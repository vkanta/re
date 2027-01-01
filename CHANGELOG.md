# Changelog

All notable changes to this project are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.11.0] - 2027-01-01

### Added

- **Native wireframe & quad-mesh rendering.** Two new fence languages draw 3D meshes as terminal art: a
  ` ```wireframe ` fence renders every edge as a slope-character line (see-through, `+` at each vertex); a
  ` ```quadmesh ` fence fills faces instead — quads split into two triangles — with flat Lambertian shading
  through a z-buffer, so hidden surfaces are removed and the mesh reads as a solid object. Face seams are
  deliberately not overdrawn in quad mode: on an organic mesh they turn the silhouette into noise (topology
  is what the wireframe mode is for). The format is minimal: one `v x y z` vertex per line, then `f i j k [l]`
  faces counting vertices in order (`#` comments allowed). Meshes are projected at a fixed yaw/pitch, scaled to
  the transcript pane (capped at 26 rows), and cached per (width, mode, source) like Mermaid diagrams.
  Streaming fences show their source until closed; anything unparseable or too narrow falls back to plain
  code lines — never worse than before. The `OUTPUT_FORMAT` contract now tells the model about both fences.

- **Vision input: images named in a prompt are sent to the model.** Any image reference in your message —
  a local path (`screenshot.png`, `/tmp/shot.jpg`, `@`-mentions included) or an image URL (any `http(s)`
  link with an image extension anywhere in it, CDN/wikia `/revision/latest?cb=…` forms included) — is read
  from disk or fetched and attached as an OpenAI-style multimodal content part (`image_url` with a
  `data:<mime>;base64,…` URL, i.e. exactly what `base64 -w 0 image.png` produces; data URLs rather than the
  remote link because local inference servers generally cannot fetch images themselves). PNG/JPEG/GIF/WebP
  are recognised by magic bytes — never the extension, Content-Type or file name alone — capped at 5 MB each
  and 4 per message; remote fetches time out after 20 s and refuse as soon as the first bytes prove they are
  not an image, so pasting an ordinary web link costs nothing. Anything refused is reported in the transcript
  footer, never dropped silently. Works with any vision-capable model (Qwen4 and friends); text-only prompts
  keep sending plain-string messages exactly as before. Session resume, compaction summaries and the context
  meter all handle image-carrying history (images count as a fixed token estimate; their bytes never reach
  the transcript or the summarizer).

### Changed

- `@`-mentioning an image file no longer reports it as "skipped: binary" — it is handed to the vision path
  and reported as attached image content.

- **Wireframe quality: depth cueing, depth-priority compositing, per-tier colour.** The three tricks that
  make merman's diagrams read cleanly, adapted to true diagonals (a projected 3D edge has no orthogonal
  route): edges fade with camera distance — near solid slope glyphs, mid dashed, far sparse dots — so the
  front grid pops instead of merging into a wire mess; strokes composite per cell by depth (nearer wins,
  vertex markers protected) rather than last-write-wins, keeping front lines unbroken; and `wireframe`
  fences now reach the transcript as `(glyph, tier)` cells coloured accent / body / muted by proximity.
  Vertex `+` anchors follow the same rule — only near vertices are marked, because on a dense mesh every
  joint would otherwise become polka (merman's sparse diagrams can afford `┼`-style junction glyphs; a
  projected mesh cannot). Quad-mesh shading is untouched.

