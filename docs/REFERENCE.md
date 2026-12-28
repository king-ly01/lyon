# Lyon 0.31.0 · 完整参考手册

[中文首页](../README.md) · [English](README.en.md) · [发布记录](https://github.com/king-ly01/lyon/releases)

这里记录当前源码。已发布的同版本号二进制可能早于下列改动；请用 `lyon --help` 和 `/help` 核对本机功能。下文的 `lyon-rust` 是 Cargo 产物名，一键安装后使用 `lyon`。

## R43 · 长回合与任务验证

- **计划清单**：模型通过 `update_tasks` 更新终端底部的清单，通过 `read_tasks` 读回。无工作区的流式请求也可使用清单。清单表示进度，不代替验证结果。历史中已有未完成的清单时，用户发来的追加消息会带上 `[open_tasks]` 提醒，模型应先调用 `update_tasks` 按新消息增删、取消或清空清单，再继续处理。
- **失败后的下一步**：读取后直接把可继续的工作交还用户时，防过早交接检查会提示模型再试一次。重复读取失败或编辑定位不准时，模型可收到重试提示或附近行；权限拒绝仍然有效。验证只覆盖它之前的修改，之后再次编辑需要重新验证。
- **大输出**：支持转存的工具结果超过 16 KiB 或 200 行时，模型先看到首尾、关键失败行和输出编号。常见凭据会被遮盖；副本放在会话库旁的 `tool-outputs/<session>/out-N.log`，Unix 私有目录和文件分别使用 `0700`、`0600`。单份最多 4 MiB，超过时标明截断。`read_tool_output` 按 `output_id`、`offset_line`、`limit_lines` 分页查看本会话副本，默认 80 行，每页最多 200 行、16 KiB。脱敏不能保证识别所有秘密。
- **回合内压缩**：工具批次之间可压缩上下文。远端摘要失败时，本地回退保留任务要点、工具结果等信息；需要原文时应重新读取。

### Linux 独立运行

`--detach` 必须放在首位。返回的 `run_id` 用于跟踪或取消；`started` 只说明已启动。独立运行不能关闭沙箱、跳过审批或使用 `accept-edits`。这与随会话清理的 `background_run` 不同。

```sh
lyon --detach --allow-read -p "概括 README.md 的安装步骤"
lyon --list-runs
lyon --follow-run <ID>
lyon --cancel-run <ID>
```

`--follow-run` 回放并跟随 JSONL 事件。工具 `manage_task` 的 `verify` 操作使用后台任务的 `task_id`，不能用独立运行的 `run_id` 替代。

Linux、macOS 与 Windows 原生 CLI。交互终端默认使用备用屏幕，`inline` 保留终端滚动历史。未配置模型时可以在本地预览输入。非交互环境无参数运行时输出五行标识并退出。

Windows 终端可能把粘贴拆成连续按键。Lyon 会合并连续到达的多行文本；等输入框显示末行后再按 Enter。若终端逐行慢速发送且没有粘贴标记，换行仍可能被识别为提交。识别为粘贴的文本若会让草稿超过 64 KiB，整次粘贴会被拒绝，原草稿保留。

Windows 审批时请单独按选项键，要求输入 `confirm` 时请逐键输入再按 Enter。连续成批到达的确认文本会被拒绝。搜索遇到系统拒绝读取的文件或达到 50,000 项遍历上限时，会返回已找到的结果并说明遗漏。可用 `grep_search` 的 `path` 缩小搜索范围。

## 安装与 `lyon install`

`lyon install [--dir <path>]` 把当前运行的可执行文件原子复制到 `--dir`，默认读取 `LYON_INSTALL_DIR`，否则为 `~/.local/bin`（Windows 为 `%USERPROFILE%\.local\bin`）。Unix 设置 `0755`；Windows 追加写入用户级 `Path`（幂等，不重复）并广播 `WM_SETTINGCHANGE`。源与目标为同一文件时跳过复制。集群模式下该子命令在 broker 启动前直接返回。

`install.sh` / `install.ps1` 接受离线包：第一个位置参数或 `LYON_FILE` 指向 `lyon-<platform>.tar.gz` / `.zip`、裸 `lyon` / `lyon.exe`，或包含这些文件的目录；同目录有 `SHA256SUMS` 时先核对再安装，损坏或不匹配即退出。npm 侧 `lyon-npm-<version>-<platform>.tgz` 由 `scripts/pack-npm.mjs` 生成，内含启动器与 `vendor/<platform>/`，`npm i -g ./file.tgz` 无需 registry。

## 启动更新提醒

进入交互式聊天后，Lyon 在后台通过 HTTPS 查询 [GitHub 最新发布](https://github.com/king-ly01/lyon/releases/latest)。成功检查后，Lyon 在配置目录的 `update-check.json` 中保存结果，1 小时内直接读取缓存。请求最多等待 4 秒。离线、超时或遇到限流时，Lyon 会静默跳过检查。

发现新版本后，备用屏幕和 `inline` 都会等到界面空闲再显示选择卡片。按 ↑ 或 ↓ 循环选择，按 Enter 确认，也可以直接按数字键。

| 按键 | 操作 |
|---|---|
| `1` | **立即更新**。后台下载并核对 SHA-256，原子替换程序。成功后重启 `lyon` 生效。 |
| `2` 或 `Esc` | **本次跳过**。下次启动再提醒。 |
| `3` | **忽略此版本**。发布更新版本后再提醒。如果当前版本低于发布说明中的 `min_version: X.Y.Z`，即使已忽略，也会再次提示「包含重要修复」。 |

设置 `LYON_RUST_NO_UPDATE_CHECK=1` 可关闭启动检查。`CI` 非空时以及 `-p`、`--batch`、集群模式下都不会自动检查。仍可手动运行 `/update check` 或 `/update`。

## 遥测与隐私

遥测默认关闭，仅在显式设置 `LYON_TELEMETRY=1` 时启用。`LYON_TELEMETRY_URL` 只指定端点，不代表同意发送；仅允许 HTTPS，拒绝 HTTP，不跟随重定向。禁用设置优先：`LYON_NO_TELEMETRY`、`DO_NOT_TRACK` 或 `CI` 中任一设为 `1`、`true` 或 `yes` 时，即使已选择加入也不发送。

每日后台遥测请求的 JSON 正文仅含 `install_id`（安装标识）、`app`（`lyon`）、`version`、`os` 和 `arch`，不发送提示词、路径或密钥。启动更新检查由 `LYON_RUST_NO_UPDATE_CHECK` 单独控制。

## 编译与运行

```sh
cargo build --release --locked
cargo test --locked
./target/release/lyon-rust
./target/release/lyon-rust inline
```

从 Releases 获取：七个归档 `lyon-linux-arm64.tar.gz`、`lyon-linux-arm64-musl.tar.gz`、`lyon-linux-x86_64.tar.gz`、`lyon-linux-x86_64-musl.tar.gz`、`lyon-macos-arm64.tar.gz`、`lyon-macos-x86_64.tar.gz`、`lyon-windows-x86_64.zip`（内含 `lyon.exe`；`-musl` 为 Alpine、HarmonyOS PC 等纯静态环境的 Linux 构建），以及合并的 `SHA256SUMS`，用 `sha256sum -c SHA256SUMS`（macOS 用 `shasum -a 256 -c SHA256SUMS`）校验。tag `v*` 或手动触发 `.github/workflows/release.yml` 构建。

从源码构建：Linux/macOS 执行 `cargo build --release --locked`，产物为 `./target/release/lyon-rust`；Windows PowerShell 执行同一命令，产物为 `.\target\release\lyon-rust.exe`。macOS 需要 Xcode 命令行工具，Windows 需要 MSVC Build Tools（依赖里的 `ring` 编译 C 代码）。Linux 上交叉检查其他平台：`rustup target add x86_64-pc-windows-gnu` 后 `cargo check --target x86_64-pc-windows-gnu`；在 Mac 上 `cargo check --target x86_64-apple-darwin`。

## 模型和独立会话

首次接入时，启动 `lyon-rust`，输入 `/connect`。预览和实时会话都能使用向导。按 Esc 取消。

1. 输入关键词筛选供应商，用 ↑/↓ 和 Enter 选择。可选 OpenAI、DeepSeek、火山方舟、智谱 GLM、OpenRouter、Ollama 或自定义 OpenAI 兼容端点。
2. 确认或编辑 Base URL。地址应包含版本路径，例如 `http://127.0.0.1:11434/v1`。粘贴完整端点时，末尾的 `/chat/completions`、`/responses` 或 `/models` 会自动去掉；只填主机（如 `https://example.com`）而 `<地址>/models` 返回 404 时，Lyon 改试 `<地址>/v1/models`，并把 `<地址>/v1` 记为 Base URL。带凭据的非回环地址必须使用 HTTPS。带凭据的回环 HTTP 请求强制直连；自定义端点可在本地 `profiles.json` 中按需设置 `"no_proxy": true`。
3. 在掩码框内输入或粘贴密钥，或输入 `$OPENAI_API_KEY` 这类环境变量引用。看到复用提示时，留空使用已有密钥。免认证的本地服务可以直接回车。
4. 输入关键词筛选，Enter 选择模型。输入完整模型 ID 时优先精确匹配，Ctrl+S 原样保存输入的 ID。Lyon 请求 `<Base URL>/models`，超时为 10 秒，最多读取 2 MiB，不跟随重定向。发现失败时可手动输入 ID。
5. 确认模型后可立即发送消息。首次保存且没有默认配置时，该模型成为默认值。

配置目录为 `$XDG_CONFIG_HOME/lyon-rust`，未设置时使用 `~/.config/lyon-rust`。直接输入的密钥保存在 `keys/<供应商>.key`。名称已占用时追加 `-2` 等编号，避免覆盖旧密钥。只有地址匹配时才提示复用。`profiles.json` 只保存 `key_file` 或 `key_env` 引用。写入使用原子替换，目录权限为 `0700`，文件权限为 `0600`，拒绝符号链接和多重硬链接文件。

| 命令 | 操作 |
|---|---|
| `/models` | 搜索配置名、模型和主机，查看当前与默认标记。用 ↑/↓ 和 Enter 切换，Esc 取消。 |
| `/connect NAME`、`/models NAME`、`/model NAME` | 切换并记住所选模型。菜单确认也会保存，重启或升级后优先恢复。启动参数 `-m`、`--profile` 仅覆盖本次启动。 |
| `/connect default NAME`、`/models default NAME` | 设置下次启动的默认配置。 |
| `/connect remove NAME` | 移除配置。如果它是默认值，同时清除默认设置。保留密钥文件。 |

`-m` 和 `/models` 先匹配配置名或完整模型 ID，再解释 `配置名/模型ID`。同名 ID 优先当前账户；多个其他账户匹配时需明确指定。可用 `--profile P -m M` 或 `@P/M` 强制使用配置 P。`/models refresh` 按地址和凭据隔离缓存：成功取得非空列表后替换旧快照，失败或空列表保留上次结果。旧的未分账户缓存不用于带凭据的配置，请刷新一次。

`--list-models --output-format json` 的 `profile` 是配置名，`model` 是实际请求 ID，`display` 是显示名，`key` 可用于选择。`api`、`current`、`default` 分别表示协议、上次选择和默认配置；`base_url` 只显示协议、主机和端口。

`/models`、`/models NAME`、`/connect NAME` 在任务运行或排队中也能切换：正在进行的请求不受影响，下一轮改用新模型，状态栏随切换更新；Ctrl+C 中止当前请求。

设置 `LYON_RUST_BASE_URL` 为兼容 Chat Completions 的模型服务地址，包含 `/v1`。设置 `LYON_RUST_MODEL` 为模型 ID。需要认证时，通过环境变量 `LYON_RUST_API_KEY` 提供令牌。程序不会自动导入现有凭据。

```sh
./target/release/lyon-rust -p '给出一个 Rust 迭代器示例'
./target/release/lyon-rust -c -p '为这个示例写测试'
./target/release/lyon-rust --list
./target/release/lyon-rust --batch tasks.txt --jobs 4
./target/release/lyon-rust --allow-read --mode plan --effort high -p '规划测试' --output-format json
./target/release/lyon-rust -r SESSION_ID -p '继续' --output-format stream-json
./target/release/lyon-rust --allow-web -p '读取 https://example.org/docs 并总结要点'
./target/release/lyon-rust -f screenshot.png -f notes.txt -p '这个报错怎么修'
```

Orca Chat 可通过 [Lyon ACP 适配器](../extras/orca/README.md) 调用 Rust 和 Go 版。新构建支持 `--prompt-stdin` 从标准输入读取单轮消息，支持配合 `--resume` 与 `--output-format stream-json` 使用。

Windows 试验入口 `/permissions trial <命令>` 仅在本地主终端逐次确认，不消耗 `/permissions once`。需要将 `LYON_TRIAL_WORKER` 指向工作区外支持试运行协议 v2 的可信 `lyonex.exe`，将 `LYON_TRIAL_SHA256` 设为该文件的 SHA-256。命令运行在排除元数据和常见凭据文件的临时副本中，结束后丢弃修改。若私有窗口站或 AppContainer 不可用，启动失败；普通受限 Shell 仍保持拒绝。

新版 worker 为复制和审批握手合计预留两分钟，在目录条目和文件分块之间检查取消。已阻塞的系统读写可能延长等待时间。副本跳过 `.lyonex-tmp`，遇到重解析点（包括部分云盘占位文件）会停止。请用 Ctrl+C 中断；强制结束 worker 可能留下副本和 AppContainer 配置。

新会话默认保存到 `$XDG_DATA_HOME/lyon-rust/sessions.db`，未设置时使用 `~/.local/share/lyon-rust/sessions.db`。用 `--store` 或 `LYON_RUST_STORE` 指定独立数据库。`-c` 选择当前目录最近的会话，`-s ID` 选择指定会话。重用会话会将该会话的上下文发送到当前选择的模型服务。

`-r` 和 `--resume` 等同于 `--session`。`-p` 默认输出文本。`--output-format json` 输出一个 `type=result` 对象；`--output-format stream-json` 按发生顺序每行输出一个事件，每个事件都含 `session`，最后输出 `result`。回合出错时，错误写入标准错误，进程返回非零状态。

两种格式的 `result.ok=true` **只表示回合完成，不表示所有工具都成功**。`result.tools` 按本回合的工具调用结果分别计数：`succeeded`（成功）、`failed`（失败）、`blocked`（被阻止）、`unknown`（结果未知）。没有工具调用时四项均为 0。遇到 `unknown`，重试前须核实实际副作用。

`--strict-verify` 仅可与 `-p` 一起使用，不改变 `result.ok` 的含义。启用后，回合成功完成且 `verification=PASS` 时进程才返回 0；其他验证结果均返回 1，即使 `ok=true`。引擎未启用验证时，结果为 `UNVERIFIED`。

模型服务返回非 2xx 时，最多读取 8 KiB 错误体，解析 OpenAI 风格的 `{"error":{"message","code","retryable"}}`。消息去掉控制字符、折叠空白、遮盖当前密钥并截断到 200 字符，`code` 只保留由字母、数字、`_`、`.`、`-` 组成的短标记，显示为 `model HTTP 503: individual weekly quota exhausted (quota_exhausted)`；错误体无法解析时显示 `model HTTP status 503`。

`LYON_MAX_RETRIES` 控制模型请求遇到 HTTP 429、502、503、504 瞬时错误时的重试次数（不含首次请求）。取值为 `0..6` 的整数，`0` 关闭重试，未设置、无效或越界时默认为 6。`Retry-After` 支持秒数或 HTTP 日期，换算出的等待时间上限为 30 秒，实际等待取该值与本地退避时间中的较大者。实时界面状态栏显示重试进度，`stream-json` 发出 `retry` 事件，Ctrl+C 取消重试等待。

上述状态下，`retryable=false` 通常会阻止重试，但 `code` 为 `upstream_rate_limit_exceeded`、`rate_limit_exceeded`、`too_many_requests` 或 `overloaded` 时仍可在预算内重试。配额、余额或账号受限的判断优先：若 `code` 或消息包含 `quota_exhausted`、`insufficient_quota`、`insufficient_balance`、`upstream_account_restricted` 等信号，即使遇到限流也立即停止重试，并提示切换备用模型。

| `type` | 字段 |
|---|---|
| `thinking` | `text` 是模型返回的思考增量。结束时 `text` 为空，`elapsed_ms` 是本次请求到首段正文或工具调用的耗时。 |
| `retry` | 自动重试前发出。`attempt` 从 1 开始，`retry.max` 为 `LYON_MAX_RETRIES` 的生效值，`reason` 是已过滤的错误摘要。 |
| `tool_start` | `call_id` 用于关联同一次调用的结束事件，`name` 是工具名，`title` 是开始时显示的摘要。 |
| `tool_end` | `call_id` 对应开始事件。`tool_end.status` 是本次调用的结果：`succeeded`、`failed`、`blocked` 或 `unknown`。另含 `name`、`ok`、`elapsed_ms`、`summary` 和预览行数组 `preview`。 |
| `delta` | `text` 是回复增量，可能包括调用工具前的过渡语。 |
| `result` | `ok` 表示回合是否完成，`verification` 是引擎验证结果，`tools` 汇总工具调用计数，`text` 只含最终回答。 |

也可以创建 `$XDG_CONFIG_HOME/lyon-rust/profiles.json`（默认 `~/.config/lyon-rust/profiles.json`）：

```json
{"default":"local","profiles":{"local":{"base_url":"http://127.0.0.1:8000/v1","model":"local-model","key_env":"LYON_RUST_API_KEY"}}}
```

无需认证可省略 `key_env`。指定凭据不可用时，启动或切换会报错，不会改用其他账户。带密钥的配置仅允许同源地址覆盖。显式 `--api` 在本次会话切换模型后仍有效。

### 运行信息、识图盲测与验证

```sh
./target/release/lyon-rust --runtime-info --output-format json
./target/release/lyon-rust --list-models --probe --vision --output-format json
./target/release/lyon-rust --profile local --vision-model images --review-model audit/model-id \
  --quality thorough --verify game -p '检查游戏画面和输入响应'
```

`--runtime-info` 离线显示版本、模型、配置协议 `api`、执行器与 Shell、权限策略、沙箱、验证选项和视觉实测状态。它不请求模型、不读取密钥文件、不验证认证状态，也不输出端点、目录、环境变量或原始配置。`--mode plan` 下写入、Shell、联网和 MCP 均显示为 `deny`。权限级别不是操作成功的保证；非交互运行仍需显式授权。

`--runtime-info` 中，`sandbox` 是生效策略，`sandbox_backend` 是对应后端。`sandbox_assurance` 按后端分级：`off` 为 `DISABLED`（已关闭），`unavailable` 为 `UNAVAILABLE`（不可用），其余均为 `PARTIAL`（仅部分隔离），不保证完全隔离。

`--list-models --probe` 只检查模型列表。加 `--vision` 改为对每个已配置的 profile 发送一张现场生成的随机六位数字 PNG（最多 4 并发，每项限时 30 秒，可能计费），不上传工作区文件。答案不写入文字提示；只有完整读对才是 `vision=verified`，仅返回 200、接受图片或自称能识图都不算通过。`json` 输出数组，`stream-json` 每行一个对象。

实测记录单独保存在数据目录的 `vision_probe.json`，按配置名、模型、端点和协议的组合摘要隔离，有效期 24 小时。显式盲测始终重测。若 Responses 回退至 Chat，只记录 Chat 的识图结果。`--runtime-info` 查询 `--vision-model`（未指定则为主模型）对应的缓存。`vision_tested` 表示拿到了可判定的回答，`vision_verified` 仅在答对时为真；`mismatch` 代表回答不匹配，`timeout`、`error`、`unknown` 分别表示超时、请求失败、没有有效记录。失败不证明模型不能识图，读对数字也不保证能胜任画面评审。

`--vision-model` 和 `--review-model` 分别给视觉复核和独立审查指定模型，按 `-m` 的 profile 规则解析（推荐 `NAME` 或 `NAME/MODEL`），各自沿用所属配置的端点和协议。指定外部模型前请确认允许把待复核内容发给该服务。

`-p` 未指定 `--vision-model` 且主模型的有效盲测记录为 `mismatch` 时，Lyon 只从显式授权的 fallback（`--fallback-model` 或 profile 的 `fallback`）中按配置顺序选择第一个与主模型同 profile、同端点、同协议且缓存为 `verified` 的模型做视觉复核，不额外探测。

`--quality fast|standard|thorough` 默认 `standard`，`--verify auto|game|visual|e2e|code` 默认 `auto`；这些设置在主模型回退时保留，不扩大工具权限。

`--verify game` 要求从两条实际入口分别启动并操作游戏，核对资源加载情况，打开并查看原始截图。报告应逐项说明通过、失败或受阻的状态，列出未实测的内容及原因；仅保存截图或检查日志不能判定画面通过。[可选视觉工具](../extras/visual-mcp/README.md) 可辅助浏览器交互、截图和看图，MCP 本身不会自动授予 `PASS`。

### 长任务、续跑与预算

`lyon -p "任务"` 启动时在 stderr 打印会话 ID。中断后在同一工作区运行 `lyon -s <ID> -p "继续"`，或用 `lyon -c -p "继续"` 恢复最近会话。工具批次执行后保存检查点；中断时仍在执行的外部操作应先核对结果。`--fallback-model a,b` 或 profile 的 `"fallback":["a","b"]` 可在配额耗尽或连续连接失败时按顺序接管同一会话。

默认仅设 5000 次防失控上限；显式指定 `--max-tool-calls`（1–2000）时启用硬预算。可执行修改的任务从 4 次预算起，尚无写入时过半提醒、到 75% 暂停只读探索；最后两次留给写入、验证和清理。代码验收中已修改且可用 Shell 时，最后一次优先留给测试或构建。预算拦截不扣执行额度，但保留调用 ID，单轮第 9 次预算拦截触发收尾。`lyon --allow-write --max-read-calls 0 -p "生成 hello.txt，内容为 hello"` 可跳过只读探索；该开关不授予权限。超过 400 行的文本默认先返回大纲，可指定行号或 `full=true`。

`-p` 因工具上限、步数上限、反复拦截或预算拦截后未恢复而停止，即使生成了总结也返回非零，JSON `result.ok=false`，`stop_reason` 分别为 `tool_limit`、`step_limit`、`guard_limit`、`budget_guard`。正常用完最后一次并完成回合不是超限。业务验收仍看 `verification` 和 `--strict-verify`。

流式模型请求默认最多等待 120 秒接收响应头，之后每收到一块数据就重新计时，限制的是相邻数据块之间的等待时间，不是整个请求的总时长。Kimi 等模型处理长请求时若迟迟未返回响应头，可设置 `LYON_MODEL_IDLE_SECS=300`。取值为 1–3600 的整数秒，未设置、无效或越界时使用默认值 120 秒。连接超时仍为 12 秒；此设置不影响模型列表、探测或纯思考限时。

`LYON_MAX_THINK_SECS` 默认 120，设为 0 取消纯思考限时。仅在明确允许写入、非计划且非只读模式下，成功完成的工作区笔记写在 `.lyon/notes.md`，设置 `LYON_NO_NOTES=1` 关闭。Lyon 清理自己创建的会话临时目录；达到上限时会列出新出现的 `.tmp-*` 目录供核对。

每个配置可选 `api`。未指定时，按最终模型 ID 为 GPT-5/6、o3/o4、codex 选择 `responses`，其余使用 `chat`；自动选择的协议不写入配置。显式 `--api` 优先于配置中的 `api`。`/responses` 返回 404 或 405 时，本次会话内改走 `/chat/completions` 重试并记住该选择。Lyon 将系统提示转换成 `instructions`，把对话、图片和工具结果转换成 `input`，流式接收正文、思考摘要和函数调用，并累计响应中的 token 用量。两种协议共用会话记录。

`key_file` 和 `key_env` 只能选一个。文件路径必须是绝对路径或以 `~/` 开头。仅接受硬链接数为 1 的普通文件，组和其他用户不能有任何权限，建议设为 `0600` 或 `0400`。路径中不允许符号链接。文件最多 4096 字节，去掉首尾换行后必须是非空的合法 HTTP 头值。`no_proxy` 默认 `false`，设为 `true` 可跳过宿主代理直连模型服务。

```json
{"default":"direct","profiles":{"direct":{"base_url":"https://example.org/v1","model":"model-id","key_file":"~/.config/lyon-rust/token","no_proxy":true}}}
```

顶层和单个 profile 还可设置 `env`（字符串映射，profile 覆盖顶层）和 `tmpdir`（可写目录，支持 `~/` 与 `{workspace}` 占位）：子 Shell、钩子和 MCP 进程启动时注入，`tmpdir` 同时设为 `TMPDIR`/`TMP`/`TEMP`；`PATH`、`HOME`、`TMPDIR` 等基础变量、`LYON_*` 和各 profile 的 `key_env` 不会被覆盖，目录不可写时忽略。示例：`{"env":{"PYTHONPATH":"{workspace}/.venv"},"tmpdir":"~/.cache/lyon-tmp","profiles":{...}}`。`lyon --list-models --probe` 对每个 profile 发起 `GET /models` 探测（4 并发、各 8 秒超时），输出 profile、模型、状态（ok/配额耗尽/鉴权失败/超时/其他 + HTTP 码），支持 `--output-format json`；结果缓存到数据目录（`$XDG_DATA_HOME/lyon-rust`）的 `model_probe.json`，24 小时内有效。`-p` 模式首个请求就因配额或鉴权失败时，会列出最近探测为 ok 的替代模型并提示 `-m <模型>` 或 `--fallback-model <模型>`。普通参数错误（如 HTTP 400 `insufficient parameters`）不触发模型回退。

## 项目上下文和文件引用

实时对话和 `-p` 会把当前目录的 `LYON.md`、`AGENTS.md` 作为系统指令发送给模型，每个文件最多 16 KiB。技能索引取自配置目录 `skills/*/SKILL.md` 和项目 `.lyon/skills/*/SKILL.md` 的 frontmatter，包含名称和简介，合计最多 8 KiB。`/cd` 后按新目录读取。

输入 `@src/m` 模糊查找项目文件，最多显示 200 个结果，跳过 `.git`、`target`、`node_modules` 和符号链接。用 ↑↓ 选择，PgUp/PgDn 翻页，Tab 或 Enter 补齐，Esc 收起。完整路径按 Enter 直接发送。

发送 `请检查 @src/main.rs` 会给本轮请求附上文件内容，即使 `-p` 没有启用文件工具。每条消息最多附加 4 个文件，UTF-8 文本每个最多 16 KiB。历史和回放保留用户原话。批处理和集群任务不自动加载本机上下文。

`@shot.png` 或 `-f shot.png` 附加图片，支持 `.png`、`.jpg`、`.jpeg`、`.webp`，扩展名不区分大小写。图片必须是工作目录内的常规文件，经 `openat` 和 `NOFOLLOW` 打开，最多 4 MiB，并核对 PNG、JPEG 或 WebP 文件头，以 base64 图片块发送。`-f`/`--file` 可重复，与 `@` 引用合计最多 4 个附件，随首条消息发送，不能与 `--batch`、`--import`、`--list` 同用；路径无效、超出大小或文件头不符时启动即报错。会话库只保存 `[image: 路径]` 或 `[attached: 路径]` 标记，不保存图片数据和 base64；模型若在回复或工具参数里回显图片数据，入库前替换为 `[image data]`。

## 并行编程

批量文件每行一个提示，按完成顺序输出 JSON 行，`line` 从 1 开始。任何任务失败会使进程返回非零退出码。`--jobs N` 临时指定固定并发，`--agents N` 临时指定单批子任务上限（0 关闭，最大 2048）。交互窗口默认允许模型按需委派，单批最多 64 项；`-p`、`--batch` 仍需显式传入 `--agents N` 启用。只读子任务不能递归委派、写文件或执行 Shell。

### 子任务调度与费用控制

`/agents` 面板显示调度及角色绑定。`/agents schedule` 查看实际并发与预算，以下设置保存到用户配置目录的 `scheduler`，重启继续生效：

| 命令 | 行为 |
|---|---|
| `/agents schedule auto` | 初始 4，持续有负载且请求成功时逐步增加，最多 16；`auto 8` 可自设上限。各服务地址按 origin 独立响应 429，减半 HTTP 并发，冷却后恢复。Linux 低可用内存时收紧委派并发。 |
| `/agents schedule eco`、`balanced`、`performance`、`turbo` | 固定 2、4、8、16 并发。`/agents schedule manual 24` 可手动指定，范围 1–2048。 |
| `/agents schedule tasks 32` | 单批最多 32 项。`/agents 8` 仍只修改当前会话。 |
| `/agents schedule requests 80` | 每轮最多 80 次模型 HTTP 尝试，含子任务和重试，默认 512 次。 |
| `/agents schedule tokens 200000` | 按供应商返回的 usage 累计；达到阈值停止后续请求。0 为不限制（默认）。已发出的并行请求仍可能产生用量，供应商不报 usage 时以请求上限为准。 |
| `/agents model explore PROFILE` | 为探索任务绑定已有配置；`core` 用于复杂修改，`audit` 用于独立审计。`/agents model` 查询，`/agents model audit off` 解绑。角色依据任务文本推断，未绑定继承父模型。绑定信息在 `agent-routing.json`，不保存密钥。 |

角色分工由你指定模型，不自动比较价格。跨供应商绑定后子任务内容和该子任务读取的资料会交给对应服务。模型负责决定是否委派及是否补跑；同轮成功的相同只读任务可复用，出现写入或其他可能改变工作区的操作后丢弃缓存。工具和读取预算由整个父子任务共享，编译与测试命令另有并发上限。任务间同路径写入在独立工作树中完成，报告会提示重叠文件，需检查后合并。

交互模式下，当前会话委派子任务时，底栏显示 `Agents · 9 running · 任务一 / 任务二 / 任务三 / +6`。底栏最多显示三个任务标题，其余用 `+N` 表示，所有子任务结束或取消后自动收起。`9 running` 表示已启动但尚未结束的子任务数，不是同时发出的模型请求数；后者受 `--jobs` 限制。

独立任务宜放在同一次 `delegate` 的 `tasks` 数组里。部分子任务失败时，父模型按原顺序收到成功报告和 `Subagent #N failed: …`，可以只重试失败项。全部失败或合计输出超过 4 MiB 时，整批返回错误。

`timeout_secs` 为每个子任务单独计时，默认 900 秒，可设为 1–3600 秒，从工作区准备完毕、开始模型调用时算起。审计保存任务和模型名称的摘要、写入和 Shell 能力、超时及报告状态。`reported_pending_review` 表示已返回报告，仍需验收。

`/swarm 任务` 排队一次协作请求，让模型拆分并行任务、调用 `delegate`、汇总结果并验证。关闭普通委派时，该轮临时允许 4 个子任务。需要写文件时，模型可传 `writable: true`。Lyon 检查写权限，要求当前目录是干净的 Git 主工作树根目录，在取得执行槽位后创建独立分支和工作树。成功后，报告包含分支名、路径、文件列表和 `git diff --stat`。改动保留在对应工作树中，尚未提交。用 `git -C <路径> diff HEAD` 查看。失败或取消时仅自动清理可确认干净的工作树。

```sh
./target/release/lyon-rust --agents 8 --jobs 4 --allow-read -p '并行检查各模块的测试覆盖'
./target/release/lyon-rust --batch tasks.txt --workspaces ./run-001 --source . --allow-write --allow-shell -j 8
```

批量写入或执行命令必须指定 `--workspaces` 新目录，各行分别使用编号子目录。`--source` 从本地 Git 项目克隆当前分支的已提交内容，省略时目录为空。产物留在各目录，不自动合并。每进程最多同时进行 4 次克隆、64 个文件操作和 16 个 Shell。每个批量 Shell 使用该任务的目录作为沙箱工作区。系统临时目录仍然共享。

## 工具权限

### 只记住这一条工具调用

例如，遇到 `git status` 的审批时，按 **4** 保存 `command(git status)`。下次即使重启或换项目，这条命令也可以直接执行；`git status -s` 仍按自己的规则判断。无需开启全局自动批准。

| 按键 | 授权范围 |
|---|---|
| `1` 或 `y` | 仅本次，默认选中 |
| `2` | 当前会话内的同类工具，范围比单个目标大；`a` 仅选中，再按 Enter 确认 |
| `3`、`n` 或 Esc | 拒绝本次 |
| `4` | 始终允许所示目标，保存到全局 allowlist。仅在可保存时显示 |

也可用 ↑↓ 选择、Enter 确认。Ctrl+C 取消任务。写入与编辑共用会话写入授权，Shell 单独授权，MCP 按工具名授权。

在彩色实时终端输入 `/permissions` → **Global**（所有项目）或 **Project**（当前项目）。←→ 切换 `allowlist`、`denylist`、`asklist`；↑↓ 选择规则，`a` 添加、`e` 编辑、`d` 或 Backspace 删除，Enter 确认、Esc 返回。撤销上面的授权：Global → allowlist → 选中 `command(git status)` → `d` → Enter。

- 规则按 `拒绝 > 每次询问 > 允许` 生效。每次询问只可允许一次或拒绝，优先于全局自动批准和会话授权。工具类别的拒绝、计划模式、只读和沙箱限制仍生效。未信任项目的 allowlist 不生效。
- `command`、`background_run` 精确匹配命令文本；`web_fetch` 匹配规范化网址；MCP 永久允许请在审批时按 `4`，匹配服务配置及工具名，适用于该工具的所有参数。服务配置变化需重新批准。拒绝或每次询问可直接填写 `mcp(mcp__server__tool)`。全局规则在每个工作区按相同目标解释。
- 文件允许规则只匹配指定工具和工作区相对路径（如 `write_file(notes.md)`，不限定写入内容）。拒绝和每次询问也覆盖子路径：`read_file` 与 `view_image` 互通，`write_file` 与 `edit_file` 同时限制补丁和截图。`grep_search` 检查搜索范围内的读取和 `list_dir` 限制，`find_files` 检查目录限制。文件规则不限制独立的 Shell 或 MCP 访问。
- 规则明文保存在配置目录或项目 `.lyon/` 下的 `permission-rules.json`。含查询参数的网址、疑似凭据、无法表示为单个目标的调用等不提供永久授权。保存失败不会执行该次调用。

### 全局自动批准与工具边界

`mode: auto` 仍按规则询问。在 `/permissions` 首屏选择「全局自动批准」可直接切换。进入 Project、Global 或 Session 后，也可从清单标签或 Session 的 mode 按 ↑ 到首行「全局自动批准」，按 Enter 选择 ON 或 OFF，再按 Enter 确认。此操作独立于规则保存。也可输入 `/permissions global on`。开启后，当前用户所有项目的交互窗口会自动批准原本需要询问的工具，包括 Shell、联网和 MCP。新窗口和重启后继续生效，`deny`、`asklist`、计划模式、只读限制及可用的沙箱仍然有效。**Windows 缺少普通 Shell 隔离后端时，该开关也可能自动放行无沙箱命令**，详见下文。输入 `/permissions global status` 查看，`/permissions global off` 关闭。开关单独保存在配置目录的 `auto-approve`，不改写项目或全局规则。「本会话允许」仍只对当前会话生效。

工具执行失败时，`tool_end` 的 `ok` 为 `false`。模型会收到脱敏后的 `tool error (工具名): 原因`，可以改用其他工具或解释失败原因。`elapsed_ms` 从审批通过后计算。无需审批或钩子的纯只读调用可并行执行，模型按原顺序收到结果。

| 工具 | 用法与边界 |
|---|---|
| `apply_patch` | 需 `write`。`patch` 以 `*** Begin Patch` 和 `*** End Patch` 包围，支持 `*** Add File:`、`*** Update File:`、`*** Delete File:`。`@@` 块以空格、`-`、`+` 标记上下文、删除和新增。只接受主工作区相对路径。先检查整批文件，再逐文件原子替换，发布失败时回滚已完成项。多文件操作不保证掉电事务性。 |
| `web_search` | 需 `web`。`query` 必填，`max_results` 默认 5，范围 1 至 10。依次尝试已配置的 `SEARXNG_URL`、`TAVILY_API_KEY`、`BRAVE_API_KEY`，无可用结果时回退到 Bing 和 DuckDuckGo 的 HTML。每源限时 10 秒，沿用抓取工具的公网 HTTPS、DNS 固定和 512 KiB 上限。返回编号、标题、网址与摘要。 |
| `load_skill` | 需 `read`。按 `name` 读取项目或全局技能完整的 `SKILL.md`，上限 1 MiB，优先项目。找不到时列出候选名称。 |
| `read_tasks` | 无参数。返回当前会话最近一次成功 `update_tasks` 的清单，未设置时返回 `[]`。 |
| `background_run`、`manage_task` | 需 `shell`。每个会话最多同时运行 16 个后台任务。启动后用 `list` 列出任务，或指定 `task_id` 执行 `status`、`wait`、`kill`。`wait` 默认等待 10 秒，最长 60 秒，超时不取消任务。当前进程可取最近 32 KiB 合并输出。切换会话或正常退出时清理进程树。续聊可查已保存的状态、时间和退出码；任务记录不保存命令、输出或 PID。遇到 `interrupted` 应先核对产物，Lyon 不会自动重跑。 |

新项目默认未信任。`.lyon/permissions.json` 只能收紧默认或全局权限。例如，项目可以把 `read` 降为 `ask`，不能把 `shell` 提升为 `allow` 或把 `workspace-write` 改成 `off`。

用 `/trust` 查看当前目录状态。`/trust allow` 或 `/trust on` 信任当前目录，`/trust revoke` 或 `/trust off` 撤销信任。保存 Project 的高级设置也会信任当前目录；仅编辑目标清单不会授予信任。`<配置目录>/trusted.json` 记录规范绝对路径，不包含其子目录。信任后项目可以覆盖默认的 `ask`，仍不能覆盖全局显式 `deny` 或更严的全局沙箱。

切换信任时保留当前的计划模式和 Session 权限限制。即使项目权限文件已经损坏，`/trust revoke` 仍会移除信任记录。此时 Lyon 会报告配置错误并禁用当前会话的工具，修复文件后可再次执行 `/trust revoke` 重载配置。

`/cd`、`/open 目录` 同时切换项目权限和 `pre_tool`、`post_tool` 的工作目录。`--batch --workspaces` 在每个任务目录建好后分别读取权限。显式命令行开关仍优先。

彩色终端里，长命令和 MCP 参数可用 PgUp、PgDn 翻页（状态行显示 `PgUp/PgDn n/m`），翻页只影响查看，任何一页都能直接作答。Alternate、`inline` 与 `NO_COLOR` 下是同一组行，`NO_COLOR` 用纯文本换行并在移动高亮时打印 `> 2. 本会话允许同类`，实时会话仍开启终端的粘贴分帧，以区分按键和粘贴。计划模式下 `/remember` 和 `/forget` 也会被拒绝。

权限由 `sandbox`、`mode`（`auto`、`plan`）和五类工具 `read`、`write`、`shell`、`web`、`mcp` 组成，每类有 `allow`、`ask`、`deny` 三个级别：`allow` 直接执行，`ask` 执行前询问，`deny` 不向模型提供该类工具，模型仍请求时收到拒绝。默认 `read=allow`，其余为 `ask`。配置分三层，按字段叠加：全局 `<配置目录>/permissions.json`，项目 `<工作目录>/.lyon/permissions.json`，最后是命令行（`--allow-read`、`--allow-write`、`--allow-shell`、`--allow-web`、`--dangerously-skip-permissions` 把对应类别设为 `allow`，其中 `--allow-write`、`--allow-shell`、`--allow-web` 也包含读取；`--mode plan` 等同于 `mode: plan`）。文件示例：

```json
{"mode": "auto", "read": "allow", "write": "ask", "shell": "deny", "web": "ask", "mcp": "allow", "sandbox": "workspace-write"}
```

文件里没写的字段沿用下一层，未知字段忽略，经符号链接到达的文件按不存在处理；存在但无法解析的文件让启动失败，而不是放行。文件经 `openat` + `NOFOLLOW`（Windows 不跟随 reparse point）读取，经临时文件 + 原子替换写入，权限 `0600`。没有配置目录时没有全局层。彩色终端里 `/permissions` 打开权限配置编辑器：第一步选 Project、Global 或 Session 作用域并显示文件路径与是否已存在，选择 Project 或 Global 后进入目标清单，选择末尾的「高级设置」或从首页选择 Session 才进入分类编辑。分类页首行为全局自动批准，后面七行是 `mode`、`read`、`write`、`shell`、`web`、`mcp`、`sandbox`，初值为当前生效的级别；↑/↓ 移动，Space 或 → 切到下一级别（allow → ask → deny），← 反向，Enter 保存并立即应用到本会话（Session 只改会话，不写文件；Project 和 Global 写入全部七个字段再重新叠加命令行），Esc 回到上一步或关闭。`NO_COLOR` 或带参数时 `/permissions` 输出文本。没有显示可以询问的运行（`-p`、`--batch`、集群）里 `ask` 等同于不提供：只有命令行允许且级别为 `allow` 的类别可用，配置文件不能在非交互运行中放开命令行没有授予的类别。

### Shell 写入范围

交互主会话使用默认 `workspace-write` 时，`shell` 和 `background_run` 的审批可按 **5** 让本次命令以当前用户的系统权限执行。它可以写工作区外的文件，不会自动获得管理员身份。选择 `1`、`2` 或 `4` 不会解除沙箱。后台任务的授权仅跟随本次启动的进程树。

只有主终端可以批准单次无沙箱运行。若只需要在另一个目录工作，可用 `/add-dir 路径` 将它加入工作区。任务结束后用 `/add-dir remove @别名` 移除，或用 `/add-dir clear` 清空附加目录。移除仅影响后续调用，不会收回已启动进程的权限。

模型可以在 `shell` 或 `background_run` 调用里指定 `sandbox_permissions="require_escalated"` 并填写 `justification`。主终端会先显示命令和理由。按 `5` 仅允许本次执行，按 `3` 拒绝。有可用沙箱时，已记住的允许规则、全局自动批准和 `--allow-shell` 都不能替代这次确认。非交互环境拒绝该申请。

用 `/permissions check shell git status -sb` 或 `/permissions check background_run git status` 可预览普通调用的权限判断，不执行命令、不消耗单次审批。`mandatory=true` 表示命中强制询问规则。临时审批、显式提权和系统沙箱还会在执行时另行检查。

`command_prefix(git status)` 同时匹配前台和后台命令，按参数边界匹配。允许规则只适用于由简单单词组成的命令，含管道、换行、替换或串联操作符时不会自动放行。拒绝和询问还会检查操作符分隔的各段。文本匹配可能误判引号内的示例，也无法判断脚本和程序内部行为，不能代替沙箱。

`/permissions mode` 查看当前会话。`plan` 限制为计划，`read-only` 禁止文件写入和 Shell，`auto` 在工作区内自动批准普通读写和 Shell。`full-access` 需在主终端另行输入 `confirm`，可能关闭文件沙箱并允许所有工具，仍受显式拒绝、强制询问和配置底线约束。`reset` 恢复原策略。预设不写入权限文件。

启动前设置 `LYON_SHELL_NETWORK=deny` 可限制命令及其子进程，即便选择 `5` 或 `off` 也保留此限制；`read-only` 模式始终拒绝网络，无需设置该变量。Linux x86-64、ARM64 用 seccomp 阻止新建套接字和连接本机 Unix 域服务，保留内部 `socketpair`。启动时对描述符 3 及以上设置 close-on-exec：优先使用 `close_range(CLOSE_RANGE_CLOEXEC)`，内核不支持或 seccomp 策略拒绝（`ENOSYS`、`EINVAL`、`EPERM`）时回退为枚举 `/proc/self/fd` 并设置 `FD_CLOEXEC`，其他错误或枚举不完整则拒绝启动；标准输入输出或错误流为套接字时拒绝启动。文件、管道等仍可与其他进程交换数据。macOS 使用 Seatbelt。无法实施时拒绝启动。留空或 `allow` 沿用原策略。`--runtime-info` 中 `shell_network_policy` 和 `execution_report` 的 `network` 表示实际生效的策略（`read-only` 下为 `deny`）。此选项不控制模型或 Web 工具。

如果已开启自动批准或记住了命令，输入 `/permissions once`，再要求执行命令。下一次工具调用——无论是 Shell、后台命令还是文件写入——都会先显示给你确认，即使全局自动批准已开启；确认一次后该标记即消耗。`/permissions once cancel` 撤销额外询问。不会自动重跑失败的命令。计划、只读、拒绝、子代理和非交互任务不提供这个选项。

`/settings`、`/status` 和 `/debug` 显示当前后端和生效策略，例如 `sandbox: landlock (workspace-write)`。`shell` 和 `background_run` 共用策略。`--allow-shell` 和 `--dangerously-skip-permissions` 不关闭沙箱。项目和会话不能放宽全局显式设置的策略。

| `sandbox` | Linux 和 macOS 上的写入范围 |
|---|---|
| `workspace-write`（默认） | 工作目录、`--add-dir` 和 `/add-dir` 注册的目录及必要设备。Linux 默认使用工作区内的私有临时目录，不开放整个 `/tmp`；macOS 也允许系统临时目录。 |
| `read-only` | 禁止写入普通文件，包括工作区和临时目录，并拒绝网络。允许使用 `/dev/null` 等设备。`plan` 强制只读，并禁用 Shell 工具。 |
| `off` | 显式关闭 Shell 文件系统限制。 |

- **Windows**：Job Object 可以管理进程树，不能隔离工作目录。旧版在默认 `workspace-write` 下会在普通命令审批前报告缺少隔离后端，需模型申请单次授权或用户启用 `/permissions once` 才能按 **5**。当前版本在缺少后端时可直接显示无沙箱审批，默认拒绝，`Esc` 取消。用 ↑/↓ 选择、Enter 确认；**5** 只放行一次，**6. 本会话无沙箱自动允许** 可放行后续符合条件的命令。两者均以当前用户权限执行，可访问工作区外的文件。普通允许规则不等于无沙箱授权。`/permissions global on` 跨项目持久生效，也可能自动批准此类调用；每次询问规则和 `/permissions once` 仍要求逐次确认。只读、计划、显式拒绝及非交互运行均不提供此例外。启动独立桌面应用请用前台 `shell` 的 `start "" "C:\路径\应用.exe" <NUL >NUL 2>&1`；`background_run` 会在启动器退出时清理子进程。

输入 `/doctor` 查看当前工作目录、审批默认值及来源、沙箱后端与网络策略。`lyon --doctor` 默认显示文本，`lyon --doctor --output-format json` 可离线查看 JSON 中的 `execution_report`：`sources` 标明权限来源，`process` 给出 UID、有效 UID、宿主和前台命令的 NoNewPrivs 状态，`background_group_guard` 单列后台限制。Linux 下还会提示 Landlock、固定 `/tmp` 路径和显示变量；变量存在不能证明桌面可用。
- **Linux**：受限 Shell 要求 Landlock ABI >= 3，才能限制文件截断。Landlock 不可用或 ABI 过低时尝试 `bwrap`（Bubblewrap），通过固定目录描述符的 `--bind-fd` 只开放已验证的写入目录，并仅对这些描述符清除 close-on-exec；无法建立沙箱就拒绝启动，不会自动切换到 `off`。`read-only` 同时由 seccomp 拒绝网络；`workspace-write` 不限制网络，除非设置 `LYON_SHELL_NETWORK=deny`。
- **macOS**：使用 Seatbelt，`read-only` 还禁止网络访问，`workspace-write` 不限制网络。沙箱初始化失败时拒绝启动命令。

`-p` 和 `--batch` 默认关闭模型工具，不弹出审批。以下参数授予相应权限。`--yolo` 是 `--dangerously-skip-permissions` 的别名，仅本进程生效，不写入权限配置、不关闭沙箱，`--mode plan` 仍为只读。该选项把五类工具全部设为 `allow`，并允许实时会话和 `-p` 直接调用已配置的 MCP 工具。计划模式始终禁止写入、Shell、联网工具和 MCP。批量任务结束时，无论成功或失败，Lyon 都会清理该任务启动的后台进程。集群 Worker 只调用模型。

| 参数 | 能力 |
|---|---|
| `--allow-read` | `read_file` 读取 UTF-8 文本，可用 `start_line`、`end_line` 指定从 1 开始的闭区间。`list_dir` 列目录。`find_files` 用 `pattern` 匹配 glob 或子串。`grep_search` 按 `query` 搜索，可传 `path` 和 `case_insensitive`。`recall_memory` 查询项目记忆。 |
| `--allow-write` | 包含读取。`write_file` 逐级创建目录并原子写入。`edit_file` 接受一组 `target` 和 `replacement` 或最多 256 项的 `edits` 数组；依次匹配，每个目标必须唯一，任一失败则整批不写入。`remember` 保存项目记忆。 |
| `--allow-shell` | 包含读取。`shell` 以当前用户身份运行命令，环境仅设置 PATH。`timeout_secs` 范围 1 至 300 秒，默认 30 秒。写入范围由 `sandbox` 单独控制。 |
| `--allow-web` | 包含读取。`web_fetch` 抓取公网 HTTPS 页面，`url` 必填，`max_chars` 范围 1000 至 32768，默认 8000。只接受 `https`，拒绝带用户名或密码的地址，以及回环、私网、共享地址、链路本地、组播、未指定、保留与文档网段，IPv6 只接受 2000::/3 内的全球单播，IPv4 映射、兼容与 6to4 形式按内嵌的 IPv4 判定，NAT64 和其余特殊用途网段一并拒绝）。DNS 解析结果经校验后固定到本次连接，不跟随重定向，不使用宿主代理。连接与总时限均为 15 秒，响应体最多 512 KiB，只接受文本类 Content-Type。HTML 去除注释、`script`、`style` 和其余标签，折叠空白，过滤控制字符。 |

`shell` 超时后，同一轮内再次请求相同命令会被拦截，即使更换调用 ID 或调整 `timeout_secs` 也不会重跑。防重不跨轮，不识别改写后的等价命令，也不会回滚超时前已产生的副作用。

文件工具以工作目录描述符为根，拒绝上级目录、符号链接穿越和硬链接写入。`--add-dir PATH` 可重复，隐含 `--allow-read`。附加目录经 `openat` 和 `NOFOLLOW` 逐级打开。通过 `@别名/相对路径` 或附加目录的绝对路径访问，别名取目录名。`apply_patch` 不接受附加目录。`/add-dir PATH` 在会话中追加，`/add-dir` 列出，`/cd` 切换后附加目录保留。未知别名、`..` 穿越和别名冲突都被拒绝。普通文件读取上限 256 KiB，写入上限 1 MiB。搜索跳过 `.git`、`target` 和 `node_modules`，最多扫描 5 万项、递归 64 层。内容搜索跳过二进制和大于 1 MiB 的文件。独立批量工作区不共享项目记忆。

`--mode auto` 遵循权限配置。`--mode accept-edits` 仅自动批准待询问的 `write_file`、`edit_file` 和 `apply_patch`，保留拒绝和只读限制；写入记忆、可写委派、Shell、网络和 MCP 仍按配置执行。`--mode plan` 只读。选择「本会话允许」后，切换模型保留授权；新会话或切换目录重新检查。MCP 授权仅适用于选中的具体工具。

`--effort` 支持 `none`、`low`、`medium`、`high`、`max`，优先于配置文件和模型推断。实时会话中 `/effort 级别`（`/variants 级别` 同）立即生效，并保存到当前配置的 `effort`；未通过配置连接（`--model`、`LYON_RUST_MODEL`）时保存到 `profiles.json` 顶层的 `effort`，重启后沿用，保存失败时会话内仍生效并提示原因。取值顺序为配置的 `effort`、顶层 `effort`、按模型推断：模型 ID 含 GPT-5/6、o1/o3/o4、codex、R1、QwQ、thinking 等推理模型时为 `high`，其余为 `none`（省略 `reasoning_effort`）。`/models`、`/connect` 切换后按新配置重新取值。

## 查看实时过程

默认开启 `/thinking on`。终端默认先显示 `▾ 思考过程 · 3.2s` 标题，再以柔和的斜体显示模型返回的 `reasoning_content`、`reasoning` 或 `thinking`。每次请求最多显示 8 KiB、96 行，超出后显示「思考已折叠」。`/thinking off` 隐藏思考正文，保留耗时摘要。如果模型没有返回思考字段，等待首段正文或工具调用达到 300 ms 才显示耗时。这个时间包含网络等待，非流式响应还包括接收整个响应的时间。

`●` 表示工具开始执行。`✓` 或 `✗` 后显示结果或错误及耗时。Grep 最多预览 3 行，Shell 最多预览 4 行标准输出和错误输出，MCP 和编号子任务只预览首行。预览过滤控制字符、当前模型密钥和常见凭据标记。`NO_COLOR` 保留文字和符号。

默认由终端自动折行，思考正文无左侧边线。SQLite 保留模型继续对话所需的工具调用和原始工具消息，不另存展示事件。`/copy`、`json` 的 `text` 和 `stream-json` 的 `result.text` 只包含最终回答。

## 本地和远程 MCP 服务

在 `profiles.json` 同目录创建 `mcp.json`。例如：

```json
{"mcpServers":{"docs":{"command":"/opt/tools/docs-server","args":["--stdio"],"env":{}}}}
```

远程服务用 `url` 代替 `command` 和 `args`。`bearer_env` 填环境变量名。设置该变量后启动 Lyon，配置文件无需包含令牌。`headers` 可传自定义请求头，不能包含控制字符。

握手和列工具超时为 15 秒，工具调用默认 120 秒，名称含 `image`、`video`、`audio`、`render` 或 `generate` 的工具默认 300 秒。可在单个服务器配置中设置 `"tool_timeout_secs":600`，或用 `LYON_MCP_TOOL_TIMEOUT` 全局覆盖；均为 1–3600 的整数秒。

```json
{"mcpServers":{"docs":{"url":"https://example.org/mcp","bearer_env":"DOCS_MCP_TOKEN","headers":{"X-Client":"Lyon"}}}}
```

Streamable HTTP 客户端只接受 HTTPS，回环测试可使用 `http://127.0.0.1` 或 `http://[::1]`。客户端不跟随重定向，支持 JSON 和 SSE 响应，并在后续请求中带上服务端分配的 `Mcp-Session-Id`。两种传输共用工具审批和图像处理。

只配置可信的本地程序。`command` 使用绝对路径或可执行文件名。子进程只继承默认 `PATH=/usr/bin:/bin` 和配置的 `env`。服务默认启用，用 `"disabled": true` 或 `"enabled": false` 关闭。最多启用 16 个服务。发现工具时 Lyon 会启动服务进程，完成 JSON-RPC 初始化并请求 `tools/list`。审批控制的是 `tools/call`。模型看到的名称为 `mcp__docs__工具名`。每次调用默认限时 15 秒，文本输出上限 64 KiB。工具结果里的 `image` 内容（`image/png`、`image/jpeg`、`image/webp`、`image/gif`，每张解码后不超过 4 MiB，每次最多 2 张）作为图片随下一次请求发给模型，文本部分用 `[image: image/png]` 占位；图片数据不会写入会话库、历史、导出或终端，回放显示 `含 N 张图片`。无法解码或类型不支持的内容以 `[invalid image content omitted]`、`[image content omitted]` 占位，调用照常进行。服务使用独立进程组，任务结束时清理。`/mcps` 列出配置，不显示参数或环境变量。

服务应支持 `2025-06-18` 协议。客户端会回应请求期间的 `ping`。服务端若需凭据，使用专用 `env` 字段，避免在进程参数里传递令牌。

实时会话中，`/mcp`（或 `/mcps`）打开 MCP 面板：↑/↓ 选服务，Enter 查看工具或启停服务，Esc 返回。发现进度和错误只显示在面板内；`NO_COLOR` 仍输出文本摘要。输入 `/mcps add docs /usr/bin/python3 /opt/docs/server.py` 添加服务，`/mcps remove docs` 移除配置。参数按空白拆分，包含空格的参数请写入 `mcp.json`。`plan` 模式只列配置，不启动服务或修改文件。

## 自定义 Agent 和工具钩子

`~/.config/lyon-rust/agents/*.md` 和项目 `.lyon/agents/*.md` 定义自定义 Agent；符号链接、非 UTF-8 和超过 16 KiB 的文件跳过。文件开头的 `---` frontmatter 可写 `name`、`description`、`model`（`profiles.json` 中的名称）和 `effort`，其余正文作为系统提示。`name` 缺省为文件名，规则 `[A-Za-z][A-Za-z0-9_-]{0,63}`，未知键或不合法的 effort 使整个文件被跳过，项目同名覆盖全局。`--agent NAME` 以该 Agent 启动，`/agents` 列出全部 Agent（`●` 为当前）以及子任务与并发上限，`/agents NAME` 切换，`/agents off` 关闭，`/agents N` 仍调整子任务上限。Agent 的提示追加在项目指令之后，它声明的 `effort` 和模型覆盖会话设置；委派的子任务不继承。

`profiles.json` 同目录的 `hooks.json` 配置工具钩子：

```json
{"pre_tool": [{"tool": "shell", "command": "echo denied >&2; exit 1"}],
 "post_tool": [{"tool": "write_file", "command": "printf '%s\\n' $LYON_HOOK_TOOL >> /tmp/lyon-hooks.log"}]}
```

`pre_tool` 在工具执行前、审批询问之前运行：非零退出阻止该工具，模型收到 `pre_tool hook blocked <tool>: <stderr 摘要>`，本轮继续；钩子无法启动（例如 `/bin/sh` 缺失）同样视为阻止。`post_tool` 在工具实际执行后运行，结果只作提示。钩子以 `/bin/sh -c` 运行，环境只有 `PATH`、`LYON_HOOK_EVENT` 和 `LYON_HOOK_TOOL`，stdin 收到脱敏后的工具参数 JSON，5 秒超时后结束整个进程组，API 密钥不会进入钩子。`hooks.json` 必须是单链接的常规文件（符号链接、硬链接、超过 64 KiB、每类超过 32 条或未知字段都会使启动失败），`/hooks` 列出已加载的钩子。

另有两个可选工具事件，同样需要指定 tool 和 command：

- pre_approval：仅在即将询问用户时触发。stdin 为权限类别 class 和审批摘要 summary；非零退出会拒绝操作，不能授予权限。
- tool_error：工具报错、权限被拒或前置钩子拦截时触发。stdin 只含 category（execution、permission 或 pre_tool）及结果字节数 bytes；退出状态不改变执行结果。

## 检索与验证

- grep_search 的 symbol 选项接受单个标识符，例如 {"query":"load_config","symbol":true}。先列可能的声明，再列引用，每组最多 40 行。按词法匹配，不能区分重载和同名符号；用 path 缩小范围。
- 修改文件后，失败的 Shell 命令需要同一命令成功复验。其他命令成功不会清除失败记录。未完成清单、空答复和未复验失败各最多提醒一次，不代替外部验收。
- Responses 的缓存路由按工作区路径摘要分组；服务是否复用前缀以供应商 usage 为准。MCP 配置无法解析时显示错误，避免静默隐藏服务。
- web_search 顺序尝试服务商，每个最多 4 秒，总预算 8 秒。仅对 Bing 的指定区域入口重新构造 HTTPS 查询；不转发用户凭据。需要权威版本号时用 web_fetch 核对官方来源。
- browser 默认使用 Chromium 的系统沙箱。若系统缺少可用沙箱，使用具备沙箱支持的 Chromium 安装并通过 LYON_CHROME_BIN 指定路径。不会降级到无沙箱运行。

## 只读快照

```sh
./target/release/lyon-rust --db /path/to/snapshot.db --list
./target/release/lyon-rust --db /path/to/snapshot.db -c --replay-limit 20
./target/release/lyon-rust --import /path/to/snapshot.db
```

使用 SQLite 一致性快照；`--db` 优先于环境变量。`--list` 和 `-c` 按当前目录精确匹配未归档主会话，`-s` 按完整 ID 查询。回放上限按数据库消息数计算，非显示消息也占用额度。`--import` 将当前目录主会话或 `-s ID` 选中的会话写入独立 Rust 库，保留 ID 和文本顺序，排除已撤销消息、内部摘要和工具内容。不迁移附件或原模型配置。重复导入相同会话会跳过，同 ID 内容冲突则整批回滚。导入时需在内存中容纳所选历史。

## 界面语言

界面默认简体中文（`zh-CN`），可切换为繁體中文（`zh-TW`）、English（`en`）、日本語（`ja`）、한국어（`ko`）、Español（`es`）、Français（`fr`）、Deutsch（`de`）、Português（`pt`）、Русский（`ru`）、العربية（`ar`）或 हिन्दी（`hi`）。启动时读取 `<配置目录>/language`；文件不存在、无法读取、超过大小限制或内容无效时使用 `zh-CN`。彩色终端实时会话输入 `/language`（别名 `/lang`）打开 12 种语言的选择器，用 ↑/↓ 移动、Enter 确认，并可按代码、母语名或英文名筛选；`NO_COLOR` 下直接打印用法。`/language <代码或母语名>` 直接切换，大小写与 `-`/`_` 均可，并原子写入 `language` 文件（权限 `0600`，拒绝符号链接和多重硬链接）；写入失败时当前会话仍切换为新语言并显示保存失败提示。切换立即作用于欢迎提示、状态栏、`/` 命令说明、审批与提问弹窗、权限面板、`/connect` 向导和提示消息等核心界面文案；非默认语言启动时在系统提示末尾附加简短的回复语言偏好。未翻译的文案回退为中文源文，默认中文输出保持不变。

## 终端交互

全屏模式下，收起菜单后用 PgUp、PgDn 或鼠标滚轮回看输出。状态栏显示“↑ 回看中 · End 跳回底部”。按 End 或发送新消息返回底部。`inline` 使用终端原生滚动历史。菜单、面板和底部各行在重绘前先清除整行，面板打开、切换或关闭后不会留下上一帧的残余字符。

空草稿时按 `?` 在对话中打印快捷键速查（Shift+Tab、Ctrl+R、F6、Tab、PgUp/PgDn、Ctrl+C、`@`、`/`），不输入字符。输入 `/` 在输入框上方查看命令和说明，每页最多 6 条，按前缀筛选。上下键选择，PgUp/PgDn 翻页。菜单展开时 Tab 或鼠标点击可补全。部分命令按 Enter 先补全，再按 Enter 执行。完整命令按 Enter 立即执行。Esc 先收起菜单并保留输入，Tab 可重新打开；再次按 Esc 清空草稿。Ctrl+C 在空闲且无面板时退出并恢复终端。支持中文输入和退格，调整窗口保留草稿。蓝色提示符遵循 `NO_COLOR`。

输入 `/` 浏览 66 组内置命令，别名跟在主命令旁；输入 `/help /` 查看全部 81 个拼写。详见[完整命令目录](slash-commands.md)。

未连接时用 `/connect` 接入供应商，或用 `/models` 选择已有配置。显式 `--db` 快照模式只展示只读预览命令。

还没有会话时，`/usage`、`/stats`、`/cost` 显示零统计，`/context` 显示 `消息 0 · 上下文 0 字节`，`/tasks` 显示「当前暂无任务清单」；`/timeline`、`/history`、`/copy`、`/compact`、`/undo`、`/redo`、`/export`、`/fork`、`/rename` 只提示「当前还没有对话记录，发送一条消息后即可使用」。这些回答不创建会话，也不显示红色错误。

| 用途 | 实时命令 |
|---|---|
| 会话 | `/sessions`、`/list` 列出当前目录会话。`/new [标题]` 新建，`/resume` 输入关键词筛选，↑↓ 选择、Enter 恢复、Esc 取消。`/resume ID` 直接恢复，`/continue` 继续最近会话。`/pin [ID]`、`/unpin [ID]` 置顶或取消置顶，省略 ID 为当前会话；置顶会话在 `/resume` 和 `/sessions` 中带 `📌` 排在最前，记录保存在会话库同目录的 `pinned.json`（`0600`，原子替换，不跟随符号链接）。`--list` 输出格式不变，同样把置顶会话排在前面。 |
| 历史 | `/rename 标题`、`/fork [标题]`、`/undo`、`/redo` 管理会话和对话轮次。撤销对话不回滚文件。`/timeline` 回放，`/export` 显示摘要，`/export 相对路径` 写 Markdown，需写权限。 |
| 模型 | `/mode`、`/effort` 与命令行取值一致；空闲时 Shift+Tab 在 `auto → accept-edits → plan` 间循环。`/thinking off` 隐藏片段，`on` 恢复。`/agents` 列出自定义 Agent，`/agents NAME` 激活，`/agents off` 关闭，`/agents 0..2048` 调整委派上限。 |
| 任务 | `/tasks` 显示最近保存的清单。`/queue` 查看等待项，`/queue clear` 清空等待项。`/btw 问题` 单独回答且不存入会话。`/plan 任务` 临时只读规划，`/goal 目标` 按步骤执行。`/init` 提交仓库分析任务，生成或更新根目录 `LYON.md`（提示词要求只写有依据的内容，无法确认的标注「未确认」）。`/handoff [路径]` 写交接记录，默认 `docs/handoff/HANDOFF.md`，路径必须位于当前目录内，提示词要求不把密钥、令牌等凭据写进记录。`/boost 任务` 以 `high` 推理强度执行一次任务（先计划、再执行、严格验证、最后汇报），会话默认 effort 不变；当前 Agent 自己声明了 effort 时按 Agent 的 effort 运行，并提示一行说明。`/schedule <秒数\|Nm> <提示词>` 定时发送（1 秒到 24 小时），`/schedule list` 列出，`/schedule cancel 编号` 取消；到点自动排队执行，面板打开或队列满时等待，不改写草稿；退出会话时未触发的定时器全部取消。 |
| 项目 | `/cd [目录]` 查看或切换工作区，`/project`、`/projects` 浏览近期项目。`/project 目录` 或 `/open 目录` 切换并创建新会话；不带参数的 `/open` 仍列出本会话工具读写过的文件。`/pwd` 查看目录，`/add-dir [路径]` 列出或附加工作目录。`/read 路径` 预览文件。`/diff` 查看 Git 状态与统计，`/review` 在轮到该任务时读取状态和已暂存、未暂存差异，提交模型只读审查。这些读取操作需读权限。`/worktrees` 或 `/worktrees list` 列出仓库的工作树（路径 · 分支 · 提交，当前工作树带「当前」），`/worktrees add 分支 [路径]` 检出已有分支或新建分支，默认创建在会话库目录的 `worktrees/<目录名>/<分支>`，显式路径必须位于当前目录或该工作树目录内；会话目录不变，用 `/open 路径` 切换，链接工作树中 `/diff` 和 `/review` 不读取差异并提示切回主工作树根目录。分支名只接受字母、数字和 `._-/`，本地配置含过滤器或工作树重定向的仓库会被拒绝，拒绝时不创建任何目录。 |
| 记忆和配置 | `/remember 内容`、`/memory [关键词]`、`/forget ID或关键词` 管理独立项目记忆。`/skills` 扫描配置目录的 `skills` 和项目 `.lyon/skills`。`/mcps` 查看服务和工具摘要。`/mcps add NAME COMMAND [ARGS...]` 添加 stdio 服务，`/mcps remove NAME` 移除服务。变更原子写入配置目录的 `mcp.json`，保留其他服务的 `env`。`/reload` 重新读取 `profiles.json`、全局和项目的 `skills`、`agents`、`hooks.json` 与自定义命令（`mcp.json` 每个回合都会重新读取，不需要重载），输出「已重载配置：N 模型 · N 技能 · N Agent · N 自定义命令」。`/skill`、`/agent`、`/hook`、`/worktree` 分别是 `/skills`、`/agents`、`/hooks`、`/worktrees` 的别名。 |
| 外部程序 | `/editor` 在 `$VISUAL`、`$EDITOR`（按空白拆成程序和参数，回退 `vi`、`nano`）中编辑当前草稿，编辑器退出后内容回到草稿，按 Enter 才发送；编辑器无法启动、以非零退出，或退出后没有留下文件时，草稿都不变并说明原因。`/terminal` 打开 `$SHELL`（回退 `/bin/sh`），退出后回到 Lyon。两者都暂时释放终端并交给子进程，返回后重绘界面；子进程被 Ctrl-Z 挂起时直接结束，草稿不变。 |
| 诊断 | `/status`、`/settings` 查看运行状态或有效配置（含每类工具的级别），`/permissions` 打开权限配置编辑器（`NO_COLOR` 下输出级别和配置文件路径），`/debug` 查看版本、进程和工作目录，不显示原始配置。`/settings` 和启动画面的权限标签含 `web`。`/context` 显示上下文占比。`/stats`、`/usage`、`/cost` 按会话统计轮次、字符和已记录耗时，token 为本进程累计（标注「本次运行累计」），不代表实际账单。 |
| 更新 | `/update` 向 `https://api.github.com/repos/king-ly01/lyon/releases/latest` 询问最新版本（只接受 HTTPS，10 秒超时，`User-Agent: lyon-rust/<版本>`），有新版本时下载本平台的安装包和 `SHA256SUMS` 到程序所在目录的临时文件，核对 SHA-256 后原子替换当前可执行文件，输出 `已更新至 Lyon vX.Y.Z，重启 lyon 后生效`；已是最新则输出 `当前已是最新版本 Lyon X.Y.Z`。`/update check` 只检查。校验和不匹配时放弃并删除下载文件；安装包必须恰好包含一个普通文件且路径不能指向包外；任何失败都输出 `更新失败：…`，不显示响应内容。Windows 上正在运行的 `lyon.exe` 先改名为 `lyon.exe.old`，下次启动时清理。 |
| 界面 | 彩色终端中，`/theme`（或 `/themes`）打开主题选择器，↑/↓ 预览，Enter 应用，Esc 取消。`/themes default\|ocean\|mono\|edge\|sigil` 直接应用。`/language`（别名 `/lang`）选择或切换界面语言，`/language <代码或母语名>` 直接切换并保存，见上文「界面语言」。`/help` 打开帮助，←/→ 或 Tab 切换概览、命令和快捷键，↑/↓ 浏览；Esc 关闭，重新打开保留标签页和行号。`/help 关键词` 输出筛选结果。`/title on\|off` 开关终端标题，`/exit`、`/quit`、`/q` 退出。 |
| 钩子 | `/hooks` 列出已加载的 pre_tool / post_tool 钩子。 |

`/plugins`（别名 `/plugin`）管理 Lyon 原生扩展：`list`、`reload`、`install 路径或git来源`、`update 名称`、`remove 名称`、`verify`。`/reload` 可刷新整个命令目录。

`/workflow run spec.json` 从工作区读取工作流，`/workflow list` 查看进度，`/workflow resume 运行ID` 继续。遇到需批准的节点，请核对命令后使用输出中的 `/workflow approve` 指令，包含提示的确认码。

`~/.config/lyon-rust/commands/*.md` 和项目 `.lyon/commands/*.md` 是自定义命令，文件名即命令名（`[A-Za-z0-9_-]+`），项目同名覆盖全局，并出现在 `/` 菜单中。符号链接、目录、非 UTF-8 和超过 16 KiB 的文件跳过。开头的 `---` frontmatter 可写 `description` 作为菜单说明，否则取正文第一行；正文中的 `$ARGUMENTS` 替换为参数。`/名称 参数` 立即发送替换后的正文，`/名称` 只把正文填入草稿等待编辑。输入 `/技能目录名 参数` 时，若名称与内置命令、自定义命令都不冲突而恰好是 `skills/` 下的目录名，则发送 `请阅读并遵循技能 <名称>（<SKILL.md 路径>）：<参数>`；不带参数只填入草稿。没有对应命令的名称给出最接近的 1 到 3 个名称，例如 `· 未找到命令 /hlep，你是不是想输入：/help（输入 /help 查看全部）`。

`/clear` 在备用屏幕清理当前界面，在 inline 仅重置当前输入，保留滚动历史。

`/stats`、`/usage`、`/cost` 显示本进程内累计的 token：模型响应中的 `usage` 字段按轮累加，流式响应取最后一个含 `usage` 的分块，非流式直接读取，Chat 流默认发送 `stream_options.include_usage=true`，网关明确返回 400 不支持该字段时移除它重试一次。模型未返回 `usage` 时按字符数除以 3 估算，并标注「未返回 usage，估算」。统计随进程退出清零。

配置模型后，`/new` 新建会话，`/resume [ID]` 切换会话，`/history [关键词]` 或 Ctrl+R 搜索当前会话的输入，Enter 填入草稿。`/compact` 请求模型生成私有摘要，后续请求从摘要继续，原文仍可回放。Lyon 按约 4 个 ASCII 字符或 1 个非 ASCII 字符折算 1 个 token。`--compact-bytes` 默认 196608，约为 49152 个 token，0 关闭自动压缩。单条长文本超过 32 KiB 时只保存头尾。Shell 分别裁剪标准输出和错误输出。委派结果按子任务分配约 64 KiB 总文本预算，保留数组顺序。回合内摘要失败时，Lyon 在模型请求中缩短旧工具输出，保留最近一组调用和结果并继续回答。

写文件、截图（`screenshot`）、Shell、后台任务、可写委派和 MCP 等操作纳入工具预写日志（WAL）。执行前，Lyon 在会话库 `tool_wal` 中记录 `running`，随后更新调用状态。日志记录调用标识、工具名、状态以及参数和结果的大小。会话提交时同步清除日志。

`shell`、`background_run` 和 `manage_task` 另在会话库旁的 `execution-audit/` 写入 JSONL。即使设置 `LYON_LOG=off`，也可以按同一文件内的 `attempt` 关联预检、交互审批（如有）、授权和工具结果。命令参数只记摘要，记录不含原始命令或输出。执行前无法写入审计时阻止启动；结果记录失败时应先核对产物，避免重复执行。后台启动成功不代表任务完成。Windows 的 `/permissions trial` 单独记录确认和试运行结果，`exit_reported` 仅表示收到了退出码。

`host_principal_hash` 来自宿主有效 UID 或 Windows 进程令牌 SID，`reviewer_channel` 区分宿主终端和已认证附着端，不能据此认定具体自然人。正常取消会尝试记录 `interrupted`；强杀进程时，缺少结果的授权记录应视作结果未知。

后台任务的 `background_final` 独立于启动结果。按会话摘要和任务编号查询，`origin` 区分进程监控、会话清理和重启后首次读取记录。宿主被强杀后只有在重新打开任务记录时才能补记中断。

Windows 实验命令 `/permissions apply <命令>` 使用工作区外的可信 AppContainer v4 worker（同样设置 `LYON_TRIAL_WORKER` 和 `LYON_TRIAL_SHA256`）。需要 `workspace-write`、明确的写权限和本地主终端确认。在临时副本中执行，退出码为 0 后才可回写最多 64 项文件变更，**包括覆盖和删除**。它不是普通 Shell 的默认后端。执行前审计失败会阻止启动；回写失败时先检查工作区。

Windows 实验命令 `/permissions export report.txt <命令>` 要求匹配的 v3 worker、`workspace-write`、明确允许写入和本地主终端确认。只有退出码为 0 才能把指定的新文件从副本导出到工作区根目录，限 8 MiB，支持 `.txt`、`.csv`、`.json`、`.log`、`.stl`、`.png`。重名拒绝覆盖，其他改动丢弃。写盘故障后需检查是否留下部分文件。

`manage_task` 的 `verify` 需提供 `task_id`、`path` 和独立来源的预期 `sha256`，同时要求任务管理和文件读取权限。仅检查已停止任务的文件内容（最多 64 MiB），保留原退出码。摘要匹配不能证明文件由该任务生成，也不能证明外部设备已接单。

Linux 可在启动前设 `LYON_PRIVATE_TMP=1`，让 `workspace-write` 使用 Bubblewrap 临时挂载独立的 `/tmp`，用于写死临时路径的工具。每次执行独立，宿主 `/tmp` 中已有的显示套接字也会被遮蔽。该选项要求用户命名空间可用，失败时不回退到共享 `/tmp`。只读策略不会获得可写挂载，`off` 不提供隔离。

`/permissions mode`、`once`、`global on|off`、`/mode`、`/trust` 和 `/add-dir` 记录变更请求及处理结果。`requested` 不证明已生效，请看后续 `applied` 或 `error`，再用 `/doctor` 核对。审计不可写时仍可关闭全局自动批准、撤销信任、移除附加目录、切换至计划或只读模式。审计文件独立于诊断日志轮转，由本机用户管理，不能抵抗同一系统用户的修改。

进程意外退出后，重新加载会话会写入恢复说明。遗留的 `running` 或 `unknown` 都表示结果无法确认，不代表操作未执行。**重试前须核实副作用**，例如检查截图文件是否已生成、文件是否已修改，或外部任务是否已经启动。

`/copy-mode [on|off|status]` 控制此进程后续回复的显示方式。默认 `on` 使用完整复制排版，`off` 切换到经典边框，无参数查看当前状态。选择代码时从正文首字符拖到末字符，不含上下横线；终端、复用器、分页及制表符可能影响选择结果。全屏模式用 PgUp/PgDn 回看最多 20,000 行或 16 MiB（先到为准）。默认让终端处理鼠标选择；设置 `LYON_RUST_MOUSE=1` 开启滚轮回看后，部分终端需要按 Shift 拖选。`LYON_RUST_MOUSE=0` 禁用鼠标捕获。

`/copy`、`/copy last` 和 F6 复制最近的完整回复。`/copy code` 复制该回复的最后一个完整代码块正文，`/copy thinking` 复制同一轮最后一段可见思考，`/copy all` 按顺序复制该轮可见思考及助手正文，段间用两个换行分隔。`/copy N` 和 `/copy file [N]` 仍可使用。复制从会话原文取值，不经过显示排版。`LYON_CLIPBOARD=auto` 默认本地先尝试系统剪贴板，再尝试 OSC 52；SSH 不写远端系统剪贴板。`native`、`osc52` 分别限定传输方式，`off` 禁止复制。OSC 52 仅在支持的交互终端发送，不保证写入成功，原文上限 74,000 字节。不可用时可用 `/copy file` 保存回复。

远端令牌认证要求 HTTPS，本机回环服务可以使用 HTTP。

在含 `.git` 目录的仓库根目录运行 `/diff` 和 `/review`。为避免 Git 调用外部程序或访问重定向的工作区，Lyon 会拒绝配置了过滤器、外部配置引用或工作树重定向的仓库。每条 Git 命令最多读取 64 KiB 输出。

项目记忆保存在会话库同目录的 `<数据库文件名>.lyon-memory.json`，按工作目录区分。每条最多 4096 字节，总容量 4 MiB。`/forget` 接受数字 ID 或关键词，关键词会删除所有包含它的条目。撤销立即写入 SQLite，重做栈保留至当前进程退出或该会话写入新对话。

回复过程中可排队 8 项任务。Ctrl+C 在保存开始前取消当前任务，随后运行下一项；开始保存后等待写入结果。工具执行后遇到断流、步数上限或 Ctrl+C，Lyon 会保存本轮已完成的调用、结果和中止说明，不记录没有结果的调用。退出会丢弃排队项。

### 让模型提问

实时会话里模型可以调用内置工具 `ask_question`（`question` 必填，`options` 2 到 9 个，`multi_select` 可选）向用户提问，终端弹出 `? 问题` 与编号选项，最后一行是 `自定义输入…`。单选：`↑`/`↓` 选择，Enter 确认，数字 `1`-`N` 直接选；多选：Space 勾选 `[x]`，Enter 提交，结果以 `, ` 连接；自定义输入：在最后一行按 Enter 输入自己的答案，Enter 提交，Esc 返回列表。Esc 取消提问，模型收到 `user cancelled question`，会话继续；Ctrl+C 取消当前任务。回答记录为 `· 已回答：…` 或 `· 已取消提问`。`--mode plan` 下同样提供。`-p`、`--batch`、集群和子任务没有显示，不提供该工具。

### 平台差异

- 文件安全：Unix 以目录描述符为根，`openat` + `NOFOLLOW` 逐级打开，目录列表也经描述符读取；Windows 先 `canonicalize`，再对每一级用 `FILE_FLAG_OPEN_REPARSE_POINT` 打开并检查句柄，符号链接、junction 与其他 reparse point 一律拒绝，普通文件还要求单个硬链接（`GetFileInformationByHandle`）。Windows 上中间各级是先按路径检查再使用，检查与使用之间的间隙没有消除，不如 Unix 的描述符逐级打开严密。配置写入都是临时文件 + 原子替换。
- 进程：Unix 使用进程组，Windows 使用 Job Object。前台 `shell` 的启动器正常成功退出后，独立启动的桌面应用可以继续运行。超时或取消时清理进程树；`background_run` 的子进程随任务结束。
- Linux 后台任务使用独立会话，允许 `setpgid` 创建子进程组。每个任务由独立的 subreaper 回收后代。即使关闭文件沙箱，也会启用 NoNewPrivs，并用 seccomp 禁止 `setsid`。需要新会话的程序可能报 `Operation not permitted`，请改用前台 `shell`。后台过滤支持 x86_64 和 aarch64，无法安装过滤器时不启动任务。
- 路径显示：Windows 的 verbatim 路径在状态栏、欢迎行、`/settings`、`/permissions`、`/debug` 等处去掉系统前缀，`\\?\C:\dir` 显示为 `C:\dir`，`\\?\UNC\server\share\dir` 显示为 `\\server\share\dir`。
- Shell：Windows 使用 `cmd.exe /C`。单次无沙箱审批及桌面应用启动方式见 [Shell 写入范围](#shell-写入范围)。Windows PowerShell 5.1 执行不含 UTF-8 BOM 的 `.ps1` 时按本地 ANSI 代码页解析，含中文等非 ASCII 字符的脚本会报 `Missing closing '}'` 等语法错误；`write_file` 写入含非 ASCII 文本的 `.ps1` 时自动加上 BOM，`powershell -File` 可直接运行，纯 ASCII 脚本和已带 BOM 的脚本保持原样。
- `/editor` 与 `/terminal`：Unix 下子进程取得终端前台，Ctrl-Z 挂起的子进程会被结束并回收；Windows 下子进程共享控制台，直接等待其退出。
- **按 F6 或输入 `/copy` 一次复制整条回复**。从会话原文取正文，保留代码缩进、空行和 Markdown，不包含终端折行、颜色或边框。`/copy 2` 复制上一条。macOS 使用 `pbcopy`，Linux 使用 `wl-copy`、`xclip` 或 `xsel`，Windows 使用 PowerShell 以 Unicode 写入并回读。系统剪贴板不可用时，支持的终端可通过 OSC 52 接收复制请求。若终端限制长度或禁止复制，用 `/copy file` 或 `/copy file 2` 将原文另存为 UTF-8 Markdown，路径会显示在终端中。
- 配置与数据目录：Linux 遵循 `XDG_CONFIG_HOME`/`XDG_DATA_HOME`（否则 `~/.config/lyon-rust`、`~/.local/share/lyon-rust`）；macOS 同 Linux（`HOME` 下同样路径）；Windows 为 `%APPDATA%\lyon-rust` 与 `%LOCALAPPDATA%\lyon-rust`。Windows 上的 `%APPDATA%` 等目录按用户配置文件私有，不再额外设置权限位。
- 信号：Unix 的 `-p` 模式响应 SIGTERM 与 Ctrl+C；Windows 只有 Ctrl+C。
- Windows 与 macOS 的运行行为未在本次验收的机器上实测（只做了编译检查），见 VALIDATION.md。

## 多用户和跨节点执行

调度端分别从 `LYON_CLUSTER_USERS`、`LYON_CLUSTER_WORKERS` 读取名称到令牌的 JSON 对象。为每个身份生成独立的随机令牌（至少 32 字节）。Worker 进程只需自己的 `LYON_CLUSTER_WORKER_TOKEN` 和模型配置。两端只使用回环地址；跨主机时在 Worker 机通过 SSH 本地转发连接调度端。

```sh
# 调度端
./target/release/lyon-rust serve --max-jobs 2048 --max-pending 2000 --per-user 4
# Worker 机，保持转发运行
ssh -N -L 127.0.0.1:8787:127.0.0.1:8787 broker-host
# Worker 机另一终端
./target/release/lyon-rust --profile local worker
```

用户以 `Authorization: Bearer TOKEN` 调用 `POST /jobs`，JSON 请求体为 `{"prompt":"..."}`。用 `GET /jobs/ID` 查询，`POST /jobs/ID/cancel` 取消，`DELETE /jobs/ID` 释放容量。每个受信 Worker 每次领取一个任务，可见分配给它的提示，只运行模型请求。共享 Worker 不执行文件或 Shell 工具。心跳租约默认 30 秒，含排队的总时限默认 600 秒。失联任务不自动重放。完成结果保留一个时限周期，期间仍占配额；调度端重启清空全部任务。

## 验证

```sh
cargo fmt --check
# 临时目录须在任何 Git 仓库之外（默认 /tmp）：不要把 TMPDIR 指进本仓库的 target/
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release
# 交叉检查只需编译；先 rustup target add x86_64-pc-windows-gnu
cargo check --target x86_64-pc-windows-gnu
# 在 Mac 上
cargo check --target x86_64-apple-darwin --all-targets
target/release/lyon-rust --version
python3 -I tests/slash.py target/release/lyon-rust
python3 -I tests/terminal.py "$PWD/target/release/lyon-rust"
python3 -I tests/assistant.py target/release/lyon-rust
python3 -I tests/context.py target/release/lyon-rust
python3 -I tests/mcp.py target/release/lyon-rust
python3 -I tests/hooks.py target/release/lyon-rust
python3 -I tests/live.py target/release/lyon-rust
python3 -I tests/connect.py target/release/lyon-rust
python3 -I tests/progress.py target/release/lyon-rust target/progress013.txt
python3 -I tests/delegation.py target/release/lyon-rust 2000
python3 -I tests/workspaces.py target/release/lyon-rust 2000
python3 -I tests/users.py target/release/lyon-rust 2000
python3 -I tests/bench.py target/release/lyon-rust
```

`slash.py` 使用 tmux 检查预览和实时模式下的分页、缩放、鼠标与键盘补全。`terminal.py`、`assistant.py` 和 `live.py` 使用真实 PTY 或 tmux。`context.py` 测试直连与代理对照、请求内容和回放。`mcp.py` 启动本地 stdio 服务。`hooks.py` 对发布二进制检查 `--add-dir` 的别名与越界拒绝、阻塞型和 post_tool 钩子、符号链接 `hooks.json` 使启动失败，以及 `--agent` 的提示与 effort。`delegation.py`、`workspaces.py` 和 `users.py` 依次验证子请求同时在途、独立目录中的真实文件写入和 Shell 测试，以及在线用户的权限与配额，需要足够的文件描述符和临时磁盘空间。`bench.py` 在隔离的临时 HOME、回环模型和空会话库上测量冷启动、1000 条历史恢复、峰值 RSS 和首个流式 token 延迟，输出 Markdown 表格；`--samples N` 调整样本数。见[验收记录](../VALIDATION.md)。

### `manage_task` · `wait`

`{"action":"wait","task_id":"all","timeout_secs":60}` waits for the tasks running when the call starts. Later tasks are not included. Use `any` (or omit `task_id`) for the first completion, or supply a specific task ID. `timeout_secs: 0` checks immediately. A timeout or cancelled wait leaves the tasks running. For `all`, `tasks` contains completed snapshots and `still_running` lists pending IDs. An empty group returns `status: idle`.
