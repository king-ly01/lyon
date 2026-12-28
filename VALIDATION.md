# Lyon 0.14.2 验收记录

## 0.14.2 身份与技能目录声明 + Responses 回退解码修复（Linux 6.8，2026-12-17）

### 验收结果

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test` | 362 个单元测试和 10 个集成测试通过，0 失败，0 忽略。含系统提示词 Lyon 身份/全局技能目录单测与 Responses 404 非流式回退解码回归测试。 |
| `cargo build --release`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.14.2`。 |
| `python3 tests/bench.py target/release/lyon-rust` | Alternate 冷启动中位数 **2.5 ms**，Inline **2.4 ms**，1000 条历史恢复 **6.5 ms**，峰值 RSS **11.9 MiB**，回环首 token **15.4 ms**（每项 5 样本）。 |

### 本次改动要点

- **系统提示词身份与技能路径声明**（`src/context.rs`）：明确告知模型自身是独立的 Lyon CLI（非 Codex / Claude Code / OpenCode），禁止提示重启 Codex 或将技能安装到 `.codex/skills` / `.claude/skills`，并直接注入当前平台真实的全局技能目录路径（Windows `%APPDATA%\lyon-rust\skills`，Linux/macOS `~/.config/lyon-rust/skills`）与项目 `.lyon/skills` 路径。
- **Responses 404/405 回退非流式 JSON 解码缺陷修复**（`src/model.rs:553`）：非流式响应分支改为判断回退后的局部变量 `api`（而非 `self.api`），修复回退到 `/chat/completions` 返回普通 Chat JSON 时被误按 Responses 格式解码的问题。

## 0.14.0 架构加固（Linux 6.8，2026-12-17）

### 验收结果

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo check --target x86_64-pc-windows-gnu`、`cargo check --target x86_64-apple-darwin --all-targets` | 交叉检查通过。macOS 的 C 依赖用 Zig 编译。两个目标均未在原生系统运行。 |
| `cargo test --locked` | 355 个单元测试和 10 个集成测试通过，0 失败，0 忽略。包含 12 种语言的键与占位符检查。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.14.0`。 |
| 发布版 Python 验收 | `bench`、`assistant`、`context`、`mcp`、`hooks`、`connect`、`progress`、`terminal`、`live`、`slash`、`delegation`、`workspaces`、`users` 共 13 套全部通过。最后三套各运行 2000 项。 |

`bench.py` 在隔离的 HOME 中预置有效更新缓存，从进程创建返回测到真实 PTY 首次显示「就绪」。每项取 5 个样本。Alternate 冷启动中位数为 **2.6 ms**（2.5 至 11.8 ms），Inline 为 **2.4 ms**（2.3 至 2.4 ms）。恢复 1000 条历史的中位数为 6.3 ms，峰值 RSS 中位数为 11.9 MiB。回环模型首个流式 token 中位数为 16.5 ms。

### 验收方法

- 在隔离的 HOME 和配置目录里，用发布版 PTY 打开含 `shell: allow`、`sandbox: off` 的项目。依次执行 `/trust`、`/trust on`、`/trust off`，检查提示依次为未信任、已信任、未信任。后两步核对 `trusted.json` 的实际内容为当前规范路径数组和空数组。权限单测另检查符号链接、硬链接、全局拒绝和项目保存。
- 本机 Landlock ABI 查询返回 4。`sandbox_shell_grants_only_pinned_roots` 检查工作区内外写入，后台任务测试检查只读、16 个并发任务、跨会话隔离和终止后释放名额。
- `tool_wal_recovers_once_after_restart_and_never_steals_live_work` 从旧表结构开始，用第二个连接读取活跃会话，再模拟未保存就重启。验证 `ok`、`error`、`running` 只恢复一次。`interrupted_write_is_visible_to_the_next_model_request` 检查实际落盘文件和下次模型请求。
- 发布版在临时 HOME 里执行 `write_file`，回环模型收到工具结果后向 Lyon 发送 `SIGKILL`。核对退出信号和文件内容，再执行两次 `-c -p resume`。两次模型请求中都只有一条 `write_file: ok` 恢复说明。
- 回归检查覆盖切换信任时保留 Plan 和 Session 限制、项目配置损坏时仍能撤销信任、活跃工具执行期间拒绝跨进程撤销，以及 HTTP 短版本号不误伤工具输出。
- `/cd` 和 `/open` 测试让钩子写出 `pwd`。批量测试用目标目录的只读沙箱和工具规则检查命令行优先级。摘要失败测试让回环模型返回 400，检查新请求保留最近工具组，旧输出保留多字节文本头尾。
- `loopback_auth_session_discovery_and_open_sse_call` 检查 HTTP MCP 的初始化、鉴权、会话头、工具发现、流式文本和图片。回环服务保持 SSE 连接打开，验证收到完整事件即可返回。另测敏感值、重定向和响应上限。


## 0.13.0 启动更新检查

### 验收结果（Linux 6.8，2026-12-17）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo check --target x86_64-pc-windows-gnu`、`cargo check --target x86_64-apple-darwin --all-targets` | 通过，零警告。macOS 的 C 依赖用 Zig 交叉编译。两个目标均未在原生系统运行。 |
| `cargo test --locked` | 344 个单元测试、10 个集成测试通过，0 失败、0 忽略。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.13.0`。 |
| 发布版离线 PTY | 用 `strace` 让 `connect` 返回 `ENETUNREACH`。无缓存时正常就绪，无错误提示，不写缓存。分别设置 `CI=1`、`LYON_RUST_NO_UPDATE_CHECK=1` 后未观察到 IP 连接尝试。 |
| 发布版手动安装失败 | 对临时程序副本按 `1`，断网时先显示下载校验提示，再显示更新失败。原程序 SHA-256 不变，`/exit` 正常退出。 |
| 发布版 Python 验收 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users`、`bench` 共 13 套通过。委派、工作区和用户测试各运行 2000 项。 |

同机交替运行两个发布版各 5 轮，每轮每种模式取 5 个样本。下表给出各轮中位数的中位数和范围。0.13.0 两种模式的各轮中位数均保持在 2 至 3 ms。0.12.0 首轮较慢，不能据此推断提速。

| 冷启动 | 0.12.0 | 0.13.0 |
|---|---|---|
| Alternate | 2.4 ms（2.1 至 5.9） | 2.3 ms（2.1 至 2.4） |
| Inline | 2.3 ms（2.1 至 3.1） | 2.3 ms（2.0 至 2.4） |

### 验收方法

- `src/update.rs` 的测试使用临时配置目录和模拟 Release。首次检查后验证 `notice` 和版本字段。第 3599 秒读取缓存，第 3600 秒重新请求。请求失败时保留原文件。测试还覆盖 `CI`、`LYON_RUST_NO_UPDATE_CHECK=1`、符号链接和硬链接。
- `src/terminal.rs` 的测试检查任务、草稿、回看和其他面板对弹窗的影响，覆盖 ↑/↓ 循环、Enter、1/2/3 和 Esc。安装测试通过回环服务提供压缩包与 `SHA256SUMS`，检查临时程序替换、校验失败和下载文件清理。
- `tests/live.py` 在临时 HOME 写入有效缓存，用真实 PTY 操作发布程序。备用屏幕按 ↓ 和 Enter 后不记录忽略版本。Inline 按 3 后检查磁盘上的 `skipped_version`。再提高 `min_version`，确认重新显示「包含重要修复」，按 Esc 后缓存不变。
- `tests/bench.py` 预置一小时内的当前版本缓存，保留后台任务和缓存读取。冷启动从 `Popen` 返回计到 PTY 首次显示「就绪」。不需要访问 GitHub。

### 独立审查与修复

一轮只读审查发现，并发启动时，较晚返回的检查可能覆盖另一实例刚保存的忽略版本。刷新和忽略操作现在都用 `config_lock` 保护读写。刷新在网络请求结束后加锁，重新读取忽略版本再写入。`startup_preserves_a_skip_saved_during_the_request` 复现该时序并通过。修复后重新运行上表全部检查。

## 0.12.0 验收结果（Linux 6.8，2026-12-17）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test --locked` | 335 个单元测试、10 个集成测试通过，0 失败、0 忽略。 |
| `cargo check --target x86_64-pc-windows-gnu`、`cargo check --target x86_64-apple-darwin --all-targets` | 零错误、零警告。macOS 目标用 Zig 交叉编译 C 依赖。两个目标均未在原生系统运行。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.12.0`。 |
| 发布版 Python 验收 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users`、`bench` 全部通过。委派、工作区、用户三套各运行 2000 项，`bench` 使用默认 5 个样本。 |

## 0.12.0 验收方法

- 发布版 Inline 实跑中，`/settings` 显示 `sandbox: landlock (workspace-write)`。在 `/permissions` 的 Session 范围切到 `read-only` 后，`/status` 和 `/debug` 首屏均显示 `sandbox: landlock (read-only)`，项目目录没有新增权限文件。
- 在 Inline 终端执行 `write_file`，等待文件写入后按 Ctrl+C。SQLite 按顺序保留用户请求、工具调用、工具结果和中止说明。下一次模型请求包含这条中止说明。
- Linux 6.8 上运行真实 Shell。工作区和附加目录可写，工作区外的对照目录位于 `/tmp` 之外。先用 `off` 写入对照文件，再检查默认策略拒绝覆盖和创建文件。`read-only` 还必须阻止工作区内写入和后台建目录。
- 用回环模型调用发布版 `--allow-shell --add-dir`。固定项目策略为 `off`，全局为 `workspace-write` 时工作区和附加目录能写，外部目录被拒绝。全局为 `read-only` 时工作区写入也被拒绝。全局为 `off` 后，同一外部路径写入成功。
- 权限测试覆盖编辑器循环、三种作用域、配置往返、全局限制和 `plan`。对照 11 张翻译表检查键、排序与占位符。
- 用回环模型触发回合内压缩，分别检查下一次模型请求和完整历史。模拟步数耗尽、摘要失败、批次中途取消，核对调用 ID 和结果一一对应。
- `tests/progress.py` 等待真实 Shell 写入并收到下一次模型请求后，向 `-p` 进程发送 SIGINT。进程退出后核对文件、SQLite 工具记录和中止说明。
- 解析 `.github/workflows/release.yml`，检查四个不同的构建目标、macOS arm64 的 `macos-15` runner 和两个作业的 25 分钟超时。

## 0.12.0 独立审查与复验

一次独立审查发现 `-p` 输出失败会提前丢弃正在运行的回合。`tests/progress.py` 在 Shell 完成后关闭 `stream-json` 读取端，再让模型发送增量文本。修复前，文件已写入，SQLite 中没有该轮记录。修复后，输出失败触发协作取消，命令等待引擎完成保存后才退出。回归测试检查完整的调用与结果、对应 ID 和中止说明。

## 0.11.0 最终结果（Linux，2026-12-17）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test --locked` | 327 个单元测试和 10 个集成测试通过，0 失败、0 忽略。 |
| `cargo check --target x86_64-pc-windows-gnu`、`cargo check --target x86_64-apple-darwin --all-targets` | 交叉检查通过，零警告。macOS 目标使用 Zig 交叉 C 编译器。两个平台均未原生运行。发布工作流的 macOS arm64 runner 为 `macos-14`。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.11.0`。 |
| 发布版 Python 验收 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users`、`bench` 全部通过。委派、工作区、用户三套分别使用 2000 并发。 |

`bench` 每项取 5 个样本的中位数。Alternate 冷启动 2.4 ms，Inline 冷启动 2.5 ms，恢复 1000 条历史 6.2 ms，峰值 RSS 11.8 MiB，回环模型首个流式 token 14.6 ms。

Linux 发布二进制 SHA-256：`46e384c8276da44a02459b134309a0425bdf513a083ea087ea6bd6687cc1cd9e`。

## 0.11.0 验收方法

- 用回环模型检查真实请求。工具报错后核对 `tool_end.ok=false`、下一请求的 `role: tool` 和最终回复。审批测试对比授权后的耗时。并发测试确认第二个只读工具先于第一个结束事件启动，并核对回传顺序。
- `tests/mcp.py` 用本地 stdio 服务提供图片，检查下一轮 `image_url`、终端输出和 SQLite 占位。Responses 回环测试检查请求路径、`instructions`、图片、工具参数增量、`function_call_output`、思考、正文与用量。
- 文件测试覆盖整批预检、越界和链接拒绝、后续文件冲突回滚。网页搜索使用模拟响应验证 JSON、HTML、跳转网址还原与多源回退。后台任务测试检查环形输出、会话隔离、退出码及子进程清理。
- 在临时 Git 仓库验证可写委派、主工作树隔离、脏仓库拒绝和取消清理。检查项目权限不能覆盖全局拒绝，切换目录后立即采用目标策略。`/swarm` 测试覆盖队列、空参数和所有界面语言。

