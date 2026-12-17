# OpenCode Mini → Lyon slash command parity

The original OpenCode Mini 2.3.2 menu snapshot contained 69 entries, including four local commands. Lyon 0.14.1 recognizes 61 of those names. A shared name does not imply identical behavior.

## Lyon 0.14.1 workspace and recovery behavior

`/trust` shows the current workspace status. `allow` or `on` trusts its canonical path. `revoke` or `off` removes it. Saving Project settings in `/permissions` grants trust. An untrusted checkout can only restrict permissions. A trusted checkout still cannot override a global denial or weaken an explicit global sandbox. `/cd` and `/open` rebind hooks. Each batch workspace loads its own policy before CLI overrides.

Shell commands fail if the requested sandbox cannot start. macOS read-only mode also denies network access. Windows requires explicit `sandbox: off` for shell commands. Each session can run 16 background tasks at once.

Lyon journals side-effecting tool calls before execution. After a crash, the next load records one recovery note. A `running` entry has an unknown outcome. Long tool results retain their head and tail. If a mid-turn summary fails, Lyon shortens older tool results and continues.

`/mcps` lists both stdio and Streamable HTTP services. Set `url`, optional `bearer_env` and optional `headers` in `mcp.json`. HTTPS is required except for literal loopback addresses `127.0.0.1` and `[::1]`. Both transports support text and image results.

## 0.12.0 tools and delegation

`/swarm <task>` queues one collaboration turn. It asks the model to split independent tasks, call `delegate`, verify the results and report them. The turn uses the configured agent limit or four when delegation is off. `delegate` defaults to read-only. With write approval and a clean Git root, `writable: true` gives each child a separate branch and working directory. Successful edits stay uncommitted in those directories. Failures and cancellation trigger cleanup.

| Tool behavior | Lyon 0.12.0 |
| --- | --- |
| Patch and search | `apply_patch` validates the complete batch before writing. `web_search` uses configured JSON services or bounded HTTPS HTML fallback. |
| Checklist and skills | `read_tasks` reads successful `update_tasks` calls. `load_skill` reads a project or global skill by name. |
| Background commands | `background_run` and `manage_task` provide session-local start, list, status and kill operations. |
| Execution | Read-only batches can overlap. Results keep their original order. A failed tool returns an error to the model. Approval time is excluded. |
| Model transport | A profile can select `chat` or `responses`. `/connect` saves GPT-5/6, o3/o4 and codex models with `"api":"responses"`; a 404 or 405 from `/responses` retries the turn through `/chat/completions`, remembered for the session. MCP images travel in the next request only. Saved tool messages contain placeholders. |

`/permissions` sets `sandbox` for the project, global configuration or session. `workspace-write` allows writes in the workspace, added directories and temporary storage. `read-only` blocks file writes. `off` disables the filesystem policy. Project and session overrides cannot weaken an explicit global policy. `/settings`, `/status` and `/debug` show the active backend. Linux uses Landlock when available. macOS uses Seatbelt. Windows Job Objects control process lifetime only.

Long turns can compress earlier tool rounds while keeping the request and latest tool exchange in context. If a turn fails or is cancelled after a tool finishes, the transcript retains completed calls, their results and an interruption note.

Project permission files cannot override explicit global denials. Workspace switches reload the destination policy.

## 0.10.0 batch

| OpenCode entry | Lyon behavior | Remaining difference |
| --- | --- | --- |
| `/update` | `/update` asks `https://api.github.com/repos/king-ly01/lyon/releases/latest` (HTTPS only, 10 s, `User-Agent: lyon-rust/<version>`), compares `X.Y.Z` with the running build, downloads the platform asset (`lyon-linux-x86_64.tar.gz`, `lyon-macos-arm64.tar.gz`, `lyon-macos-x86_64.tar.gz`, `lyon-windows-x86_64.zip`) and `SHA256SUMS` into temporary files next to the executable, verifies the SHA-256 before anything on disk changes, extracts the one regular file (names with `..`, a root, a drive letter or a backslash are refused) and swaps the executable in one rename (`lyon.exe` → `lyon.exe.old` on Windows, removed at the next start). `/update check` only reports. | Updates the Lyon executable from Lyon's own GitHub release, not OpenCode; no channel selection or rollback. |
| `/permissions` (not in the Mini menu) | Lyon's own editor, opened by the typed command in a color terminal: step 1 picks the scope (Project `<workspace>/.lyon/permissions.json`, Global `<config root>/permissions.json`, Session), step 2 edits `mode`, `sandbox` and the five tool levels (`read`, `write`, `shell`, `web`, `mcp`); Enter applies to the session at once and writes the two file scopes atomically (all seven fields, `0600`, never through a link). Command-line `--allow-*`, `--dangerously-skip-permissions` and `--mode plan` stay above the files; `NO_COLOR` prints the effective levels and file paths instead. | No Mini equivalent was captured in the 2.3.2 menu; Mini keeps its permission rules in configuration. |
| `/plugins` | Unchanged since 0.7.0: lists and manages OpenCode plugins through `LYON_RUST_OPENCODE`; `/plugin` is an alias. | Still acts on OpenCode's global configuration, not on Lyon. |
| `/language`, `/lang` (not in the Mini menu) | Lyon's own 12-language interface switch: bare `/language` in a color terminal opens a picker over `zh-CN`, `zh-TW` and ten other languages with ↑/↓, Enter and fuzzy search by code, endonym or English name (`NO_COLOR` prints the usage line); `/language <code-or-native-name>` switches at once and persists to `<config root>/language`, and a failed save still switches the current session with a warning. An absent, unreadable or invalid file falls back to `zh-CN`. Core UI copy (including `/connect` and `/update`) follows the language at once and a non-default language appends a short reply-language hint to the system prompt. | No Mini equivalent was captured in the 2.3.2 menu; untranslated strings fall back to the Chinese source and the default stays Simplified Chinese. |

