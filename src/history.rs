use crate::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::{io::Write, path::Path};

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

pub fn show(
    path: &Path,
    list: bool,
    session: Option<&str>,
    limit: Option<i64>,
    color: bool,
    out: &mut impl Write,
) -> Result<()> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.pragma_update(None, "trusted_schema", false)?;
    let tx = db.transaction()?;
    let id = if let Some(id) = session {
        tx.query_row("SELECT id FROM session_v2 WHERE id = ?1", [id], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .ok_or("会话 ID 不存在")?
    } else {
        let cwd = std::env::current_dir()?;
        let mut stmt = tx.prepare(
            "SELECT id, coalesce(title, '') FROM session_v2
            WHERE directory = ?1 AND time_archived IS NULL AND parent_id IS NULL
            ORDER BY time_updated DESC, id DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query((
            cwd.to_str().ok_or("目录不是 UTF-8")?,
            if list { -1 } else { 1 },
        ))?;
        if list {
            while let Some(row) = rows.next()? {
                let title = clean(&row.get::<_, String>(1)?).replace(['\n', '\t'], " ");
                writeln!(out, "{}\t{title}", clean(&row.get::<_, String>(0)?))?;
            }
            return Ok(());
        }
        rows.next()?.ok_or("当前目录没有会话")?.get(0)?
    };
    let start: Option<i64> = match limit {
        Some(n) => tx.query_row("SELECT seq FROM session_message WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1 OFFSET ?2", (&id, n-1), |r| r.get(0)).optional()?,
        None => None,
    };
    let mut messages = tx.prepare(
        "SELECT id, type, data FROM session_message
        WHERE session_id = ?1 AND seq >= ?2 ORDER BY seq",
    )?;
    let mut parts = tx.prepare(
        "SELECT data FROM session_part WHERE message_id = ?1 AND type = 'text' ORDER BY ordinal",
    )?;
    let mut rows = messages.query((&id, start.unwrap_or(i64::MIN)))?;
    while let Some(row) = rows.next()? {
        let data: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        match row.get::<_, String>(1)?.as_str() {
            "user" => {
                let text = clean(data["text"].as_str().unwrap_or_default());
                if color {
                    writeln!(out, "\x1b[1m› {text}\x1b[0m")?;
                } else {
                    writeln!(out, "› {text}")?;
                }
            }
            "assistant" => {
                let mut stored = parts.query([row.get::<_, String>(0)?])?;
                while let Some(part) = stored.next()? {
                    write_text(&serde_json::from_str(&part.get::<_, String>(0)?)?, out)?;
                }
                if let Some(content) = data["content"].as_array() {
                    for part in content {
                        write_text(part, out)?;
                    }
                }
            }
            "compaction" => writeln!(
                out,
                "{}",
                match data["status"].as_str() {
                    Some("completed") => "✓ 上下文已压缩",
                    Some("failed") => "上下文压缩失败",
                    _ => "正在压缩上下文",
                }
            )?,
            _ => (),
        }
    }
    Ok(())
}

fn write_text(part: &Value, out: &mut impl Write) -> Result<()> {
    if part["type"] == "text"
        && let Some(text) = part["text"].as_str()
    {
        writeln!(out, "{}", clean(text))?;
    }
    Ok(())
}