## 0.11.0 独立审查与复验

一轮只读审查发现四处问题。可写子任务和批量工作区的钩子现以各自的目录运行。创建工作树前先单独创建分支，签出失败时清理已取得的资源。回归测试用钩子在子目录留下标记，并阻止 Git 写入工作树登记目录，核对失败前后的分支列表。

批量任务结束时按会话清理后台进程。在 `--jobs 1` 的两行批次中，首行启动后台命令，先写启动标记，再延迟写第二个文件。分别让模型正常结束和返回 HTTP 400。第二行运行期间，两次均只看到了启动标记。Responses 的流式函数调用必须出现在最终 `output` 中，测试覆盖先添加调用、随后以空列表结束的拒绝路径。

## 0.10.0 验收方法

0.10.0 在 0.9.0 之后尚未提交的工作区直接收尾，不使用 git worktree，没有提交或推送。全部测试使用临时目录、回环 HTTP 服务与随机测试密钥，不读写 `~/.config/lyon-rust` 与 `~/.local/share/lyon-rust`。最终树的完整门禁日志保存在 `target/gate-rust-010-final.log` 与 `target/python-gate-010-final.log`，发布文件校验值是 `target/sha256-0.10.0.txt`。

- 权限（`src/permissions.rs`、`src/terminal.rs`）：分层读取全局 `<配置目录>/permissions.json`、项目 `<工作区>/.lyon/permissions.json` 与命令行开关，`mode` 取 `auto`/`plan`，`read`/`write`/`shell`/`web`/`mcp` 取 `allow`/`ask`/`deny`；文件缺失、链接、硬链接、超过 64 KiB 或无效 JSON 不改变现有权限并给出带路径的错误。`/permissions`（`PermissionPanel`）在彩色终端先选范围再编辑六项，Enter 立即应用到会话并原子写入文件范围；`NO_COLOR` 打印当前生效级别与文件路径。解析错误已接入 i18n，默认中文输出不变。
- 自我更新（`src/update.rs`、`src/commands.rs`）：`/update` 与 `/update check` 只访问 HTTPS 发布地址，10 秒超时、限重定向、限读取大小；下载平台资产与 `SHA256SUMS` 到程序目录旁的临时文件，先在内存中核对 SHA-256，再解包出唯一的普通文件并原子替换可执行文件（Windows 先改名为 `.old`，下次启动清理）；拒绝越界路径、多文件包、非文件条目与损坏包。所有成功与错误消息均走 i18n，新增 `update::tests::messages_follow_the_interface_language` 验证英文下的检查结果与错误。
- 连接与跨平台（`src/model.rs`、`src/profiles.rs`、`src/terminal/connect.rs`、`src/platform.rs`、`src/mcp.rs`）：`/connect` 与配置保存会去掉粘贴地址末尾的 `/chat/completions`、`/responses`、`/models`，保留已有版本路径；只填主机时发现请求遇到 404 会回退到 `/v1`；带凭据的非回环地址必须 HTTPS，回环带凭据请求强制直连。`platform` 统一 Unix/Windows 的文件、目录、进程与路径显示；MCP 状态行、配置格式错误与图片结果沿用既有安全过滤并接入 i18n。
- 界面语言（`src/i18n.rs`、`src/i18n/*.rs`、`src/commands.rs`、`src/terminal.rs`、`src/terminal/connect.rs`、`src/context.rs`、`src/main.rs`）：支持 `zh-CN`、`zh-TW`、`en`、`ja`、`ko`、`es`、`fr`、`de`、`pt`、`ru`、`ar`、`hi` 共 12 种语言；每张非中文表 486 条，key 列表、严格排序、非空值与占位符列表由测试逐行核对（`zh_tw` 也单独纳入检查）。默认 `ZhCn` 直接返回中文源串，未翻译文案回退源文，中文界面逐字节不变。`t!` 支持位置参数、命名参数与混合占位符；`fill` 只在字面量片段折叠 `}}` 并正确跳过 `{{`，不会改写参数值。启动读取 `<配置目录>/language`，缺失、不可读、链接、超过 65 字节或非法内容都回退 `zh-CN`；`/language`（别名 `/lang`）无参数在彩色终端打开 12 语言选择器（↑/↓、Enter、按代码/母语名/英文名筛选，`NO_COLOR` 打印用法），带代码或母语名直接切换并原子保存（`0600`，拒绝链接与多重硬链接）；保存失败时当前会话仍切换并显示错误提示。切换实时作用于欢迎提示、状态栏、`/` 命令说明、审批与提问、`/permissions`、`/connect`、`/update` 与常见提示；非默认语言在系统提示末尾附加简短回复语言偏好。测试使用线程局部 `i18n::scoped` 避免并发污染，覆盖语言解析/渲染/持久化、选择器、直接切换与保存、`/connect` 英文提示、非默认语言系统提示。
- 配额受限（`src/model.rs`）：HTTP 错误 `code` 为 `quota_exhausted`、`upstream_account_restricted`、`insufficient_quota`、`insufficient_balance`、`quota_exceeded`、`billing_hard_limit_reached`，或消息含对应配额/账号受限子串时，视为非瞬时拒绝：即使状态码是 429 或 503 也立即停止重试，并在错误末尾按当前语言附加使用 `/models` 切换备用模型的提示。普通 429/502/503/504 的 2 次重试与退避不变。
- 文档与脚本：`README.md` 更新 0.10.0、`/connect` 地址规范化、权限与 `/update`、MCP 图片、界面语言（含彩色/`NO_COLOR`、母语名与保存失败行为）以及配额受限提示；`docs/opencode-mini-parity.md` 补 0.10.0 对照。`tests/assistant.py`、`tests/connect.py`、`tests/mcp.py`、`tests/slash.py` 随 0.10.0 的版本、权限面板标题、状态与 MCP 图片结果格式更新断言。

## 0.10.0 最终结果（Linux，2026-12-17）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo check --target x86_64-pc-windows-gnu` | 通过，0 错误、0 警告；仅做编译检查，Windows 未运行。 |
| `cargo test --locked` | 307 个单元测试、10 个集成测试（`assistant` 6、`chat` 1、`replay` 1、`terminal` 2），共 317 项通过，0 失败、0 忽略。新增 `i18n` 7 项、`update` 13 项、`permissions` 5 项，以及 `terminal` 语言选择器/切换、核心界面翻译、`/connect` 英文提示、`context` 语言提示、`model` 配额受限等测试。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.10.0`。`Cargo.toml` 为 `/update` 新增 `sha2`、`flate2`、`tar`、`zip`（`zip` 关闭默认特性，只启用 `deflate`），`Cargo.lock` 同步。 |
| 发布版 Python 脚本 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users` 共 12 套对最终发布二进制（默认 `TMPDIR`，后三项带 `2000`）全部通过，退出码 0。 |
| `python3 -I tests/bench.py target/release/lyon-rust` | 退出码 0，见下表。 |
| 发布版 `/language` 实测 | tmux 隔离配置预写 `en` 启动后状态栏显示 `Ready`；执行 `/language ja` 后即刻显示日文状态栏与「準備完了」，并确认 `language` 文件写入 `ja`。 |

| 指标 | 中位数 | 样本 |
|---|---|---|
| 冷启动 Alternate (ms) | 2.7 | 5 |
| 冷启动 Inline (ms) | 2.2 | 5 |
| 1000 条历史恢复 (ms) | 7.0 | 5 |
| 峰值 RSS (MiB) | 11.4 | 5 |
| 首个流式 token (ms) | 14.1 | 5 |

发布文件 `target/release/lyon-rust`（10 871 176 字节）的 SHA-256 为 `39e5975974329a675c3e3d672826a74ecb0994fa952fe37d2c36732d9a26a6a9`。

## 0.10.0 独立审查

`pstack-reviewer`（独立只读）审查相对 HEAD 的全部未提交改动（含未跟踪的 `src/i18n.rs`、`src/i18n/`、`src/permissions.rs`、`src/update.rs`）。首轮发现两项需修与几项文档/测试缺口，均已处理；同一审查者复审确认无阻断缺陷。审查为静态只读，构建与运行结果由上面的门禁和实测提供。

| 发现 | 级别 | 处理 |
|---|---|---|
| `/update` 与 `/update check` 的用户文案未走 i18n，非中文界面仍显示中文，安装成功消息也没有翻译 key | 阻断 | `src/update.rs` 所有生产路径成功/错误文案改用 `t!`/`render`，复用已有检查消息 key 并新增 28 条更新相关 key 到全部 11 张非中文表；新增英文消息测试。 |
| `i18n::fill` 处理 `{{` 时多跳一个字符，并对最终输出全局 `replace("}}", "}")`，会改写参数值里的 `}}` | 潜在数据错误 | 重写为 `push_literal` 只处理字面量片段中的 `}}`，修正 `{{` 推进；补 `{{foo}}`、混合字面量与参数含 `}}` 的测试；修正占位符测试 helper 并让 `zh_tw` 表也接受排序/空值/占位符断言。 |
| `README` 把 `/language` 直接参数写成「语言名」，未说明 `NO_COLOR` 下不打开选择器；保存失败仍切换内存语言未写明 | 文档不一致 | 明确为「代码或母语名」，彩色终端打开选择器、`NO_COLOR` 打印用法，保存失败仍切换当前会话并提示；`docs/opencode-mini-parity.md` 同步。 |
| 复审指出 `README` 终端交互表仍写「语言名」 | 小修 | 统一为「代码或母语名」。 |

复审另确认：`quota_restricted()` 与 `transient()` 不会误伤普通 429/503 重试；测试只使用线程局部语言覆盖，无全局竞态；默认中文输出与原有断言一致；依赖与文档中没有写入非公开供应商或个人配置。


## 0.9.0 验收方法

0.9.0 以 pstack 流程在 0.8.0 提交（`7f1ce09`）之后尚未提交的工作区上直接修改，不使用 git worktree，没有提交或推送。动手前先取基线（`target/baseline090.log`、`target/baseline090-win.log`、快照 `target/before090/`）：252 项 Rust 测试全部通过；`cargo check --target x86_64-pc-windows-gnu` 在依赖编译通过后报 103 个错误，全部在 `lyon-rust` 自身。此后按单元落地，文件集不相交的单元并行（U1b 与 U3，U2 与 U4a），每个单元由执行者实现，协调者自己重跑每道门（`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --locked`、发布构建、12 套 Python 脚本与 `bench.py`、Windows 与 macOS 编译检查）并阅读新代码后再验收，决策与证据逐条记在 `target/decisions090.tsv`。协调者另用发布二进制在 tmux（100×24 Alternate、90×20 Inline）里操作审批列表的方向键与 `ask_question` 弹窗（Down+Enter、数字 `3`、自定义输入、Esc、多选 Space 与 Enter、弹窗打开时的 Ctrl+C 与其后的再次提问），最终二进制上再跑一遍。全部测试使用临时目录、回环 HTTP 服务与随机测试密钥，不读写 `~/.config/lyon-rust` 与 `~/.local/share/lyon-rust`。

