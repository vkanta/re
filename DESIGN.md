# re — character-based IDE for local models

A fast, lightweight terminal (character) IDE for chatting with and delegating to local
models served by **llmster** (LM Studio's headless daemon), OpenAI-compatible.

`re` = rust editor: a ratatui TUI around an agent loop that can read, search, write and
edit files in your workspace, run shell commands, show diffs for every mutation, and call
MCP tools defined in TOML config.

## Goals / non-goals

**Goals (v1)**
- Sub-second startup; streaming token output straight from llmster (SSE).
- Auto-detect the *active* model: `GET /api/v1/models` → first LLM with
  `loaded_instances`; fallback to `GET /v1/models` first entry.
- Built-in tools: `search`, `read`, `write`, `edit`, `bash` (shell, timeout-capped),
  `web_fetch` (page fetch + keyless web search via curl: Bing RSS/JSON → HTML → DuckDuckGo).
  Every file mutation renders a unified diff (inline summary + full-screen viewer).
- MCP servers declared in config (stdio JSON-RPC) become model-callable tools.
- System prompt, sampling params (`temperature`, `top_p`, `top_k`, `max_tokens`),
  thinking level for Qwen4-style models (`reasoning_effort`, cycled at runtime with `ctrl+t`),
  server URL/token all live in one TOML file **and** are editable from the TUI at runtime.

**Non-goals (v1)**: HTTP/SSE MCP transport, remote editors, model
management actions (load/unload) — listed as roadmap. Image/vision input landed later: image file paths
and image URLs named in a prompt are sent as multimodal `image_url` content parts (`agent/vision.rs`).

## Architecture

```mermaid
flowchart LR
  subgraph TUI thread [tokio current_thread runtime]
    EV[crossterm events + AgentEvent mpsc] --> SM[App state machine]
    SM -- draw --> RT[ratatui Terminal]
    SM -- send prompt / cancel | save config | pin model --> AG
  end
  subgraph Agent task [same runtime, spawned]
    AG[Agent loop: stream → tools → repeat] --> OA[OpenAI streaming client]
    AG --> REG[Tool registry]
    REG --> BUILTIN[built-ins search/read/write/edit/bash/web_fetch]
    REG --> MCP[MCP clients ×N]
  end
  OA -- SSE chunks --> SM
  BUILTIN -. diff .-> SM
```

One runtime, two cooperating async tasks. The agent task never touches the terminal; it
emits an `AgentEvent` stream (`Token`, `ToolStart/Done`, `Note`, `Finished`, `Compacted`). Cancellation
is a shared `AtomicBool`; Ctrl+C flips it and drops the SSE body mid-stream. File tools run
via `spawn_blocking`; `bash` is async-native with a per-call timeout (default 60 s, cap
300 s) plus `kill_on_drop`, so neither can stall rendering. Dispatch enforces
`agent.allow_tools`: a tool that exists but is not enabled is refused at call time.

## Modules

| file | responsibility |
|---|---|
| `main.rs` | clap CLI: `re` (chat, default; `--new` skips auto-resume), `re probe`, `re init`, `re config-path`, `re sessions [--rm <id>]`; tracing → `$XDG_STATE_HOME/re/re.log` |
| `config.rs` | TOML schema, defaults, load/save (atomic tmp+rename), path precedence `--config > $RE_CONFIG > ~/.config/re/config.toml` |
| `llmster.rs` | model discovery + active-model detection; server health probe |
| `openai.rs` | `/v1/chat/completions` streaming client: SSE line parser, tool-call delta accumulation by index |
| `agent.rs` | the loop: system+history → stream → execute tool calls → append results → repeat until the model stops calling tools (esc cancels); auto-compaction (`compact`: summarize everything older than a user-boundary tail, protocol-safe) and the chars/4 history token estimator |
| `tools/mod.rs` | registry + built-ins; output contracts (truncation caps, binary detection) |
| `diff.rs` | `similar`-based unified diff (+context 3) and `+N −M` stats |
| `mcp.rs` | stdio JSON-RPC 2.0 client: Content-Length framing, id-correlated requests, initialize handshake, `tools/list`, `tools/call`; dead-process detection |
| `session.rs` | session store + persistence: JSONL files under `$XDG_STATE_HOME/re/sessions/`, pid-file locking with stale reclamation, append-or-atomic-rewrite sync, torn-line tolerance on load |
| `tui/*` | event loop, state machine, views (transcript/input/sidebar/statusline), modals (settings form + prompt editor, diff viewer, models picker, sessions picker, help), line-based renderer for model output (the `OUTPUT_FORMAT` contract appended to every system prompt), theme (dark/light) |
| `tui/complete.rs` | Tab-completion popup: `/command`, `@file`, bare path tokens; capped/timed workspace index, ranking, popup key routing |
| `tui/suggest.rs` | prompt completion while typing. `Suggester`: n-gram table (word counts + word-after-word counts, bigrams never span lines or code) rebuilt from `History::prompts()` only when `History::revision()` changes; a candidate must extend the typed prefix (≥2 letters), the one most often following the previous word wins, ties go alphabetical. Quiet for paths/`@mentions`/flags/identifiers/open backtick spans, `/command` lines, mid-line carets. `ModelGhost` holds the model's continuation for one exact input text and shrinks as it is typed; `clean_model_output` reduces raw model text to one capped line |
| `tui/wrap.rs` | word-wrap layout for the input box (row breaking, caret row, cell widths) shared by renderer, height calc and Up/Down |
| `tui/history.rs` · `histsearch.rs` | prompt history: JSONL store (newest 500, cleared drafts kept in memory only), Up/Down recall with draft stash; `ctrl+r` search helpers (all-words match, hit ranges, scroll window) |
| `tui/queue.rs` | bounded FIFO (3) for prompts typed while a turn runs; `Full` rejection keeps the draft |
| `tui/mention.rs` | `@path` expansion on send: workspace-only, text-only, size-capped; `split` hides the bodies when a session is replayed |
| `tui/toollabel.rs` | compact tool-row labels (`read src/a.rs:10-40`) from the truncated JSON preview; expanded-output line capping |
| `tui/mermaid.rs` | native rendering of ` ```mermaid ` fences in assistant answers: `merman` (headless pure-Rust Mermaid; dependency trimmed to the parsers + ASCII target, no SVG engines) lays a diagram out within the transcript pane width — `Paragraph` wrapping would mangle box-drawing — with a per-thread (width, source) cache so layout runs once per diagram, not once per frame. Unparseable input or too-narrow panes return `None` and the caller shows the raw fence body |
| `tui/mesh.rs` | native rendering of ` ```wireframe ` / ` ```quadmesh ` fences: `v x y z` vertices and `f i j k [l]` faces are parsed, rotated (fixed yaw/pitch) and projected onto a character canvas fitted to the pane width — wireframe draws every edge see-through with `+` at vertices; quad mesh splits quads into triangles and fills them with flat Lambertian shading through a z-buffer (hidden surfaces removed), face seams deliberately not overdrawn so organic silhouettes stay clean. Per-thread cache like mermaid; unparseable input or too-narrow panes return `None` and the caller shows the raw fence body |
| `tui/scroll.rs` | transcript block offsets and previous/next-prompt jumps |

## Config schema (`~/.config/re/config.toml`)

```toml
[server]
url = "http://192.168.2.27:1234"   # llmster base URL, no /v1 suffix
api_token = ""                     # optional Bearer token
# stream_idle_secs = 300           # max silence *between* SSE chunks before a stream is failed
#                                  # (then retried); raise for servers that buffer long thinking
# first_token_secs = 600           # same guard for the wait before the first chunk — prefill scales
#                                  # with prompt size, so it gets its own (longer) budget

[model]
name = ""          # empty = auto-detect active model each start
temperature = 0.2
top_p = 0.95
top_k = 20         # passed through in the request body; servers ignore unknown fields
# max_tokens = 4096   # omitted (default) = auto: not sent per-request; the meter/compaction
#                     # budget comes from the server-reported window of the selected model
# reasoning_effort = "high"   # Qwen4-style thinking level: none|minimal|low|medium|high|xhigh;
                              # omit = don't send (server default); ctrl+t overrides at runtime

[system]
prompt = "You are re, ...see DEFAULT_SYSTEM_PROMPT"

[agent]
allow_tools = ["search", "read", "write", "edit", "lsp_definition", "lsp_references",
               "lsp_hover", "lsp_symbols", "bash", "web_fetch", "task"]
subagents = true     # the `task` tool; false removes it even if listed above
max_parallel = 2     # most subagents one `task` call may spawn at once (hard cap 8);
                     # also editable from the in-app Settings page (agent.max_parallel row)
scout_model = ""     # model for read-only `scout` subagents; "" = same as the parent

[[mcp]]            # repeatable; stdio servers only in v1
name = "myserver"
command = "/usr/local/bin/mcpsrv"
args = []
env = {}
cwd = ""           # optional working directory for the server process

[session]
auto_resume = true   # resume the most recent session for this cwd on start

[context]
auto_compact = true  # summarize older history at a turn boundary when estimated
                     # context reaches threshold × budget (server-reported window, or
                     # [model].max_tokens when explicitly set)
threshold = "auto"   # "auto" (75% of the budget) or a fraction 0.05–1.0, e.g. 0.5; drawn as
                     # the │ marker on the ctx meter. `config::CompactThreshold`: bare numbers
                     # from older configs still load; out-of-range ones are clamped at use

[ui]
theme = "dark"     # dark | light
sidebar = true
suggest = true     # ghost-text word completion from prompt history
model_suggestions = false  # model-written continuation while typing (opt-in: it sends the
                           # typed text and recent messages to the provider)
```

Save is a full serde round-trip (we own every field) followed by atomic replace. The TUI's
settings view (sections Server · Model · Context · UI & prompt, a hint line for the selected row; `context.auto_compact` and `context.threshold` sit together, the first toggled with ←/→, the second `auto`, `0.50` or `50%`) edits a copy; `Ctrl+S` persists and the agent picks it up on the next request
— no restart needed.

`agent.allow_tools` is an explicit allow-list that fully replaces the built-in defaults, so
a config written before a new tool shipped does not pick it up automatically (e.g.
`web_fetch`). Fix: add the name to the list, or delete the key to restore all defaults.

## OpenAI protocol notes

- Request: standard `chat/completions`, `stream: true`. Body always carries `temperature`
  and `top_p`; `max_tokens` only when `[model].max_tokens` is set (unset = server default);
  `top_k` is an extra field llmster accepts (LM Studio sampling
  params) and other servers ignore. Thinking level rides as top-level `reasoning_effort`
  (Qwen4-style; llmster validates it server-side — unknown values get a structured 400
  listing the supported set, while `chat_template_kwargs` variants are silently ignored).
- SSE: buffer by `\n`, dispatch on `data:` payloads, terminate on `[DONE]`. A chunk may
  carry both `delta.content` and `delta.tool_calls[]`; tool calls arrive **incrementally**
  (`index` identifies the call; `id`/`name` in the first fragment, `function.arguments` as
  string pieces). The accumulator merges by index into `{id, name, arguments}`.
- `finish_reason`: `stop` (or `end_turn`) → done with text; `tool_calls` → execute and loop.
- Tool round-trip: assistant message keeps its `tool_calls`; each result goes back as a
  `role:"tool"` message with matching `tool_call_id`.

## Tools contract

All paths resolve relative to the app's working directory unless absolute. Output is plain
text for the model, capped (~8 KB search, ~30 KB read) with an explicit truncation note —
models must cope, so caps are stated in tool descriptions.

`DEFAULT_SYSTEM_PROMPT` (`src/config.rs`) states an explicit tool priority ahead of the
rules list: search/read for inspection and write/edit for changes, bash only for what those
cannot do (builds, tests, git, package managers). This is not stylistic — `write`/`edit`
report the language server's diagnostics on the new content directly in the tool result and
keep LSP clients' open buffers in sync (`with_lsp_errors`, `LSP_REPORT_WAIT`); a file
changed via `bash` only gets a best-effort, delayed `didChangeWatchedFiles` refresh with no
diagnostics returned to the model (`notify_lsp_bash_edits`). A model that defaults to
`bash cat`/`sed`/`grep` for in-workspace files pays for that in both tokens (unstructured,
uncapped-by-design output) and in losing the actual-time diagnostics loop; the prompt says
so plainly because models otherwise default to shell habits learned elsewhere.

| tool | args | behavior / diff rule |
|---|---|---|
| `search` | `pattern`, `path?`, `glob?`, `max_results?≤500` | regex over files via `ignore::WalkBuilder` (respects `.gitignore`); skips >1 MB and binary; emits `rel/path:LINE:text`; default 200 results |
| `read` | `path`, `start_line?`, `end_line?` | numbered lines `   12→code`; binary detect = NUL in first 8 KB → error; 30 KB cap with note |
| `write` | `path`, `content` | creates parents; **diff against previous content when the file existed** |
| `edit` | `path`, `old_string`, `new_string`, `replace_all?`, `near_line?` | exact literal match first (`src/tools/edit_anchor.rs`); only if that finds nothing does a whitespace-insensitive pass try, collapsing runs and trimming both sides so drifted indentation still matches — the result then says `(matched ignoring whitespace differences)`. Several candidates: `replace_all` takes them all, `near_line` picks the closest by line distance, an exact tie is refused rather than guessed. Replacement is verbatim over the matched span (no re-indentation); returns unified diff of the whole file (context 3) |
| `bash` | `command`, `timeout?≤300s (default 60)` | runs `/bin/sh -c` in the workspace root; output = exit code + stdout/stderr, each stream capped at 8 KB; non-zero exit or timeout → failed outcome with a one-line summary |
| `web_fetch` | `url`, or `query` + `max_results?≤20 (default 8)` | **Fetch** (`url`): http(s) only, every redirect hop resolved and vetted for public addresses before curl is pinned to it with `--resolve`; body capped at 5 MB; HTML → readable text (script/style/nav dropped, `<main>`/`<article>` preferred over page chrome), JSON/text passed through, binaries refused. **Search** (`query`): keyless endpoints fetched via **curl** (its browser-like TLS fingerprint passes bot checks that embedded clients fail), tried in order until one answers with organic results — Bing's *structured* feeds first (`search?format=rss`, then `format=json`, both carrying the real destination URL so no redirect has to be decoded), then Bing HTML and DuckDuckGo's HTML endpoint as a last resort; numbered title/url/snippet lines, snippet cut on word boundaries (~40 words); 30 s timeout per provider; challenge pages detected (unambiguous markers in a small body only — a large page that merely mentions "captcha" is content) and skipped; all providers blocked → error naming each one instead of reporting "no results" |
| `lsp_definition` / `lsp_references` / `lsp_hover` | `path`, `line`, `column?` (1-based in and out; LSP counts from 0) | read-only language-server questions over the client that already runs for diagnostics (`LspManager::request_for`, which starts the server, syncs the file and checks the provider capability first). Locations render as `path:line:` plus the source line so a hit can be judged without another `read`; capped at 60 with the rest counted. A server that has just started answers nothing while it indexes: the tool waits up to 5 s with backoff, then says `(may still be indexing)` rather than reporting a miss |
| `lsp_symbols` | `path` | one file's outline — nested `DocumentSymbol[]` indented by depth, flat `SymbolInformation[]` handled too (rust-analyzer answers that shape when the client declares no hierarchical support); kinds are the protocol's own numbering, capped at 300 entries |
| `task` | `tasks: [{task, agent?}]` (1..=`max_parallel`, default cap 2, hard cap 8) | spawns one throwaway [`Agent`] per entry, all run concurrently (`join_all`); see "Subagents" below |

Diff semantics: computed *before* writing for `edit`; after reading old content for
`write`. Diff text is stored on the transcript block, summarized as `+N −M`, viewable in a
full-screen color viewer (`ctrl+d`).

### Subagents (`task`, `src/tools/subagent.rs`)

Design goal: let the model fan independent work out in parallel (research, multi-file
edits) without paying for it in the parent's context the way a serial chain of tool calls
would. Modeled loosely on the "scout vs. worker" split used by other multi-agent TUI
coding tools (read-only cheap research agents vs. full-capability edit agents), adapted to
re's existing `Agent`/`Registry` types instead of introducing a second agent runtime.

Mechanics:
- `SubagentRunner` owns the pieces needed to build a child agent: workspace root, a cloned
  `LlmClient`, the parent's enabled tool names (for `worker`), parent model id, optional
  scout model id, and `max_parallel` (also surfaced as an editable row in the Settings
  page, `agent.max_parallel`, validated against `MAX_PARALLEL` on save).
- Each `task` call builds one fresh `Agent` per entry — own `Registry`, own (empty) history
  — and drives it with `Agent::run_turn` exactly like a normal top-level turn, just with a
  short, role-specific system prompt instead of the user's configured one.
- `scout` gets a fixed read-only tool list (`search`, `read`, the four `lsp_*` queries,
  `web_fetch`) and, when
  configured, a cheaper model (`[agent].scout_model`); `worker` gets the parent's full tool
  list minus `task` itself (depth-1 only — no recursive spawning) and always the parent
  model, since it may edit files.
- All entries in one call run concurrently via `futures_util::future::join_all`; the tool
  call returns once every subagent has finished (or timed out / been cancelled).

Token-consumption choices (the actual point of the feature, not just an implementation
detail):
- **No shared history.** A subagent sees only its `task` text plus `AGENTS.md` — never the
  parent's transcript. This keeps the per-subagent prompt tiny and forces the caller to
  state every needed fact explicitly, instead of silently re-sending the whole
  conversation N times (the dominant cost of naive multi-agent fan-out).
- **Compressed return, not a transcript.** Only the subagent's last assistant message
  reaches the parent (via the tool result), capped at `RESULT_CAP_CHARS` (4000 chars) with
  a truncation marker — the parent's history never contains a subagent's intermediate tool
  calls/results, only its verdict.
- **Cheaper research by default.** `scout`'s smaller tool list means fewer tool-spec tokens
  per request; `reasoning_effort: Low` is forced for all subagents (they are meant to be
  quick, bounded tasks, not deep multi-step reasoning).
- **Parent prompt stays byte-stable.** The parent's own system prompt/tool specs are
  unaffected by which subagents ran — nothing about `task` execution leaks into the
  parent's next-request cache key.

Safety/liveness:
- Writers are serialised: every `worker` task takes one lock per `task` call (`writer_permit`) because they share
  the parent's working tree, while read-only scouts fan out freely. See TODO.md for what real isolation would need.
- `SUBAGENT_TIMEOUT` (900 s) wraps each subagent's `run_turn` in `tokio::time::timeout`; on
  expiry the timeout drops that subagent's future — which closes its in-flight HTTP request
  server-side — and only that one entry is reported as failed. The shared cancel flag is
  deliberately *not* flipped: it is the parent turn's Esc flag, so siblings and the user's
  whole turn stay unaffected. A real Esc still unwinds subagents promptly because their
  streams poll the flag directly every 100 ms.
- `Registry::run_with_cancel` threads the parent turn's own cancel `AtomicBool` through to
  every subagent, so pressing Esc during a `task` call stops the whole tree, not just the
  parent's own request. `Registry::run` (used by tests and one-off callers) is a thin
  wrapper that passes a fresh always-false flag.
- Config: `[agent].subagents` (default true) disables the tool outright when false —
  `Registry.subagents` stays `None` and dispatch returns a clear error instead of a panic;
  `[agent].max_parallel` (default 2, hard cap `MAX_PARALLEL=8`) bounds one call's fan-out.

## MCP client

Minimal spec-conformant stdio transport (protocol `2025-06-18`):
spawn → `initialize` request (id-correlated, 10 s timeout) → `notifications/initialized` →
`tools/list`. Each server tool is registered as `mcp__<server>__<tool>` with its original
JSON schema. A dedicated reader task parses Content-Length frames and routes responses to a
pending-id map of oneshots; server notifications are logged, not acted on. If the child dies,
the client marks itself dead: configured tools remain listed (with an error note in the
sidebar) but calls fail fast with `mcp server <name> is down`.

## Sessions

Conversations persist per working directory so a disconnected or killed run loses nothing:
the next start resumes the most recent session for that cwd (unless `--new` or
`[session].auto_resume = false`).

- **Storage**: one JSONL file per session at `$XDG_STATE_HOME/re/sessions/<id>.jsonl`.
  Line 1 is a meta record (`v`, `t:"meta"`, id, created_ms, cwd, model); every later line
  wraps one protocol message as `{v:1, t:"msg", m:<message>}`. Ids are
  `<millis>-<nanos^pid-hex>` — sortable and collision-proof in practice.
- **Sync point**: the file is written only at turn boundaries (`AgentEvent::Finished`),
  mirroring `app.history`. The agent rolls back history on failed/cancelled turns, so a
  persisted file always contains a protocol-consistent conversation the server would
  accept — even if the process dies mid-turn. Sync appends new messages or atomically
  rewrites (tmp + rename) when the tail shrank; no-op when already in sync.
- **Crash safety**: load tolerates a torn final line (dropped); any other parse failure
  skips the file rather than crashing startup.
- **Locking**: `<id>.lock` holds the owning pid. `try_lock` refuses only *live* foreign
  pids, reclaims stale ones (crash), and is re-entrant for its owner. A second `re` in the
  same directory starts fresh instead of double-writing one file; the lock is removed on
  clean exit.
- **Resume**: startup loads the most recent non-empty session for the cwd, replays it into
  the transcript (display state — tool status, summaries — is *derived* from the messages
  via the `error:` prefix convention, never stored), and takes its lock. The title bar
  shows a short session id; `ctrl+o` opens the picker (resume / new / delete-with-confirmation
  / refresh). `re sessions [--rm <id>]` does the same from the shell.

## Context meter & auto-compaction

The sidebar's CONTEXT section carries the context meter (block bar + exact counts, e.g.
`8.2k / 131k tok · auto@75%`): fill = estimated session token usage vs `[model].max_tokens`,
`│` = the `[context].threshold` marker, color zones accent → warning (approaching) →
error (>100%). During a turn the estimate moves live with streamed tokens.

Occupancy is the server-reported `usage.prompt_tokens + completion_tokens` at the last
turn boundary when available, otherwise a chars/4 estimator (`agent::estimate_history_tokens`)
— used before the first report, after compaction (the summarizer's own usage describes the
summary call, not the new conversation), and on resume.

At every turn boundary over `threshold × max_tokens` ([context], default 0.75) — and once
at startup/resume, since a restored session's estimate is known before any request ships —
`Agent::compact` runs: everything older than a recent tail (`COMPACT_KEEP_TAIL`, advanced
forward to a user-message boundary so no tool result is orphaned) is rendered to plain text
(capped, reasoning excluded) and summarized in one tools-less chat request; the new history
is `[summary-user, ack-assistant] ++ tail`. Success replaces `app.history` and persists via
the normal shrink-rewrite sync; failure keeps the conversation untouched, notes the error,
and retries at the next boundary. Prompts typed while a compaction is in flight are queued like those typed during a turn.

Compaction runs on `[agent].compact_model` when one is configured (see "Model roles" below), so summarising
need not use the model you converse in.

It can also be triggered by hand with `/compact`, which refuses — with a reason in the status line — while a
turn runs, because `app.history` belongs to that turn's task for its duration and summarizing this copy would
describe something stale; when one is already in flight; or when the conversation is short enough that only
the kept tail exists. Both paths share `begin_compaction`, so they announce themselves identically.

## Model roles

Three jobs are cheap enough to run on a different model than the conversation: `scout_model` (read-only
research subagents), `compact_model` (the summarizer above) and `suggest_model` (as-you-type continuation,
which fires after a typing pause). All default to the selected model.

Resolution is one rule (`models::role_model`) with three outcomes for a configured name: used as-is when some
provider lists it — by id *or* display name, matching what `[model].name` accepts; refused in favour of the
selected model when it is listed but cannot serve `/chat/completions`; and refused likewise when no listing
contains it. With nothing discovered from either provider there is no basis to contradict the user, so the
name goes out as configured — guessing wrong costs one failed request, which beats second-guessing a config
that may be valid on a server we simply could not read.

Where the fallback is *reported* differs by how often the job runs: compaction says so in the transcript (rare
enough to be news), suggestions do not (a note per keystroke would be noise, and the log carries it). Scouting
resolves when subagents are wired and stays silent for the same reason — `unusable_role_models` already names
it once at startup.

That startup check covers all three keys regardless of whether their job ever runs, which matters for
`scout_model`: with `[agent].subagents = false` nothing else would look at it, so a typo would sit unnoticed
until subagents were switched on.

## TUI state machine

```mermaid
stateDiagram-v2
  Main --> Settings : ctrl+s or /settings
  Main --> DiffViewer : ctrl+d or /diff (cycles diffs)
  Main --> Models : ctrl+l or /models
  Main --> Sessions : ctrl+o or /sessions
  Main --> Help : F1 or /help
  Main --> HistorySearch : ctrl+r or /history
  HistorySearch --> Main : Enter (fills input) / Esc
  Main --> Generating : Enter (non-empty input, idle)
  Generating --> Generating : Enter queues (max 3) · 4th refused
  Generating --> Generating : Finished, queue non-empty → next prompt starts
  Generating --> Main : Finished, queue empty
  Generating --> Main : Esc / ctrl+c cancel (queue discarded)
  Settings --> PromptEditor : Enter on prompt field
  PromptEditor --> Settings : Esc
  Settings --> Main : Ctrl+S save / Esc discard
```

Frame cost is proportional to what is *visible*, not to how long the session is. `App::rendered` holds,
per block, a fingerprint (`tui::block_fingerprint`: variant, every string it carries, tool status and diff
stats, the fold flags and the measuring width) plus its wrapped height — so scrolling stays exact however
long the transcript gets, on 8 bytes of height per block. Rendered *lines* are kept only for blocks within
a couple of viewports of the scroll position and re-rendered when scrolled back to (`evict_far_blocks` /
`ensure_lines`), which bounds memory by the window instead of by the session. Only blocks intersecting the
visible rows are assembled into a frame: a stream therefore re-renders one block per frame, not all of them. `tui/render/bench.rs` measures it (`cargo test --release bench:: -- --nocapture`) so a change
that makes drawing scale with session length shows up as a number rather than as lag nobody can pin
down; the ceiling test asserts an 800-block streaming frame stays well inside a 60 fps budget.

Layout: title bar (model, thinking level, session; `ctx N%` when the sidebar is hidden) ·
transcript (scrollable, word-wrapped) · input box · status line. Transcript blocks: user
prompt, thinking (open while streaming, folded to one line afterwards), assistant text
(` ```mermaid ` fences inside it render as terminal diagrams via `tui/mermaid.rs`, and
` ```wireframe `/` ```quadmesh ` fences draw 3D meshes via `tui/mesh.rs`; anything that
will not parse shows as ordinary code), tool
rows (`✓ read src/a.rs:1-40`, optional `+N −M` diff stats, one-line summary or — with `alt+e` —
up to 40 lines of the result), a dim per-turn footer (`1.8k in · 220 out · 41 tok/s · 3.2s`)
and centered notes. The input box is multiline (`Ctrl+J` newline, `Enter` send), word-wraps
to the full terminal width — long words hard-break, wide glyphs count their cells — and
Up/Down move by *visual* row keeping their display column; it grows to a third of the screen.
The status line fits its hints by priority (lowest dropped first, never clipped) and gives the
right-hand message (queue depth, cancel/quit, errors) first claim on space. The right sidebar
(`ui.sidebar`; hidden below 90 columns) shows CONTEXT first (the figure that changes every
turn), then MODELS, TOOLS on one wrapped line (`name?` flags an `allow_tools` entry that matches
nothing) and SERVICES (MCP + LSP servers with status dots and diagnostic counts).

