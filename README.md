<h1 align="center">Lyon</h1>

<p align="center">
  <a href="https://github.com/king-ly01/lyon/stargazers"><img src="https://img.shields.io/github/stars/king-ly01/lyon?style=flat&amp;color=08C" alt="GitHub stars" /></a>
  <a href="https://github.com/king-ly01/lyon/releases/latest"><img src="https://img.shields.io/github/v/release/king-ly01/lyon?label=latest&amp;color=08C" alt="Latest release" /></a>
  <img src="https://img.shields.io/badge/license-unspecified-lightgrey" alt="License unspecified" />
  <img src="https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux-4493F8" alt="macOS | Windows | Linux" />
  <img src="https://img.shields.io/badge/Rust-Native-292929?logo=rust&amp;logoColor=white" alt="Rust Native" />
</p>

<p align="center"><sub>中文 · <a href="docs/README.en.md">English</a> · <a href="docs/REFERENCE.md">完整参考手册</a></sub></p>

<h2 align="center">在终端里，从读懂代码到验证修改。</h2>

<p align="center">Lyon 是为日常终端工作打造的多模型 AI 编程 CLI，Rust 原生程序启动轻快，无需额外语言运行时。<br />它采用 AGY / Codex 风格的「计划、执行、验证」循环，由本地权限规则决定哪些操作可以执行。</p>

## 一行安装

**Windows · PowerShell 5.1+ / pwsh**

```powershell
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12; irm https://raw.githubusercontent.com/king-ly01/lyon/main/install.ps1 | iex
```