- U1（`src/terminal.rs`）：审批由只接受 `y / a / n` 改为三行列表 `1. 允许一次`、`2. 本会话允许同类`、`3. 拒绝`，默认高亮第一行，`↑`/`↓` 首尾循环，Enter 确认高亮行，`1`/`y`、`2`/`a`、`3`/`n`/Esc 在任意一页直接作答，PgUp/PgDn 只翻页（状态行 `PgUp/PgDn n/m`），「翻到末页才能允许」取消；Alternate、Inline 与 `NO_COLOR` 共用同一组行，`NO_COLOR` 在移动高亮时打印 `> N. …`。单元测试 `approval_question_only_takes_y_a_n_and_esc` 由 `approval_question_takes_arrows_enter_and_every_shortcut_on_any_page` 取代。验收时发现 `approval_inline` 没有把状态行宽度计入 `inline_menu_widths`（缩窄窗口时少算折行、留下旧行），交 U1b 修正。
- U1b（`tests/live.py`，+199/−15）：真实 PTY 下的审批断言改为列表操作（`↑`/`↓` + Enter、`1`/`y`、`2`/`a`、`3`/`n`/Esc、翻页不设门），`x\r` 的「吞键」用例因 Enter 现在确认高亮行而按设计改断言；Inline 下的列表进入原生滚动历史。
- U3（`src/tools.rs`、`src/context.rs`、`src/agents.rs`、`src/commands_catalog.rs`，以及 `src/platform.rs` 的 `Dir::entry_names`）：`/proc/self/fd` 不再出现，目录列表改为 `rustix::fs::Dir::read_from` 经目录描述符读取，`list_dir`、`@` 补全、技能索引、Agent 与自定义命令的扫描共用这一个入口；`shell` 的工作目录改为规范化后的路径。新增源码扫描测试 `tools::tests::listings_never_name_a_directory_by_path`（用 `concat!` 拼出要查的路径，逐个读 `src/` 下的 `.rs`）。行为变化：可读但不可搜索（无 `+x`）的目录上 `list_dir` 现在返回 `EACCES`，与 `std::read_dir` 一致；`read_file`、`find_files`、`grep_search` 一直需要 `+x`。
- U2（`src/engine.rs` +267/−6、`src/terminal.rs`、`tests/live.py`）：内置工具 `ask_question`（`question` 必填，`options` 2 到 9 个非空字符串，`multi_select` 可选）只在带显示的实时会话里进入工具列表（`--mode plan` 同样提供），经通道到达终端。终端弹出 `? 问题` 与编号选项，末行 `自定义输入…`：单选（`↑`/`↓`、Enter、数字直接选）、多选（Space 勾选 `[x]`、Enter 提交、结果以 `, ` 连接）、自定义输入（末行 Enter 进入、Enter 提交、Esc 返回列表）；Esc 取消时模型收到 `user cancelled question`，会话继续；回答记录为 `· 已回答：…` 或 `· 已取消提问`。问题与选项去掉控制字符、换行折叠为空格、脱敏当前密钥，其余按模型原话显示、不截断。测试：`engine::tests::ask_question_is_advertised_only_with_a_live_display_and_awaits_the_reply`（无显示时不广告、有显示时等待回复、取消、`multi_select` 透传、非法参数的固定错误）与 `terminal` 的三个弹窗测试（单选、多选、`NO_COLOR` 折行与 Inline 行占用）；`tests/live.py` 在真实 PTY 中覆盖单选、多选、自定义输入、Esc 与 Ctrl+C。
- U4a（`src/platform.rs` 新模块 1039 行；`src/tools.rs`、`src/store.rs`、`src/context.rs`、`src/agents.rs`、`src/commands_catalog.rs`、`src/profiles.rs`、`src/hooks.rs`、`src/mcp.rs`、`src/main.rs`、`src/commands.rs`、`Cargo.toml`）：文件层集中到 `platform::Dir`。Unix 分支是原来 `tools.rs`、`store.rs` 里的同一批 rustix 调用（`openat` + `NOFOLLOW`、`renameat` 原子替换、目录锁、`0700`/`0600`）；Windows 分支先 `canonicalize`，再对驱动器根以下每一级用 `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS` 打开并以 `GetFileInformationByHandle` 检查句柄：reparse point 一律拒绝，普通文件要求单个硬链接（FFI 绑定，没有新 crate）。`rustix`、`libc`、`crossterm` 改为 `[target.'cfg(unix)'.dependencies]`，Windows 只有 `crossterm`；`Cargo.lock` 不变。偏差：会话库目录本身现在以 `NOFOLLOW` 打开，数据目录是符号链接时拒绝；硬链接的 `pinned.json` 读作「没有置顶」；技能根目录与 `--add-dir` 仍从 `/` 逐级下降。此后的 Windows 检查剩 67 个错误，只在 `terminal`（50）、`commands`（8）、`mcp`（5）、`hooks`（2）、`main`（2）。
- U4b（`src/platform.rs`、`src/terminal.rs`、`src/tools.rs`、`src/hooks.rs`、`src/mcp.rs`、`src/commands.rs`、`src/main.rs`）：进程层进入 `platform`：`shell_command`（Unix `/bin/sh -c`，Windows `cmd.exe /C`）、`interactive_shell`、`own_group`（Unix `process_group(0)`，Windows `CREATE_NEW_PROCESS_GROUP`）、`Group`（Unix 整组 `SIGKILL`，Windows 空守卫，靠 `kill_on_drop`）、`kill`（Windows 走 `taskkill /PID /F`）、`terminate`（Unix SIGTERM，Windows 永不触发）、`keep_basics`（仅 Windows 编译，在 `env_clear` 后保留 `SYSTEMROOT`、`COMSPEC`、`PATHEXT`、`PATH`、`TEMP`、`TMP`）；`/editor` `/terminal` 的 Unix 前台逻辑原样搬入，Windows 直接 `spawn` 并等待；`/copy` 按平台选择程序（macOS `pbcopy`，Linux `wl-copy`、`xclip`、`xsel`，Windows `clip.exe`）；配置与数据目录在 Windows 为 `%APPDATA%\lyon-rust` 与 `%LOCALAPPDATA%\lyon-rust`；`-p` 与实时会话的终止信号经 `platform::terminate`。新增 `platform::tests` 4 项：`shell_command_runs_through_the_shell`、`interactive_shell_names_a_program`、`a_group_ends_the_whole_tree`、`kill_ends_a_stuck_program`。Linux 行为变化：`TMPDIR` 的最后一级现在也 `NOFOLLOW`，硬链接的编辑器临时文件读作「没有留下文件」。验收时发现 `/plugins` 的子进程在 Windows 上缺少 `keep_basics`，交 U5。
- U5：`Cargo.toml`、`Cargo.lock` 的 `lyon-rust` 版本行、`src/terminal.rs` 的测试字面量、`tests/connect.py`、`tests/slash.py` 改为 0.9.0；`src/commands.rs` 的 `/plugins` 在 `spawn` 前加 `#[cfg(windows)] crate::platform::keep_basics(&mut command)`；README 与本文件按代码现状改写。

## 0.9.0 最终结果（Linux，2026-12-16）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test --locked` | 252 个单元测试、10 个集成测试（`assistant` 6、`chat` 1、`replay` 1、`terminal` 2），共 262 项通过，0 失败、0 忽略。按名称比对，修改前的 252 项中 251 项保留，新增 11 项：`engine` 1 项、`platform` 4 项、`store` 1 项、`terminal` 4 项、`tools` 1 项；`terminal::tests::approval_question_only_takes_y_a_n_and_esc` 由 `approval_question_takes_arrows_enter_and_every_shortcut_on_any_page` 取代。验收期间完整运行四次（依次在修复轮 A 之后、修复轮 B 之后、热日志修复之后、修复轮 C 之后）：第一次 250/251（下文的 `discovery_times_out…` 偶发），第二次单元 251 通过、集成 5/6（下文的热日志问题，已修复），第三次 262/262，第四次在最终树上 262/262。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.9.0`。`Cargo.toml` 把 `crossterm`、`rustix`、`libc` 移到 `[target.'cfg(unix)'.dependencies]`，Windows 只保留 `crossterm`（`osc52`），没有新增 crate；`Cargo.lock` 只改 `lyon-rust` 的版本行（`git diff --stat` 为 1 行）。 |
| 发布版 Python 脚本 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users` 共 12 套对最终发布二进制（默认 `TMPDIR`，`delegation`、`workspaces`、`users` 带 `2000`）全部通过，退出码均为 0。 |
| `python3 -I tests/bench.py target/release/lyon-rust` | 退出码 0，见下表。 |
| `cargo check --target x86_64-pc-windows-gnu` | 0 错误、0 警告（`--message-format=short`，`src/` 下没有 error/warning 行）。只做编译检查（本机 `rustup` 目标加 mingw-w64），Windows 上没有运行。 |
| `cargo check --target x86_64-apple-darwin --all-targets` | 0 错误、0 警告。只做编译检查：`ring` 的 C 代码经 `/tmp/opencode/zig-cc.sh`（zig 0.13 的 `cc` 代替 macOS 工具链，去掉 `-arch`、`-mmacosx-version-min`）编译，macOS 上没有运行。 |
| `.github/workflows/release.yml` | Python `yaml` 解析通过：`push` tag `v*` 与 `workflow_dispatch` 触发，矩阵 4 个资产（`lyon-linux-x86_64`、`lyon-macos-arm64`、`lyon-macos-x86_64` 为 tar.gz，`lyon-windows-x86_64` 为 zip、内含 `lyon.exe`），各资产的 `.sha256` 合并为 `SHA256SUMS` 一并发布；tag 构建先核对二进制 `--version` 与 tag 一致。没有在 GitHub 上运行。 |

| 指标 | 中位数 | 样本 |
|---|---|---|
| 冷启动 Alternate (ms) | 2.2 | 5 |
| 冷启动 Inline (ms) | 2.1 | 5 |
| 1000 条历史恢复 (ms) | 6.4 | 5 |
| 峰值 RSS (MiB) | 10.8 | 5 |
| 首个流式 token (ms) | 16.8 | 5 |

冷启动 Alternate 的首个样本 17.0 ms 是构建后第一次运行，其余 4 个样本在 2.1 到 2.3 ms 之间。发布文件 `target/release/lyon-rust`（9 884 040 字节）的 SHA-256 为 `072bb8c871e9a5baae8df5dc47273abfe777e661f761acf5a2b2d8f560a5eea5`（`target/sha256-0.9.0.txt`）。上表的 `cargo test --locked` 在默认 `TMPDIR`（`/tmp`，位于任何 Git 仓库之外）下运行。README 验证块原有的一行 `export TMPDIR="$PWD/target"`（0.6.0 起就有）已删除：按它把临时目录指进本仓库后，`commands::tests::worktrees_list_reports_every_block_and_add_keeps_the_directory` 失败并返回 `请先用 /cd 切换到 Git 仓库根目录`（该测试来自 0.8.0，本次未改动：它在临时目录下造一个「不是仓库」的目录，而 `target/` 仍在 lyon-rust 仓库内，`git rev-parse --show-toplevel` 成功），`tests/slash.py` 的 4 个场景也全部失败（「仓库外 `/worktrees`」用例）；两者在默认 `TMPDIR` 下都通过，换成了一行说明注释。基线里已记录的 `model::tests::discovery_times_out_while_waiting_for_the_body` 在全量并行下偶发失败一次（夹具线程的 `read` 被 `EINTR` 打断后 `unwrap`），单独运行 3 次通过（`target/flaky-solo-090.log`），`src/model.rs` 未改动。

### 评审与修复

- 修复轮 A（协调者）：`ask_question` 在 `--mode plan` 下同样提供（需求只排除 `-p`、`--batch`、集群与子任务；计划模式保留只读工具，提问没有副作用），引擎测试改为计划模式下广告、提问到达显示、回复进入工具结果；README 补充一句。README 验证块删除 `export TMPDIR="$PWD/target"`（见上）。
- 独立评审：`pstack-reviewer`（`独立评审模型`，只读）审查全部未提交改动（19 个已修改文件加未跟踪的 `src/platform.rs`、`.github/workflows/release.yml`），6 条发现，5 条采纳并在修复轮 B 落地：（1）Windows 上 `shell` 工具先 `keep_basics` 后 `env_clear`，保留的变量又被清掉，调用顺序改为与钩子、MCP、`/plugins` 一致；（2）当时的门禁日志不支持「0 失败」——最终树上重跑全量验收，本文件的数字、bench 与 SHA-256 全部来自这次日志；（3）`ask_question` 的问题与选项经 `shield` 按关键字整体遮盖（含「密码」「token」「cookie」等词的整句变成 `[redacted]`，模型也收到 `[redacted]`），改为 `progress::safe_text`：去掉控制字符、脱敏当前密钥、措辞保留、不截断（修复轮 B 时还保留了凭据形状的脱敏，复审后去掉，见下文「复审」），转录里的工具标题维持原有策略；（4）Windows 的 `on_path` 按 `PATHEXT` 补扩展名；（5）README 的 Windows 文件安全描述补上「中间各级先按路径检查再使用」；（6）`release.yml` 未发现缺陷。评审同时确认：Unix 安全底线不变（同一批 rustix 调用搬入 `platform`，`walk` 与 0.8.0 相同）、提问的生命周期与 Ctrl+C 路径、`Cargo.lock` 只改版本行。
- 注释审查：`comment-sicko`（`独立评审模型`，只读）审查新增的约 6000 行代码 diff，列出 297 行注释的删除清单与 10 个重构标记（计数与处置记在 `target/comment-pass-090.txt`）。删除清单整体驳回：协调者逐行读过全部新增注释（同一 diff 复核为 296 行含注释的 Rust 新增行：190 行 `///`、104 行 `//`、2 行行尾注释），都是本仓库原有风格的描述性文档与测试分节注释，没有叙述改动、为变通辩解或「不要删除」类的内容。接受 6 个重构：`Dir::open_file` 的裸字符串 `"refusing non-regular or hardlinked file"` 改为类型化的 `Refusal::Irregular`（生产代码里 5 处 `contains("non-regular")`/`contains("hardlinked")` 文本匹配删除，`tools.rs` 测试里对消息文本的 4 处断言保留，消息不变）；`store::initialize` 的「仅当目标不存在时发布」下沉为 `platform::publish_new`，`store.rs` 不再直接用 `rustix`；`Exited::Stopped` 改为 `#[cfg(unix)]`；`keep_basics` 改为 `#[cfg(windows)]`（`/plugins` 的调用点同步）；`Dir::open_absolute` 的文档改准确（Unix 下中间的链接按设计跟随，只有最后一级拒绝）；Win32 常量用 SDK 名字。驳回 4 个（提问弹窗字段改结构体、`EditorFile` 写入挪进方法、`write` 改名、`below()` 的 `:` 检查抽谓词：沿用的是 0.8.0 已有形态）。
- 热日志（0.8.0 遗留，第二次全量验收时暴露）：集成测试 `live_progress_and_structured_output` 失败一次，`Lyon: attempt to write a readonly database`。复现：`tests/progress.py` 结束时 `tmux kill-server`，tmux 里的 Lyon 正在写库，SIGHUP 的默认动作直接终止进程，留下 `store.db-journal`；下一次启动时 `Store::open` 先以只读连接探测 schema，只读连接面对热日志第一次读就返回 `SQLITE_READONLY_ROLLBACK`（扩展码 776，用 Python 验证），且不清日志，于是此后每次启动都同样失败，直到别的程序以读写方式打开一次（用修复前的发布二进制按此配方确定性复现）。修复（`src/store.rs`，约 20 行）：探测抽成 `checked(&Connection)`，仅当错误是 776 时以读写方式额外打开一次并读取（SQLite 自己回滚热日志），再检查一次，之后流程不变；健康的库与没有热日志的外来文件走的路径不变（只读校验先于任何写）。有意接受的窄化：路径上若是别的程序留下的、带热日志的库，SQLite 会先回滚它再被校验拒绝，与那个程序自己下次打开时相同——只读连接面对热日志读不出任何信息，无法先区分（复审备注 N1）。新增 `store::tests::a_hot_journal_left_by_a_crashed_writer_is_rolled_back_on_open`（子进程写 2 MB 后 `abort`，断言库能打开、崩溃事务已回滚、日志文件已删除）。修复后的发布二进制按同一配方启动正常。
- 复审：`pstack-reviewer`（同一模型，只读）对修复轮 B 与热日志修复的增量（`/tmp/opencode/p090/roundB.diff`）逐项确认：每项修复达到声称的效果，`Refusal::Irregular` 在原 5 处文本匹配的位置分类与之前相同、两个平台分支都编译，环境变量顺序、`on_path`、`safe_text` 与 VALIDATION 的数字均与日志一致，没有发现回归与阻塞缺陷；4 条备注的处置：（N1）热日志恢复在 776 下先写后校验——有意接受并写明（见上）；（N2）`safe_text` 沿用的 `redact_shapes` 把 32 位以上的十六进制或混合大小写数字串（如 40 位提交 SHA）显示为 `[redacted]`，弹窗里两行无法区分，终端返回给模型的也是 `[redacted]`——采纳，修复轮 C：`safe_text` 只去掉控制字符并脱敏当前密钥，其余按模型原话显示（`redact_shapes` 原本只用于抓取的网页与 URL 这类外部文本，且在进入模型之前就已应用；其他工具结果返回模型时本来就只脱敏当前密钥；模型回显密钥时整轮在更早一层被拒绝），引擎测试改为断言带 40 位 SHA 的选项原样到达显示、问题折叠为一行，`cargo fmt`/`clippy` 通过，全量验收第四次运行见上表；（N3）不再截断——接受，超长问题在备用屏幕分页、`NO_COLOR`/Inline 下整段打印，记入已知限制；（N4）四项数字没有可读的日志文件——补写证据文件：`target/sha256-0.9.0.txt`、`target/win-all-targets-090.log`、`target/flaky-solo-090.log`、`target/comment-pass-090.txt`。