Input while a turn runs: `Enter` queues the prompt (`tui/queue.rs`, capacity 3, status bar
`queued n/3`); further prompts are refused with an error and stay in the input. Queued prompts
start one by one from the event loop after each `Finished`; cancelling or a failed turn
discards the queue into the in-memory history so `↑` still recalls them.

Keys are fixed in code (no remapping); the complete, grouped list lives in `HELP_SECTIONS`
in `tui/render.rs` (the `F1` overlay, scrollable) and in the README keymap, and a test fails if
a chord or slash command is bound but missing from the overlay. View switches are Ctrl
chords so plain typing is never intercepted: `ctrl+s` settings · `ctrl+l` models · `ctrl+o`
sessions · `ctrl+d` diff · `ctrl+r` history search · `F1` help · `ctrl+t`/`shift+tab` thinking
level · `ctrl+c` cancel/clear/quit-twice · `ctrl+q` quit. `ctrl+h` is Backspace (terminals send
it for that key). Editing follows readline (`ctrl+a/e/u/k/w`, `alt+b/f/d`). Slash commands
(`/clear /help /history /models /sessions /settings /diff /thinking /model-suggestions:on /model-suggestions:off /quit`) are listed in
`complete::SLASH_COMMANDS`, offered by Tab, and executed by `slash_command` / `start_turn`.

