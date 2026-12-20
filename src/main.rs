//! re — a fast character-based IDE for local LLMs (llmster / LM Studio).

// The binary links the `re` library rather than recompiling the same modules: one
// source of truth, faster builds, and integration tests exercise exactly this code.
use re::{config, copilot, llmster, session, tui};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Parser)]
#[command(
    name = "re",
    version,
    about = "re — terminal IDE for local LLMs (llmster)"
)]
struct Cli {
    /// Path to config file (default: $RE_CONFIG or ~/.config/re/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Start a fresh session instead of resuming the most recent one for this directory
    #[arg(long)]
    new: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Check connectivity to the llmster server and list models (no TUI)
    Probe,
    /// Create a default config file at the resolved path (and exit). With `--upgrade`, migrate
    /// an existing one instead: canonicalize renamed tool names and add built-ins introduced
    /// since it was generated (e.g. `task`), preserving everything else in the file.
    Init {
        #[arg(long)]
        upgrade: bool,
    },
    /// Show where re looks for its config
    ConfigPath,
    /// List sessions for this directory; `--rm <id>` deletes one
    Sessions {
        #[arg(long)]
        rm: Option<String>,
    },
    /// GitHub Copilot credentials (login / status / logout)
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Device-flow login against github.com or a GHE instance (--host ghe.corp.io)
    Login {
        /// GitHub Enterprise host (blank = github.com)
        #[arg(long)]
        host: Option<String>,
    },
    /// Show the stored Copilot logins (accounts) and their endpoints
    Status,
    /// Delete stored logins: `--host ghe.corp.io` removes one account (blank = github.com);
    /// without `--host` every login is removed
    Logout {
        /// Only log out of this host
        #[arg(long)]
        host: Option<String>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    init_logging();

    if let Err(e) = run(cli).await {
        eprintln!("re: error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let new_session = cli.new;
    match cli.command {
        None => tui::run_app(cli.config, new_session).await,
        Some(Command::Probe) => probe(cli.config).await,
        Some(Command::Sessions { rm }) => sessions_cli(rm),
        Some(Command::Auth { cmd }) => auth_cli(cmd).await,
        Some(Command::Init { upgrade }) => {
            let path = config::config_path(cli.config.as_deref())?;
            if !upgrade || !path.exists() {
                init_config(&path)?;
                println!("wrote default config to {}", path.display());
            } else {
                upgrade_config(&path)?;
            }
            Ok(())
        }
        Some(Command::ConfigPath) => {
            let path = config::config_path(cli.config.as_deref())?;
            if path.exists() {
                println!("{}", path.display());
            } else {
                println!(
                    "{} (does not exist yet — `re init` creates it)",
                    path.display()
                );
            }
            Ok(())
        }
    }
}

async fn probe(config_override: Option<PathBuf>) -> Result<()> {
    let path = config::config_path(config_override.as_deref())?;
    let cfg = if path.exists() {
        config::Config::load(&path)?
    } else {
        eprintln!(
            "no config at {} — using defaults (server={})",
            path.display(),
            config::Config::default().server.url
        );
        config::Config::default()
    };

    println!("re probe — server {}", cfg.server.url);
    // Copilot provider: probe the Copilot API instead of the local server.
    if cfg.copilot.enabled {
        return probe_copilot(&cfg).await;
    }
    let client = llmster::ServerClient::new(&cfg.server.url, &cfg.server.api_token);
    match client.list_models().await {
        Ok(models) => {
            if models.is_empty() {
                println!("server reachable; no models registered");
            }
            for m in &models {
                let mark = if m.loaded { "⚡ loaded" } else { "   idle  " };
                let ctx = m
                    .context_length
                    .map(|c| format!("  ctx={c}"))
                    .unwrap_or_default();
                let extra = if m.id == m.display_name {
                    String::new()
                } else {
                    format!("  ({})", m.id)
                };
                println!("{mark} {}{}{}", m.display_name, ctx, extra);
            }
            let (id, info) = client.resolve_model(&cfg.model.name).await?;
            let ctx = info
                .and_then(|i| i.context_length)
                .map(|c| format!("  ctx={c}"))
                .unwrap_or_default();
            println!("\nactive model: {}{}", id, ctx);
        }
        Err(e) => {
            eprintln!("cannot reach server: {e:#}");
            eprintln!(
                "hint: make sure llmster is running (default port 1234) and reachable from this machine."
            );
            return Ok(()); // not an exit-code error — the point of probe is diagnostics
        }
    }
    Ok(())
}

/// `re probe` with `[copilot] enabled`: resolve the token, discover the endpoint, list models.
async fn probe_copilot(cfg: &config::Config) -> Result<()> {
    let conn = match copilot::connect(
        &cfg.copilot.token,
        Some(&cfg.copilot.enterprise_domain),
        cfg.copilot.api_endpoint.as_deref(),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("copilot: {e:#}");
            return Ok(()); // diagnostics, not an exit-code error
        }
    };
    let api_base = conn.api_base;
    println!("copilot endpoint: {api_base}");
    match copilot::list_models(&api_base, &conn.token).await {
        Ok(models) => {
            if models.is_empty() {
                println!("endpoint reachable; no models listed");
            }
            for m in &models {
                let ctx = m
                    .context_length
                    .map(|c| format!("  ctx={c}"))
                    .unwrap_or_default();
                println!("  {}{}", m.display_name, ctx);
            }
        }
        Err(e) => eprintln!("model listing failed: {e:#}"),
    }
    Ok(())
}

/// One device-flow login attempt against `domain` (None = github.com): authenticate,
/// verify the endpoint serves models, persist credentials. Shared by the CLI flag and
/// the interactive menu so both paths behave identically.
async fn run_device_login(path: &std::path::Path, domain: Option<String>) -> Result<()> {
    if let Some(d) = domain.as_deref() {
        println!("logging in against GitHub Enterprise: {d}");
    }
    // Login bases follow the configured/derived hosts (tests inject local ones).
    let login_base = match domain.as_deref() {
        None => "https://github.com".to_string(),
        Some(d) => format!("https://{d}"),
    };
    let github_api = copilot::github_api_base(domain.as_deref());
    let auth = copilot::login(domain.as_deref(), &login_base, &github_api).await?;

    // Verify the endpoint actually serves models before persisting.
    let api_base = auth
        .api_endpoint
        .clone()
        .unwrap_or_else(|| copilot::copilot_base_url(auth.enterprise_domain.as_deref()));
    match copilot::list_models(&api_base, &auth.token).await {
        Ok(models) => {
            println!("\nendpoint {api_base} — {} models:", models.len());
            for m in &models {
                let ctx = m
                    .context_length
                    .map(|c| format!("  ctx={c}"))
                    .unwrap_or_default();
                println!("  {}{}", m.display_name, ctx);
            }
        }
        Err(e) => eprintln!("warning: endpoint reachable but model listing failed: {e:#}"),
    }

    let mut list = copilot::load_sessions(path).unwrap_or_default();
    copilot::upsert_session(&mut list, auth);
    copilot::save_sessions(path, &list)?;
    println!("\nsaved credentials to {}", path.display());
    Ok(())
}

/// Character-based menu for `re auth login` without `--host`:
///   1) github.com device registration (default)
///   2) GitHub Enterprise — ask for the tenant URL, e.g. https://<tenant>.ghe.com
///
/// Returns the chosen domain (None = public github.com). Std-only I/O so it works
/// over SSH and in CI-less environments; non-tty stdin falls back to option 1.
fn login_menu() -> Result<Option<String>> {
    use std::io::{BufRead, Write};

    println!("re auth — choose where to register this device:");
    println!("  1) github.com            (default)");
    println!("  2) GitHub Enterprise     (provide a tenant URL, e.g. https://<tenant>.ghe.com)");
    print!("choice [1/2]: ");
    std::io::stdout().flush()?;

    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line)? == 0 {
        // Non-interactive stdin (piped/closed): keep the historical default.
        println!("(no input — assuming github.com)");
        return Ok(None);
    }
    match line.trim() {
        "" | "1" => Ok(None),
        "2" => loop {
            print!("GHE URL (e.g. https://<tenant>.ghe.com): ");
            std::io::stdout().flush()?;
            let mut url = String::new();
            if stdin.lock().read_line(&mut url)? == 0 {
                println!("(no input — assuming github.com)");
                return Ok(None);
            }
            match copilot::normalize_domain(&url) {
                Some(d) => return Ok(Some(d)),
                None => println!("  could not parse a host from {url:?} — try again"),
            }
        },
        other => {
            println!("unknown choice {other:?} — assuming github.com");
            Ok(None)
        }
    }
}

/// `re auth login|status|logout` — GitHub Copilot credential management.
async fn auth_cli(cmd: AuthCmd) -> Result<()> {
    let path = copilot::auth_path().context("cannot determine the state directory")?;
    match cmd {
        AuthCmd::Login { host } => {
            // No --host: show a small character-based menu (github.com vs GHE tenant).
            // With --host the target is explicit and no prompt is needed.
            let domain = match host.as_deref() {
                Some(h) => copilot::normalize_domain(h),
                None => login_menu()?,
            };
            run_device_login(&path, domain).await
        }
        AuthCmd::Status => {
            let list = copilot::load_sessions(&path)?;
            if list.is_empty() {
                println!("not logged in — run `re auth login`");
                return Ok(());
            }
            for (i, a) in list.iter().enumerate() {
                let host = a.enterprise_domain.as_deref().unwrap_or("github.com");
                let ep = a
                    .api_endpoint
                    .clone()
                    .unwrap_or_else(|| copilot::copilot_base_url(a.enterprise_domain.as_deref()));
                println!(
                    "{}{host}  endpoint: {ep}  token: {}…",
                    if i == list.len() - 1 { "* " } else { "  " }, // * = default (most recent)
                    a.token.chars().take(8).collect::<String>()
                );
            }
            Ok(())
        }
        AuthCmd::Logout { host } => {
            let mut list = copilot::load_sessions(&path)?;
            match host.as_deref() {
                Some(h) => {
                    let domain = copilot::normalize_domain(h);
                    if copilot::remove_session(&mut list, domain.as_deref()) {
                        copilot::save_sessions(&path, &list)?;
                        println!(
                            "logged out of {}",
                            domain.unwrap_or_else(|| "github.com".into())
                        );
                    } else {
                        println!("no login for {h}");
                    }
                }
                None => {
                    if path.exists() {
                        std::fs::remove_file(&path)?;
                        println!("removed {} (all logins)", path.display());
                    } else {
                        println!("nothing to remove ({})", path.display());
                    }
                }
            }
            Ok(())
        }
    }
}

/// `re sessions` — list the sessions for this directory, or delete one with `--rm <id>`.
fn sessions_cli(rm: Option<String>) -> Result<()> {
    // Propagate the failure: silently falling back to "." would key sessions under a
    // bogus directory and mix unrelated projects together.
    let cwd = std::env::current_dir().context("cannot determine the current directory")?;
    let cwd = cwd.to_string_lossy().to_string();
    match session::Store::open() {
        None => println!("no sessions (cannot determine the state directory)"),
        Some(store) => {
            if let Some(id) = rm {
                store.delete(&id)?;
                println!("deleted session {id}");
                return Ok(());
            }
            let list = store.list(&cwd);
            if list.is_empty() {
                println!("no sessions for {cwd}");
                return Ok(());
            }
            println!("{} session(s) for {} (most recent first):", list.len(), cwd);
            let now = session::now_ms();
            for info in &list {
                println!(
                    "  {}  {:<9}  s:{}  {}  “{}”  ({} msgs)",
                    session::format_utc_ms(info.meta.created_ms),
                    session::format_age(info.updated_ms, now),
                    info.meta.id,
                    info.meta.model,
                    info.title,
                    info.msg_count,
                );
            }
        }
    }
    Ok(())
}

fn init_logging() {
    let log_dir = dirs::state_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("re");
    let _ = std::fs::create_dir_all(&log_dir);
    let file = log_dir.join("re.log");
    let env = tracing_subscriber::EnvFilter::new(
        std::env::var("RE_LOG").unwrap_or_else(|_| "re=info".into()),
    );
    let writer = open_log(file);
    match tracing_subscriber::registry()
        .with(env)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(move || writer.clone())
                .with_ansi(false),
        )
        .try_init()
    {
        Ok(()) => {}
        Err(e) => eprintln!("re: cannot init logging: {e}"),
    }
}