### 行为变化与已知限制

- 审批：旧的「只按 `y`/`a`/`n` 作答、翻到末页才能允许」已由列表取代；`y`/`a`/`n` 仍作为快捷键在任意一页生效，PgUp/PgDn 只翻页。
- `ask_question`：实时会话新增内置工具（`--mode plan` 同样提供），`-p`、`--batch`、集群与子任务不提供；Esc 取消时模型收到 `user cancelled question`。问题与选项去掉控制字符、折叠换行、只脱敏当前密钥（模型回显密钥时整轮在更早一层就被拒绝），其余按模型原话显示、不截断——包括提交 SHA 这类长十六进制串，用户能读懂，模型拿回的就是所选的选项；超长问题在备用屏幕分页，`NO_COLOR`/Inline 下整段打印。转录里的 `Ask …`/`Answered …` 标题沿用所有工具标题的关键字遮盖策略。
- 崩溃在写事务中留下的热日志现在由下一次启动回滚：原先 `Store::open` 的只读探测遇到热日志即失败（`attempt to write a readonly database`），并且每次启动都如此，直到别的程序以读写方式打开该文件；现在仅在该错误下以读写方式额外打开一次让 SQLite 回滚，再照常校验；路径上若是别的程序留下的带热日志的库，它会先被回滚（与该程序自己下次打开时相同）再被拒绝（0.8.0 遗留问题，见「评审与修复」）。
- `list_dir` 在可读但不可搜索（无 `+x`）的目录上现在失败并返回 `EACCES`：原先经 `/proc` 的列目录不需要 `+x`，`read_file`、`find_files`、`grep_search` 一直需要。
- 会话库目录本身不能再是符号链接（以 `NOFOLLOW` 打开）；`pinned.json` 若是硬链接，读作「没有置顶」。
- Windows 运行行为未实测，已知限制：没有进程组，只能结束直接子进程，不能结束整棵进程树；`/editor` `/terminal` 没有作业控制；`cmd.exe` 的引号规则；对目录句柄的 `LockFileEx` 未验证；OneDrive 占位文件带 reparse 属性，会被拒绝；中间各级是先按路径检查再使用。`/editor` 的后备编辑器查找按 `PATHEXT` 补扩展名（`nano` 即 `nano.exe` 或 `nano.cmd`），同样只做了编译检查。测试代码没有在 Windows 目标上编译：`cargo check --target x86_64-pc-windows-gnu --all-targets` 有 36 个错误（`target/win-all-targets-090.log`），全部来自早于 0.9.0 的测试用到的 Unix 专有 API（`std::os::unix`、`rustix`、`from_mode`），本次未把它列为门禁。
- macOS 运行行为未实测；`tests/mcp.py` 与 `tests/bench.py` 读取 `/proc`，只能在 Linux 上运行；钩子的 Python 套件启动 `/bin/sh`。

## 0.8.0 验收方法

0.8.0 在 0.7.0 之后尚未提交的工作区（`/plugins`、`/project`、`/debug`、`/variants`、`/open`、`title:` 检索，修改前 208 个单元测试与 10 个集成测试全部通过）之上直接修改，不使用 git worktree：所有单元都要写 `src/terminal.rs` 与 `src/commands.rs`，拆到独立工作树会丢失未提交的前置工作。三个执行单元串行落地，每个单元结束后协调者先重跑 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` 与 `cargo test --locked` 并阅读新代码，再启动下一个单元：U1 版本号、空会话软提示、别名、命令解析器与自定义命令、`/reload`；U2 `pinned.json` 与 `/pin` `/unpin`、`/editor` 与 `/terminal` 的挂起与恢复、`/worktrees`；U3 `/init` `/handoff` `/boost` `/schedule`。全部测试使用临时目录、回环 HTTP 服务与随机测试密钥，不读写 `~/.config/lyon-rust` 与 `~/.local/share/lyon-rust`。没有提交或推送。

- `src/commands_catalog.rs`（新模块）：`parse` 取 `description` frontmatter，否则取正文第一行，正文中的 `$ARGUMENTS` 替换两次；全局与项目命令按名称合并，项目同名覆盖全局，符号链接、目录、非 UTF-8、超过 16 KiB 和名称不合法的文件跳过；`suggest` 先按编辑距离、再按前缀、最后按名称排序；未知名称给出最近的几个，没有相近名称时只指向 `/help`。
- `src/terminal.rs`：`resolve` 依次回答内置命令、自定义命令、技能目录名；`/skill` `/agent` `/hook` `/worktree` 解析为对应命令；空会话下 `/usage` `/stats` `/cost` `/context` `/tasks` 与需要会话的命令都输出暗灰色 `· ` 行，不创建会话、不显示 `✗`；`/` 菜单在内置命令之后列出自定义命令并补全；`/reload` 报告重读的数量并在重读后按名称保留当前 Agent；`/resume` 选择器给置顶会话加 `📌` 且仍能按标题检索；编辑器退出后草稿跟随编辑结果、临时文件被删除；编辑器文件 `0600`、预填草稿、按文件名读回；`$VISUAL`、`$EDITOR`、`PATH` 的解析顺序；子进程在自己的进程组里取得前台，被 Ctrl-Z 挂起的子进程被结束并回收；`/boost` 不带任务给出用法、带任务时排队 `Job::Boost` 且会话引擎的 effort 不变，请求带 `reasoning_effort: high`，当前 Agent 自己声明 effort 时追加一行说明；编辑器以 0 退出却没有留下文件时草稿不变，空文件仍清空草稿；`title:` 检索对置顶且非当前的会话同样去掉 `📌`。
- `src/commands.rs`：未知命令经 `execute` 也得到软回复；`/worktrees list` 解析 `--porcelain` 的每个块，`add` 保持会话目录不变；分支名先于任何 git 调用检查；`hardened_git` 清空环境并限制输出，`/diff` 只从安全仓库的主工作树读取；stderr 摘要保留前 4 KiB 并排空其余部分；`/pin` `/unpin` 作用于当前或指定会话；`/handoff` 的路径限制在工作目录内；`/init` `/handoff` `/boost` 的提示词点名各自的目标；`parse_delay` 接受秒与整分钟并检查范围；`/schedule` 参数安排、列出、取消；定时器到点只触发一次，`Drop` 中止全部定时器；`/schedule list` 按截止时间排序、取消一次生效、编号不复用；`/reload` 读取 Agent 列表失败时 hooks 与 Agent 都保持原值；本地配置含过滤器的仓库拒绝 `/worktrees add` 且不留下目录；`/diff`、`/review` 与内部的 git 读取在链接工作树给出指向主工作树的提示，在非仓库目录仍是原来的 `/cd` 提示。
- `src/store.rs`：`pinned.json` 缺失、为符号链接或不合法时读作空集，植入的链接不被跟随且下一次写入替换链接本身而不采纳它指向的内容；写入经目录 fd 原子替换为 `0600`，不留临时文件，重复置顶不写；`list()` 在置顶与未置顶两组内各自保持 `updated DESC, id DESC`。
- `tests/slash.py` 在四组 tmux 场景（备用屏幕与 inline，各含预览与实时）里新增：未知命令的最近名称提示与只指向 `/help` 的提示；`/hook` 别名在菜单里紧邻 `/hooks` 且 Enter 运行 `/hooks`；仓库外 `/worktrees` 的提示；`/pin` 后 `/resume` 与 `/sessions` 带 `📌`、`/pin` 未知 ID、`/unpin` 后恢复；`/worktrees` 列出当前工作树（比较时忽略空白，根路径过长时该行会在窗格宽度处折行）、拒绝非法分支名、`add` 后会话目录不变且 `/pwd` 仍为根目录、列出两个工作树；`/reload` 报告重读结果；`/` 菜单列出自定义命令及其说明；自定义命令与 `/<技能目录名>` 不带参数只填草稿、带参数发送展开或拼装后的内容；`/help /` 在 30 行的窗口里列出全部命令；`/schedule 2 …` 到点后请求的最后一条消息就是提示词并打印 `定时任务 #1 触发`，`/schedule 60 x` 后 `list` 显示 `#2`、`cancel 2` 后 3 秒内没有该请求；`/boost` 的请求带 `reasoning_effort: "high"` 与 `严格验证`，随后的普通请求不带 `high`；`/handoff ../x` 被拒绝且不发送；`$EDITOR` 指向不存在的程序时（同一 tmux 服务器上的第二个 Lyon 会话，只在两组实时场景运行），`/editor` 打印红色的 `无法启动编辑器`，随后 `/pwd` 仍能回答，证明前台已经收回、进程没有被 SIGTTOU 停住，整个过程不发送请求、不创建会话。`tests/connect.py` 只改版本号。