## Prompt completion

Two tiers feed one ghost text, painted dimmed after an end-of-text caret (`input_row_line`, left
out unless it fits the row whole). `tui::ghost_text` is the single source: rendering and the
Tab/→ accept both call it, so what is accepted is exactly what was shown. It returns nothing when
`ui.suggest` is off, while browsing history, or while the completion popup is open.

1. **Local word model** (always on): `suggest::Suggester`, no I/O, instant, deterministic.
2. **Model continuation** (`/model-suggestions:on`, or `[ui] model_suggestions`; off by default):
   `schedule_model_suggestion` runs after every key: it aborts the in-flight request, lets
   `ModelGhost::advance` follow the typing, and — when the input is eligible (caret at the end,
   ≥8 chars, not a `/command`, main view, no turn or compaction running, no popup, no model
   ghost yet) — arms a 500 ms deadline that the event loop selects on. When it fires,
   `Agent::complete_prompt` sends one tools-less request (system prompt + the last ≤4 messages
   at ≤400 chars each + the typed text, `max_tokens` 32, thinking off, temperature 0.2) on the
   active model and reports `AgentEvent::PromptSuggestion`. `apply_agent_event` keeps it only if
   the input is still exactly the text it was asked about, then `clean_model_output` trims it.
   While a model ghost is valid it wins over the word ghost.