The same 0.10.0 work also makes upstream quota and account restrictions final in `src/model.rs`: `quota_exhausted`, `upstream_account_restricted`, `insufficient_quota`, `insufficient_balance`, `quota_exceeded`, `billing_hard_limit_reached` and matching messages stop retrying even on 429/503 and append localized guidance to switch models with `/models`.

## 0.8.0 batch

| OpenCode entry | Lyon behavior | Remaining difference |
| --- | --- | --- |
| `/pin`, `/unpin` | `/pin [ID]` and `/unpin [ID]` pin the current or a named session of this directory. Pins live in `pinned.json` next to the session store (JSON array, `0600`, atomic replace through the store's dirfd, symlinks never followed), so the SQLite schema validation is untouched. Pinned sessions sort first in `/resume` and `/sessions` with `📌`; `--list` keeps its format and inherits the order. | Pins are per store, not per OpenCode server. The `/resume` picker does not pin by itself. |
| `/worktrees` | `/worktrees` or `/worktrees list` runs `git worktree list --porcelain` and prints `path · branch · sha8` with the current one marked. `/worktrees add <branch> [path]` checks out an existing branch or creates a new one, by default under `<store directory>/worktrees/<root name>/<branch>`; an explicit path must stay inside the root or that directory. The session directory never moves; the reply hints `/open <path>`. Works from a linked worktree (`.git` file). | No remove, prune or refresh. Repositories with filters or `core.worktree` are refused like `/diff`, before any directory is created; `/diff` and `/review` still require the main worktree root and say so when run inside a linked worktree. |
| `/terminal`, `/editor` | Both suspend the TUI (Alternate leaves the alternate screen; Inline clears the prompt row and keeps native scrollback), hand the foreground to a child process group through `tcsetpgrp` with `SIGTTOU`/`SIGTTIN` ignored, and restore raw mode, the screen and the transcript on every path. `/editor` edits the draft in `$VISUAL`, then `$EDITOR`, then `vi` or `nano`, through a `0600` temp file and refills the draft; nothing is sent until Enter. A failed start, a non-zero exit or a vanished file keeps the draft and says why. `/terminal` runs `$SHELL` (fallback `/bin/sh`). A child stopped with Ctrl-Z is killed and reaped, never left behind. | The editor value is split on whitespace only. No multi-file session. |
| `/schedule` | `/schedule <秒数\|Nm> <prompt>`, `/schedule list`, `/schedule cancel <编号>`: one tokio timer per item on the session runtime, ids count up and are never reused. A fired prompt is queued like typed input, waits behind an open panel or a full queue, and never touches the draft; the live loop caps its poll timeout at the next deadline. Dropping the schedule aborts every timer. | Per session and in memory: nothing survives a restart, and there is no recurrence. |
| `/boost` | `/boost <task>` queues one turn on a clone of the engine with `Effort::High` and a plan, execute, verify, report prompt. The session's own effort setting is untouched. | A custom agent's own effort still applies inside `run_messages`, as before; the reply then says which effort the turn runs with. No provider-specific variants. |
| `/handoff`, `/init` | Fixed structured prompts sent as one turn. `/init` analyses the repository and writes or updates `LYON.md`. `/handoff [path]` writes `docs/handoff/HANDOFF.md` by default; the path must stay inside the working directory and is checked before anything is sent. | The prompt text is Lyon's, not OpenCode's; no skill dependency chain. |
| `/reload` | Rereads `profiles.json`, global and project `skills`, `agents`, `commands` and `hooks.json`, rebuilds the engine's hooks and the active agent, refreshes the command catalog and prints `已重载配置：N 模型 · N 技能 · N Agent · N 自定义命令`. `mcp.json` is already read on every turn. | Does not switch the active model; `/models` and `/connect` still do. |
| `/codex-handoff-create`, `/codex-handoff-resume`, `/poteto-mode`, `/setup-pstack` | Reachable without being built in. `~/.config/lyon-rust/commands/*.md` and `.lyon/commands/*.md` are custom slash commands in the `/` menu: `description` frontmatter or the first body line describes them, `$ARGUMENTS` is replaced, `/name args` sends and `/name` fills the draft. `/<name>` that matches a `skills/<name>` directory sends `请阅读并遵循技能 <name>（<path>）：<args>`, or fills the draft without args. Symlinks, directories, non-UTF-8 and oversize files are skipped; project overrides global. | OpenCode's own command and skill directories are not read; Lyon keeps its own. |

The same batch removes the harsh replies: an unknown `/name` suggests the nearest few (`· 未找到命令 /hlep，你是不是想输入：/help（输入 /help 查看全部）`), `/skill`, `/agent`, `/hook` and `/worktree` are aliases, and before the first message the session commands answer with dim lines instead of a red `✗` (zero statistics, `当前暂无任务清单`, `当前还没有对话记录，发送一条消息后即可使用`).

## 0.7.0 batch

| OpenCode entry | Lyon behavior | Remaining difference |
| --- | --- | --- |
| `/plugins` | With `LYON_RUST_OPENCODE` set to a trusted absolute binary path, lists OpenCode plugins and supports `check`, `add <package>`, `update <target>` and `remove <package>`. `/plugin` is an alias. | Uses OpenCode's global environment from HOME, not a native Lyon plugin host or project plugin inventory. Mutations act on OpenCode, not Lyon. |
| `/project`, `/projects`, `/open <directory>` | Browse recent Lyon session directories, or explicitly open a path and create a fresh session there. | Bare `/open` still lists files touched in the Lyon session. Lyon does not move an existing conversation when opening a directory. |
| `/debug` | Opens a local diagnostic view with Lyon version, PID, directory, session and execution mode. | No OpenCode server diagnostics or credentials. |
| `/variants` | Opens Lyon's `/effort` selector. A typed or picked level applies at once and is saved as the profile's `effort`, or as the top-level `effort` without a profile. A new session takes the profile's `effort`, else the top-level `effort`, else `high` for reasoning models (GPT-5/6, o1/o3/o4, codex, R1, QwQ, thinking) and `none` for others; `--effort` overrides both. | Lyon reasoning levels, not arbitrary per-provider variants. |
| `/resume` | `title:` restricts matching to titles; Esc clears the search before closing. | No grouping, secondary source, rename or delete from the picker. |

## Initially absent; still pending

| Commands | What needs to be implemented or decided |
| --- | --- |
| `/pair`, `/web`, `/restart`, `/highlights` | Expose equivalent operations where Lyon has the relevant service and release infrastructure. Do not restart or upgrade OpenCode as a substitute. |

## Already named in Lyon

The original overlap was 44 names; this is not a count of commands with equivalent behavior. The unchanged entries still need case-by-case checks:

`/agents` `/btw` `/cd` `/clear` `/compact` `/connect` `/context` `/continue` `/copy` `/cost` `/diff` `/effort` `/exit` `/export` `/forget` `/fork` `/goal` `/help` `/history` `/mcps` `/memory` `/models` `/new` `/q` `/queue` `/quit` `/read` `/redo` `/remember` `/rename` `/review` `/sessions` `/settings` `/skills` `/stats` `/status` `/tasks` `/themes` `/thinking` `/timeline` `/undo` `/usage`.

`/open` and `/resume` complete the original 44. Later releases added `/plugins` (`/plugin`), `/project`, `/projects`, `/open <directory>`, `/debug`, `/variants`, `/update` and `/swarm`. Mini `/read` opens a reply reader while Lyon reads a file. Mini `/clear` opens a fresh session while Lyon clears the visible screen. Mini `/tasks` manages subagent jobs while Lyon shows task-list output.

## Verification

- `cargo fmt --check`, Clippy with warnings denied, and the Rust tests passed; the counts are in [VALIDATION.md](../VALIDATION.md).
- The release build passed all 12 Python suites. The slash suite covers tmux alternate/inline in both preview and live modes; the 0.8.0 cases exercise the empty-session lines, suggestions, a custom command, `/<skill>`, `/reload`, `/pin` with `/resume`, `/worktrees list` and `add`, `/editor` with a mock editor, `/schedule` firing and cancelling, `/boost` with `reasoning_effort: "high"` on that request only, and `/init` and `/handoff` prompts.
- Lyon's `/plugins` list was exercised against the installed OpenCode CLI. Add/update/remove were verified with an isolated CLI fixture for exact argument forwarding; no real plugin installation, removal or update was performed.
