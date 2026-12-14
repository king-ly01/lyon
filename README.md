# Lyon Rust

首个迁移阶段：Linux 终端只读历史浏览器。`lyon-rust` 独立运行，不连接后台或加载模型凭据。无参数显示五行启动标识后退出。

```sh
cargo build --release --locked
cargo test --locked
export LYON_RUST_DB=/absolute/path/to/snapshot.db
./target/release/lyon-rust --list
./target/release/lyon-rust -c --replay-limit 20
./target/release/lyon-rust -s ses_example
```

使用 SQLite 一致性快照；`--db` 优先于环境变量。`--list` 和 `-c` 按当前目录精确匹配未归档主会话，`-s` 按完整 ID 查询。读取 `session_v2`、`session_message`、`session_part`，按消息序号和分片顺序输出文本。回放上限按数据库消息数计算，非显示消息也占用额度。只展示用户和助手文本及压缩状态，不还原附件、工具、撤销视图或模型上下文。

此阶段不支持继续对话。后续阶段：双模式终端交互、模型流式通信、工具与任务调度。
