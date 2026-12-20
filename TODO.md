# TODO — disconnection resilience

Work list for "big sessions / long thinking get disconnected". Saved 2026-12-12 so the
work can be resumed. Status markers: [x] done, [ ] open.

## Done

- [x] **A — bounded auto-retry of transient stream failures** (`Agent::run_turn`, src/agent.rs)
  - connect-phase transport errors (a `reqwest::Error` anywhere in the anyhow chain) are
    retried; HTTP status rejections are deliberate server verdicts and never retried
  - budget: `STREAM_MAX_ATTEMPTS = 3` per model call (reset between tool rounds),
    backoff 1 s → 2 s (`retry_backoff`), Esc-aware waits (`sleep_cancellable`,
    `wait_to_retry` sends an Info note so retries are visible)
- [x] **B1 — mid-stream retry with UI reset** (was: "retries stop after the first token")
  - new `AgentEvent::StreamReset`: sent before every stream-phase retry; the TUI handler
    (`drop_partial_answer` in src/tui/events.rs) pops trailing Assistant/Thinking blocks —
    during a live stream nothing else can follow them, so that is exactly the failed
    attempt's visible output. Counters restart via the ContextEstimate that opens the retry
  - `run_turn`'s stream-error branch now retries regardless of `saw_event` (the old flag is
    gone); safety argument: tools never run mid-stream and history is untouched until a
    stream completes, so restarting cannot duplicate side effects — only display, which
    StreamReset clears
- [x] **B2 — `[server] stream_idle_secs`** (was: "make `CHUNK_IDLE` configurable")
  - default stays 300 s; `LlmClient::with_stream_idle` (clamped >= 1 s) feeds a per-client
    `EventSource.idle`; wired at both client construction sites (tui/run.rs discover_models,
    tui/auth.rs reconnect_copilot); old configs parse unchanged (`#[serde(default)]`)
- [x] **Subagent timeout no longer cancels the parent turn** (src/tools/subagent.rs)
  - bug: on `SUBAGENT_TIMEOUT` expiry `run_one` flipped the *shared* cancel flag — that is
    the parent turn's Esc flag, so one slow subagent aborted every sibling and the whole
    user turn (DESIGN.md always claimed "siblings are unaffected"; the code disagreed)
  - fix: no flip — `tokio::time::timeout` drops the child future anyway, and dropping its
    `EventSource` closes the HTTP request server-side; Esc still unwinds subagents because
    their streams poll the shared flag directly every 100 ms
  - `SUBAGENT_TIMEOUT` raised 300 s → 900 s (a single bash call can burn 300 s by itself)
- [x] tests: retry recovery / 4xx never retried / mid-stream truncation recovers with no
  duplicated prefix / StreamReset precedes the retry note / budget exhaustion surfaces /
  cancel during backoff / backoff doubling / transport classification vs a real refused
  connect / `sleep_cancellable` semantics / configured idle fails a silent server fast /
  `drop_partial_answer` pops exactly the trailing partials / config default+override /
  subagent timeout isolation (parent flag stays clear)
- [x] CHANGELOG + DESIGN.md + README.md updated

## Open — deliberate follow-ups, not started

- [ ] Same retry treatment for `Agent::compact` and `complete_prompt` streams (single-shot
  today; a blip there fails the whole compaction/suggestion)
- [ ] Consider retrying transient *HTTP status* verdicts too — 429/502/503/504 from a proxy
  or a restarting server are retryable by nature, but today only transport-level failures
  (no HTTP answer at all) are retried; 4xx must stay final
- [ ] Revisit `SUBAGENT_TIMEOUT = 900 s` after real big-session use; consider a config key
- [ ] Backoff jitter: omitted on purpose (one client per server, nothing to desynchronize);
  add only if that changes

## Resume notes

- Retry policy lives in the `'step` loop of `run_turn`: an `attempt` counter outside the
  loop (reset after each successful model call) plus two `continue 'step` sites — one for
  connect-phase errors, one for stream errors (which now always send `StreamReset` first).
  Helpers next to the impl: `is_transient_transport_error`, `retry_backoff`, `wait_to_retry`,
  `sleep_cancellable`.