**Linux · macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
```

安装器从 [GitHub Releases](https://github.com/king-ly01/lyon/releases) 下载并核对 `SHA256SUMS`。Windows 安装到 `%USERPROFILE%\.local\bin` 并更新用户 PATH；Linux 和 macOS 安装到 `~/.local/bin`，如有提示请将该目录加入 PATH。

**npm（可选，含平台二进制）**

```sh
npm i -g @king-ly01/lyon
# 中国大陆免梯子（阿里云 npmmirror 镜像）：
npm i -g @king-ly01/lyon --registry=https://registry.npmmirror.com
```

`@king-ly01/lyon` 是启动器，按平台通过 `optionalDependencies` 拉取对应二进制包（`linux-x64`、`linux-x64-musl`、`linux-arm64`、`linux-arm64-musl`、`darwin-arm64`、`darwin-x64`、`win32-x64`），无需 Node 之外的语言运行时。

**中国大陆免梯子直连安装（Gitee 镜像，¥0 免费、免登录 Gitee）**

当仓库配置好 `GITEE_DIST_REPO` 与 `GITEE_TOKEN` Secrets 后，每次发布会自动将全平台安装包、`SHA256SUMS` 与不到 1 KB 的引导脚本同步至 Gitee 公开镜像库，国内装有 `git` 的电脑无需梯子、无需登录 Gitee 即可一行安装：

```powershell
# Windows PowerShell 5.1+ / pwsh
irm https://gitee.com/<你的Gitee用户名>/lyon-dist/raw/main/get.ps1 | iex
```

```sh
# Linux / macOS / HarmonyOS PC
curl -fsSL https://gitee.com/<你的Gitee用户名>/lyon-dist/raw/main/get.sh | sh
```

**中国大陆免梯子直连安装（阿里云 OSS 镜像）**

当仓库配置好 `ALIYUN_OSS_*` Secrets 后，每次发布会自动将全平台安装包、`SHA256SUMS` 与内置镜像地址的 `install.sh` / `install.ps1` 同步至阿里云 OSS，无需 Node 或代理即可一行安装：

```sh
# Linux / macOS / HarmonyOS PC
curl -fsSL https://<你的OSS域名>/lyon/install.sh | sh
```

```powershell
# Windows PowerShell 5.1+ / pwsh
irm https://<你的OSS域名>/lyon/install.ps1 | iex
```

**离线安装**

从 Releases 下载对应的 `lyon-<platform>.tar.gz` / `.zip`，或整包 `lyon-npm-<version>-<platform>.tgz`，不联网即可安装：

```sh
sh install.sh ./lyon-linux-x86_64.tar.gz      # 或 export LYON_FILE=... ；同目录有 SHA256SUMS 时自动核对
npm i -g ./lyon-npm-0.31.0-linux-x64.tgz      # 启动器 + 平台二进制，无需 registry
./lyon install                                 # 把当前 lyon 原子安装到 ~/.local/bin（--dir <path> 指定目录）
```

```powershell
.\install.ps1 .\lyon-windows-x86_64.zip        # 或 $env:LYON_FILE = ...；必须与 SHA256SUMS 同目录
.\lyon.exe install                            # 安装到 %USERPROFILE%\.local\bin 并更新用户 PATH（--dir <path> 指定目录）
```

Windows 离线 ZIP 安装强制校验同目录的 `SHA256SUMS`（Release 发布的整包校验表，每行 `<64 位十六进制 SHA-256>  <压缩包文件名>`，与 `.github/workflows/release.yml` 生成的归档级清单一致）；缺少该文件、清单格式错误、同一文件名重复或哈希不匹配都会在解压前拒绝安装。它校验的是 ZIP 压缩包本身，不是单独的 `lyon.exe` 清单。

**HarmonyOS PC · Linux musl（Alpine 等纯静态环境）**

```sh
curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
# 或手动指定：... | LYON_LIBC=musl sh
```

Linux 每个架构提供 glibc 与纯静态 musl 两种发布包。安装器自动识别 musl：`uname -s` 为 `HarmonyOS` / `OpenHarmony` / `OHOS`、`ldd` 报告 musl，或系统只有 `/lib/ld-musl-*.so.1` 而无 glibc 加载器时，选择不依赖 glibc 的 `lyon-linux-<arch>-musl.tar.gz`；`LYON_LIBC=gnu` 可强制使用 glibc 版本。

<details>
<summary>镜像、代理、指定版本与源码构建</summary>

在运行安装命令前设置环境变量。`LYON_BASE_URL` 优先于 `LYON_MIRROR`，填可信镜像的 HTTPS 仓库根地址，安装器自动追加 `/releases/...`。镜像同时提供发布包和校验表。下载脚本本身仍访问 GitHub；代理请配置在下载客户端中。把发布包（或含它的目录）作为第一个参数传给安装脚本，或设置 `LYON_FILE`，即跳过下载、离线安装。

```sh
export LYON_VERSION=v0.29.0
export LYON_INSTALL_DIR="$HOME/.local/bin"
```

```powershell
$env:LYON_VERSION = 'v0.29.0'
$env:LYON_INSTALL_DIR = "$env:USERPROFILE\.local\bin"
```

默认版本为 `latest`。本地测试可用 `http://127.0.0.1` 或 `http://localhost`。从源码构建需 Rust stable；macOS 需 Xcode 命令行工具，Windows 需 MSVC Build Tools。

```sh
git clone https://github.com/king-ly01/lyon.git
cd lyon
cargo build --release --locked
```

运行 `./target/release/lyon-rust`，Windows 使用 `.\target\release\lyon-rust.exe`。

</details>

## 30 秒上手

1. 在项目目录运行 `lyon`。
2. 输入 `/connect`，选择供应商，确认地址、凭据和模型。
3. 输入 `/doctor`，检查当前工作区、权限和沙箱。然后试试：**“找出项目的测试入口，先告诉我你准备运行哪些命令。”**

## 核心功能

以下以当前源码为准。已发布版本可能有差异，可用 `lyon --help` 和 `/help` 核对。右栏为命令和流程示例。

<table>
<tr>
<td width="50%" valign="middle">

### 随时切换模型

用 `/connect` 接入云端或本地模型。任务运行中也能用 `/models` 切换：当前请求继续执行，下一次请求用新模型。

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

### 看得见的计划，能继续的任务