Failures are dropped silently — a missing suggestion never interrupts typing. The switch is
per-run (`App::model_suggestions`); the config key only sets its start value. Privacy is why it
is opt-in: each pause sends the typed text and recent conversation to the configured provider.

## Error handling

- Server unreachable at start → status line shows the error in red; TUI stays usable for
  config editing and tool browsing; first send retries discovery. `re probe` gives a
  non-TUI diagnostic (exit code 0/1).
- Mid-stream HTTP/SSE failure → the request is retried automatically while attempts remain
  (2 retries for a call that produced nothing, 3 when it had already streamed a real answer —
  losing most of a long generation to one hiccup costs more than failing to connect; backoff
  1 s/2 s/4 s capped, announced as an info line, Esc interrupts the wait): transport-level
  connect/send failures, stream drops and streams that end at EOF with no `[DONE]` and no finish
  reason alike — the last one is a server closing mid-answer (context limit, recycled worker), not
  a finished reply. A drop after tokens were already shown sends `AgentEvent::StreamReset` first —
  the UI removes the partial assistant/thinking blocks so the retry's fresh text never duplicates
  them; nothing is committed to history until a stream completes, so restarting is always safe.
  HTTP status verdicts (4xx/5xx) are never re-sent. When the budget runs out the turn ends with
  `Note(error)` plus one log line naming the model-call number, elapsed time, prompt size and how
  far the stream got — the context needed to tell a dead server from an oversized prompt. Silence
  is bounded by two guards: `[server] first_token_secs` (default 600 s) before the first chunk and
  `[server] stream_idle_secs` (default 300 s) between chunks; sharing one constant made a slow
  prefill look like a dead stream, retried until the turn died.