- Classification rule: retryable == transport (`reqwest::Error` in chain) OR any stream-phase
  error while attempts remain. Verified empirically that anyhow's `downcast_ref` and
  `chain().is::<T>()` both see through `.context()` wrappers on this toolchain (1.85).
- UI reset: `AgentEvent::StreamReset` → `drop_partial_answer(&mut app.transcript)`; the only
  exhaustive match on AgentEvent is `apply_agent_event` in src/tui/events.rs.
- Idle guard: `CHUNK_IDLE` (openai.rs) is now just the default; per-stream value rides in
  `EventSource.idle`. The direct EventSource construction in openai.rs tests needs the field.
- Test harnesses: `flaky_server` / `status_server` / `truncate_then_server(n, answer)` /
  `slow_drop_server` in the src/agent.rs tests mod; `hanging_server` in subagent.rs tests;
  silent-after-headers server inline in openai.rs. All plain TCP on 127.0.0.1:0 (tokio "net"
  is enabled transitively via reqwest).
- Known test timing budget added: ~1 s recover, ~3 s exhausted, ~1.2 s idle-guard, rest <0.5 s.
---

# TODO — omp features: anchored edits + language-server tools

Started 2026-12-12 after comparing re with oh-my-pi (`omp`). Two of its ideas ported onto re's
architecture. Status markers: [x] done, [ ] open. Resume here if a turn is interrupted.

## Done (uncommitted as of writing — see `git status`)

- [x] **1 — anchored edits** (`src/tools/edit_anchor.rs`, new; wired into `fsops::do_edit`)
  - optional `near_line` argument on `edit`: the line the fragment was on when it was read. Several
    exact matches are resolved by proximity instead of refused; an exact tie is still refused, and a
    result that landed away from the anchor says which line it took
  - whitespace-insensitive fallback pass (runs collapsed, both sides trimmed) so indentation or line
    breaks that drifted between read and write no longer fail the edit — the outcome then reports
    `(matched ignoring whitespace differences)`; replacement stays verbatim over the matched span
  - pure string work, no I/O: every rule is unit-tested in `edit_anchor.rs` + `src/tools/tests.rs`
- [x] **2 — language-server tools** (`src/tools/lsp_tools.rs`, new)
  - four read-only tools: `lsp_definition`, `lsp_references`, `lsp_hover`, `lsp_symbols`; all share
    one `Registry::run_lsp_query` and differ only in method, capability and renderer
  - positions are 1-based in both directions to match `read`; the conversion happens in `position()`
    and nowhere else. Locations render as `path:line:` plus the source line (capped at 60), hover at
    2000 chars, outline at 300 entries
  - cold-start handling: a server younger than `lsp::COLD_START_WINDOW` (30 s) that answers nothing
    is polled with backoff up to 5 s, then the result says it may still be indexing — rust-analyzer,
    gopls and jdtls all answer navigation queries with `null` until they have indexed
  - plumbing: `LspManager::request_for` (starts the server on first use, syncs the file, checks the
    provider capability via `provider_supported`, which accepts both the flat and `textDocument/`-
    nested spellings) — shares start/fail/missing-binary bookkeeping with diagnostics
  - scout subagents get all four (`SCOUT_TOOLS`); default `allow_tools` lists them; `re init
    --upgrade` appends them to older configs via the existing `upgrade_allow_tools`
- [x] docs: README (tool table + count, symbol-question paragraph, config sample), DESIGN.md (tool
      table rows, `allow_tools`, subagent section), system prompt in `src/config.rs`, CHANGELOG
- [x] tests: 20 unit tests (`edit_anchor.rs` rules, `lsp_tools/tests.rs` rendering) + two end-to-end
      integration tests in `tests/test_lsp.rs` against a fake navigation server — full path through
      `Registry::run` (1-based in → 0-based out, source beside each hit, nested outline), and the
      "server does not offer definitionProvider" error naming the missing capability

## Open — deliberate follow-ups

- [ ] **hashline-style line anchors** (the full omp variant): have `read` emit a short per-line
      content hash so a model can edit position-independently without reproducing context. Costs
      tokens on every read, so it must be opt-in (`[tools]` key) — the cheap `near_line` version
      above covers most of the reliability win first