`update_tasks` 把清单放在终端底部。模型读完代码就过早交还任务时，Lyon 会提醒它继续；重复失败时给出具体的重试线索。

</td>
<td width="50%" valign="middle">

```text
[x] 读取失败日志
[>] 修复解析器
[ ] 重跑测试
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 长日志，按需回读

大输出先显示首尾和关键错误。常见凭据脱敏后，副本存入私有目录（Unix 目录 `0700`、文件 `0600`），可用 `read_tool_output` 分页回读。回合内压缩失败时可在本地生成摘要。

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

### 分工、后台与独立运行

用 `delegate` 分派子任务，`background_run` 启动后台命令。`manage_task` 的 `verify` 操作通过结构化 `checks` 断言（如 `file_exists`、`json_field`、`regex`、`sha256`）验证已停止任务的结果。Linux 还可让单轮请求脱离终端运行。

</td>
<td width="50%" valign="middle">

```text
lyon --detach -p "解释递归"
lyon --list-runs
lyon --follow-run <ID>
lyon --cancel-run <ID>
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 决定哪些命令能运行

Linux 用 Landlock，macOS 用 Seatbelt。Windows 可通过 `/permissions apply` 在 AppContainer 副本中运行。普通 Shell 缺少隔离时，用 ↑↓ + Enter 选择授权范围。AGY 式 `/permissions global on` 跨项目生效，可能放行无沙箱命令。执行前审计写入失败则阻止启动。

</td>
<td width="50%" valign="middle">

```text
5. 无沙箱运行一次
6. 本会话无沙箱自动允许
3. 拒绝 (Esc)
/permissions global off
```

</td>
</tr>
<tr>
<td width="50%" valign="middle">

### 接入 Orca，诊断与更新

用 [ACP 桥接器](extras/orca/README.md) 在 Orca Chat 中调用 Lyon。`extras/orca/lyon-acp.mjs` 需要 Node.js 22+。`--doctor` 和 `/doctor` 共用诊断，`/update` 校验后更新，重启生效。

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

## 支持的模型供应商

<p><kbd>OpenAI</kbd> &nbsp; <kbd>DeepSeek</kbd> &nbsp; <kbd>火山方舟</kbd> &nbsp; <kbd>智谱 GLM</kbd> &nbsp; <kbd>OpenRouter</kbd> &nbsp; <kbd>Ollama</kbd> &nbsp; <kbd>任意 OpenAI 兼容 API</kbd></p>

## 常用斜杠命令

| 命令 | 用途 |
| --- | --- |
| `/connect` · `/models` | 添加连接、切换模型 |
| `/doctor` · `/status` | 检查环境、查看当前状态 |
| `/permissions` · `/permissions once` | 管理规则、要求下一次工具调用先询问 |
| `/copy` · `/copy 2` | 复制最近或上一条回复 |
| `/update check` · `/update` | 检查版本、安装更新 |
| `/help /` | 浏览命令与别名 |

[完整参考手册](docs/REFERENCE.md) · [命令目录](docs/slash-commands.md) · [Orca 接入](extras/orca/README.md)

## 平台与安全边界

| 发布平台 | Shell 隔离与限制 |
| --- | --- |
| Linux · x86_64 / ARM64 | Landlock ABI ≥ 3，不可用时尝试 Bubblewrap。无法建立受限环境则拒绝启动；文件只读不代表断网。 |
| macOS · Intel / Apple Silicon | Seatbelt 初始化失败则拒绝启动。`workspace-write` 默认允许联网，`read-only` 也限制网络。 |
| Windows · x86_64 | Job Object 管理进程树，不隔离文件。普通 Shell 无沙箱授权可访问工作区外文件。实验性 `/permissions apply` 另需可信 v4 worker、写权限和本地确认；成功后可回写覆盖或删除。 |

**审批范围**：选项 6 仅限本会话。`/permissions global on` 会跨项目、跨重启生效；用 `/permissions global status` 查看，`/permissions global off` 关闭。显式拒绝、强制询问和计划模式仍有效。