/// Thread-safe append-only log writer; rotates once to `.old` on open when > 2 MB.
#[derive(Clone)]
struct LogWriter {
    sink: Arc<Mutex<Sink>>,
}

/// Where log lines go, or nowhere at all when the disk refused us. Logging is a diagnostic, never a reason
/// not to start: an unwritable state dir (or a machine with no writable temp dir) means re runs *without*
/// logs and says so on stderr, instead of aborting before the terminal exists.
enum Sink {
    File(std::fs::File),
    Unwritable,
}

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sink::File(f) => f.write_all(buf).map(|()| buf.len()),
            Sink::Unwritable => Ok(buf.len()), // reported as written so tracing does not complain
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sink::File(f) => f.flush(),
            Sink::Unwritable => Ok(()),
        }
    }
}

fn open_log(path: PathBuf) -> LogWriter {
    if path
        .metadata()
        .map(|m| m.len() > 2_000_000)
        .unwrap_or(false)
    {
        let _ = std::fs::rename(&path, path.with_extension("old"));
    }
    let fallback = std::env::temp_dir().join("re.log");
    LogWriter {
        sink: Arc::new(Mutex::new(open_sink(&path, &fallback))),
    }
}

/// The log file at `path`, else the shared temp fallback, else nothing. Both attempts report on stderr —
/// silently losing every diagnostic is how a bug becomes unreportable.
fn open_sink(path: &Path, fallback: &Path) -> Sink {
    let open = |p: &Path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
    };
    match open(path) {
        Ok(f) => Sink::File(f),
        Err(e) => {
            eprintln!("re: cannot open log file {}: {e}", path.display());
            match open(fallback) {
                Ok(f) => Sink::File(f),
                Err(e2) => {
                    eprintln!(
                        "re: logging disabled (also failed on {}): {e2}",
                        fallback.display()
                    );
                    Sink::Unwritable
                }
            }
        }
    }
}