- [ ] `lsp_rename` / `lsp_code_action`: skipped on purpose — they write across files or need a UI
      choice, and re's diff-review model wants those handled deliberately
- [ ] Consider surfacing `lsp_*` availability in the sidebar/settings page (which servers answer
      which providers) if models start asking for tools their file type has no server for

## Resume notes

- Dispatch: `src/tools/mod.rs` matches the four names and calls `run_lsp_query`; specs live in
  `src/tools/specs.rs::lsp_query_specs`. A new query = one arm in `Query::for_tool`, one spec, one
  entry in the dispatch match, one line in `toollabel::target`.
- The AGENTS.md rule about LSP activity display is untouched: nothing here changes `$/progress`
  handling or what the sidebar shows.
- Integration-test harness: `tests/test_lsp.rs` fakes servers as Python scripts pointed at through
  `[lsp].commands`; tests skip when no python3 is on PATH. `FAKE_NAV_SERVER` is the navigation one.
- Not started from the omp comparison (decided against for now): TTSR mid-stream rules, DAP
  debugger, browser/SSH/kernel tools, cross-tool config discovery. Next-best candidates if asked:
  plan mode, model roles + fallback chain, git-worktree isolation for subagents.

---

# TODO — connection resilience, round two (mid-stream drops)

Follow-up to the retry work in `88fb952`, prompted by "in the middle of work it loses the connection"
with `stream failed` on screen. Done 2026-12-12, uncommitted at time of writing — resume here if a turn
is interrupted.

## Done

- [x] **A — a failed turn keeps what it finished** (`src/agent.rs`)
  - `run_turn` tracks `safe_len`: just after the user message, then after every *complete* tool round
    (assistant tool calls plus all their results). Failure/cancel rolls back to it instead of to the
    user message, so committed rounds — and files they changed — stay in the conversation
  - never rolls back mid-round: an assistant `tool_calls` message whose results did not all arrive is
    dropped with the rest (strict servers reject that shape). `run_tool_round` returns "cancelled" for
    exactly that case; the old `abort` helper is gone
  - notes say what survived ("… 3 tool rounds done and kept; send `continue` to pick up from there")
- [x] **B — a stream cut short is not an answer** (`src/openai.rs`, `src/agent.rs`)
  - `StreamEnd::{Done, Eof, Cancelled, Open}` on `EventSource`; `[DONE]`, bare EOF and Esc used to all
    surface as the same `Ok(None)`. A stream ending at EOF with no finish reason now fails like a drop
    (`drain_call`), so a server hitting its context limit or recycling a worker cannot commit a
    half-written reply or a truncated tool call
- [x] **C — prefill has its own timeout** (`[server] first_token_secs`, default 600 s)
  - one constant used to bound both the wait for the first chunk and gaps between chunks, so a slow
    prefill was killed → retried (re-prefilling the same prompt) → killed until the turn died. Guard
    state (`started`/`last_byte`) moved onto `EventSource`: per-call locals reset on every poll, which
    would have applied the prefill budget to every mid-stream gap
- [x] **D — late drops get more retries + diagnosable failures**
  - `attempt_budget(deltas)`: 3 tries normally, 4 once an attempt has streamed `LATE_DROP_DELTAS` (32);
    backoff capped at 4 s (`RETRY_BACKOFF_MAX`) so the larger budget cannot hang a turn for 15 s
  - one log line per failed call: phase, model-call number in the turn, elapsed, prompt-token estimate,
    chunks received and generated deltas
- [x] tests: `StreamEnd` for all three ways a stream ends; both stall guards firing independently;
      cut-short stream retried and nothing committed; finished rounds kept after a failure (history
      shape asserted); late drop spends the larger budget; `attempt_budget`/`retry_backoff` units;
      config default + override for `first_token_secs`
- [x] docs: DESIGN.md (error-handling section, config sample, testing strategy), README `[server]`,
      CHANGELOG under Unreleased → Fixed

## Open — deliberate follow-ups

