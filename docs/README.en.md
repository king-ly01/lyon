<h1 align="center">Lyon</h1>

<p align="center">
  <a href="https://github.com/king-ly01/lyon/stargazers"><img src="https://img.shields.io/github/stars/king-ly01/lyon?style=flat&amp;color=08C" alt="GitHub stars" /></a>
  <a href="https://github.com/king-ly01/lyon/releases/latest"><img src="https://img.shields.io/github/v/release/king-ly01/lyon?label=latest&amp;color=08C" alt="Latest release" /></a>
  <img src="https://img.shields.io/badge/license-unspecified-lightgrey" alt="License unspecified" />
  <img src="https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux-4493F8" alt="macOS | Windows | Linux" />
  <img src="https://img.shields.io/badge/Rust-Native-292929?logo=rust&amp;logoColor=white" alt="Rust Native" />
</p>

<p align="center"><sub><a href="../README.md">中文</a> · English · <a href="REFERENCE.md">Full reference (中文)</a></sub></p>

<h2 align="center">From reading code to verifying a fix, right in your terminal.</h2>

<p align="center">Lyon is a multi-model AI coding CLI built for everyday terminal work, with fast native Rust startup and no extra language runtime.<br />Its AGY / Codex-style agent loop plans, acts and verifies changes under local permission rules.</p>

## One-line install

**Windows · PowerShell 5.1+ / pwsh**

```powershell
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12; irm https://raw.githubusercontent.com/king-ly01/lyon/main/install.ps1 | iex
```

**Linux · macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
```

The installers check downloads from [GitHub Releases](https://github.com/king-ly01/lyon/releases) against `SHA256SUMS`. Windows installs to `%USERPROFILE%\.local\bin` and updates your user PATH. On Linux and macOS, add `~/.local/bin` to PATH if prompted.

**npm (optional, ships the platform binary)**

```sh
npm i -g @king-ly01/lyon
```

`@king-ly01/lyon` is a launcher that pulls the matching binary package through `optionalDependencies` (`linux-x64`, `linux-x64-musl`, `linux-arm64`, `linux-arm64-musl`, `darwin-arm64`, `darwin-x64`, `win32-x64`); no language runtime beyond Node is needed.

**Offline install**

Download `lyon-<platform>.tar.gz` / `.zip`, or the self-contained `lyon-npm-<version>-<platform>.tgz`, from Releases and install without network access:

```sh
sh install.sh ./lyon-linux-x86_64.tar.gz      # or export LYON_FILE=... ; a sidecar SHA256SUMS is verified when present
npm i -g ./lyon-npm-0.31.0-linux-x64.tgz      # launcher + platform binary, no registry needed
./lyon install                                 # atomically installs this lyon into ~/.local/bin (--dir <path> to choose)
```

```powershell
.\install.ps1 .\lyon-windows-x86_64.zip        # or $env:LYON_FILE = ... ; a sidecar SHA256SUMS is verified when present
.\lyon.exe install                            # installs into %USERPROFILE%\.local\bin and updates the user PATH (--dir <path> to choose)
```

**HarmonyOS PC · Linux musl (Alpine and other pure-static systems)**

```sh
curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
# Or force it: ... | LYON_LIBC=musl sh
```

Each Linux architecture ships a glibc build and a pure-static musl build. The installer detects musl automatically: when `uname -s` reports `HarmonyOS` / `OpenHarmony` / `OHOS`, `ldd` reports musl, or the system has `/lib/ld-musl-*.so.1` and no glibc loader, it selects `lyon-linux-<arch>-musl.tar.gz`, which has no glibc dependency. Set `LYON_LIBC=gnu` to force the glibc build.

<details>
<summary>Mirrors, proxies, pinned versions and source builds</summary>

Set variables before running the installer. Point `LYON_BASE_URL` (preferred) or `LYON_MIRROR` at a trusted HTTPS repository root. The installer appends `/releases/...` and fetches both the package and checksums from that mirror. The bootstrap command still uses GitHub; configure proxies in your download client. Pass a release archive (or a directory holding one) as the first argument, or set `LYON_FILE`, to skip the download and install offline.

```sh
export LYON_VERSION=v0.29.0
export LYON_INSTALL_DIR="$HOME/.local/bin"
```

```powershell
$env:LYON_VERSION = 'v0.29.0'
$env:LYON_INSTALL_DIR = "$env:USERPROFILE\.local\bin"
```

The default is `latest`. Local tests can use `http://127.0.0.1` or `http://localhost`. Source builds require stable Rust, plus Xcode Command Line Tools on macOS or MSVC Build Tools on Windows.

```sh
git clone https://github.com/king-ly01/lyon.git
cd lyon
cargo build --release --locked
```