impl std::io::Write for LogWriter {
    /// A poisoned lock means some thread panicked *inside* a log write — not that the file is damaged.
    /// Recovering keeps diagnostics alive; propagating the panic would silence the log exactly when it is
    /// most needed, and can re-enter from the panic path itself.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut g = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        g.write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let mut g = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        g.flush()
    }
}

/// Create the default config (never overwrites an existing file).
fn init_config(path: &std::path::Path) -> Result<()> {
    if path.exists() {
        return Err(anyhow::anyhow!("{} already exists", path.display()));
    }
    let cfg = config::Config::default();
    config::Config::save(path, &cfg).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Migrate an existing config in place (`re init --upgrade`): canonicalize renamed tool names
/// and append built-ins added since the file was generated. Everything else is preserved as-is;
/// each change is printed so the user can trim `agent.allow_tools` afterwards (an upgrade adds
/// every current built-in, including ones that may have been deliberately removed before).
fn upgrade_config(path: &std::path::Path) -> Result<()> {
    let mut cfg = config::Config::load(path)?;
    let (tools, changes) = re::tools::upgrade_allow_tools(&cfg.agent.allow_tools);
    if changes.is_empty() {
        println!("{} is already up to date", path.display());
        return Ok(());
    }
    println!("upgrading {}:", path.display());
    for c in &changes {
        println!("  agent.allow_tools: {c}");
    }
    cfg.agent.allow_tools = tools;
    config::Config::save(path, &cfg).with_context(|| format!("writing {}", path.display()))?;
    println!("saved — remove any added tool you don't want enabled");
    Ok(())
}

#[cfg(test)]
mod log_tests {
    use super::*;
    use std::io::Write;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("re-test-log-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A panic inside a log write poisons the mutex. Every later diagnostic must still land: losing the log
    /// at exactly the moment something went wrong is how a bug becomes unreportable, and the panic path can
    /// itself log — so re-panicking here could recurse.
    #[test]
    fn logging_survives_a_poisoned_lock() {
        let dir = temp("poison");
        let path = dir.join("re.log");
        let mut writer = open_log(path.clone());

        // Clone the writer: `clone` shares the same `Arc<Mutex<..>>`, so panicking under *this* handle's lock
        // poisons the very mutex `writer` will next use. Poisoning is per-mutex — locking a fresh one proves
        // nothing, which is how this test was first written and passed for the wrong reason.
        let sibling = writer.clone();
        std::thread::spawn(move || {
            let _g = sibling.sink.lock().unwrap();
            panic!("simulated failure inside a log write");
        })
        .join()
        .ok();

        writer
            .write_all(b"still logging\n")
            .expect("logging must not fail after poisoning");
        writer.flush().unwrap();
        let logged = std::fs::read_to_string(&path).unwrap();
        assert!(logged.contains("still logging"), "got {logged:?}");
    }

    /// Neither the state dir nor the temp fallback is writable: re must start anyway, with logging off and a
    /// note on stderr — not abort before the terminal exists.
    #[test]
    fn an_unwritable_log_disables_logging_instead_of_panicking() {
        // /dev/null cannot be a directory, so both opens fail with ENOTDIR regardless of permissions or uid.
        let sink = open_sink(
            Path::new("/dev/null/re.log"),
            Path::new("/dev/null/also-re.log"),
        );
        assert!(matches!(sink, Sink::Unwritable));

        let mut writer = LogWriter {
            sink: Arc::new(Mutex::new(sink)),
        };
        // `write_all` returns (), so the sink's own contract is what matters: it accepts the bytes.
        writer.write_all(b"dropped\n").unwrap();
        writer.flush().unwrap();
    }

    /// The happy path still writes, and rotation moves an oversized file aside rather than appending forever.
    #[test]
    fn a_writable_log_is_written_and_rotated() {
        let dir = temp("write");
        let path = dir.join("re.log");
        std::fs::write(&path, "x".repeat(2_000_001)).unwrap();

        let mut writer = open_log(path.clone());
        writer.write_all(b"after rotation\n").unwrap();
        assert!(
            dir.join("re.old").exists(),
            "the oversized file was rotated aside"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after rotation\n");
    }
}