- [ ] `run_turn` is still 199 lines (limit 60; it was 194 before this work). Extracted so far:
      `drain_call`, `retry_stream`, `lost_link_hint`, `run_tool_round`. The remaining bulk is the
      `'step` loop's request-building and history bookkeeping — split it when touching it next
- [ ] A `/continue` command (or keybinding) that re-sends "continue" now that a failed turn keeps its
      rounds. The note tells users to type it; automating it is a small addition to the slash-command
      table, not done because the manual path already works
- [ ] Consider triggering auto-compaction when a failure lands on an oversized prompt (the log line
      now records `prompt_tokens`, so the correlation can be checked before building anything)

## Resume notes

- Failure paths all funnel through `end_turn(history, safe_len, rounds, tx, kind, msg)`; the hint text
  comes from `kept_hint(rounds)`. Retry decisions are in `retry_stream` → `Retry::{Again, Cancelled,
  GiveUp}`. Budget rule: `attempt_budget`, constants next to `STREAM_MAX_ATTEMPTS`.
- Test servers added to the `src/agent.rs` tests mod: `tool_then_dead_server` (answers a tool call,
  then stops), `cut_short_server` (clean EOF with no `[DONE]`), `late_drop_server` (streams N deltas
  then hangs up). The two stall-guard tests share `silent_after(head, idle_ms, first_token_ms)` in
  `src/openai.rs`.
- Cost: the late-budget test really waits out its backoffs (~7 s); the suite is ~15 s now.

---

# Done — render performance (frame cost no longer scales with session length)

2026-12-12. Measured, fixed, and locked by a benchmark so it cannot silently regress.

- [x] `bench.rs` in the render tree: builds an offline `App`, draws N frames at 50/200/800 blocks
      idle and streaming, prints ms/frame. Run with `cargo test --release bench:: -- --nocapture`.
- [x] Per-block render cache (`App::rendered`: block + lines + height + the flags that produced them)
      replacing `block_heights`; an entry is rebuilt when its block differs (Block gained PartialEq),
      when alt+t/alt+e changed, or when the measuring width did. Previously *every* block was
      re-measured every frame while generating.
- [x] Visible-window assembly: only blocks intersecting the scroll offset are turned into lines, and a
      window starting mid-block is shifted by exactly the rows above it (`window()` returns both).
- [x] Numbers (release build, 120x40, 20 frames): 800 blocks streaming 10.6 ms/frame → 0.12; idle
      1.95 → 0.11. Flat in session length now instead of linear. Debug build: 85.8 → 1.03.
- [x] tests: window arithmetic (`window()` unit + two end-to-end scroll cases), cache invalidation
      (unchanged block not re-rendered, streaming block re-rendered, fold toggle, in-place tool-status
      update), plus the bench ceiling test.

## Follow-ups noticed but not done

- [x] ~~The cache holds a clone of every block's lines~~ — fixed the same day: `Rendered` now keeps a
      fingerprint plus height per block and holds rendered lines only within ~2 viewports of the scroll
      position (`evict_far_blocks`, re-rendered by `ensure_lines` when scrolled back to). The tests count
      renders through a thread-local counter in `render/blocks.rs` instead of guessing from timings.
- [ ] Fingerprinting walks every block's text each frame, so that part still scales with the session:
      0.3 ms/frame at 3_000 blocks (release) against 10.6 ms for the whole pre-cache algorithm at 800.
      Fine; if it ever shows up, an O(1) signature (variant + text length + tool status) would cover every
      mutation site that exists today (`push_str` on the last block, `on_tool_done`) — but it trades exact
      detection for speed, so only with a test pinning those call sites.
- [ ] `measure_lines` caps a single block at 512 wrapped rows (`src/tui/render/mod.rs`), so one very
      long assistant message measures short and scroll offsets drift slightly for it. Pre-existing;
      would need a height formula instead of a render-to-measure.

---

# TODO — from the improvement review (2026-12-19)

- [x] CI: `.github/workflows/ci.yml` runs `cargo test --all-targets`, `cargo clippy -D warnings` and
      a release build on push/PR; a non-blocking `live` job runs the `#[ignore]`d network/LSP tests.
      The four pre-existing clippy warnings in `tui/complete.rs` were fixed so `-D warnings` is real.