## 0.8.0 最终结果（Linux，2026-12-16）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test --locked` | 242 个单元测试、10 个集成测试，共 252 项通过，0 失败、0 忽略，连续两次全量运行都通过。修改前的 208 + 10 = 218 项全部保留，新增 34 个单元测试：`commands_catalog` 5 项、`commands` 16 项、`terminal` 12 项、`store` 1 项。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.8.0`。`Cargo.toml` 新增直接依赖 `libc = "0.2"`（锁定文件里原已是 0.2.191 的传递依赖，用于 `SIGTTOU`/`SIGTTIN` 的信号处置与 `tcsetpgrp`），其余依赖不变。 |
| 发布版 Python 脚本 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users` 共 12 套对最终发布二进制（默认 `TMPDIR`）全部通过；修复轮之后 `slash` 另在 `TMPDIR=/tmp/opencode/fix1/tmp` 下通过一次（长路径让 `/worktrees` 的行在 65 列窗格处折行，该断言已改为忽略空白比较），`slash` 在修复前后各通过四次全量运行，`terminal` 三次。 |
| `python3 -I tests/bench.py target/release/lyon-rust` | 退出码 0，见下表。 |

| 指标 | 中位数 | 样本 |
|---|---|---|
| 冷启动 Alternate (ms) | 2.1 | 5 |
| 冷启动 Inline (ms) | 2.0 | 5 |
| 1000 条历史恢复 (ms) | 6.1 | 5 |
| 峰值 RSS (MiB) | 10.6 | 5 |
| 首个流式 token (ms) | 14.2 | 5 |

发布文件 `target/release/lyon-rust` 的 SHA-256 为 `cb95f3af420f411eca5c39c47ab611a0a4d5315cf0e0466bbbd4f5eb1ed397fe`。另在 tmux 里用最终二进制连续三次触发 `$EDITOR` 不存在的 `/editor`：每次都打印 `无法启动编辑器`，进程没有被停住，也没有留下 `<defunct>` 子进程。

## 0.8.0 独立审查

`pstack-reviewer`（`独立评审模型`，只读）审查了相对 HEAD `c9bd44e` 的全部未提交改动，含未跟踪的 `src/commands_catalog.rs` 与 `docs/`，并逐条核对不变量：inline 路径没有 DECSTBM，`\x1b[r` 只出现在 Alternate 分支，`draw_input_row_inline`、`reserve_prompt`、`Screen::save`/`restore` 没有改动；`pinned.json` 经 `openat` 加 `NOFOLLOW` 读取、64 KiB 上限、`renameat` 覆盖原名；git 子进程 `env_clear` 并固定 `GIT_CONFIG_NOSYSTEM`、`GIT_CONFIG_GLOBAL=/dev/null`、`core.hooksPath=/dev/null`；没有命令打印文件内容、密钥或环境变量；自定义命令、技能和编辑器返回都不自动发送，定时任务只经 `enqueue` 排队；`Schedule` 的 `Drop` 中止全部定时器，编号单调递增，`event::poll` 以最近的截止时间为上限；引擎重建保留授权、用量与当前 Agent；`COMMANDS` 既有行的顺序与 `/help` 的前 17 条不变。审查没有阻断项，一处应修，四处小修，全部已处理：

| 发现 | 级别 | 处理 |
|---|---|---|
| `foreground()` 在 `spawn` 成功之后才构造归还前台的守卫，而 `pre_exec` 在 exec 之前就已把前台交给子进程组：`$EDITOR` 指向不存在的程序时 `spawn` 返回错误，守卫不存在，SIGTTOU 恢复默认后 `suspend` 返回路径上的 `tcsetattr` 把 Lyon 自己停住 | 应修 | 守卫改在 `spawn` 之前构造（归还给父进程自己的进程组总是合法，仍声明在 `Ignored` 之后以保证先析构）。`tests/slash.py` 新增 `EDITOR=/nonexistent/lyon-editor` 的第二个 tmux 会话：`/editor` 打印 `✗` 后 `/pwd` 仍能回答，证明进程没有被停住。把守卫移回 `spawn` 之后重跑，该用例在两组实时场景下失败；在带作业控制的交互式 bash 里前台运行时，未修复的进程状态为 `T`（被停住），修复后为 `S`。 |
| 子进程继承父进程守卫设置的 `SIGTTIN=SIG_IGN`，`pre_exec` 只复位 SIGTTOU，注释里「首次 read 会被停住」不成立，用户的 shell 和编辑器带着非标准处置运行 | 小修 | `pre_exec` 同时把 `SIGTTIN` 复位为 `SIG_DFL`。无 tty 的单元测试覆盖不到，由 `tests/slash.py` 的 `/editor` 与 `/terminal` 场景在真实 pty 下运行。 |
| `EditorFile::create` 的 `write_all` 失败时 `Self` 尚未构造，`Drop` 不会删除临时文件 | 小修 | 先构造 `Self` 再写入。写入失败无法在测试里稳定制造，未加测试。 |
| `worktree_add` 在 `config_is_safe` 之前就 `create_dir_all`，仓库配置被拒绝时留下空目录 | 小修 | `config_is_safe` 提前到创建任何目录之前；测试补「含过滤器的仓库拒绝 `add b1 nested/subdir` 且 `nested` 不存在」（只写 `add b1 subdir` 时旧代码也不会留下目录，因为它只创建显式路径的父目录）。 |
| `/reload` 先替换 hooks 与 Agent，之后 `agent_list` 或 `profiles::choices` 出错时界面显示 `✗` 但新旧配置各一半 | 小修 | `terminal::reload` 先读取模型数，`commands::reload` 先读取 Agent 列表，全部成功后才替换。`Hooks::load` 出错保留旧值的既有用例继续通过。 |
| 编辑器以 0 退出却没有留下文件时，草稿被清空并提示「已载入编辑内容」 | 小修 | `read` 区分「没有文件」与「空文件」：没有文件时草稿不变并提示 `编辑器没有留下文件；草稿未改动。`，空文件仍按用户清空处理。 |
| `Picker::matches` 的 `strip_suffix(" · 当前")` 回退到带 `📌 ` 的完整标签 | 小修 | 链到已去掉前缀的切片。 |
| `EditorFile::path()` 原样拼接 `TMPDIR`，相对的 `TMPDIR` 与 `editor.current_dir(root)` 一起使用时编辑器打开的是项目里的另一个文件 | 小修 | `create` 对临时目录取绝对路径；测试断言 `path()` 是绝对路径。 |
| `/boost` 在声明了 `effort` 的自定义 Agent 下发送的是 Agent 的 effort，与帮助文字「以 high 推理强度执行一次任务」不符 | 小修 | 引擎规则不变（Agent 的 effort 是用户的配置），排队成功后追加暗灰色提示 `当前 Agent 固定 effort <x>，本次推进按 <x> 运行。`。 |
| `/handoff` 的目标文件会提交进仓库，提示词缺少凭据约束；`/init` 缺少「不确定处标注」 | 小修 | `handoff_prompt` 增加「不要把密钥、令牌、密码等凭据写进记录」，`init_prompt` 增加「无法确认的内容写「未确认」」。 |
| `/worktrees add` 把用户引到链接工作树后，`/diff` 仍说「请先用 /cd 切换到 Git 仓库根目录」 | 小修 | `.git` 是文件时改为「链接工作树中不读取差异，请 /cd 到主工作树根目录（/worktrees list 查看）」；不是仓库根目录的提示不变。 |

未改动的备注：`/pin <ID>` 与 `/resume <id>` 一样只接受完整 id（选择器只显示前 8 个字符，`/list` 显示完整 id）；`suspend` 返回路径上 stdout 已损坏时直接返回；`/handoff .git/...` 是用户显式指定的路径，写入仍经审批；`git()` 重复调用一次 `at_main_worktree` 只多一次 `symlink_metadata`；`schedule_fires_once_on_its_timer_and_drop_aborts_the_timers` 经私有字段取 `abort_handle` 观测 `Drop`，因为接收端随 `Schedule` 一起销毁，公开接口无法观测。

复审（同一 `pstack-reviewer`，只读）逐项确认 11 处修复正确且完整、没有引入回归：`Foreground` 在 fork 失败、exec 失败、正常退出、被信号结束、被停住与 `waitpid` 出错每条路径上都先于 `Ignored` 析构，成功路径的行为不变；`SIGTTIN` 复位后后台子进程的首次 read 以 SIGTTIN 停住并由父进程结束回收，`waitpid` 没有 `NOHANG`、代码库没有忽略 `SIGCHLD`，没有忙等或挂起的路径；`/reload` 在每条出错路径上 settings、engine 与 catalog 都与之前一致，`agent_list` 不依赖 hooks；`/worktrees list|add` 仍接受 `.git` 文件，不受新的 `/diff` 提示影响。复审指出一处可收紧的地方并已处理：`EditorFile::create` 改为先 `openat` 再构造守卫，`openat` 失败时不会对不属于本进程的名字调用 `unlinkat`。复审列出的测试缺口与不补的理由：`write_all` 失败路径需要 ENOSPC；`Left::Nothing` 只对已删除文件与符号链接练习；A1 的真实序列只在 `tests/slash.py` 的两组实时场景里运行（`cargo test` 没有 tty，`had_foreground` 为假）；终端层 `reload()` 的出错路径没有不依赖环境变量的注入点。

基线用例 `model::tests::discovery_times_out_while_waiting_for_the_body`（`src/model.rs`，本批次未改动其产品代码）在共享机器的负载下偶发失败：242 个测试并行时，服务线程的 14 秒读超时先于被延迟调度的客户端关闭，`read` 超时使线程 panic。处理只改测试：读超时改为 30 秒，耗时窗口改为 9 到 30 秒；错误文本 `model list timeout (10s)` 的断言不变，等待仍钉在客户端自己的 10 秒超时上，客户端若不再超时该断言照样失败。

## 历史记录：Lyon 0.7.0

### 0.7.0 验收方法

`target/before070/` 是修改前主工作区的快照（`src/`、`tests/`、`Cargo.toml`、`Cargo.lock`、README、VALIDATION），`target/baseline070.log` 记录合并前工作区的 171 个单元测试和 10 个集成测试，`target/change070.diff` 是快照与当前工作区在 0.7.0 范围内的差异，`target/retest070.log` 是主工作区的最终验收输出。七项功能在两个隔离的 git worktree 中分别实现（引擎侧：多根目录、自定义 Agent、钩子、`/open`；终端侧：Shift+Tab、速查、思考折行、`/copy`、`/title`），再用 `git merge-file` 以快照为基线三方合并到主工作区；`connect()`、`/cd` 和 `/agents` 重建引擎处的冲突手工合并，三处都保留 `inherit_usage`。合并后 `draw_input_row_inline`、`reserve_prompt` 与快照逐字节一致，没有改动 inline 原生滚动的任何状态。没有提交或推送。全部测试使用回环 HTTP 服务、临时目录和随机测试密钥，不调用真实供应商账号，不读写 `~/.config/lyon-rust` 与 `~/.local/share/lyon-rust`。

- `src/tools.rs`：附加目录通过 `@别名/相对路径`、`@别名` 和绝对路径读取、列目录、grep、写入和编辑；`@别名/../x`、`@未知/x`、主目录内的绝对路径、附加目录之外的绝对路径、符号链接、硬链接和指向目录的符号链接都被拒绝，外部文件原样未动；`find_files` 与 `@` 补全仍只覆盖主目录；只读引擎对附加目录拒绝写入。`with_dir` 拒绝符号链接、普通文件、不存在的路径、重复目录（含 `x/./same` 写法）和别名冲突。
- `src/agents.rs`：frontmatter 解析覆盖 CRLF、引号、空值、正文中的 `---` 和 64 字符名；未知键、非法 effort、数字或横线开头、含空格、斜杠、点或非 ASCII 的名称、超过 64 字符都使文件被跳过。`load` 按名称排序合并全局与项目目录，项目同名覆盖全局；`.txt`、未知键、超过 16 KiB、非 UTF-8、符号链接和目录都被跳过，符号链接目录整体为空。
- `src/hooks.rs`：解析接受两个可选列表，拒绝非 JSON、非对象顶层、未知键、超过 32 条、未知字段、空或含控制字符的 tool 与 command、超过 4096 字节的 command 和 64 字节的 tool。加载只接受单链接常规文件：符号链接、硬链接、目录、超过 64 KiB 和相对路径被拒绝，符号链接目录与符号链接文件区分开。`run` 返回首个失败的钩子，无法启动的钩子按拒绝处理（`could not start`），stderr 摘要截到 200 字符，超过上限的 stderr 回退为退出码，当前密钥在 stderr 摘要和 stdin 中替换为 `[redacted]`；钩子环境只有 `PATH`、`LYON_HOOK_EVENT`、`LYON_HOOK_TOOL`；`sleep 30` 的钩子在 5 秒超时后返回 `timed out after 5s`，6 秒后它的后台任务不再出现。
- `src/engine.rs`：`pre_tool` 钩子非零退出时 `shell` 不执行、不弹审批，模型收到 `pre_tool hook blocked shell: …`，本轮继续，`post_tool` 只在工具实际执行后运行；自定义 Agent 的描述与提示追加在系统消息末尾，`reasoning_effort` 取 Agent 的 effort，关闭后恢复会话默认，Agent 未声明 effort 时继承会话设置；委派的子任务既不带 Agent 的提示也不带它的 effort，`/btw` 两者都带；`/open` 的记录按会话去重排序，失败的读取不记录，子任务的读取计入父会话。
- `src/commands.rs`：`/add-dir` 列表、追加与拒绝，忙时仍可追加，`/cd` 切换后保留附加目录，未启用 `--allow-read` 时拒绝；`/hooks` 列表；`/open` 无会话、无记录和去重排序三种输出；`/agents` 列出全局与项目 Agent、项目覆盖同名全局 Agent、切换与关闭。测试注入全局目录，不读取真实配置目录。
- `src/terminal.rs`：Shift+Tab 只在实时会话且没有菜单或审批时循环 `auto → accept-edits → plan`；`?` 只在空草稿时打开速查且不进入草稿，Alt+? 与 Ctrl+? 不是快捷键，有草稿时是普通字符；速查每行以暗灰色 `· ` 输出。思考文本在宽度 20 时 16 个单元格恰好填满首行，后续分片续写未关闭的行，续行带 `  │ ` 前缀，CJK 占两格且不拆字；宽度 6 到 40 下混合 ASCII、CJK、emoji 和空行的每一行都不超过宽度并以 `  │ ` 开头。`/copy` 的 N 拒绝 `0`、`x`、`-1`、`1.5` 和溢出，`nth_reply` 跳过空回复、无 content 的消息和 tool 消息；本地剪贴板依次尝试各程序，一个失败后用下一个，70 KiB 写入不读 stdin 的程序在 3 秒内放弃并杀死进程，接收后继续运行的程序保持存活。`/title` 默认不输出，开启后状态变化才写 OSC 0，`\x07`、`\x1b`、换行和制表符不能伪造序列，标题不经过 `Screen` 的行与光标计数。
- `tests/slash.py` 在四组 tmux 场景（备用屏幕与 inline，各含预览与实时）里都把 `/` 翻到末页，确认 `/hooks`、`/open`、`/title` 在列，`/co` 过滤仍为 4 条，`/help /` 列出 `/add-dir`、`/hooks`、`/open`、`/title`。实时场景依次验证 Shift+Tab 三次切换各自打印 `已切换模式：accept-edits`、`plan`、`auto` 且状态栏同步，空草稿 `?` 打印含 Shift+Tab、Ctrl+R、PgUp/PgDn、Ctrl+C、F6 的速查而草稿仍为空，裸 `/title` 报告 off，`/title on` 后 tmux `pane_title` 变为 `Lyon · …` 而 `/title off` 清除，`/copy 2` 超出回复数、`/copy x` 给出用法、`/copy` 成功，之后 `-l ab?` 把 `?` 当普通字符。`tests/hooks.py` 对发布二进制检查 `--add-dir` 别名与绝对前缀可读、`..` 与符号链接拒绝，`pre_tool` 阻塞 `shell` 且钩子环境干净、`post_tool` 跟随实际执行的工具、符号链接 `hooks.json` 使启动失败，以及 `--agent` 的提示与 effort、项目覆盖同名全局 Agent、未知 Agent 与未知模型拒绝。`tests/progress.py` 的 `/copy` 断言按本机是否存在剪贴板程序接受两种提示。`tests/mcp.py` 的 `dead()` 把读取 `/proc/<pid>/status` 时的 `ESRCH` 也视为进程已消失：复验时它在进程被回收的瞬间偶发一次 `ProcessLookupError`。

### 0.7.0 最终结果（Linux，2026-12-15）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test --locked` | 193 个单元测试、10 个集成测试，共 203 项通过，0 失败、0 忽略。按名称比对，合并前工作区的 181 项全部保留，新增 22 项：`tools` 2 项、`agents` 3 项、`hooks` 7 项、`engine` 3 项、`commands` 1 项、`terminal` 6 项。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.7.0`。未新增依赖，`Cargo.toml` 与 `Cargo.lock` 除版本号外与快照相同。 |
| 发布版 Python 脚本 | `slash`、`terminal`、`assistant`、`context`、`mcp`、`hooks`（新增）、`live`、`connect`、`progress`、`delegation`、`workspaces`、`users` 共 12 套对 0.7.0 发布二进制全部通过；`live` 连续 4 次、`slash` 连续 3 次、`terminal`、`progress` 与 `hooks` 各连续 2 次通过。 |
| `python3 -I tests/bench.py target/release/lyon-rust` | 退出码 0，连续 3 次，约 0.4 秒，见下表。 |

| 指标 | 中位数 | 样本 |
|---|---|---|
| 冷启动 Alternate (ms) | 2.0 | 5 |
| 冷启动 Inline (ms) | 1.9 | 5 |
| 1000 条历史恢复 (ms) | 5.7 | 5 |
| 峰值 RSS (MiB) | 10.3 | 5 |
| 首个流式 token (ms) | 14.4 | 5 |

发布文件 `target/release/lyon-rust` 的 SHA-256 为 `cf8316463cbcd656fc3dd60483c7f7af52f09da41a751927c6af5458348dfa55`。

### 0.7.0 独立审查

`pstack-reviewer` 对 `target/change070.diff`（`target/before070/` 与当前工作区在 0.7.0 范围内的差异，含未跟踪的 `src/hooks.rs`、`src/agents.rs`、`tests/hooks.py`）做只读静态审查，并逐条核对七项不变量：附加目录与所有文件工具路径仍经 `openat` 加 `NOFOLLOW` 逐级打开，`strip_prefix` 按路径分量匹配所以 `/extra` 不会匹配 `/extra2`；钩子环境只有三个变量、stdin 与摘要脱敏、超时杀整个进程组、被阻止的工具不进审批、`post_tool` 只跟随实际执行的工具；Agent 文件的跳过规则与 `--agent` 未知即失败；Shift+Tab、`?`、思考折行、`/copy`、`/title` 的门控与 sanitising；inline 原生滚动相关函数没有改动；48 条原有命令名与顺序不变，`/agents N` 仍调子任务上限，三处重建引擎都调用 `inherit_usage`。审查没有阻断项。

| 发现 | 级别 | 处理 |
|---|---|---|
| 自定义 Agent 的 `effort` 进入委派子任务：`run_messages` 取 Agent 的 effort 时没有像提示那样排除 `detached`，与 README「委派的子任务不继承」相反 | 应修 | 加 `.filter(\|_\| !detached)`，子任务请求沿用会话 effort。`custom_agent_prompt_and_effort_reach_the_model` 增加 `delegate` 路径：主请求 `reasoning_effort` 为 `max`，子任务请求没有 `reasoning_effort`，系统消息仍是默认的研究助手指令。 |
| 钩子进程无法启动时 `.spawn().ok()?` 按「通过」处理，`could not start` 分支不可达 | 应修 | 抽出 `spawn(program, hook, tool)`，启动失败返回 `could not start: <原因>`，经 `Hooks::run` 脱敏后作为阻止原因：`pre_tool` 阻止该工具，`post_tool` 只作提示。新增 `a_hook_that_cannot_start_counts_as_refused`，README 注明。 |
| 空匹配的 `@` 菜单打开时 Shift+Tab 仍切换模式 | 小修 | 条件改为 `menu.is_none()`；单元测试新增零匹配 `@` 菜单下 BackTab 为 `Action::None` 且草稿保留。 |
| `/hooks` 在没有 HOME 与 XDG_CONFIG_HOME 时报错，而启动路径按「无钩子」继续 | 小修 | 同样返回「未配置钩子」。 |
| `through_linked_directory` 的注释写「自根向下、遇到第一个链接即止」，实际逐级 `symlink_metadata` 向上检查 | 小修 | 改正注释。 |

复审确认五项均已解决，并指出修复引入的两处问题，同样已处理：

| 发现 | 级别 | 处理 |
|---|---|---|
| 用 `!detached` 排除子任务的 effort 时也排除了 `/btw`：它运行在主引擎上、带 Agent 的提示，却没有 Agent 的 effort | 应修 | effort 与提示改为同一条件（都在 `local` 分支内取 Agent 的值），子任务与 `reviewing()` 两者都不带，`/btw` 与主回合两者都带。测试新增 `/btw` 路径：`reasoning_effort` 为 `max`，系统消息以 Agent 提示结尾。 |
| 「无法启动即拒绝」的测试只调用 `spawn`，没有经过 `execute` 返回原因的分支 | 小修 | `execute` 接收程序路径，生产路径传 `/bin/sh`；测试经 `execute` 断言返回 `could not start: …`。 |

最终复审确认两处均已解决：`agent.effort` 只剩一个读取点并与提示同条件，`detached` 仍用于审批、只读工具集和 `model.plan`；`execute` 的唯一生产调用传 `/bin/sh`，把 `execute` 改回 fail-open 会让新测试失败。复审未发现这两处引入的新问题。

## 历史记录：Lyon 0.6.0

### 0.6.0 验收方法

`target/before060/` 是本次修改前的工作区快照，包含未跟踪源码、`Cargo.toml`、`Cargo.lock`、README 和两份 Python 断言。`target/baseline060.log` 记录原 150 个单元测试和 10 个集成测试，`cargo test` 约 39 秒。全部新测试使用回环 HTTP 服务、临时目录和随机测试密钥，不调用真实供应商账号。

- `src/model.rs` 的回环测试覆盖 `{"error":{"message","code"}}`、旧式 `{"error":"text"}`、数字 `code` 和纯文本错误体：消息中的当前密钥替换为 `[redacted]`，纯文本体只显示 `model HTTP status 401`。含 ANSI 转义、换行和 500 个字符的 `message` 被压成一行并截断到 200 字符，带 `retryable:false` 的 503 只请求一次。密钥含制表符或连续空格时，原文与折叠空白后两种形态都被替换；消息含他人密钥形态的令牌或带 userinfo 的 URL 时整条丢弃，凭据形态的 `code` 同样丢弃。另两个测试分别让服务先返回一次 503 再成功、连续三次 503，核对总等待不少于 500 ms 和 1500 ms、请求次数为 2 和 3、`retry` 事件的 `attempt` 依次为 1 和 2；`quota_exhausted` 和 `retryable:false` 的 429 同样只请求一次。`stream-json` 的 `retry` 事件只含 `type`、`attempt`、`max`、`reason`、`session`。
- 流式回复在末段和非流式 JSON 中各带一份 `usage`，核对解析结果按轮累加到引擎；分块中没有 `usage` 时保持为零。Chat 请求验证 `stream_options.include_usage=true`，兼容网关明确拒绝时只移除该字段重试一次。
- `src/tools.rs` 的测试先拒绝 `http://`、带用户名密码、无主机名、含换行和超过 2048 字符的 URL，再逐个判定 `127.0.0.1`、`10.1.2.3`、`172.16.0.1`、`192.168.1.1`、`169.254.1.1`、`0.0.0.0`、`100.64.0.1`、`192.0.2.1`、`198.51.100.1`、`203.0.113.1`、`240.0.0.1`、`::1`、`fe80::1`、`fc00::1`、`fec0::1`、`::192.168.1.1`、`::ffff:192.168.1.1`、`64:ff9b::a00:1`、`2001::1`、`2001:db8::1`、`2002:c0a8:101::1`、组播和广播为非公网，`8.8.8.8`、`172.32.0.1`、`1.1.1.1`、`2606:4700::111`、`2001:4860::8888`、`2002:808:808::1` 为公网。随后用 `web_fetch` 请求绑定在回环端口的监听器，确认被拒绝且监听器未收到连接。回环测试服务验证 HTML 单遍去除注释、`script`、`style` 和标签并折叠空白（引号内的 `>` 不结束标签，`</script-x>` 不结束脚本块，注释内的 `<script>` 不吞掉后文），非文本 Content-Type、超过 512 KiB 的响应和重定向各自返回固定错误，输出按 `max_chars` 截断并追加 `[truncated]`。审批摘要只含 scheme、主机、端口与路径，查询串显示为 `?…`。
- `src/engine.rs` 的测试在模型请求 `web_fetch` 时核对审批：默认拒绝且不出现在工具列表，`--allow-web` 或 `--dangerously-skip-permissions` 时直接放行，实时会话按 `y`/`a`/`n` 分别允许一次、本会话允许或拒绝，审批摘要显示目标地址；计划模式下工具列表不含 `web_fetch`。压缩期间的 `retry` 事件到达界面通道。
- `src/context.rs` 的测试用 PNG、JPEG 和 WebP 文件头构造图片，检查请求 `content` 为 `text` 加 `image_url` 的 base64 数组，MIME 与文件头一致；会话库重读的用户消息只有 `[image: 路径]` 标记，没有 base64。伪扩展名、超过 4 MiB、符号链接、目录和绝对路径均报错。`-f` 与 `@` 引用合计 4 个后，第 5 个以 `[not attached: …]` 告知模型；`-f` 指向的文件不存在时同样告知模型且不记为已附件；非 UTF-8 的 `--file` 路径被拒绝。模型回显的 `data:image/…;base64,` 载荷在助手文本、工具参数与工具结果中替换为 `[image data]`，引擎测试核对存储与下一请求都不含 base64。

### 0.6.0 最终结果（Linux，2026-12-15）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告。 |
| `cargo test`、`cargo test --locked` | 166 个单元测试、10 个集成测试，共 176 项通过，0 失败、0 忽略。按名称比对，原 160 项全部保留，新增 14 项需求测试和 2 项审查回归测试（`compaction_announces_retries`、`echoed_image_payloads_are_scrubbed_from_the_turn`）。 |
| `cargo build --release --locked`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.6.0`。未新增依赖，`Cargo.lock` 与快照只差 `lyon-rust` 版本行。 |
| 发布版 Python 脚本 | `assistant`、`slash`、`live`、`connect`、`mcp`、`progress`、`context`、`terminal`、`delegation`、`users`、`workspaces` 共 11 套对 0.6.0 发布二进制全部通过；`live` 连续 4 次、`slash` 连续 3 次通过。 |
| `python3 -I tests/bench.py target/release/lyon-rust` | 退出码 0，连续 3 次，约 0.5 秒，见下表。 |

| 指标 | 中位数 | 样本 |
|---|---|---|
| 冷启动 Alternate (ms) | 2.1 | 5 |
| 冷启动 Inline (ms) | 2.1 | 5 |
| 1000 条历史恢复 (ms) | 6.0 | 5 |
| 峰值 RSS (MiB) | 10.2 | 5 |
| 首个流式 token (ms) | 14.2 | 5 |

`tests/bench.py` 只用标准库。每次运行创建临时 HOME、XDG 目录、独立 SQLite 和回环模型服务，结束后删除；环境里不设置 `NO_COLOR`，因为纯文本渲染器不输出「就绪」。冷启动在 PTY 中分别以备用屏幕和 inline 启动，计进程启动到「就绪」帧的耗时；历史恢复先用 `-p` 完成一轮真实对话，再向 SQLite 追加到 1000 条消息，以 `-s ID` 启动计到「就绪」的耗时，并读取 `/proc/<pid>/status` 的 `VmHWM`；首 token 在实时会话发送 `hello`，计按键到首个回复标记在 PTY 上可见的耗时。失败路径（二进制缺失、模型未响应、进程超时、子进程非零退出）返回非零并清理临时目录。

### 0.6.0 独立审查

`pstack-reviewer` 对 `target/change060.diff`（`target/before060/` 与当前 `src/`、`Cargo.toml`、`tests/` 的完整差异）做只读静态审查。审查确认正确：重试状态码与否决条件、上限、可取消的退避；`Retry` 事件的序列化与渲染；末段与 JSON `usage` 解析；请求体不带 `stream_options`；`complete()` 签名与 `list_models` 不变；`web_fetch` 的 https、不跟随重定向、`no_proxy`、字面 IP 检查与固定 DNS；计划模式不含 web；附件上限、打开规则与文件头检查；48 条命令不变。下列发现逐条对照代码核实后处理，并补充回归测试。

| 发现 | 级别 | 处理 |
|---|---|---|
| `HttpError::text` 只在折叠空白后替换密钥：含连续空格或制表符的密钥会泄露；其它凭据（如回显的 `Authorization` 头）原样显示；凭据形态的 `code` 放行 | 阻断 | 先在原文替换密钥，再折叠空白并替换折叠形态；截断时去掉被截断的密钥前缀；消息与 `code` 若仍呈凭据形态（当前密钥、令牌形态、带 userinfo 的 URL）则整体丢弃。新增 `progress::credential_bearing`、`progress::redact`。测试覆盖四种含空白的密钥、他人密钥、userinfo URL 与凭据形态 `code`。 |
| 审批提示在 URL 校验前显示原始 `web_fetch` URL（含 userinfo 与签名查询串） | 阻断 | 先经 `web_url` 校验；无效 URL 直接放行，因为工具本身会拒绝且不产生网络请求；有效 URL 用 `web_summary` 只显示 scheme、主机、端口与路径，有查询串时显示 `?…`。 |
| 工具结果进入模型请求与存储前未经凭据过滤 | 阻断 | 与 MCP 结果口径一致：工具结果中的当前模型密钥在进入预览、下一次模型请求与存储前替换为 `[redacted]`。 |
| 回显的图片 data URI（助手文本、工具参数、工具结果）会进入存储 | 应修 | 新增 `context::scrub_images`：非用户消息中 ≥64 字节 base64 的 `data:image/…` 载荷替换为 `[image data]`，在保存前与压缩摘要上应用；引擎测试让模型回显载荷并核对存储与下一请求。 |
| `is_public` 放行 IPv4 兼容地址、站点本地、转换地址与部分保留 IPv4 | 应修 | 只接受 2000::/3 内的全球单播 IPv6（拒绝 2001::/23 特殊用途、2001:db8::/32、3fff::/20 文档段，6to4 按内嵌 IPv4 判定），`to_ipv4()` 同时覆盖 mapped 与 compatible 形式；IPv4 补齐 192.0.0.0/24、192.0.2.0/24、192.88.99.0/24、198.18.0.0/15、198.51.100.0/24、203.0.113.0/24 和 ≥240。表格测试扩展到 27 个地址。 |
| HTML 剥离：部分同名的结束标签（`</script-x>`）提前结束块、注释吞掉后续内容、引号内的 `>` 提前结束标签、`decode_entities` 对 `;` 的查找无界 | 应修 | `tag_at` 跳过引号内的 `>`；`html_to_text` 改为单遍扫描，注释在起点处跳过，`<script>`/`<style>` 用 `raw_end` 要求 `</name` 后接空白、`/` 或 `>`；实体解码的 `;` 前瞻限定 13 字节。 |
| `-f` 文件在 `/models`、`/connect`、`/cd` 重建引擎时重新挂载 | 应修 | 首轮入队时清空 `settings.files`；忙时这些命令本就被拒绝，保证携带文件的引擎就是执行该轮的引擎。 |
| 消失的 `-f` 文件被静默丢弃但历史记录为已附件；`to_string_lossy` 让非 UTF-8 路径指向别的文件 | 应修 | `gather` 标记显式附件，`render` 以 `[not attached: @路径: 原因]` 告知模型；`annotate` 只记录实际附加的文件；`check_files` 拒绝非 UTF-8 路径。 |
| `Usage::saturating_add` 在一侧缺 `total_tokens` 时少计；`/usage` 未标明 token 为引擎级累计 | 应修 | 相加时两侧都取 `total()`；`/stats`、`/usage`、`/cost` 的 token 行标注「本次运行累计」，README 同步。 |
| 压缩与委派循环丢弃 `Retry` 事件 | 应修 | `compact` 接收事件通道并转发 `Retry`；委派循环转发子代理的 `Retry`。新增测试 `compaction_announces_retries`。 |
| `bench.py` 首个 token 样本在子进程崩溃或未回到空闲时仍计入 | 应修 | 子进程非零退出直接判定失败（除非已有异常在传播），首轮中途退出不再降级为警告；文档写明指标为按键到 PTY 上可见的首个 token。 |
| `--dangerously-skip-permissions` 帮助与 `/settings` 页脚未提 web | 小修 | 两处补上 `web_fetch`。 |
| `quota_exhausted…` 测试的 `<500 ms` 墙钟断言脆弱 | 小修 | 删除，以请求次数与空通道为证。 |
| 截断到 8 KiB 的错误体被当作无 `retryable` 字段（fail-open） | 接受 | 截断体多为中间设备的 HTML 错误页（Cloudflare 502/503 大于 8 KiB），此时重试正确；代价上限为 2 次请求与 0.5/1 秒退避；宽松解析半截 JSON 需要启发式解析器。 |

审查之外发现并纠正：执行者曾重写 inline 渲染器（`Screen.inline_*`、`draw_input_row_inline`），超出需求范围，并使原有 `tests/live.py` 不稳定（0.6.0 上 4 次中 3 次失败，0.5.2 发布版上 4 次全过），同时给 `live.py` 加了回退正则。已回退到 0.5.2 的实现，`src/terminal.rs` 只保留 `Update::Retry` 分支、`compact(&id, tx)` 与两处 `files.clear()`；`tests/live.py` 与快照逐字节一致，回退后在 0.6.0 上 4 次全过，`tests/slash.py` 连续 3 次全过。

复验结果见本节末尾的「审查复验」。

## 部署记录

应用户要求，把 0.6.0 发布版安装为 ubuntu 用户的稳定 `lyon`：`~/.local/bin/lyon-rust`（9.3 MB）和指向它的 `~/.local/bin/lyon`。安装前该路径不存在 `lyon` 或 `lyon-rust`，无需备份。`~/.config/lyon-rust` 与 `~/.local/share/lyon-rust` 未改动。独立审查修复后于 2026-12-15 20:08 重新安装，`target/release/lyon-rust` 与 `~/.local/bin/lyon-rust` 的 SHA-256 同为 `e57eab0122e20d8d33b76f8f14849b543c41f1fc6a0c823ba9e5daa4172fd38d`，登录 shell 的 `lyon --version` 输出 `Lyon 0.6.0`。

## 历史记录：Lyon 0.5.2

### 实时过程验收方法

`target/before052/` 是本次修改前的工作区快照，包含未跟踪源码。`target/rust051.log` 记录原 152 项 Rust 测试。旧版运行新增的 `tests/progress.py` 时，模型分三段返回思考，终端只显示第一段，Shell 结束时重复命令。见 `target/baseline052.log`。

`tests/progress.py` 启动隔离 HOME、临时 SQLite、独立 tmux socket 和回环模型。模型发送思考后等待测试端放行。测试先取帧，确认后续分片已经出现，再让模型发出工具调用。Shell 运行期间读取两次状态栏，确认仍在刷新。模型发出部分 Markdown 后再次等待，测试看到「回复中」才放行末段。

脚本读取 tmux 的原始 OSC 52 字节，解码后与最终 Markdown 逐字比较。另查 SQLite 消息、`json` 结果和 `stream-json` 事件。静默请求延迟 370 ms，分别在 65×24 彩色终端和 25×9 `NO_COLOR` 终端检查耗时。工具错误用不存在的文件、Shell 非零退出和按 `n` 拒绝写入触发。

## 历史记录：Lyon 0.5.1

任务开始时用 `cargo test --locked` 运行原始工作区，112 个单元测试和 8 个集成测试通过。`target/before051/` 保存改动前的文件，包含当时尚未跟踪的源码和测试。测试使用临时 HOME、XDG 目录、回环服务和随机测试密钥。

## 0.5.1 最终结果（Linux，2026-12-15）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告 |
| `cargo test` | 143 个单元测试、9 个集成测试，共 152 项通过，0 失败、0 忽略。按名称比对，原 120 项全部保留，新增 32 项。 |
| `cargo build --release`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.5.1` |
| 发布版终端与协议 | `connect`、`slash`、`terminal`、`assistant`、`context`、`mcp`、`live` 全部通过，包括 4 组 tmux 场景和真实 PTY。 |
| 发布版并发 | `delegation`、`workspaces`、`users` 分别以 2000 运行，全部通过。 |

本次构建日志：`target/retest051.log`、`target/rust051.log`、`target/finalrelease051.log`。服务端使用回环模拟，未调用真实供应商账号。

## 接入回归方法

- `tests/connect.py` 在备用屏幕和 inline 的控制终端中分别启动未配置的 Lyon。检查逐字输入与粘贴的原始终端字节，取消后检查没有生成文件。模型发现期间按 Esc，回环服务必须观察到连接关闭。
- 模拟服务核对 `/v1/models` 和 `/v1/chat/completions` 的路径、Bearer 头、实际模型和上一轮用户消息。第一次从预览进入实时会话，第二次在原会话中用环境变量接入。服务返回带测试密钥的 404 错误体，向导应只显示安全原因并允许手动输入。
- 读取配置与文件权限，确认默认项、删除行为和 `key_env` 引用。检查其他服务的 `env` 在 MCP 增删后仍一致。扫描测试目录中除密钥文件外的所有文件，检查凭据是否进入回放或配置。
- `tests/slash.py` 通过 tmux 在 65×24 终端搜索 Ollama，检查默认地址、掩码与 Esc。`tests/terminal.py` 在 `--db` 快照下尝试进入向导，核对数据库字节。`tests/assistant.py` 在实时会话中检查两条按名称切换命令和选择器。
- `src/profiles.rs` 的子进程测试把密钥文件和 `profiles.json` 分别替换为符号链接与硬链接，验证拒绝保存且原文件不变。另用不可用代理检查 `no_proxy: true` 配置的模型发现可以直连。
- `src/model.rs` 的回环测试检查发现请求去重排序、跨地址重定向、超出 2 MiB 的响应、非 HTTPS 远端认证，以及远端在模型 ID、JSON 回复或流式回复中回显测试密钥的情况。

- 纯文本预览在默认配置引用的环境变量缺失时仍可启动。`tests/connect.py` 在此状态粘贴带末尾换行的密钥，检查括号粘贴开关、掩码、Esc 取消和原配置字节。另启动等待 30 秒的模拟 MCP 服务，验证可用 Ctrl+C 取消发现。
- `tests/context.py` 配置不可用的 HTTP 代理，确认带认证的回环请求仍能直连，免认证请求仍受代理控制。`src/model.rs` 另测流式分片、思考预览和 JSON 转义的工具参数键名与值，防止凭据进入审批提示。

## 独立审查与复验

`pstack-reviewer` 对照任务前快照审查完整差异，覆盖 Git 未跟踪文件。修复了带凭据的回环代理路径、分片回显、纯文本粘贴、默认项不可用时的恢复入口、手填 ID 与搜索冲突、MCP 发现阻塞和取消提示竞态。复审追加检查了思考预览和解码后的工具参数。Rust 验收清理了与隔离副本共享的项目编译缓存，按名称核对原始测试及新增向导测试。

复现命令见 [README](README.md#验证)。

## 历史记录：Lyon 0.5.0

Linux 隔离工作区，2026-12-15。模型请求使用回环 HTTP 服务。测试使用临时 HOME、独立数据库和模拟凭据。

## 发布构建实测

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 均通过 |
| `cargo test` | 112 个单元测试、8 个集成测试，共 120 项通过，无失败或忽略。按名称核对，原 90 项全部保留。 |
| `cargo build --release`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.5.0`。编译依赖清单指向主工作区源码。 |
| 发布版 Python 脚本 | 原 6 套和新增 `context.py`、`mcp.py`、`live.py` 全部通过。 |
| tmux 与 PTY | 65×24 全屏和 inline 各覆盖预览与实时模式；25×9 纯文本拒绝通过。比对命令表，48 个命令和别名全部保留。 |
| 三项独立负载场景 | 2000 个同时在途的委派请求、2000 个用户、2000 个独立工作区分别通过。 |

发布文件 `target/release/lyon-rust` 的 SHA-256 为 `da15d470ddd1ced3f0df93580850b4c093f50df7a6fb3ec9e4b9b552700f613c`。工作区保留 `target/acceptance-050.txt`（含真实终端输出）与 `target/verified050.sha256`（本次验收的源码、测试和 Cargo 文件校验清单）。

## 本轮检查

- `tests/context.py` 在不可用代理下检查 `no_proxy` 开关，验证文件凭据、全局与项目技能、项目指令和 `@文件`。重放原消息并核对批处理请求不带本机上下文。
- `src/engine.rs` 的回环测试在写入前检查文件不存在，再核对一次许可、拒绝结果、会话授权和取消。另一个测试检查自动压缩后保存的用户原话和摘要。
- `tests/assistant.py` 在全屏和 inline 下分别拒绝、允许同一个 MCP 工具，以服务进程写入的标记文件确认执行结果。`-p` 默认和 `plan` 的工具列表均不得包含它。
- `tests/mcp.py` 用本地 Python 子进程和模拟模型检查 stdio JSON-RPC 初始化、发现与调用。
- `tests/live.py` 在真实 PTY 中检查模糊排序、翻页、补全、附件正文、审批时保留草稿、取消和新会话重新询问。用带行号的输出核对 PgUp、PgDn、滚轮、End 和流式回看，再检查 inline 原生滚动与 `NO_COLOR` 窄屏提示。

## 独立审查与回归

首轮 `pstack-reviewer` 对照任务开始时的快照检查完整差异和当前源码。初次审查期间 PTY 附件断言已修正为核对模型实际收到的正文。复核又发现连续标点和 Cookie 回显两个边界问题。修复后重新运行全部检查，源码与测试校验清单均匹配。

| 审查发现 | 修复与检查 |
|---|---|
| 纯文本模式可能把粘贴当作许可 | 在 25×9 PTY 核对粘贴分帧开启，粘贴 `a`、`y` 后按 Esc，核对模型收到拒绝且没有写文件。 |
| 长命令看不全，MCP 缺少调用详情 | 长操作分页，翻至末页才能允许。PTY 检查超过 240 字符的命令尾部和 MCP 嵌套敏感字段遮盖。 |
| 极窄屏折行不前进 | 单元测试用一列宽度处理双宽汉字。 |
| 带标点的文件名被误解 | 同时创建 `report` 与 `report!`，检查请求只附上后者；另测 `@report!。`、`（@report!）。` 和无空格的中文输入，按最长存在路径匹配。 |
| 旁问缺少项目指令，计划模式可手动改记忆 | 检查 `/btw` 系统消息与独立用户消息，检查 `/remember` 和 `/forget` 在 plan 下均被拒绝。 |
| 外部终止时 MCP 后代进程残留 | 实时终端和 `-p` 分别阻塞在工具调用中，发送 SIGTERM，检查 Lyon 退出并通过 `/proc` 确认子进程不再运行。 |
| MCP 版本、服务端请求和凭据回显 | 用模拟服务检查版本协商、`ping` 响应以及工具描述和调用结果中的模拟令牌。分别回显完整 Cookie 请求头和单独的会话值，核对两者均未进入模型请求。 |

最终 `pstack-reviewer` 对照冻结差异与工作区源码，确认连续标点的附件选择和 Cookie 请求头及会话值过滤两项均已解决。独立复核为静态检查，运行结果来自主工作区的完整验收。

## 验收方法

复现命令见 [README](README.md#验证)。从改动前的工作区副本运行 `cargo test --locked`，85 个单元测试和 5 个集成测试全部通过。

- `tests/assistant.py` 逐行检查 CLI JSON，并核对服务端实际收到的 effort、工具声明和会话历史。即使模型主动请求写入，计划模式也必须拒绝，测试检查文件没有生成。
- 同一脚本在备用屏幕与 inline 的控制终端内操作选择器、会话分叉、撤销和重做，检查 SQLite 重读、项目记忆、目录切换和导出。通过阻塞一次模型响应检查队列清空和 Ctrl+C 后自动续跑。
- `tests/slash.py` 使用独立 tmux 窗口检查预览和实时模式下的菜单、窄屏、鼠标、Tab 和 Enter。`tests/terminal.py` 检查中文输入、粘贴、快照只读和退出后终端还原。
- `tests/delegation.py` 在所有子请求到达后才释放响应。`tests/users.py` 检查所有者可读、跨用户拒绝和配额。`tests/workspaces.py` 在各自目录执行两次写入并用 Shell 检查结果。三项为独立场景。

## 安全与一致性

撤销和重做使用同一 SQLite 事务内的临时表，重启后保留撤销结果。写回同时核对消息条数与修订号，拒绝等长替换后的过期任务。记忆单独写入 `<数据库文件名>.lyon-memory.json`。思考通知独立于回答增量，内部摘要不出现在回放和 Markdown 导出中。

临时 Git 仓库实验证实，关闭外部 diff 和 textconv 后，仓库的 clean 过滤器仍可能执行。命令会先检查仓库配置。回归用例同时检查提示和过滤器标记文件。

## 0.4 系列保留的回归用例

`pstack-reviewer` 对照任务开始时的工作区快照审查完整增量，包括未跟踪文件。首轮提出以下四项，修复后独立静态复核已确认四项均解决。构建、测试和终端实测由集成端执行。

| 问题 | 验证方法 |
|---|---|
| 排队的审查看到旧差异 | 阻塞前一项，排入 `/review` 后再改文件。取消前一项，核对请求包含新内容和暂存区差异，且没有写工具。 |
| 并发编辑覆盖彼此 | 两个任务分别替换同一文件的首尾，检查两处替换均保留。锁约束使用相同目录锁的 Lyon 写入，不限制外部编辑器。 |
| 同一目录的会话库共享记忆 | 用两个不同库访问同一项目，检查第二个库既读不到也删不掉第一个库的记忆。 |
| 工具调用过渡语混入最终结果 | 回环模型在工具调用时返回额外文本，检查 `json` 与 `stream-json` 的最终结果只含工具调用后的回答。 |

## 未验证范围

未调用付费远端模型，未迁移正式数据，未开展跨机器负载或性能对比；bench 数据来自单机回环服务，只适合纵向对比。0.6.0 已按用户要求安装为 ubuntu 用户的 `~/.local/bin/lyon`，0.7.0 只构建在 `target/release/`，未替换它；`oc`、`opencode`、`agy` 和 `~/.config/lyon-rust` 未改动。本机没有 `wl-copy`、`xclip`、`xsel`，`/copy` 的发布版检查走 OSC 52 回退，本地剪贴板分支只由单元测试用临时脚本覆盖。模型未返回 `usage` 时令牌数按字符粗估。OSC 52 是否写入宿主剪贴板取决于终端授权。超过 8 KiB 被截断的错误体读不到 `retryable` 字段，429/502/503/504 仍按可重试处理（最多 2 次）；`/stats` 的 token 为本进程累计，`/cd`、`/connect` 与 `/agents` 重建引擎后沿用累计。原有 `discovery_times_out_while_waiting_for_the_body` 依赖 10 秒墙钟，在全量并行测试偶发的机器高负载下可能超窗失败一次；0.7.0 复验时又出现一次（服务端线程在对端复位连接时读到错误），随后连续两次全量运行通过，仍未改动。
