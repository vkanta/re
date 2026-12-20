//! `/login` — the Copilot account manager: device-flow login/logout, the overlay's key handling,
//! the usage-bar quota fetch with its follow-up schedule, and re-resolving the Copilot connection
//! after an in-TUI login/logout.

use std::time::Instant;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::copilot;
use crate::openai::LlmClient;

use super::app::{App, LoginState, MsgKind, View, WaitingLogin};
use super::keys::Action;

/// The saved logins as they are on disk (empty when none / unreadable).
fn load_login_sessions() -> Vec<copilot::StoredAuth> {
    copilot::auth_path()
        .and_then(|p| copilot::load_sessions(&p).ok())
        .unwrap_or_default()
}

pub(crate) fn open_login(app: &mut App) {
    app.view = View::Login(LoginState {
        sel: 0,
        sessions: load_login_sessions(),
        pending_logout: None,
        entering_url: false,
        url: String::new(),
        waiting: None,
    });
}

/// What a key means for the login overlay (decided without holding a borrow of `app`).
enum LoginAct {
    None,
    Close,
    Start(Option<String>),
    Logout(Option<String>),
    Info(String),
    Err(String),
}

pub(crate) async fn login_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let no_ctrl = !k.modifiers.contains(KeyModifiers::CONTROL);
    let act = match &mut app.view {
        View::Login(st) => {
            if st.entering_url {
                url_entry_act(st, k, no_ctrl)
            } else if st.waiting.is_some() {
                waiting_act(k)
            } else {
                list_act(st, k, no_ctrl)
            }
        }
        _ => return Ok(Action::Continue),
    };
    apply_login_act(app, act).await;
    Ok(Action::Continue)
}

/// URL entry mode: every key edits the tenant URL.
fn url_entry_act(st: &mut LoginState, k: KeyEvent, no_ctrl: bool) -> LoginAct {
    match k.code {
        KeyCode::Esc => {
            st.entering_url = false;
            st.url.clear();
            LoginAct::None
        }
        KeyCode::Backspace => {
            st.url.pop();
            LoginAct::None
        }
        KeyCode::Enter => {
            let url = std::mem::take(&mut st.url);
            st.entering_url = false;
            match copilot::normalize_domain(&url) {
                Some(d) => LoginAct::Start(Some(d)),
                None => LoginAct::Err(format!("cannot parse a host from {url:?}")),
            }
        }
        KeyCode::Char(c) if no_ctrl && c.is_ascii_graphic() => {
            st.url.push(c);
            LoginAct::None
        }
        _ => LoginAct::None,
    }
}

/// A device flow runs in the background; only closing is allowed.
fn waiting_act(k: KeyEvent) -> LoginAct {
    match k.code {
        KeyCode::Esc => LoginAct::Close,
        _ => LoginAct::None,
    }
}

/// The account list plus the two action rows ("log in to github.com", "GitHub Enterprise…").
fn list_act(st: &mut LoginState, k: KeyEvent, no_ctrl: bool) -> LoginAct {
    let n = st.sessions.len() + 2; // session rows + two action rows
    match k.code {
        KeyCode::Esc => LoginAct::Close,
        KeyCode::Up | KeyCode::Char('k') if no_ctrl => {
            st.sel = st.sel.saturating_sub(1);
            st.pending_logout = None;
            LoginAct::None
        }
        KeyCode::Down | KeyCode::Char('j') if no_ctrl => {
            st.sel = (st.sel + 1).min(n - 1);
            st.pending_logout = None;
            LoginAct::None
        }
        KeyCode::Enter => match st.sessions.get(st.sel) {
            Some(a) => {
                let ep = a
                    .api_endpoint
                    .clone()
                    .unwrap_or_else(|| copilot::copilot_base_url(a.enterprise_domain.as_deref()));
                LoginAct::Info(format!(
                    "{} — endpoint {ep} · token {}…",
                    a.enterprise_domain.as_deref().unwrap_or("github.com"),
                    a.token.chars().take(8).collect::<String>()
                ))
            }
            // Action row 0: log in to github.com; row 1: GHE (ask for the URL).
            None if st.sel == st.sessions.len() => LoginAct::Start(None),
            _ => {
                st.entering_url = true;
                st.url.clear();
                LoginAct::None
            }
        },
        KeyCode::Char('d') if no_ctrl => match st.pending_logout {
            Some(i) if i == st.sel && st.sessions.get(i).is_some() => {
                let host = st.sessions[i].enterprise_domain.clone();
                st.pending_logout = None;
                LoginAct::Logout(host)
            }
            _ => {
                st.pending_logout = (st.sel < st.sessions.len()).then_some(st.sel);
                LoginAct::None
            }
        },
        _ => LoginAct::None,
    }
}