- [ ] Enforce MSRV (`rust-version = 1.85`) in CI once measured: the refreshed lockfile's dependencies
      may now require a newer compiler, which would make an unverified floor job fail for non-defects.
- [ ] **PTY end-to-end harness** — DESIGN.md used to claim E2E coverage ("driven through the real TUI
      in a PTY", "pyte screen assertions") that does not exist in this repository; corrected 2026-12-19.
      Split in two on 2026-12-20:
      - [x] **Event-loop wiring, headless** — done without any dependency: `drain_queue` and the cancel path are
            driven directly against an `App` (queue holds while a turn or compaction is in flight, runs when free;
            a prompt that cannot start drops the rest into ↑ recall). Rendering was already covered at buffer level
            by the per-module render tests, so this was the only genuinely untested half.
      - [ ] **Real terminal driver** — still needs `portable_pty` (dev-dependency) plus a scripted fake OpenAI
            server, and is deferred until pulseengine's `re exec` or a concrete terminal-init bug justifies it:
            buffer assertions already cover streaming render, tool rows, diff viewer and overlays.
- [x] ~~`cargo fmt`: the repo is not rustfmt-clean~~ — done 2026-12-20: tree reformatted in its own commit
      (`b0833ed`, listed in `.git-blame-ignore-revs`) and CI now runs `cargo fmt --all --check` before tests.
      The habit is over: an unformatted commit fails the build instead of drifting.

---

# Proposal — subagent isolation & merge-back semantics (draft, 2026-12-20)

Not implemented; written down because the merge-back question decides whether worktrees are worth building at
all. Facts below were read out of the code, not assumed.

## What actually happens today

- `worker` subagents get the parent's full tool set and run against `Registry::new(self.root)` — **the same
  working tree as the parent**. With `max_parallel` defaulting to 2, two workers can write the same file at once
  with no boundary between them.
- `scout` subagents are read-only by construction (`SCOUT_TOOLS`: search, read, lsp queries, web — no writes, no
  shell), so they are not part of this problem and must stay parallel: they are the cheap fan-out.
- `bash` runs with `current_dir(root)`, but file tools resolve relative paths against root while passing
  **absolute paths through unchanged** (`tools::resolve`). There is no confinement and no approval gate beyond
  `agent.allow_tools` and plan mode. re never invokes git anywhere today.

## The crux: what baseline does an isolated worker see?

A worktree is cut from a commit. Trees are usually *dirty* when you delegate. So isolation means either:

- cutting from HEAD, so the worker edits files as they were before your uncommitted changes — and merge-back then
  collides with work you never committed; or
- snapshotting the dirty state in (copy or `git stash create` + apply), which turns "isolation" into a snapshot
  mechanism with its own failure modes.

Either answer is defensible, but it has to be chosen deliberately: it decides what merge-back is merging *with*.

## Merge-back options

1. **Branch per task, you merge.** Each worker gets `re/task/<n>`; on finish re reports the branch and a diffstat
   and touches nothing. Honest and needs no merge engine, but merging N branches by hand is work, especially for
   tasks that touch adjacent files.
2. **Auto-merge clean paths, quarantine conflicts.** Three-way merge per path; conflicting paths stay in the
   worktree and are reported with instructions. Best effort-to-effort ratio, needs git plumbing (which re does
   not have yet) and a story for non-git directories.
3. **Patch hand-off.** Workers produce patches; the parent applies them serially at the end, surfacing rejected
   hunks. Easiest to reason about, but rejected hunks are unpleasant to resolve inside a TUI.

## Recommendation

- **Done 2026-12-20: workers no longer run in parallel.** `writer_permit` gates every `worker` on one lock per
  `task` call while scouts fan out as before (read-only, so they need no slot and may overlap a worker). No git,
  no worktrees, no merge semantics — the concurrent-write harm is gone. Cost: delegating several *writing* agents
  at once now takes them in sequence.
- **Then, if parallel workers earn their keep: option 1 first.** Report-only merge-back tells us whether conflicts
  are real before building a merge engine; option 2 can follow with evidence rather than speculation.

## Decisions needed before any of this is built

1. Is isolation for **conflict avoidance** between trusted agents, or a **safety boundary**? Worktrees only serve
   the first — absolute-path writes and `bash` escape them entirely.
2. Should file tools be confined to `root` at all? Today they are not, and confining could break legitimate edits
   outside the project (dotfiles, `~/.config`).
3. Dirty-tree baseline: HEAD-only, or snapshot including uncommitted changes?
4. re must keep working without git: what is the fallback when the directory is not a repository — today's shared
   tree plus a warning, or refuse to run workers in parallel?

# Done — `src/agent.rs` split into a module tree (2026-12-19)

The last file over the 800-line rule (1013 non-test lines). Now:

| module | non-test lines | what it holds |
| --- | --- | --- |
| `agent/mod.rs` | 56 | facade: `Agent`, `TurnConfig`, re-exports keeping `crate::agent::*` paths unchanged |
| `agent/turn.rs` | 539 | the loop, tool rounds, retry policy, rollback rules, stream draining + its tests |
| `agent/compact.rs` | 192 | compaction: split point, summary rendering, token estimate, `Agent::compact` |
| `agent/timing.rs` | 110 | decode accounting (`DecodeSample`, `turn_timing`) + its tests |
| `agent/suggest.rs` | 70 | as-you-type prompt continuation |
| `agent/messages.rs` | 65 | history entries, output capping, first-line summaries |
| `agent/events.rs` | 73 | `AgentEvent`, `NoteKind` |

- [x] Tests moved with the code they cover (AGENTS.md rule): timing tests to `timing.rs`, compaction and
      summary tests to `compact.rs`, `cap_output` test to `messages.rs`, the whole retry/rollback harness
      (fake TCP servers) to `turn.rs`. 415 unit + 17 integration tests pass unchanged; clippy clean under
      `-D warnings`.
- [x] Public surface preserved: `crate::agent::{Agent, AgentEvent, NoteKind, TurnConfig, cap_output,
      first_line, compaction_split, COMPACT_KEEP_TAIL, estimate_history_tokens}` all still resolve, so no
      caller outside the module changed.

## Function-length work finished in the same pass (2026-12-19)

Measured with an indentation-aware scan over every non-test file (the old `plan.md` numbers were stale —
`next_event` is 55 since the `absorb` split, and several listed functions no longer exist):

| function | before | after | how |
| --- | --- | --- | --- |
| `agent::run_turn` | 199 | ~20 | `TurnState` (history + rollback point + samples + budget) plus `step`, `open_call`, `on_connect_failure`, `commit` |
| `mcp::connect` | 169 | 34 | `spawn_child`, `drain_stderr`, `spawn_writer/reader/status_watcher`, `handshake`, `cache_tools`, `parse_tool` |
| `diff::unified_diff` | 137 | 17 | `diff_ops`, `kept_flags`, `events`, `hunks`, `push_hunk`, `hunk_positions` |
| `openai::parse_chunk` | 91 | 8 | `usage_events`, `choice_events`, `tool_call_deltas` |
| `openai::chat_stream` | 85 | 40 | `request_body` (field choices in one place) |
| `tui::replay::replay_history` | 97 | 12 | `push_user`, `push_assistant`, `fill_tool_result`, `mark_interrupted` |

- [x] clippy is clean under `-D warnings` across all targets; 415 unit + 17 integration tests unchanged.

- [x] Plan mode (`/plan`) — read-only tool set enforced at both the request and dispatch layers. Model *roles*
      with a fallback chain and git-worktree isolation for subagents are still open (below).

## Still over the limit (small ones, 61–69 lines)

- [ ] `tui::render::input_box::draw_completion` (69), `tools::lsp_tools::run_lsp_query` (68),
      `mcp::FrameDecoder::push` (67), `tools::fsops::do_search` (65), `tui::run::discover_models` (62),
      `tui::mention::expand` (61), `tools::edit_anchor::plan` (61). Each is one cohesive operation whose
      branches are hard to separate without inventing a seam; left rather than split for its own sake.
      (`src/lsp.rs:345` also reports 69 but is a test helper.)