- The mode is always visible: an amber `PLAN` marker sits beside the model in the status bar both when idle and
  while a turn runs, because that is when it decides what the model may do. A transient status message keeps its
  own colour — it is news, not state. `/plan` toggles, `/build` leaves plan mode by name (a command naming the
  mode you are going *to* is what someone reaches for), and asking for the mode you are already in says so rather
  than pretending something changed. Both directions are recorded in the transcript.
- Plan mode (`/plan`) restricts a turn to `PLAN_MODE_TOOLS` (search/read/web_fetch) in two places: the request's
  tool list, and a dispatch guard that turns a mutating call into an error result. The prompt asks for a numbered
  plan; neither layer trusts the other, because a model can ignore an instruction but cannot call a tool it was
  never offered — and if it guesses one anyway, the guard answers. Per run by design: a mode that outlived the
  process would surprise.
- `/continue` re-sends "continue where you stopped" as an ordinary turn; refused with a status-line reason
  while a turn or compaction is running, or when the session has no history yet. It exists because of the rule
  below: a failed turn keeps its rounds, so resuming is one word rather than a retyped prompt.
- Compaction and prompt suggestions (`complete_oneshot`) retry transient failures like any other model call —
  transport errors *and* HTTP 408/425/429/502/503/504, which a proxy or restarting server returns. A 4xx that
  describes this request (400 malformed, 401 bad token) stays final: an identical send cannot change it.