Run `./target/release/lyon-rust` or `.\target\release\lyon-rust.exe` on Windows.

</details>

## 30-second quick start

1. Run `lyon` in your project directory.
2. Enter `/connect` and choose a provider, endpoint, credentials and model.
3. Enter `/doctor` to inspect the workspace, permissions and sandbox. Try **“Find the test entry points and tell me which commands you would run first.”**

## Core features

These features describe the current source. Check `lyon --help` and `/help` for your release. The right column shows sample commands and workflows.

<table>
<tr>
<td width="50%" valign="middle">

### Switch models mid-task

Connect a local or hosted model with `/connect`. Switch with `/models` while work is underway. The current request finishes on its original model; the next uses your selection.

</td>
<td width="50%" valign="middle">

```text
/connect
/models
/models refresh
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Live plans and automatic retries

`update_tasks` keeps a checklist at the bottom of the terminal. If the agent hands work back too soon after reading code, Lyon nudges it to continue. Repeated failures get targeted recovery hints.

</td>
<td width="50%" valign="middle">

```text
[x] Read failure log
[>] Fix parser
[ ] Rerun tests
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Page through long output

See the edges and key errors first. Lyon masks common secrets and stores a private copy (Unix: `0700` directories, `0600` files). Page through it with `read_tool_output`. Mid-turn compaction can fall back to a local summary.

</td>
<td width="50%" valign="middle">

```text
read_tool_output
  output_id   = …
  offset_line = 120
  limit_lines = 40
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Subagents and background work

Use `delegate` for subagents and `background_run` for commands. The `verify` action of `manage_task` validates a stopped task’s results using structured `checks` assertions such as `file_exists`, `json_field`, `regex`, and `sha256`. On Linux, a single prompt can outlive the terminal.

</td>
<td width="50%" valign="middle">

```text
lyon --detach -p "Explain recursion"
lyon --list-runs
lyon --follow-run <ID>
lyon --cancel-run <ID>
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Control command execution

Linux uses Landlock and macOS uses Seatbelt. On Windows, `/permissions apply` uses an AppContainer copy. When Shell isolation is unavailable, choose with ↑↓ + Enter. AGY-style `/permissions global on` persists across projects and can allow unsandboxed commands. A failed pre-execution audit write blocks launch.

</td>
<td width="50%" valign="middle">

```text
5. Run unsandboxed once
6. Automatically allow unsandboxed commands this session
3. Deny (Esc)
/permissions global off
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### Orca, diagnostics and updates

Use the [ACP bridge](../extras/orca/README.md) in Orca Chat. `extras/orca/lyon-acp.mjs` needs Node.js 22+. `--doctor` and `/doctor` share diagnostics. `/update` verifies the download before replacing the CLI. Restart to use it.

</td>
<td width="50%" valign="middle">

```text
lyon --doctor

/doctor
/update check
/update
```

</td>
</tr>
</table>

## Supported model providers

<p><kbd>OpenAI</kbd> &nbsp; <kbd>DeepSeek</kbd> &nbsp; <kbd>Volcengine Ark</kbd> &nbsp; <kbd>Zhipu GLM</kbd> &nbsp; <kbd>OpenRouter</kbd> &nbsp; <kbd>Ollama</kbd> &nbsp; <kbd>Any OpenAI-compatible API</kbd></p>

## Essential slash commands

| Command | Purpose |
| --- | --- |
| `/connect` · `/models` | Add a connection or switch models |
| `/doctor` · `/status` | Check the environment or inspect current state |
| `/permissions` · `/permissions once` | Manage rules or prompt for the next tool call |
| `/copy` · `/copy 2` | Copy the latest or previous reply |
| `/update check` · `/update` | Check for or install an update |
| `/help /` | Browse commands and aliases |

[Full reference (中文)](REFERENCE.md) · [Command index](slash-commands.md) · [Orca setup](../extras/orca/README.md)

## Platforms and security boundaries

| Release platform | Shell isolation and limits |
| --- | --- |
| Linux · x86_64 / ARM64 | Landlock ABI ≥ 3, with Bubblewrap as a fallback. Restricted commands fail if isolation cannot start. Read-only files do not imply network isolation. |
| macOS · Intel / Apple Silicon | Seatbelt initialization failure blocks launch. `workspace-write` allows network access by default; `read-only` also restricts networking. |
| Windows · x86_64 | Job Objects manage process trees, not file access. An unsandboxed Shell can access files outside the workspace. Experimental `/permissions apply` requires a trusted v4 worker, write permission and local confirmation. A successful run can overwrite or delete files. |

**Approval scope:** Option 6 lasts for the session. `/permissions global on` persists across projects and restarts. Inspect it with `/permissions global status` or disable it with `/permissions global off`. Explicit denials, mandatory prompts and plan mode still apply.
