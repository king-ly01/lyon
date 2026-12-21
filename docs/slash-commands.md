# Lyon 0.28 斜杠命令目录

实时终端输入 `/` 显示 66 组内置命令及可用的自定义命令。输入名称可搜索别名，`/help /` 列出全部 81 个内置拼写。内置名称优先于同名自定义命令。`[]` 表示可选参数。

「预」表示未连接模型时也有处理入口，「快」表示 `--db` 快照模式有入口。快照仅支持前五个主名，其中 `/connect` 仅提示不能连接。预览的 `/list` 需指定数据库，`/worktrees` 仅列出。其余命令需要实时会话。

|序号|拼写与参数|实际行为|
|---|---|---|
|1|`/help [关键词或 /]` 预快|面板或文本帮助|
|2、17、81|`/exit`、`/quit`、`/q` 预；快仅首名|退出|
|3|`/clear` 预快|彩色备用屏清屏；inline 保留滚动记录|
|4|`/connect [NAME]` 预快|接入向导或切换；`default NAME` 设默认、`remove NAME` 删除配置并保留密钥文件；快照拒绝|
|5、11|`/list`、`/sessions` 预；快仅首名|列当前目录会话，实时显示置顶|
|6|`/new [标题]`|新建会话，必要时将现有运行转后台|
|7|`/resume [ID/唯一前缀/latest]`|无参选择，有参恢复|
|8|`/history [关键词]`|检索当前会话用户输入，Ctrl+R|
|9|`/copy [N]`|倒数第 N 条回复，F6；彩色先本机再 OSC 52，纯文本拒绝|
|10|`/compact`|当前会话排队压缩|
|12、78|`/models`、`/model` 预|模型选择；共享 connect 的 NAME、default、remove；实时 `refresh` 刷缓存|
|13|`/status` 预|状态、队列、后台会话和模型；预览显示未连接|
|14、80|`/agents`、`/agent`|选择 Agent；`NAME`、`off`、`0..2048`，另有 schedule、model，见下|
|15|`/timeline`|回放当前消息|
|16|`/continue [ID/唯一前缀/latest]`|无参恢复最近；带参共享 resume|
|18|`/rename 标题`|重命名当前会话|
|19|`/fork [标题]`|分出会话|
|20|`/undo`|撤销末轮对话，不回滚文件|
|21|`/redo`|恢复撤销轮次|
|22|`/export [路径]`|显示摘要或写 Markdown|
|23、65|`/effort`、`/variants`|彩色选择，文本查询；`none/low/medium/high/max` 设置并尝试保存|
|24|`/thinking [on/off]`|彩色无参直接反转，纯文本无参查询；参数明确设置|
|25|`/mode [auto/accept-edits/plan]`|查看或设置会话执行模式|
|26|`/tasks`|任务清单及后台会话信息|
|27|`/cd [目录]`|无参显示路径，带参切换工作区|
|28|`/diff`|状态、未暂存统计和补丁，补丁最多 160 行|
|29|`/context`|消息数、上下文字节与压缩阈值|
|30|`/read 路径`|本地调用 read_file 并显示结果|
|31|`/memory [关键词]`|查看或检索项目记忆|
|32|`/remember 内容`|记忆偏好，plan 禁写|
|33|`/forget ID或关键词`|删除记忆，plan 禁写|
|34、35|`/skills`、`/skill`|彩色可带查询并选中填草稿；文本仅列表且依赖 tools|
|36、37|`/mcps`、`/mcp`|面板或发现/列服务；`add NAME COMMAND [ARGS...]`、`remove NAME`|
|38、39、40|`/stats`、`/usage`、`/cost`|同一轮次、字符、耗时与 token 统计；没有计费单价|
|41|`/settings`|只显示模型和有效策略，忽略参数|
|42|`/permissions`|管理允许、拒绝和每次询问清单；`global [on/off/status]` 管全局自动批准；`once` 单独询问下一条命令，`once cancel` 取消额外询问|
|43|`/update [check]` 预|无参异步安装更新，check 只查|
|44|`/trust [status/allow/on/revoke/off]`|查询、信任或撤销当前目录|
|45|`/pwd`|显示当前目录|
|46|`/pin [ID]`|置顶当前或指定会话|
|47|`/unpin [ID]`|取消置顶|
|48|`/editor` 预|外部编辑器打开分发时的草稿，返回后待发送|
|49|`/terminal` 预|前台交互 shell，退出返回|
|50|`/plan 任务`|排队单次规划|
|51|`/goal 目标`|生成目标提示，作为普通回合排队|
|52|`/swarm [任务]`|协作任务；省略要求已有会话|
|53|`/review`|排队审查改动，要求可读|
|54|`/btw 问题`|独立旁问，不写会话|
|55|`/queue [clear]`|查看或清空等待队列，不是取消定时器|
|56|`/density [rich/compact/plain]` 预|输出密度，彩色无参选择|
|57、79|`/themes`、`/theme` 预|选择或设置 default、ocean、mono、edge、sigil|
|58|`/add-dir [路径]`|列出或附加工作目录|
|59、60|`/hooks`、`/hook`|查看工具前后钩子|
|61|`/open [目录]`|无参列会话工具访问文件；带参切工作区|
|62、63|`/project`、`/projects`|近期项目选择或列表；传目录切换|
|64|`/debug`|本地版本、进程、工作区等诊断|
|66、67|`/plugins`、`/plugin`|原生扩展汇总及管理，子命令见下|
|68|`/workflow`|持久工作流列表、运行、恢复、批准，详见下|
|69|`/worktrees [list]` 预|列工作树；实时 `add 分支 [路径]` 创建，不自动切换|
|70|`/reload`|读模型选项、钩子、Agent、技能、自定义命令，刷新目录|
|71|`/init`|排队请求生成或更新 LYON.md|
|72|`/handoff [路径]`|校验路径后排队请求写交接；默认 docs/handoff/HANDOFF.md|
|73|`/boost 任务`|一次 high 推理，Agent 自带档位优先|
|74|`/schedule`|`延迟 提示词`、`list`、`cancel 编号`；1 秒至 24 小时，裸秒或 s/S、m/M；切换作用域取消旧任务|
|75|`/title [on/off]`|查询或开关 OSC 0 标题，纯文本不能开启|
|76、77|`/language`、`/lang` 预|彩色选择，传代码或本地语言名切换并保存|

- `/agents schedule [status]` 查状态；`auto [N]`、`eco`、`balanced`、`performance`、`turbo`、`manual N`、`tasks N`、`tokens N`、`requests N` 修改持久策略。`/agents model [status]` 查绑定，`/agents model explore|core|audit PROFILE或off` 绑定/解除。不同于延时发送的 `/schedule`。

`/plugins [list]` 看汇总，`reload` 重读钩子和 Agent，不等于刷新整个目录；`install 路径或git来源`、`update 名称`、`remove 名称`（也收 `uninstall`）、`verify`。`/workflow [list]` 最多展示 15 条；`run 规格文件路径` 读取文件，不接收内联 JSON；`resume 运行ID`、`approve 运行ID 节点ID [确认码]` 都会继续执行。