- **`py-analyzer` leads `.py` when it is on `$PATH`.** A diagnostics-only Rust language server
  ([vkanta/py-analyzer](https://github.com/vkanta/py-analyzer)) built around the property rust-analyzer has and push-only servers lack: disk is
  its source of truth — every analysis re-reads the file, a background mtime watcher republishes after edits
  made behind the server's back, and `textDocument/diagnostic` pulls are always fresh — so sidebar counts can
  no longer go stale after tool-driven edits. pyright/pylsp remain as fallbacks (re tries candidates in order,
  first one on `$PATH` wins), and a `[lsp.commands.py]` override still takes precedence over all three.

- **`go-analyzer` leads `.go` when it is on `$PATH`.** The Go sibling of py-analyzer
  ([vkanta/go-analyzer](https://github.com/vkanta/go-analyzer), same architecture line for line): unused imports and duplicate package-level declarations are reported as the
  compile errors they are in real Go, bare statement-initial `append(...)` as the classic lost-growth bug, plus
  lexer-level syntax errors — all with the same never-stale freshness guarantee. gopls remains as the
  full-featured fallback, and a `[lsp.commands.go]` override takes precedence over both.

## [0.10.0] - 2026-12-24

### Added

- **Native Mermaid diagram rendering.** A ` ```mermaid ` fence in a model answer now appears as a terminal
  diagram instead of raw syntax: `merman` — a headless pure-Rust Mermaid implementation, pulled in with only
  the parsers and the ASCII target (no SVG engines, no browser, no subprocess) — parses and lays it out
  in-process. Output is capped to the transcript pane width because `Paragraph` word-wrap would mangle
  box-drawing characters, and results are cached per (width, source), so layout runs once per diagram
  rather than once per frame. Streaming fences show their source until closed; anything unparseable or too
  narrow falls back to plain code lines — never worse than before. The `OUTPUT_FORMAT` contract now tells
  the model to use such fences when a diagram clarifies structure, and not to draw what prose already says.
- **`/compact`**: summarize the older conversation on demand instead of waiting for auto-compaction to cross
  its threshold. Refuses with a reason rather than doing nothing — while a turn runs (the history belongs to
  that turn's task, so summarizing this copy would describe something stale), when one is already in flight, or
  when the conversation is short enough that only the kept tail exists. This also makes good on the advice
  `agent/compact.rs` was already giving: "no way back but `/compact` again" referred to a command that did not
  exist until now.
- **`[agent].scout_model` is now resolved like the other roles.** It was the one role still passed to subagents
  verbatim: they are wired once at startup, before model discovery finished, so a stale or completion-only name
  failed *every* `task` call with an opaque API error. It now goes through the same rule as compaction and
  suggestions, resolved when the runner is built — with no second warning, since the startup notes already name
  it (and still do when `[agent].subagents` is off, where nothing else would look at the config).
- **Model roles**: `[agent].compact_model` (summarising when compaction fires) and `[agent].suggest_model`
  (as-you-type continuation) join the existing `scout_model`, each defaulting to the selected model — cheap
  jobs need not use the model you converse in. A configured name no provider can serve falls back to the
  selected model rather than failing the job, and is reported once at startup (`unusable_role_models`) so a
  stale key surfaces before it turns into a failed compaction or an opaque `task` error.

### Fixed

- **Subagent `worker` tasks no longer run concurrently.** They all share your working tree — there is no isolation
  (see TODO.md for the worktree proposal and what merge-back would require) — so two workers could edit one file at
  once with nothing to detect it. Writers now queue on a single lock per `task` call; scouts are read-only by
  construction, keep fanning out in parallel, and may run alongside a worker. The rule is tested through the same
  function production calls, with a scout group as the control that proves the harness can observe concurrency at
  all — otherwise "one writer at a time" would be an untested claim about a single-threaded runtime. Also corrects
  README's subagent timeout: it has been 15 minutes (`SUBAGENT_TIMEOUT = 900 s`) since `88fb952`, not the 5 minutes
  it claimed.
- **The event loop's queueing rules are now tested** — headlessly, with no PTY and no dependency. Queued prompts
  hold while a turn *or* a compaction is in flight and run when the app is free; a prompt that cannot start drops
  everything behind it into ↑ recall rather than losing the typing or firing it against the wrong conversation;
  cancelling does the same and stops the turn. Both cancel keys shared four identical lines, which are now one
  helper, so esc and ctrl+c cannot drift apart again.
- **Logging can no longer take the app down with it.** Two failure modes on the diagnostic path: a panic inside
  any log write poisoned its mutex, so every *later* log line panicked too — silencing diagnostics at exactly
  the moment they were needed, and reachable again from the panic path itself; and an unwritable state dir fell
  back to the temp dir with `panic!` if that failed as well, aborting startup before a terminal existed. The
  mutex is now recovered from poisoning (the file is fine; only the holder misbehaved) and an unwritable log
  degrades to no logging plus one stderr note. Covered by tests in the binary crate, which had none: poisoned
  lock, unwritable destination, and rotation of an oversized file.
- **Session tests**: `src/tui/sessions.rs` had none, and it holds every destructive path in the app — `d` to
  delete a conversation, resuming over the one on screen, and the lazy file creation behind both. Seven tests now
  drive them through real session files: delete needs a second press *on the same row* (moving disarms), the
  active session cannot be deleted, resume swaps the transcript and takes the lock, resume is refused mid-turn,
  startup gives up rather than resurrecting an older conversation when the newest one is open elsewhere, saving
  creates no file for an empty history and warns once when it fails, and `n` releases the previous lock.

## [0.9.0] - 2026-12-20

### Added

- **Plan mode** (`/plan`): turns run read-only — the model can `search`, `read` and `web_fetch`, and cannot
  write, edit, run bash or spawn subagents. Enforced twice rather than by prompt alone: mutating tools are left
  out of the request's tool list *and* refused at dispatch if a model calls one anyway (the refusal comes back
  as a tool result naming plan mode, so it can propose instead). The system prompt asks for a numbered plan
  with files and risks. Per run — not persisted: restarting cannot leave an invisible restriction in place.
- **`/build`**: leaves plan mode by name (`/plan` toggles). An amber `PLAN` marker sits beside the model in the
  status bar both when idle and *while a turn runs*, so a mode you forgot you turned on cannot quietly restrict
  what the model does; asking for the mode you are already in says so instead of pretending something changed,
  and switching either way is written to the transcript.
- **`/continue`**: resume after a failed or cancelled turn. Since a failure now keeps the rounds it finished,
  the conversation is mid-flight rather than lost — this sends "continue where you stopped" instead of making
  you retype the prompt. Refused (with a reason in the status line) while a turn is running or compaction is
  in flight, and on an empty session.

### Fixed

- **Compaction and prompt suggestions survive a hiccup**: both are single-shot model calls with no tool round
  to fall back on, so one dropped stream used to fail the whole compaction (leaving the conversation over
  budget) or silently lose a ghost suggestion. They now retry transient failures like any other call — and
  transient *HTTP* verdicts (408/425/429/502/503/504, i.e. a proxy or a restarting server) are retried too,
  while a 400 or 401 stays final because an identical send cannot change it.

## [0.8.0] - 2026-12-19

### Added

- **Language-server queries as tools**: `lsp_definition`, `lsp_references`, `lsp_hover` and
  `lsp_symbols` let the model ask the server that already runs for diagnostics instead of guessing
  from text — where a symbol is defined, every use of it across the project (with the source line
  beside each hit), its type and docs at a position, and one file's outline. Positions are 1-based in
  both directions to match `read`; servers are checked for the capability before a request goes out,
  answers are capped, and a server that has just started (rust-analyzer, gopls and jdtls all answer
  nothing until they have indexed) is waited for briefly and then says so rather than reporting a
  miss. Read-only, so `scout` subagents get them too; enabled by default and appended to existing
  configs by `re init --upgrade`.
- **Anchored edits**: `edit` takes an optional `near_line` — the line the fragment was on when it was
  read — which resolves a repeated fragment by proximity instead of refusing, and reports when it
  landed somewhere other than the line asked for. When no exact match exists, a whitespace-insensitive
  pass tries: indentation or line breaks that drifted between read and write no longer fail the edit,
  and the result says `(matched ignoring whitespace differences)` so the model knows the text was not
  literal. An exact tie is still refused rather than guessed.
- **Parallel subagents (`task` tool)**: the model can fan independent work out to run
  concurrently instead of serially. `scout` subagents are read-only (`search`/`read`/
  `web_fetch`) and can use a cheaper model (`[agent].scout_model`); `worker` subagents get
  the full tool set (minus `task` — no recursive spawning) and edit files/run commands.
  Each subagent starts from a clean slate (its `task` text + `AGENTS.md` only, never the
  parent's conversation) and returns a single capped final answer, keeping token cost down
  on both ends. Bounded by `[agent].max_parallel` (default 2, hard cap 8) and a 15-minute
  per-subagent timeout whose expiry fails only that subagent; cancelled along with the rest
  of the turn on Esc. New config:
  `[agent].subagents`, `[agent].max_parallel`, `[agent].scout_model` — `max_parallel` is
  also editable from the in-app Settings page (ctrl+s), validated against the hard cap.
- **`re init --upgrade`**: migrates an existing config in place instead of refusing — renamed
  tool names are canonicalized (`web_search` → `web_fetch`), duplicates that collapse after a
  rename are dropped, and built-ins added since the file was generated (e.g. `task`) are
  appended to `[agent].allow_tools`. Every change is printed; everything else in the file is
  preserved. Running it on a current config reports "already up to date" and writes nothing.
- **Java language server**: `.java` files map to `jdtls` (Eclipse JDT LS) in the built-in table; it needs a JDK 17+ on `$PATH`. The README gains an "Installing language servers without sudo" section covering rust-analyzer, pyright/pylsp, gopls, jdtls and the npm-based TypeScript/CSS/HTML servers, all installed into user-owned directories.
- **Automatic retry for transient stream failures**: long sessions no longer lose a whole
  turn to a momentary blip. When a model call fails at the transport level (server restart,
  VPN/Wi-Fi switch, connection dropped during prefill, thinking or mid-answer), `re` retries
  it — up to 2 retries with 1 s/2 s backoff, each announced as an info line and interruptible
  with Esc. If tokens were already on screen when the link died, a `StreamReset` event clears
  the partial answer first so the retry's fresh text never duplicates it; nothing reaches
  history until a stream completes, so restarting is always safe. HTTP status verdicts on the
  request are never re-sent.
- **`[server] stream_idle_secs`** (default 300): how long a streaming response may stay
  silent between chunks before the turn treats it as stalled and fails (then retries) it.
  Raise it for servers that buffer long thinking instead of streaming reasoning deltas —
  they can be quiet for minutes mid-generation without being stuck.

### Changed

- **Rendering a frame no longer costs more the longer the session gets**: each transcript block's
  lines and wrapped height are cached until that block changes (previously *every* block was
  re-measured on every frame while a turn streamed), and only the blocks intersecting the scroll
  window are assembled instead of materialising the whole transcript. Measured with the new bench
  (`cargo test --release bench:: -- --nocapture`): an 800-block session during a stream went from
  10.6 ms/frame to 0.12 ms/frame, and the figure is now flat in session length rather than growing
  with it — at 50 blocks it was already 4x the cost of an idle frame, which is what made long
  sessions feel sluggish while tokens streamed. The cache itself is bounded too: each block keeps a
  fingerprint and its height, but rendered lines are held only for the blocks around the viewport (and
  re-rendered when scrolled back to), so a long session no longer pays for a second copy of its own text.
- **Default system prompt now states an explicit tool priority**: use `search`/`read` to
  inspect and `write`/`edit` to change files already in the workspace; reach for `bash`
  only for what those cannot do (builds, tests, git, package managers). `write`/`edit`
  report LSP diagnostics on the new content directly in the tool result and keep open
  editors in sync — a `bash` edit (`sed`, heredocs, …) only gets a delayed, best-effort
  refresh with no diagnostics handed back. `re init` writes this updated prompt into every
  new `config.toml`; existing configs with a custom `[system].prompt` are unaffected.

### Fixed

- **A dropped connection no longer throws away the turn's finished work**: history used to roll back
  to the user message on any failure, so a stream that died on model call #8 discarded every tool
  round before it — including files already written — while the transcript still showed them, leaving
  you prompting about work the model could no longer see. It now rolls back only past an *incomplete*
  round (an assistant message whose tool results never all arrived, which strict servers reject) and
  the error says what survived: "… 3 tool rounds done and kept; send `continue` to pick up from
  there". Cancelling mid-turn keeps finished rounds too.
- **Streams that stop mid-answer are no longer accepted as finished**: a server closing the connection
  early — context limit reached, worker recycled, proxy timeout — ends an SSE body without `[DONE]`,
  which looked identical to a completed answer. `EventSource` now reports how a stream ended
  (`StreamEnd::Done`/`Eof`/`Cancelled`) and a cut-short one takes the retry path instead of committing
  a half-written reply or a truncated tool call.
- **Slow prefill is no longer mistaken for a dead stream**: one timeout bounded both the wait for the
  first chunk and the gaps between chunks, so a large agentic context that took minutes to prefill was
  killed, retried — re-prefilling the same prompt — and killed again until the turn died. The two waits
  now have separate budgets: new `[server] first_token_secs` (default 600 s) for prefill, with
  `stream_idle_secs` (300 s) unchanged for mid-stream silence. Old configs parse as before.
- **Late drops get more retries**: a call that had already streamed a real answer now gets three tries
  instead of two (backoff capped at 4 s), since losing most of a long generation to one hiccup costs
  more than failing to connect — and those late drops are what ended long agentic turns. Every failed
  model call also logs the context needed to diagnose it: which call in the turn, elapsed time, prompt
  size and how far the stream got.
- **tok/s now measures what it claims to**: the decode figure no longer mixes two token units in one
  turn (server `completion_tokens` and streamed-delta counts were being summed together, giving a
  number that was neither). Exact server counts are used when every generating call reported them,
  counted deltas otherwise — one basis per turn. The clock also opens on the first *generated* delta
  and closes on the last instead of on any stream event (the usage chunk arrives after the final
  token), model calls that generated nothing no longer contribute time to the denominator, and
  thinking counts as generated work on both sides — previously it was counted in one and ignored in
  the other, so the rate visibly dropped when a reasoning turn ended. A log line reports when counted
  deltas drift more than ~15% from the server's exact count, which is how far the no-usage fallback
  is off for each provider.
- **`web_fetch` results are trustworthy again**: search no longer scrapes Bing's HTML SERP first —
  it reads Bing's *structured* endpoints (`search?format=rss`, then `format=json`), which carry the
  real destination URL, so hits can no longer come back as undecoded `bing.com/ck/a…` redirects that
  are useless for a follow-up fetch. HTML parsing (Bing and DuckDuckGo) remains only as a last
  resort, and a search every provider blocked now names each failure instead of reporting "no
  results". Page fetching got the same treatment: every redirect hop is resolved and checked for
  public addresses before curl is pinned to it (`--resolve`, so DNS cannot change between check and
  use), bodies are capped at 5 MB, and non-document responses (images, PDFs) are refused instead of
  dumped as mojibake.
- **Fetched pages no longer come back empty or full of chrome**: the HTML → text reader desynced on
  a `<` inside `<script>`/`<style>` code (`if (a < b)`), which silently discarded every line after
  it; comments were skipped to the *wrong* terminator and could swallow the `<title>` plus all markup
  between two comments; void elements (`<meta>`, `<input>`, `<path/>`) stayed on the element stack, so
  a dropped ancestor like `<form>` or `<svg>` never closed and ate the rest of the page. All three are
  fixed (with tests built from a real mdBook page), and the reader now prefers a page's
  `<main>`/`<article>` region over the surrounding header/sidebar/footer chrome, falling back to the
  whole document when that region holds too little text.
- **Real pages were misreported as bot challenges**: the challenge detector matched the bare word
  "captcha", which appears in the markup of ordinary large pages (Wikipedia, GitHub), so fetching them
  failed with "answered with a bot challenge" despite an HTTP 200 and full content. Only unambiguous
  interstitial markers count now, and only inside a small body — challenges are tiny, articles are not.
- **A timed-out subagent no longer cancels the whole turn**: the `task` tool's per-subagent
  wall-clock cap used to flip the parent turn's *shared* cancel flag, so one slow subagent
  aborted every sibling and the user's entire turn (Esc semantics) — the design doc always
  promised "siblings are unaffected"; now expiry drops only that subagent's request. The cap
  itself grew from 5 to 15 minutes, since a single bash call can burn five by design.
- Language-server refresh after `bash` edits now covers every built-in extension: `.go`, `.java`, `.css`, `.scss`, `.less`, `.html`, `.htm`, `.mjs`, `.cjs` were missing from the mtime watch list, so servers never saw files changed via `sed`/code generators.
- A dropped network connection (VPN disconnect, laptop sleep, Wi-Fi switch) could take the OS up to ~15 minutes to notice (`os error 110`, ETIMEDOUT) before the stream errored. The HTTP client now sets a 15 s TCP keepalive, and the error note explains the cause instead of looking like a server failure.

## [0.7.0] - 2026-12-08

### Added

- **Copilot usage bar**: the title line shows your Copilot consumption right after the session id, e.g. `T.U: 7449 [======       ] 50000` (label, used, bar, limit). It is read from `copilot_internal/user` on the host of the account that serves your models (github.com, GHE Server `/api/v3`, or `api.<tenant>.ghe.com`). The figure is `credits_used` when the tenant reports it (token-based billing, the number the billing page shows), otherwise `entitlement - remaining`. It turns yellow from 80 % and red from 95 %, shows `∞` on unlimited plans, shrinks to `T.U: 7449/50000` on narrow terminals, and is hidden when you are not logged in to Copilot.
- **Usage refresh follows GitHub's lag**: the usage API updates in steps about five minutes apart (measured 156 s, 310 s and 311 s after a reply). After each reply the bar refetches at about 5 s, 20 s and 1 min, then every minute up to 7 min, and stops once the figure has moved and two fetches agree, but never before 5½ min, so back-to-back replies are all captured. A failed refresh keeps the last figure, dimmed. There is no idle polling.
- **`/usage:on` and `/usage:off`** show or hide the bar for the current run; `[ui] usage_bar` (default `true`) sets the startup state.

## [0.6.0] - 2026-12-13

### Added

- **AGENTS.md project instructions**: rules in an `AGENTS.md` at the launch directory are added to every turn's system prompt, re-read on each prompt so edits apply without a restart.
- **LSP client requests answered**: `re` now responds to `workspace/configuration`, `client/registerCapability` and related server-to-client requests; servers that probe the client start successfully.
- **More language servers**: Go (`gopls`), CSS, HTML and TypeScript 7 joins Rust, Python and JS/TS in the built-in table; a failed server start is no longer retried.
- **LSP diagnostics feed the model**: `write` / `edit` tool results include the language-server errors for the edited file, so the model can fix them immediately.
- **LSP activity display**: the sidebar shows what each running server is doing (`$/progress`: `↻ cargo check 3/10 30%`, indexing labels), and servers report progress instead of looking idle.
- **Ghost-text prompt completion**: word completion learned from your prompt history (`tab` / `→` accepts; `[ui].suggest`).
- **Model prompt continuations** (opt-in): with `[ui].model_suggestions` or `/model-suggestions:on`, the model continues your prompt as you type.
- **Auto-compaction threshold**: `context.threshold` is `"auto"` (75% of the model's window) or a custom fraction (`0.50`, `50%`); older bare-number configs keep working. Both compaction settings are on the `ctrl+s` page.
- **Context window auto-discovery**: the budget comes from the server-reported model window; `[model].max_tokens` is now optional and only sent when set (settings page shows it as `auto`).
- **Copilot account manager**: `/login` overlay with multi-account credentials; a saved login's host is used when `[copilot].enterprise_domain` is empty.
- **MCP framing auto-detection**: NDJSON vs Content-Length framing is detected per server; servers connect concurrently at startup.

### Changed

- Sidebar diagnostics are split by severity: red `⚠N` errors and yellow `~N` warnings instead of one combined count (info/hints not shown).
- Status bar keeps the git branch visible and shows what the turn is doing (`→ your prompt`, running tool name); the thinking level is always visible.
- A failed chat stream reports why (error note in the transcript) instead of failing silently.
- `re sessions` propagates a cwd error instead of silently keying sessions under `"."`; log fallback uses the temp dir portably.
- The binary links the `re` library instead of recompiling modules; integration tests exercise exactly the shipped code.

### Fixed

- Bash tool's file-mtime scan runs off the UI thread (no more input lag on large trees).
- Poisoned mutexes no longer take down the app: a shared `lock_unpoisoned` helper recovers where the data stays usable.

### Documentation

- `AGENTS.md` added to the repository with agent rules; README config section aligned with the settings page and current defaults.

## [0.5.0] - 2026-12-06

First tagged release. See the git history for the full development log leading
up to this point.

[Unreleased]: https://github.com/vkanta/re/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/vkanta/re/releases/tag/v0.10.0
[0.9.0]: https://github.com/vkanta/re/releases/tag/v0.9.0
[0.8.0]: https://github.com/vkanta/re/releases/tag/v0.8.0
[0.7.0]: https://github.com/vkanta/re/releases/tag/v0.7.0
[0.6.0]: https://github.com/vkanta/re/releases/tag/v0.6.0
[0.5.0]: https://github.com/vkanta/re/releases/tag/v0.5.0