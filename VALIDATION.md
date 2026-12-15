# Lyon 0.6.0 验收记录

## 0.6.0 验收方法

`target/before060/` 是本次修改前的工作区快照，包含未跟踪源码、`Cargo.toml`、`Cargo.lock`、README 和两份 Python 断言。`target/baseline060.log` 记录原 150 个单元测试和 10 个集成测试，`cargo test` 约 39 秒。全部新测试使用回环 HTTP 服务、临时目录和随机测试密钥，不调用真实供应商账号。

- `src/model.rs` 的回环测试覆盖 `{"error":{"message","code"}}`、旧式 `{"error":"text"}`、数字 `code` 和纯文本错误体：消息中的当前密钥替换为 `[redacted]`，纯文本体只显示 `model HTTP status 401`。含 ANSI 转义、换行和 500 个字符的 `message` 被压成一行并截断到 200 字符，带 `retryable:false` 的 503 只请求一次。另两个测试分别让服务先返回一次 503 再成功、连续三次 503，核对总等待不少于 500 ms 和 1500 ms、请求次数为 2 和 3、`retry` 事件的 `attempt` 依次为 1 和 2；`quota_exhausted` 和 `retryable:false` 的 429 同样只请求一次。`stream-json` 的 `retry` 事件只含 `type`、`attempt`、`max`、`reason`、`session`。
- 流式回复在末段和非流式 JSON 中各带一份 `usage`，核对解析结果按轮累加到引擎；分块中没有 `usage` 时保持为零。请求体固定不带 `stream_options`。
- `src/tools.rs` 的测试先拒绝 `http://`、带用户名密码、无主机名、含换行和超过 2048 字符的 URL，再逐个判定 `127.0.0.1`、`10.1.2.3`、`172.16.0.1`、`192.168.1.1`、`169.254.1.1`、`0.0.0.0`、`100.64.0.1`、`::1`、`fe80::1`、`fc00::1`、`::ffff:192.168.1.1`、组播和广播为非公网，`8.8.8.8`、`172.32.0.1`、`2606:4700::111` 为公网。随后用 `web_fetch` 请求绑定在回环端口的监听器，确认被拒绝且监听器未收到连接。回环测试服务验证 HTML 去除 `script`、`style` 和标签并折叠空白，非文本 Content-Type、超过 512 KiB 的响应和重定向各自返回固定错误，输出按 `max_chars` 截断并追加 `[truncated]`。
- `src/engine.rs` 的测试在模型请求 `web_fetch` 时核对审批：默认拒绝且不出现在工具列表，`--allow-web` 或 `--dangerously-skip-permissions` 时直接放行，实时会话按 `y`/`a`/`n` 分别允许一次、本会话允许或拒绝，审批摘要显示目标地址；计划模式下工具列表不含 `web_fetch`。
- `src/context.rs` 的测试用 PNG、JPEG 和 WebP 文件头构造图片，检查请求 `content` 为 `text` 加 `image_url` 的 base64 数组，MIME 与文件头一致；会话库重读的用户消息只有 `[image: 路径]` 标记，没有 base64。伪扩展名、超过 4 MiB、符号链接、目录和绝对路径均报错。`-f` 与 `@` 引用合计 4 个后，第 5 个以 `[not attached: …]` 告知模型。

## 0.6.0 最终结果（Linux，2026-12-15）

| 检查 | 结果 |
|---|---|
| `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` | 通过，零警告 |
| `cargo test` | 164 个单元测试、10 个集成测试，共 174 项通过，0 失败、0 忽略。按名称比对，原 160 项全部保留，新增 14 项。 |
| `cargo build --release`、`target/release/lyon-rust --version` | 构建通过，输出 `Lyon 0.6.0`。未新增依赖。 |
| 发布版 Python 脚本 | `assistant`、`slash`、`live` 对 0.6.0 发布二进制全部通过。 |
| `python3 -I tests/bench.py target/release/lyon-rust` | 退出码 0，约 0.6 秒，见下表。 |

| 指标 | 中位数 | 样本 |
|---|---|---|
| 冷启动 Alternate (ms) | 2.2 | 5 |
| 冷启动 Inline (ms) | 2.1 | 5 |
| 1000 条历史恢复 (ms) | 6.0 | 5 |
| 峰值 RSS (MiB) | 10.3 | 5 |
| 首个流式 token (ms) | 15.2 | 5 |

`tests/bench.py` 只用标准库。每次运行创建临时 HOME、XDG 目录、独立 SQLite 和回环模型服务，结束后删除；环境里不设置 `NO_COLOR`，因为纯文本渲染器不输出「就绪」。冷启动在 PTY 中分别以备用屏幕和 inline 启动，计进程启动到「就绪」帧的耗时；历史恢复先用 `-p` 完成一轮真实对话，再向 SQLite 追加到 1000 条消息，以 `-s ID` 启动计到「就绪」的耗时，并读取 `/proc/<pid>/status` 的 `VmHWM`；首 token 在实时会话发送 `hello`，计按键到首个回复标记帧的耗时。失败路径（二进制缺失、模型未响应、进程超时）返回非零并清理临时目录。

## 0.6.0 独立审查

待补充。

## 部署记录

应用户要求，把 0.6.0 发布版安装为 ubuntu 用户的稳定 `lyon`：`~/.local/bin/lyon-rust`（9.3 MB）和指向它的 `~/.local/bin/lyon`。安装前该路径不存在 `lyon` 或 `lyon-rust`，无需备份。登录 shell 验证 `lyon --version` 输出 `Lyon 0.6.0`，SHA-256 与 `target/release/lyon-rust` 一致。`~/.config/lyon-rust` 与 `~/.local/share/lyon-rust` 未改动。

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
- `src/profiles.rs` 的子进程测试把密钥文件和 `profiles.json` 分别替换为符号链接与硬链接，验证拒绝保存且原文件不变。另用不可用代理检查 AI Union 的模型发现可以直连。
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

未调用付费远端模型，未迁移正式数据，未开展跨机器负载或性能对比；bench 数据来自单机回环服务，只适合纵向对比。0.6.0 已按用户要求安装为 ubuntu 用户的 `~/.local/bin/lyon`，`oc`、`opencode`、`agy` 和 `~/.config/lyon-rust` 未改动。模型未返回 `usage` 时令牌数按字符粗估。OSC 52 是否写入宿主剪贴板取决于终端授权。
