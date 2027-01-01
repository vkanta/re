# re

A fast, lightweight character-based TUI IDE for local LLMs served by
[llmster](http://192.168.2.27:1234) (or any OpenAI-compatible / LM Studio server).
Chat with the model, let it edit your files through built-in tools, review every
change as a diff — all in one terminal, no browser.

Licensed under [Apache-2.0](LICENSE) · © 2026 Vasileios Kantartzis — see [License & authorship](#license--authorship).

Built in Rust on [ratatui](https://github.com/ratatui/ratatui). Single binary,
no runtime dependencies beyond libc.

## Install

```sh
cargo install --git https://github.com/vkanta/re
```

Requires Rust 1.85+ (the crate uses edition 2024). The `re` binary lands in
`~/.cargo/bin`. To build from source instead:

```sh
git clone https://github.com/vkanta/re && cd re
cargo build --release   # → target/release/re
```

## Quick start

```sh
re init         # write a default config to ~/.config/re/config.toml (never overwrites)
re init --upgrade  # migrate an existing config: fix renamed tools, add new built-ins (e.g. task)
re probe        # check the server: lists models, shows which one re will use
re              # launch the TUI
```

On startup `re` asks the server for its model list and pins the **loaded**
model automatically (`[model].name = ""`). The same resolution runs before every
turn, so loading a different model in LM Studio is picked up live.

## Sessions

Conversations are saved per working directory after every completed turn, under
`~/.local/state/re/sessions/`. Relaunching `re` in the same directory resumes the
most recent session automatically — a disconnected or killed run loses nothing.

```sh
re --new            # start fresh instead of resuming
re sessions         # list this directory's sessions (age, model, first message)
re sessions --rm <id>   # delete one
```

Inside the TUI, `ctrl+o` opens the same picker: `enter` resumes, `n` starts a new
session, `d` deletes (press twice to confirm), `r` refreshes. The title bar shows
the short id of the session being written to. A second `re` in the same directory
starts fresh rather than double-writing an open session; crashed instances are
detected via pid locks and reclaimed automatically.

Type `@` followed by part of a file name to mention a workspace file: a popup ranks matches
(basename prefix, then substring, then fuzzy; `.gitignore` honoured) and `tab` inserts the
path. `@src/` drills into a directory one level at a time. On send, every `@path` that names a
text file inside the workspace is attached to the message the model receives (up to 8 files, 32 KB
each, 96 KB total; longer files are cut and say so, binary or out-of-workspace paths are skipped).
The transcript still shows what you typed, plus a dim `attached a.rs · b.rs` line, and resumed
sessions hide the file bodies the same way. Paths containing spaces are not offered.

Images go to the model too: name an image in your prompt — a local path (`shot.png`, `/tmp/x.jpg`,
`@docs/diagram.png`) or an image URL — and it is attached as vision content for any vision-capable model.
PNG/JPEG/GIF/WebP are recognised by their bytes (never the file name), capped at 5 MB each and 4 per
message; anything refused (missing, oversized, not really an image, unreachable) is named in the dim
`attached …` footer line rather than dropped silently. Prompts without images are sent exactly as before.

The input box uses the full terminal width and word-wraps (long words hard-break), growing
up to a third of the screen — the text you send is never modified, and `↑`/`↓` move by
visual row, keeping their column, so the caret stays reachable on wrapped lines.

Tool calls render as a checklist row — `✓ read src/main.rs:10-40`, `✓ edit Cargo.toml  +3 −1`,
`✗ bash cargo test` — instead of raw JSON. Each finished turn ends with a dim footer — `1.8k in · 220 out · 41 tok/s · 3.2s` — that stays
in the transcript (the figures the server didn't report are left out). The sidebar lists tools on one wrapped line (`name?` = a configured name that matches no tool), groups MCP and LSP servers under SERVICES, and hides below 90 columns (the title bar then
shows `ctx N%`), and the status bar drops its lowest-priority hints instead of clipping.

Mermaid diagrams render natively: when an answer contains a ` ```mermaid ` fence it appears as a terminal
diagram instead of raw syntax — parsed and laid out in pure Rust (`merman`, in-process; no browser, no
subprocess), sized to fit the transcript width so nothing gets re-wrapped. A fence that is still
streaming, too narrow, or not valid Mermaid shows its source as ordinary code — never worse than plain text.

[![Mermaid diagrams rendered in the re transcript — click to watch the screencast](assets/mermaid-poster.png)](assets/mermaid.mp4)

3D meshes render natively too: a ` ```wireframe ` fence draws a mesh as see-through edge lines, and a
` ```quadmesh ` fence shades its faces (hidden surfaces removed). Inside the fence you list vertices
(`v x y z`) and faces (`f i j k` triangles or `f i j k l` quads); a fence that is still streaming, too
narrow, or malformed shows its source as ordinary code — same fallback as Mermaid.

## Keymap

| key | action |
| --- | --- |
| `enter` | send message |
| `/clear` | clear the screen (the conversation stays in context, like Linux's `clear`) |
| `/plan` | turn on plan mode: read-only turns that propose changes (status bar shows `PLAN`) |
| `/build` | leave plan mode — the model may edit files and run commands again |
| `/continue` | resume after a failed or cancelled turn — finished tool rounds are kept, so this just says "continue" for you |
| `/compact` | summarize older context now instead of waiting for auto-compaction to reach its threshold (refuses with a reason while a turn runs, or when there is nothing but the kept tail) |
| `tab` | complete under the caret: `/command`, `@file` (opens as you type) or a `src/pa` path (press Tab). Tab accepts, `↑`/`↓`/`shift+tab` select, `esc` closes; for `/commands` Enter accepts the highlighted one, otherwise Enter accepts after you moved the selection |
| `ctrl+j` | insert a newline (long lines already wrap by themselves; use this for separate paragraphs / lists) |
| `esc` | cancel generation while it is running (also discards queued prompts) |
| `ctrl+d` | open the next file-edit diff (cycles through them) |
| `ctrl+t` | cycle thinking level: off → minimal → low → medium → high → xhigh (Qwen4-style models; shown next to the model in the sidebar) |
| `ctrl+s` | settings: server, sampling params, theme, system prompt |
| `ctrl+l` | model picker — pin a model or switch back to auto-detect |
| `ctrl+o` | sessions: resume another, start new (`n`), delete (`d`, twice) |
| `F1` · `/help` | in-app help, grouped by topic and scrollable with `↑`/`↓`/`pgup`/`pgdn` (`ctrl+h` is backspace — many terminals send it for that key) |
| `/login` | GitHub account manager: see every stored login (host, endpoint, token prefix, ● in use), log in to github.com or a GHE tenant from the menu (device flow runs in the background), log out (`d`, twice) |
| `/history` `/models` `/sessions` `/settings` `/diff` `/thinking` `/quit` `/model-suggestions:on` `/model-suggestions:off` | the same actions as the ctrl keys, discoverable with `tab` |
| ghost text | while you type a word, the likeliest rest of it (learned from your prompt history) shows dimmed after the caret; `tab` or `→` accepts it. `[ui] suggest = false` turns it off |
| `/usage:on` · `/usage:off` | show or hide the Copilot usage bar after the session id in the title (see [Usage bar](#usage-bar-tu)) (`T.U: 142 [=====     ] 300`). Read from the logged-in account's own host (github.com or your GHE tenant); hidden when not logged in to Copilot or the plan reports no quota; `∞` for unlimited plans |
| `/model-suggestions:on` · `/model-suggestions:off` | let the connected model continue your prompt (a few words, from the conversation) after a 0.5 s typing pause; it replaces the word ghost while it is shown, `tab`/`→` accepts. **Sends what you type and the last few messages to the model**, so it is off by default (`[ui] model_suggestions = true` starts it on); the switch lasts for this run. Not asked while a turn runs, on `/commands`, or while browsing history |
| `↑` / `↓` | prompt history (saved in `~/.local/state/re/history.jsonl`, newest 500): `↑` on the first row recalls, `↓` walks forward and restores what you were typing |
| `ctrl+r` · `/history` | search past prompts: type words (all must appear, any order, any case; hits are underlined), `↑`/`↓`/`ctrl+r` select, `enter` puts it in the input, `del` removes it from history, `esc` closes. Cleared drafts are not searchable |
| `enter` while a turn runs | queues the prompt (up to 3; the status bar shows `queued n/3`); they are sent one after another when the turn ends. A 4th is refused with an error and stays in the input. `esc`/`ctrl+c` cancel the turn and discard the queue (`↑` recalls the prompts); a failed turn discards it too. `alt+↑` pulls the newest queued prompt back into an empty input |
| `ctrl+c` | cancel a running turn · clear the draft (`↑` recalls it) · twice on an empty input quits |
| `ctrl+a` `ctrl+e` · `ctrl+u` `ctrl+k` · `ctrl+w` `alt+d` | line start/end · delete to start/end · delete word back/forward |
| `alt+b` `alt+f` · `ctrl+←` `ctrl+→` | move by word |
| `alt+pgup` `alt+pgdn` · `ctrl+home` `ctrl+end` · `ctrl+↑` `ctrl+↓` | transcript: previous/next prompt · top/bottom · one line |
| `alt+e` | expand / fold tool output: shows up to 40 lines of each tool's result instead of its one-line summary |
| `alt+t` | expand / fold every thinking block (finished ones show as `⚡ thinking · ~142 tokens`; the live one stays open while it streams) |
| `shift+tab` | cycle thinking level (same as `ctrl+t`; selects upward when the completion popup is open) |
| `pgup` / `pgdn` | scroll the transcript (auto-repins at the bottom) |
| arrows · `home` · `end` · `backspace` · `delete` | edit the input (`↑`/`↓` follow wrapped lines) |
| `ctrl+q` | quit |

View switching is on Ctrl combos only, so plain typing is never intercepted —
a message may start with any letter. (`ctrl+m` can't be used: every terminal
sends it as `\r`, which reads as Enter.) While a turn runs, the status line
shows live activity: `→ your prompt` while the model thinks and
`edit <file> …` (or the running tool's name) while a tool executes.

**Settings view:** `↑`/`↓` move between fields, `←`/`→` on the theme and
auto-compaction rows toggles them, `enter` on the prompt row opens the
full system-prompt editor, `ctrl+s` saves to `config.toml` (applies from the
next turn), `esc` discards. Arrow keys navigate — every other character types
into the field, so tokens and URLs containing `j` or `k` work as-is.

**Diff viewer:** arrows / `pgup` / `pgdn` / `space` scroll; `esc` or `q` closes.

## Tools

The model can call eleven built-in tools (all paths resolve against the directory you
launched `re` from):

| tool | what it does |
| --- | --- |
| `search` | regex over workspace files, respects `.gitignore`; returns `path:line:text` matches |
| `read` | one file with line numbers; optional `start_line` / `end_line` range |
| `write` | create or replace an entire file |
| `edit` | replace a text fragment; `near_line` anchors a repeated one, and indentation drift is forgiven (and reported) |
| `lsp_definition` / `lsp_references` / `lsp_hover` / `lsp_symbols` | ask the language server instead of guessing: where a symbol is defined, every use of it, its type and docs at a position, one file's outline. 1-based lines, as `read` shows them |
| `bash` | run a shell command via `/bin/sh -c`; returns exit code + stdout/stderr (60 s timeout, max 300) |
| `web_fetch` | fetch a page (`url`, readable text, redirects re-vetted per hop) or search the web keyless (`query` → numbered title/url/snippet lines; Bing RSS/JSON first, DuckDuckGo last); no API key needed |
| `task` | spawn parallel subagents for independent research or edits — see below |

Commands run with your permissions in the launch directory — the same trust model as any
coding agent. Every built-in is toggled via `[agent].allow_tools` (remove `"bash"` to
disable shell access). Note that this list *replaces* the defaults: a config written
before a tool shipped does not pick it up automatically, so if `web_fetch` (or anything
else) is missing from your sidebar, add its name to the list — or delete the key entirely
to fall back to all defaults.

Every `write`/`edit` produces a unified diff (3 lines of context) shown inline in
the transcript with a `+N −M` summary; press `ctrl+d` to open the full diff viewer.

Symbol questions go to the language server rather than to grep: `lsp_references` before
deleting anything, `lsp_definition` instead of guessing where something lives. They need a
server for that file type (see [LSP](#lsp-diagnostics)); when one has just started and is
still indexing, the result says so instead of reporting a miss.

The default system prompt tells the model to prefer `search`/`read`/`write`/`edit` over
`bash` for anything already in the workspace: `write`/`edit` report LSP diagnostics on the
new content right in the tool result and keep open editors in sync, while a file changed
via `bash` (`sed`, heredocs, …) only gets a delayed, best-effort refresh with no
diagnostics handed back. `bash` stays for what the other tools cannot do — builds, tests,
git, package managers. Edit `[system].prompt` (ctrl+s → prompt row) if you want different
guidance.

### Subagents (`task`)

`task` lets the model fan out independent pieces of work to run **in parallel** instead of
doing them one at a time, then collapses the results into a single compact answer. Each
call takes a list of `{task, agent}` entries (up to `[agent].max_parallel`, default 2):

- **`scout`** — read-only (`search`/`read`, the `lsp_*` queries, `web_fetch`), no file edits,
  no shell. Cheap by
  default: pointed at `[agent].scout_model` when set, otherwise the parent's model. Use it
  for "where is X", "what does this file do", "find every caller of Y" style research.
- **`worker`** — the full tool set (minus `task` itself — no recursive spawning), always on
  the parent's model since it may edit files and run commands. Workers share your working tree, so they
  run **one at a time**; scouts are read-only and still fan out in parallel.

Each subagent is a *fresh* agent: it sees only its own `task` instruction plus the
workspace's `AGENTS.md`, never the parent conversation. That is deliberate — it keeps
subagent prompts small (no inherited transcript to pay tokens for) and forces the caller to
hand over every fact the subagent needs up front. A subagent's final answer is capped to
4000 characters before it reaches the parent's history, so a long worker run never turns
into a second full transcript sitting in context — only the verdict comes back.

A subagent run is capped at 15 minutes wall-clock (`SUBAGENT_TIMEOUT`) and is cancelled along with the rest of
the turn if you press Esc. Disable the tool entirely with `[agent].subagents = false`.

### Model roles

Not every job needs the model you converse in, so three of them can be pointed elsewhere: `scout_model`
(read-only research), `compact_model` (summarising when context compaction fires) and `suggest_model` (the
as-you-type continuation, which runs on a typing pause and wants something small). Each defaults to the
selected model.

A configured name that no provider can serve falls back to the selected model instead of failing the job —
an unknown id, or a Copilot model that cannot serve `/chat/completions`. You are told once at startup which
role models could not be used (and again when it happens during compaction); for suggestions the fallback is
silent, since a note after every typing pause would be noise.



Put rules that belong to a repository in an `AGENTS.md` at the directory you launch `re` from:
how the code is formatted, what to run before a commit, which tool to use for what. Its text is
added to the system prompt of every turn under the heading `# Project instructions (AGENTS.md)`,
after your configured prompt and before the output-format rules, which always stay last.

- The file is read at each prompt, so an edit applies to the next message without a restart;
  deleting it removes the section.
- A missing, unreadable or blank file adds nothing. Invalid UTF-8 is read lossily.
- Only the first 16 KiB are used, cut on a character boundary, with a line saying so. The text
  is sent on every call, so keep it short.
- Only the launch directory is read: no parent directories and no nested files.

Example:

```markdown
- Edit source files with the `edit` tool, one change per call, so the language server checks each.
- Format Go with `go run ./tools/gofmt-spaces`, never plain `gofmt`.
```

## LSP (diagnostics)

- **[py-analyzer](https://github.com/vkanta/py-analyzer)** — a diagnostics-only Python language
  server in Rust that leads `.py` when it is on `$PATH`. Its point is freshness: disk is the
  source of truth, every analysis re-reads the file and a background watcher republishes after
  edits made behind the server's back, so its counts never go stale behind tool-driven edits. It
  reports syntax errors plus `== None` comparisons, mutable defaults, bare excepts, duplicate
  defs and unused imports; pyright/pylsp remain as full type-checking fallbacks.
- **[go-analyzer](https://github.com/vkanta/go-analyzer)** — the Go sibling of the same project,
  leading `.go` when installed, with the same disk-is-truth freshness guarantee. It reports
  lexer-level syntax errors plus unused imports and duplicate package-level declarations (compile
  errors in real Go) and flags a bare statement-initial `append(...)` as a warning; gopls remains
  as the full-featured fallback.

Enabled by default (`[lsp].enabled = true`). When the model writes or edits a file and a
matching language server binary is on `$PATH`, `re` starts it lazily, feeds it the file and
collects its diagnostics — the sidebar's **LSP** section lists each running server with a
status dot (`●` ok / `○` down) and a `⚠N` count of reported problems. Built-in coverage:

| files | server command |
| --- | --- |
| `.rs` | `rust-analyzer` |
| `.py`, `.pyi` | `py-analyzer` leads when installed, else `pyright-langserver --stdio` (falls back to `pylsp`) |
| `.ts` `.tsx` `.js` `.jsx` `.mjs` `.cjs` | `tsc --lsp --stdio` (TypeScript 7's native server), else `typescript-language-server --stdio` |
| `.go` | `go-analyzer` leads when installed, else `gopls` |
| `.java` | `jdtls` (Eclipse JDT LS; needs a JDK 17+ on `$PATH`) |
| `.css` `.scss` `.less` | `vscode-css-language-server --stdio` |
| `.html` `.htm` | `vscode-html-language-server --stdio` |

Override or add commands per file extension:

```toml
[lsp]
enabled = true
[lsp.commands.rs]
command = "rust-analyzer"
args = []
```

Servers only start when a matching file actually changes — including edits made through the
`bash` tool (`sed`, `tee`, code generators…): after every bash command re scans source files
for mtime/size changes and syncs whichever ones moved, so language servers never fall behind
just because an edit didn't go through `write`/`edit`. An unrelated workspace never pays the
startup cost. Candidates are tried in order: for `.py` that means `py-analyzer` first when it is
installed, then `pyright-langserver`, then `pylsp`; for `.go`, `go-analyzer` then `gopls` — having
only one of them installed is enough. When **no** candidate binary
is on `$PATH`, nothing starts silently: the sidebar shows an actionable hint instead
(`⚠ py: install py-analyzer/pyright-langserver/pylsp`) and the reason lands in `re.log`. Diagnostics are
collected both ways servers deliver them — pushed (`textDocument/publishDiagnostics`) and
pulled (`textDocument/diagnostic`, for servers that advertise a `diagnosticProvider` like
rust-analyzer) — so the counts stay accurate regardless of server style. A server that asks
the client something (`workspace/configuration`, `client/registerCapability`) is answered, as
the TypeScript 7 server needs. A server that fails to start (the rustup `rust-analyzer` stub
when the component is not installed, a `tsc` without `--lsp`) is tried once, the next candidate
for the extension takes over, and the sidebar shows `name: failed to start — reason`; it is not
retried until `re` restarts. `css`/`html` servers come from `npm i -g vscode-langservers-extracted`. v1 is
diagnostics-only (no hover/definition yet); LSP failures are logged and never affect tool calls.

For npm-based servers without `sudo`, see [Installing language servers without
sudo](#installing-language-servers-without-sudo) below.

After a successful `write` or `edit`, `re` waits up to 3 seconds for the server's answer about
that file (it stops waiting as soon as the answer arrives) and adds the **errors** to the tool
result the model sees, one `path:line:col: message` per line, ten at most with the rest counted:

```
language server: 1 error(s) in internal/campaign/manager.go
  internal/campaign/manager.go:268:9: no new variables on left side of :=
```

The model can fix a mistake in the next step instead of finding it in a build. Warnings and
hints stay in the sidebar count only. Nothing is added when the file has no errors, no server
matches it, the server is missing, down or slower than the wait, or the edit itself failed.

Servers are also told about changes they cannot see themselves. After a `bash` command, every
created, changed or deleted source file and manifest (`go.mod`, `Cargo.toml`, `pyproject.toml`,
`tsconfig.json`, `package.json`, …) goes to all running servers in one
`workspace/didChangeWatchedFiles` notification, so a `go mod tidy`, a code generator or a branch
switch is picked up. After a `write`/`edit`, the diagnostics of the other files the server has
open are refreshed in the background. When the server reports prompt-cache hits, `re.log`
records `prompt cache: N/M prompt tokens cached` for each model call.

Sidebar icons in the **LSP** section:

| icon | meaning |
| --- | --- |
| `● rust-analyzer` | server running, no problems reported for open files |
| `● pyright ⚠3` | server running with 3 diagnostics (errors + warnings) across open files; the count updates as soon as the server republishes — no polling lag |
| `○ typescript-language-server` | server was started but has exited or failed to stay alive; its diagnostic counts are cleared, so a dead server never shows a stale `⚠N` |
| `(no servers yet — edits start them)` | no language server has been started this session — they launch lazily on the first write/edit of a matching file |
| `⚠ py: install pyright-langserver/pylsp` | a built-in server matches `.py`, but none of its candidate binaries are on `$PATH`; install one (or set `[lsp.commands.py]`) to enable diagnostics |

![LSP section in the sidebar](assets/lsp-sidebar.png)

With several languages active, each server gets its own row with independent counts:

![Multiple language servers running side by side](assets/lsp-servers.png)

### Installing language servers without sudo

All of the commands below install into directories you own — no root required. For npm-based
servers, first create a user-level global directory and point npm at it (once):

```sh
mkdir -p ~/.npm-global
npm config set prefix '~/.npm-global'
```

Then put the install directories on `$PATH` by adding one line to `~/.bashrc` (or your shell's
equivalent), and reload it with `source`:

```sh
echo 'export PATH="$HOME/.npm-global/bin:$HOME/.local/bin:$HOME/go/bin:$PATH"' >> ~/.bashrc
source ~/.bashrc
```

**Rust — rust-analyzer** (ships with rustup; no separate download):

```sh
rustup component add rust-analyzer
```

If `rust-analyzer` is a rustup stub that exits immediately, the component install above fixes
it; `re` detects a failed start and shows it in the sidebar.

**Python — pyright (or pylsp):**

```sh
npm i -g pyright            # installs pyright-langserver into ~/.npm-global/bin (see prefix setup above)
# or, without node:
pip install --user 'python-lsp-server'   # gives you pylsp
```

**CSS / HTML — vscode-langservers-extracted:**

```sh
npm i -g vscode-langservers-extracted
```

**Go — gopls** (needs the Go toolchain; any recent version works):

```sh
go install golang.org/x/tools/gopls@latest   # lands in ~/go/bin/gopls
```

If Go itself is not installed system-wide, download the tarball and extract it to your home:

```sh
curl -LO https://dl.google.com/go/go1.27.4.linux-amd64.tar.gz
mkdir -p ~/.local
tar -C ~/.local -xzf go1.27.4.linux-amd64.tar.gz   # → ~/.local/go/bin/go
rm go1.27.4.linux-amd64.tar.gz
```

**Java — jdtls** (Eclipse JDT LS; needs a JDK 17+ on `$PATH`):

```sh
# Debian/Ubuntu without sudo: download the .deb and unpack it locally, or use sdkman
sdk install java          # any 17+ JDK, installs under ~/.sdkman
sdk install jdtls 2>/dev/null || \
  curl -sL https://download.eclipse.org/jdtls/milestones/ \
    | grep -o 'jdtls-[^"]*\.tar\.gz' | head -1   # pick the latest, then:
# extract to ~/.local and symlink jdtls into ~/.local/bin
```

Simplest portable route for Java: grab a JDK tarball (e.g. [Adoptium](https://adoptium.net/))
into `~/.local/jdk`, add it to `$PATH`, then install `jdtls` from your distro's package or the
Eclipse milestone tarballs into `~/.local/bin`.

**TypeScript / CSS / HTML** (npm-based, installs wherever npm's global bin points):

```sh
npm i -g typescript typescript-language-server vscode-langservers-extracted
# → tsc, typescript-language-server, vscode-css-language-server, vscode-html-language-server
```

After installing, restart `re` so it sees the new `$PATH`; the sidebar hint (`⚠ py: install …`)
disappears once a candidate binary resolves. Any server can also be pointed at a custom
location per extension via `[lsp.commands.<ext>]` in the config — useful when a binary lives
somewhere unusual (e.g. `command = "/home/you/.local/bin/jdtls"`).

### Using a different server for a language

`[lsp.commands.<ext>]` does not replace the built-ins, it **prepends** to them: your command is
tried first and the built-in table stays as fallback. A config entry whose binary is missing or
fails to start costs nothing — the next candidate takes over on the following edit (the failure
is shown in the sidebar). For example, to run a Java server of your choice while keeping
`jdtls` as backup:

```toml
[lsp.commands.java]
command = "my-java-language-server"
args = ["--stdio"]
```

This is also how you pin an exact binary instead of whatever `$PATH` resolves, or add servers
for languages `re` has no built-in for (any stdio server works — the extension only needs to be
in `[lsp.commands]`). Note that IntelliJ IDEA itself has no standalone LSP server to point at;
its language support lives inside the IDE. For Java outside JetBrains tooling, `jdtls` (built
in) is the practical option.

## GitHub Copilot (provider, incl. GHE)

`re` can use **GitHub Copilot as its model provider** instead of a local server — including
**GitHub Enterprise**: point it at your instance and everything (login, endpoint discovery,
model list) follows that host. Models are detected automatically from the Copilot `/models`
endpoint; no manual model ids needed.

```sh
re auth login                  # interactive menu: 1) github.com  2) GHE tenant URL
re auth login --host ghe.corp.io   # skip the menu — straight to that instance
re auth status                 # list every login: host, endpoint, token prefix (* = default)
re auth logout                 # delete all stored logins
re auth logout --host ghe.corp.io   # log out of one account only
```

Multiple accounts can be logged in at once (github.com and any number of GHE tenants); the
credential file keeps them all. The account re uses is `[copilot] enterprise_domain` when set,
else the most recent login — `/login` in the TUI shows and switches between them live.

`re auth login` without `--host` shows a small character-based menu:

```
re auth — choose where to register this device:
  1) github.com            (default)
  2) GitHub Enterprise     (provide a tenant URL, e.g. https://<tenant>.ghe.com)
choice [1/2]:
```

Option 1 registers the device against github.com; option 2 asks for your tenant URL
(any form — `<tenant>.ghe.com`, `https://<tenant>.ghe.com`, or with a path) and runs the same
device-flow registration through that tenant. Both then print a verification URL + code,
poll until you authorize, verify the endpoint serves models, and save credentials.

How it works:

- **Login** is the standard OAuth *device flow* (`read:user` scope). Credentials land in
  `~/.local/state/re/copilot-auth.json` (mode 0600) — never in the config file. Without a
  login, re falls back to `gh auth token` and `$GITHUB_TOKEN`.
- **Endpoint discovery**: re probes `{github}/copilot_internal/user` for the plan-specific
  API endpoint (`endpoints.api`). Public accounts get `https://api.githubcopilot.com`;
  enterprise logins derive `https://copilot-api.<your-domain>` and probe your instance's own
  REST API. Set `[copilot] api_endpoint` explicitly if auto-discovery fails on your GHE setup.
- **Models** come from `/models` (name + context window per model); the first listed model is
  selected when `model.name` is empty, and ctrl+l → `r` refreshes the list live.
- Requests carry the Copilot identity headers; chat uses the `copilot-chat` surface because
  some Business orgs gate premium models per client.

```toml
[copilot]
enabled = false              # true = use Copilot instead of [server]
enterprise_domain = ""       # GHE host, e.g. "git.corp.example.com" (blank = github.com)
# api_endpoint = ""          # explicit endpoint override (skips discovery)
# token = ""                 # explicit GitHub token (else auth file → gh CLI → $GITHUB_TOKEN)
```

### Usage bar (T.U)

The first line of the screen shows your Copilot consumption right after the session id:

```
re  gpt-5 [gh] (high)  s:1a2b3c4d  T.U: 7449 [======       ] 50000
```

`T.U:` is the amount used so far this billing period, a bar, and the plan's allowance.
It is read from `{github}/copilot_internal/user` on the host of the account that serves your
models (github.com, a GHE Server `/api/v3`, or `api.<tenant>.ghe.com`). The number is
`credits_used` when your tenant reports it (token-based billing, the same figure the billing
page shows), otherwise `entitlement - remaining` (premium requests). Colour: warning from 80 %,
error from 95 %, dimmed when the last refresh failed (the previous figure stays).

**When it updates.** There is no idle polling. It refreshes at startup, after `/login` or
logout, on `/usage:on`, and after every completed reply. Billing is settled by GitHub
*after* a reply ends, and the usage API can lag by **minutes** (on a token-billing GHE tenant it
was still stale after 40 s and current about two minutes later), so the fetch made right at the
end usually shows the old figure. Measured on one such tenant (three single replies, API polled
every 5 s) the figure moved **156 s, 310 s and 311 s** after the reply, which looks like a
refresh cycle of about 5 minutes. `re` therefore fetches again about **5 s, 20 s and 1 min after
the reply, then every minute up to 7 min**, and stops once the figure has moved off its
pre-reply value and two fetches in a row agree, but never before **5½ minutes** have passed
since the reply. That floor is longer than the API's step, so when you send replies close
together, an earlier reply's credits landing first cannot end the follow-ups before the latest
reply's credits arrive. Expect the bar to trail the web page by up to
about five minutes after a reply; it cannot be faster than the API. A model that costs nothing
on your plan never changes the number, so those replies use all nine follow-ups. A new reply
cancels the pending follow-ups of the previous one. Only one tenant was measured, so the
schedule may need tuning elsewhere.

Hidden when you are not logged in to Copilot, when the plan reports no quota, or when the
terminal is too narrow (it shrinks to `T.U: 7449/50000` first); unlimited plans show `T.U: ∞`.
Switch it with `/usage:on` / `/usage:off` (this run) or `[ui] usage_bar = false` (startup).

## MCP servers

Configured MCP servers become model-callable tools named
`mcp__<server>__<tool>`. v1 speaks **stdio only**: `re` spawns each server as a
child process and talks JSON-RPC 2.0 with `Content-Length` framing
(`initialize` → `tools/list` at startup, `tools/call` per invocation). If the
child dies, calls fail fast with `mcp server <name> is down`.

```toml
[[mcp]]
name = "fs"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/projects"]
env = { FOO = "bar" }   # optional, added to the inherited environment
cwd = ""                # optional; empty = re's working directory
```

## Configuration

Location: `--config <path>` flag → `$RE_CONFIG` → `~/.config/re/config.toml`.
`re config-path` prints which one is in effect. **Unknown keys are rejected** —
typos surface as a startup error instead of being silently ignored.

The `ctrl+s` settings page edits and saves this same file. It covers nine rows:
`server.url`, `server.api_token`, `model.temperature`, `model.top_p`,
`model.top_k`, `model.max_tokens`, `context.auto_compact`, `context.threshold`
and `ui.theme`, plus the system-prompt row (open with `enter`). Everything else
below — `[model].name`, `[agent]`, `[lsp]`, `[copilot]`, `[[mcp]]`,
`[session]`, `[ui].sidebar` / `.suggest` / `.model_suggestions` — is edited by
hand in the TOML file.

```toml
[server]
url = "http://192.168.2.227:1234"  # base URL, no /v1 suffix (settings page)
api_token = ""                    # optional; sent as Bearer when non-empty (settings page)
# stream_idle_secs = 300          # max seconds a response may stay silent *between* chunks before
#                                 # the stream is treated as stalled (then retried); raise it for
#                                 # servers that buffer long thinking instead of reasoning deltas
# first_token_secs = 600          # same, for the wait before the first chunk: prefill scales with
#                                 # prompt size, so a big agentic context needs more than 300 s

[model]
name = ""          # empty = auto-detect the loaded model from the server (hand-edited)
temperature = 0.2  # settings page default; your configs may carry another value
top_p = 0.95       # nucleus sampling (settings page)
# top_k = 20       # omit the key to stop sending it (settings UI: "off")
# max_tokens = 4096   # omitted (default, settings UI: "auto") = no per-response cap is sent and re uses
#                     # the context window the server reports for the selected model; set a
#                     # number to override both
# reasoning_effort = "high"   # thinking level for Qwen4-style models:
#                             # none|minimal|low|medium|high|xhigh. Omit = server default;
#                             # ctrl+t overrides at runtime without rewriting this file

[system]
prompt = """You are re, a terminal coding agent ..."""   # editable in-app via ctrl+s → prompt row

[agent]
allow_tools = ["search", "read", "write", "edit",
               "lsp_definition", "lsp_references", "lsp_hover", "lsp_symbols",
               "bash", "web_fetch", "task"]
# subagents = true      # the `task` tool; set false to remove it even if listed above
max_parallel = 2       # most subagents one `task` call may spawn at once (hard cap 8); also
                        # editable from the in-app Settings page (ctrl+s)
# scout_model = ""      # model for read-only `scout` subagents; "" = same as the parent
# compact_model = ""    # model that summarizes the conversation when compaction fires; "" = selected
# suggest_model = ""    # model for as-you-type prompt continuation (wants something small/fast)

# [[mcp]]                        # see MCP section above

[session]
auto_resume = true   # resume this directory's most recent session on start (hand-edited)
                     # (re --new always starts fresh, regardless)

[context]
auto_compact = true  # summarize older history automatically when the estimated
                     # context reaches threshold × budget at a turn boundary
                     # (budget = server-reported window, or [model].max_tokens if set);
                     # on the settings page as an ←/→ toggle
threshold = "auto"   # "auto" = 75% of the selected model's context window; or a fraction
                     # (0.05–1.0) such as 0.50 to compact earlier. Shown as the │ marker
                     # on the ctx meter in the sidebar's CONTEXT section. Both settings
                     # are on the ctrl+s settings page, next to each other

[lsp]
enabled = true       # auto-start language servers for edited files (diagnostics in sidebar)
# [lsp.commands.rs]  # optional per-extension command overrides — see LSP section above
# command = "rust-analyzer"
# args = []

[copilot]
enabled = false    # true = GitHub Copilot as provider (see Copilot section above)
# enterprise_domain = "ghe.corp.example.com"   # GHE instance host
# api_endpoint = ""                            # explicit endpoint override
# token = ""                                   # explicit token (else `re auth login`)

[ui]
theme = "dark"     # dark | light (settings page, ←/→ toggles)
sidebar = true     # models + tools sidebar in the main view (hand-edited)
suggest = true     # ghost-text word completion from your prompt history (tab / → accepts)
model_suggestions = false  # let the model continue your prompt as you type; sends the typed
                           # text + recent messages to the model. /model-suggestions:on|off
                           # switches it for the current run
usage_bar = true   # Copilot premium-request usage in the title: used [======     ] limit.
                   # /usage:on|off switches it for the current run
```

### Context meter & auto-compaction

![Context bar with auto-compaction threshold](assets/context-bar.png)

The sidebar's CONTEXT section shows a context meter — `░░░░░░░│░░░░` with exact token
counts (`8.2k / 131k tok · auto@75%`) — where the fill is the estimated session token
usage against the **context budget**, the `│` marks the compaction threshold, and the color
warms from accent → warning as the threshold approaches (error past 100%). During a turn
the meter moves live with the streamed tokens.

The budget is discovered automatically: LM Studio/llmster report the loaded instance's
`context_length` via `/api/v1/models`, and Copilot models report their window through the
`/models` capabilities (the sidebar marks those with `[gh]`). An explicit `model.max_tokens`
overrides discovery. When no window is known, the meter shows raw token counts and
auto-compaction stays off rather than guessing.

`threshold = "auto"` (what `re init` writes) compacts at 75% of the budget. To compact earlier
or later set a fraction instead — `threshold = 0.5` — or type `0.50` / `50%` into
`context.threshold` on the settings page (`auto` goes back to the default). Bare numbers from
older configs (`threshold = 0.75`) keep working.

When usage reaches `threshold × budget` at the end of a turn — or immediately
on startup/resume if a restored session already sits over the threshold — `re`
automatically asks the model to summarize the older conversation and keeps a compact
summary plus the recent messages (never splitting a tool call from its result). The
compacted history is what gets persisted; a failed compaction leaves the conversation
untouched and retries at the next turn boundary. Set `auto_compact = false` to keep
only the meter.

Note: when you *do* set `model.max_tokens`, it is also sent as the per-response cap on
every request — so treat it as your declared working window for both purposes; raise it
(e.g. `16384`) if a response gets cut short. Left unset (the default), no cap is sent and
the server's own limit applies.

## Troubleshooting

- **`re probe` is your first stop.** It prints every registered model with its
  load state and which one `re` will use. If it can't reach the server: make
  sure llmster is running (default port `1234`) and reachable from this machine,
  then set `[server].url` explicitly if it isn't on the default address.
- **`no models available`** — load a model in LM Studio, or pin one with
  `[model].name`. With `[copilot] enabled = true`, run `re auth login` first (see the
  Copilot section); on GHE add `--host <instance>` and check `re probe` prints the
  discovered endpoint.
- **A built-in tool is missing from the sidebar** — tools are opt-in via
  `agent.allow_tools`, and existing configs do not gain new tools on upgrade. Add the
  name (e.g. `"web_fetch"`) to `[agent].allow_tools` in config.toml, or remove the key
  to restore the full default set.
- **Config errors at startup** (unknown key, bad value) are printed to stderr;
  fix the TOML and relaunch. `re init` never overwrites an existing file.
- **Logs:** `~/.local/state/re/re.log` (rotates once at 2 MB). Raise verbosity
  with `RE_LOG=debug re`.

## Contributing

The tree is rustfmt-clean and CI fails on `cargo fmt --all --check`, so run it before committing:

```sh
cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test
```

`git blame` skips the one-off reformat commit if you point it at the ignore file once:

```sh
git config blame.ignoreRevsFile .git-blame-ignore-revs
```

## License & authorship

Copyright © 2026 **Vasileios Kantartzis** ([vkanta@yahoo.com](mailto:vkanta@yahoo.com)).
Licensed under the [Apache License, Version 2.0](LICENSE).

This is Vasileios Kantartzis's work. It was developed with AI assistance, including the
Qwen4 model, under his direction.

If you copy, fork, modify or redistribute this project, the license requires you to:

- keep the [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE) files, and the copyright notice, with the code;
- state prominently in every file you change that you changed it;
- keep the attribution in `NOTICE` in any distribution of a derivative work (Apache-2.0, section 4(d)).

The license text in this repository is authoritative; the list above is a summary.

## Roadmap

- HTTP/SSE MCP transport (v1 is stdio only)
