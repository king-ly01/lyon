mod history;

use clap::Parser;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about = "Lyon · Rust 只读会话浏览器")]
struct Args {
    /// 指定 Lyon SQLite 数据库副本
    #[arg(long, env = "LYON_RUST_DB")]
    db: Option<PathBuf>,
    /// 列出当前目录的主会话
    #[arg(long, conflicts_with_all = ["session", "latest"])]
    list: bool,
    /// 按完整 ID 查看会话
    #[arg(short, long)]
    session: Option<String>,
    /// 查看当前目录最近的主会话
    #[arg(short = 'c', long = "continue", conflicts_with = "session")]
    latest: bool,
    /// 只回放最近 N 条消息
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    replay_limit: Option<i64>,
}

fn run() -> Result<()> {
    let args = Args::parse();
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let mut out = io::BufWriter::new(io::stdout().lock());
    if args.list || args.latest || args.session.is_some() {
        let db = args.db.ok_or("请用 --db 或 LYON_RUST_DB 指定数据库副本")?;
        history::show(
            &db,
            args.list,
            args.session.as_deref(),
            args.replay_limit,
            color,
            &mut out,
        )?;
    } else {
        for (pixel, rgb, label) in [
            (
                "███   ▄██▀",
                "255;121;95",
                concat!("Lyon ", env!("CARGO_PKG_VERSION")),
            ),
            ("███ ▄██▀  ", "255;174;66", ""),
            ("██████    ", "255;220;101", "Rust · 只读会话预览"),
            ("███ ▀██▄  ", "83;227;173", ""),
            ("███   ▀██▄", "82;138;253", "--help 查看命令"),
        ] {
            if color {
                writeln!(out, "  \x1b[38;2;{rgb}m{pixel}\x1b[0m  {label}")?;
            } else {
                writeln!(out, "  {pixel}  {label}")?;
            }
        }
    }
    out.flush()?;
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
        {
            return;
        }
        eprintln!("Lyon: {error}");
        std::process::exit(1);
    }
}