async fn apply_login_act(app: &mut App, act: LoginAct) {
    match act {
        LoginAct::Close => app.view = View::Main,
        LoginAct::Start(host) => start_login(app, host).await,
        LoginAct::Logout(host) => logout_account(app, host).await,
        LoginAct::Info(m) => app.status_msg = Some((m, MsgKind::Info)),
        LoginAct::Err(m) => app.status_msg = Some((m, MsgKind::Error)),
        LoginAct::None => {}
    }
}

/// Start a device-flow login for `host` (None = github.com): request the code synchronously
/// (one short HTTP round-trip), then poll in the background — the result comes back as an
/// [`crate::agent::AgentEvent::LoginFinished`] even after the overlay is closed.
async fn start_login(app: &mut App, host: Option<String>) {
    let login_base = match &host {
        None => "https://github.com".to_string(),
        Some(d) => format!("https://{d}"),
    };
    let client_id = copilot::client_id_for(host.as_deref());
    match copilot::start_device_flow(&login_base, client_id).await {
        Ok(code) => {
            let tx = app.agent_tx.clone();
            let (host_for_task, host_for_view) = (host.clone(), host);
            let shown = (code.verification_uri.clone(), code.user_code.clone());
            tokio::spawn(async move {
                let res: Result<copilot::StoredAuth, String> = async {
                    let token =
                        copilot::poll_device_token(&login_base, client_id, &code, |_| {}).await?;
                    Ok(copilot::stored_for(token, host_for_task.as_deref()).await)
                }
                .await
                .map_err(|e: anyhow::Error| format!("{e:#}"));
                let _ = tx.send(crate::agent::AgentEvent::LoginFinished(host_for_task, res));
            });
            if let View::Login(st) = &mut app.view {
                st.waiting = Some(WaitingLogin {
                    host: host_for_view,
                    verification_uri: shown.0,
                    user_code: shown.1,
                });
            }
        }
        Err(e) => app.status_msg = Some((format!("device login failed: {e:#}"), MsgKind::Error)),
    }
}

/// Remove a saved login and re-resolve the Copilot connection (the removed account may be
/// the one in use).
async fn logout_account(app: &mut App, host: Option<String>) {
    let label = host.clone().unwrap_or_else(|| "github.com".into());
    if let Some(p) = copilot::auth_path() {
        let mut list = load_login_sessions();
        if copilot::remove_session(&mut list, host.as_deref()) {
            if let Err(e) = copilot::save_sessions(&p, &list) {
                app.status_msg = Some((format!("could not save: {e:#}"), MsgKind::Error));
            }
        }
    }
    if let View::Login(st) = &mut app.view {
        st.sessions = load_login_sessions();
        st.sel = st.sel.min(st.sessions.len().saturating_add(1));
        st.pending_logout = None;
    }
    app.status_msg = Some((format!("logged out of {label}"), MsgKind::Info));
    reconnect_copilot(app).await;
}