- A failed or cancelled turn keeps what it finished: history rolls back to the last *complete* tool
  round (assistant tool calls plus all their results), never mid-round — so no dangling call is left
  for the server to reject, and the rounds already paid for survive. The note says how many were kept
  ("… 3 tool rounds done and kept; send `continue` to pick up from there"), which matters because a
  dropped connection used to discard the whole turn's work while the transcript still showed it.
- Tool errors are returned to the model as tool results with an `error:` prefix (the model
  can self-correct); only *protocol-level* failures abort the turn.
- Config parse error → CLI prints a clean message and exits non-zero; TUI falls back to
  defaults and offers `s` to fix.

## Testing strategy

Unit: SSE parser (split/multi-line/`[DONE]`, tool-call delta merge incl. split ids, the three way
a stream ends — `[DONE]` vs bare EOF vs cancel — and both stall guards firing independently), edit
uniqueness semantics, diff stats, config round-trip + defaults for omitted keys
(unknown fields are rejected via `deny_unknown_fields`; includes a `reasoning_effort`
parse/round-trip regression), MCP frame codec
(encode/decode/split frames), web SERP parsers (Bing redirect
base64url decode, DDG `uddg` percent-decode, entity decoding, snippet ownership), thinking-level
enum (wire values match the server-supported set; ctrl+t cycle covers every level), session
store (append vs. rewrite sync, torn-line tolerance, per-cwd listing order, lock
reclamation of dead pids, id uniqueness) and transcript replay from persisted history
(tool status/summary derivation, dangling-call marking). Tab completion is `tui/complete.rs`: context detection (slash at line start, `@token`,
explicit-Tab path tokens), a capped/timed `ignore` walk of the workspace refreshed at most
every 10 s when a session starts, ranking (drill-down for `a/b/c`, tiered fuzzy otherwise) and
the popup state machine, all unit-tested without a terminal; `Completion::key` owns the
popup's key routing so Esc/Up/Down/Enter fall through unchanged when no popup is open.
Prompt completion's pure parts (`tui/suggest.rs`: prefix/gating rules, n-gram ranking, revision-keyed rebuild, model-output cleaning, ghost shrink-as-typed) are unit-tested; the debounce/request wiring is not (no `App` fixture). Input wrapping is a pure module
(`tui/wrap.rs`: row breaking, caret row, cell math) unit-tested directly, plus editor-level
visual-row navigation and `TestBackend` render tests (word boundaries, caret in the spare
column, wide glyphs, height caps).
Prompt history (`tui/history.rs`: recall/draft stash, caps, persistence, search, delete),
the `ctrl+r` helpers (`histsearch.rs`), the bounded queue (`queue.rs`), `@path` expansion
(`mention.rs`: traversal and symlink escapes, binary/non-UTF-8, size and count limits, split
round-trip), tool labels, scroll maths, the readline editor primitives, the priority-fit status
bar, folded thinking, tool-row rendering and the help-overlay completeness check are pure and
unit-tested without a terminal (`TestBackend` for the overlays), including the transcript window:
which rows a scroll offset shows, that a window starting mid-block skips exactly the rows above it,
and that the render cache rebuilds only what changed (the streaming block, a toggled fold flag, an
in-place tool-status update.

**Not covered by automated tests**: behaviour that only exists once the event loop is running —
queue draining, cancel discarding the queue, `@path` reaching the model, expand/fold keys, and the
wiring between an agent event and the transcript block it should produce. Those were checked by hand
in a terminal during development; there is no PTY harness in the repository (no `portable_pty`/`pyte`
dependency, nothing under `tests/` that spawns the binary), so treat them as manually verified rather
than regression-tested. Rebuilding that harness is the largest single testing gap here — see TODO.md.
The agent loop's failure paths are tested against plain TCP servers that misbehave on cue: a
server that refuses, one that hangs up mid-body, one that streams a real answer and then dies late
(the larger retry budget), one that closes cleanly with no `[DONE]` (a truncated answer must not be
committed) and one that answers with a tool call before going silent — the last proving a failed turn
keeps its finished rounds instead of rolling them back. Ignored live tests (run with `cargo test --
--ignored`) drive the real network: web SERP
fetch through curl and — against a running llmster — that `reasoning_effort: "none"` streams
no reasoning chunks while `"high"` does.
Integration tests (`tests/`) cover the pieces that can be driven without a terminal: the Copilot
auth/device-flow codec against a stub GitHub API, the LSP client end to end against fake language
servers written in Python (start → handshake → didOpen → diagnostics, provider capability gating,
the navigation tools), and MCP framing. The agent loop's failure paths are covered by plain TCP
servers that misbehave on cue (see above). What is *not* automated is the TUI itself: no test spawns
`re` in a PTY, so streaming render, tool-row display, diff viewer layout, `/clear`, session resume and
the locked-session check are verified only by hand.