/// The background device flow finished (even after the overlay closed): save the new login and
/// refresh whatever snapshot is on screen.
pub(crate) fn on_login_finished(
    app: &mut App,
    host: Option<String>,
    res: Result<copilot::StoredAuth, String>,
) {
    let label = host.clone().unwrap_or_else(|| "github.com".into());
    match res {
        Ok(auth) => {
            if let Some(p) = copilot::auth_path() {
                let mut list = load_login_sessions();
                copilot::upsert_session(&mut list, auth);
                if let Err(e) = copilot::save_sessions(&p, &list) {
                    app.status_msg =
                        Some((format!("login ok but saving failed: {e:#}"), MsgKind::Error));
                }
            }
            // Refresh the overlay snapshot even when it was closed meanwhile.
            if let View::Login(st) = &mut app.view {
                st.waiting = None;
                st.sessions = load_login_sessions();
                st.pending_logout = None;
            }
            app.status_msg = Some((format!("logged in to {label}"), MsgKind::Info));
        }
        Err(e) => {
            if let View::Login(st) = &mut app.view {
                st.waiting = None;
            }
            app.status_msg = Some((format!("login to {label} failed: {e}"), MsgKind::Error));
        }
    }
}

/// Re-resolve the Copilot connection after an in-TUI login/logout (new token, possibly a new
/// host) and refresh the merged model list + request routing. No-op when `[copilot]` is off.
pub(crate) async fn reconnect_copilot(app: &mut App) {
    if !app.cfg.copilot.enabled {
        return;
    }
    let mut llm = LlmClient::new(&app.cfg.server.url, &app.cfg.server.api_token)
        .with_stream_idle(std::time::Duration::from_secs(
            app.cfg.server.stream_idle_secs,
        ))
        .with_first_token(std::time::Duration::from_secs(
            app.cfg.server.first_token_secs,
        ));
    app.models.retain(|m| !m.via_copilot); // the old account's models go away with it
    app.copilot_ctx = None;
    app.copilot_github_api = None;
    app.quota = None; // belongs to the old account
    app.quota_stale = false;
    match copilot::connect(
        &app.cfg.copilot.token,
        Some(&app.cfg.copilot.enterprise_domain),
        app.cfg.copilot.api_endpoint.as_deref(),
    )
    .await
    {
        Ok(conn) => match copilot::list_models(&conn.api_base, &conn.token).await {
            Ok(list) => {
                let ids: Vec<String> = list.iter().map(|m| m.id.clone()).collect();
                for m in list {
                    if !app.models.iter().any(|x| x.id == m.id) {
                        app.models.push(m);
                    }
                }
                llm = llm.add_copilot_backend(&conn.api_base, &conn.token, &ids);
                app.copilot_github_api = Some(conn.github_api);
                app.copilot_ctx = Some((conn.api_base, conn.token));
            }
            Err(e) => tracing::warn!("copilot reconnect: listing failed: {e:#}"),
        },
        Err(e) => tracing::warn!("copilot reconnect: {e:#}"),
    }
    app.agent.set_llm(llm);
    refresh_quota(app, false);
}

// ---------------------------------------------------------------------------
// Usage bar (quota)
// ---------------------------------------------------------------------------

/// GitHub's usage API lags the reply by minutes. Measured on a token-billing GHE tenant (three
/// single replies, polled every 5 s): the figure moved 156 s, 310 s and 311 s after the reply —
/// it looks like a refresh cycle of about 5 minutes. The fetch right after a turn therefore
/// shows the old figure. Follow-up fetches, as delays after the previous one (cumulative 5 s,
/// 20 s, 1 min, then every minute up to 7 min), pick the settled value up; the early stop in
/// `quota_settled` ends them once it has, but never before `QUOTA_MIN_FOLLOW`.
const QUOTA_FOLLOW_UPS: [std::time::Duration; 9] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(40),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
];

/// The follow-ups may not stop early before this long after the reply: the API updates in
/// steps about 5 minutes apart, and an earlier reply's step landing first would otherwise look
/// like "settled" while this reply's credits are still to come.
const QUOTA_MIN_FOLLOW: std::time::Duration = std::time::Duration::from_secs(330);

/// Stop following up once at least `QUOTA_MIN_FOLLOW` has passed since the reply, the figure
/// moved off its pre-turn value, and two fetches in a row agree (a free model never moves; that
/// case just runs out the list).
fn quota_settled(
    baseline: Option<copilot::Quota>,
    prev: Option<copilot::Quota>,
    cur: Option<copilot::Quota>,
    since_reply: std::time::Duration,
) -> bool {
    since_reply >= QUOTA_MIN_FOLLOW && cur.is_some() && cur == prev && cur != baseline
}

/// Fetch usage in the background from the account's own host. With `follow_up` (after a turn)
/// it fetches again after each `QUOTA_FOLLOW_UPS` delay until the figure settles. A newer
/// refresh aborts the previous task. No-op when the bar is off or nobody is logged in to Copilot.
pub(crate) fn refresh_quota(app: &mut App, follow_up: bool) {
    if !app.usage_bar {
        return;
    }
    let (Some((_, token)), Some(github_api)) = (&app.copilot_ctx, &app.copilot_github_api) else {
        return;
    };
    let (token, github_api, tx) = (token.clone(), github_api.clone(), app.agent_tx.clone());
    if let Some(old) = app.quota_task.take() {
        old.abort();
    }
    let baseline = app.quota;
    let started = Instant::now();
    app.quota_task = Some(tokio::spawn(async move {
        let mut prev = copilot::fetch_quota(&token, &github_api).await;
        let _ = tx.send(crate::agent::AgentEvent::Quota(prev));
        if !follow_up {
            return;
        }
        for delay in QUOTA_FOLLOW_UPS {
            tokio::time::sleep(delay).await;
            let cur = copilot::fetch_quota(&token, &github_api).await;
            let _ = tx.send(crate::agent::AgentEvent::Quota(cur));
            if quota_settled(baseline, prev, cur, started.elapsed()) {
                return;
            }
            prev = cur;
        }
    }));
}

/// `/usage:on|off`: show or hide the title-bar usage bar for this run; returns the status line.
pub(crate) fn set_usage_bar(app: &mut App, on: bool) -> String {
    app.usage_bar = on;
    if !on {
        return "usage bar off".into();
    }
    refresh_quota(app, false);
    if app.copilot_ctx.is_some() {
        "usage bar on".into()
    } else {
        "usage bar on — shows once you are logged in to GitHub Copilot (/login)".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_follow_up_stops_once_the_figure_moved_and_settled() {
        let q = |used| {
            Some(copilot::Quota {
                used,
                limit: 100,
                unlimited: false,
            })
        };
        let late = QUOTA_MIN_FOLLOW;
        assert!(
            !quota_settled(q(10), q(10), q(10), late),
            "unchanged since before the turn: keep going"
        );
        assert!(!quota_settled(q(10), q(10), q(12), late), "still moving");
        assert!(
            quota_settled(q(10), q(12), q(12), late),
            "moved and two fetches agree"
        );
        assert!(
            !quota_settled(q(10), None, None, late),
            "failed fetches never count as settled"
        );
        assert!(
            quota_settled(None, q(5), q(5), late),
            "first ever figure counts as a change"
        );
    }

    #[test]
    fn quota_follow_up_never_stops_before_the_minimum_window() {
        let q = |used| {
            Some(copilot::Quota {
                used,
                limit: 100,
                unlimited: false,
            })
        };
        let early = QUOTA_MIN_FOLLOW - std::time::Duration::from_secs(1);
        // An earlier reply's step landed (moved + agreeing) but this reply's may still be due.
        assert!(
            !quota_settled(q(10), q(12), q(12), early),
            "too early to trust a settled figure"
        );
        assert!(
            quota_settled(q(10), q(12), q(12), QUOTA_MIN_FOLLOW),
            "the floor itself is enough"
        );
        // The window must outlast the measured ~5 min API step (156-311 s).
        assert!(QUOTA_MIN_FOLLOW.as_secs() > 311);
        // And the follow-up list must run past the window, or it could never settle in time.
        let total: u64 = QUOTA_FOLLOW_UPS.iter().map(|d| d.as_secs()).sum();
        assert!(total > QUOTA_MIN_FOLLOW.as_secs());
    }
}
