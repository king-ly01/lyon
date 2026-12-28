use crate::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::{io::Write, path::Path};

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn boundary(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Option<String>> {
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_v2') WHERE name='revert')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let value: Option<String> =
        tx.query_row("SELECT revert FROM session_v2 WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
    let Some(raw) = value else { return Ok(None) };
    let revert: Value = serde_json::from_str(&raw)?;
    if revert.is_null() {
        return Ok(None);
    }
    let message = revert["messageID"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("无法识别会话撤销边界")?;
    Ok(Some(message.to_owned()))
}

pub async fn import(
    path: &Path,
    store: &crate::store::Store,
    session: Option<&str>,
) -> Result<usize> {
    let path = path.to_owned();
    let session = session.map(str::to_owned);
    let cwd = std::env::current_dir()?.canonicalize()?;
    let sessions = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.pragma_update(None, "trusted_schema", false)?;
        let tx = db.transaction()?;
        let mut stmt = tx.prepare(
            "SELECT id, coalesce(title, '') FROM session_v2
             WHERE (?1 IS NOT NULL AND id = ?1) OR
                   (?1 IS NULL AND directory = ?2 AND time_archived IS NULL AND parent_id IS NULL)
             ORDER BY time_updated, id",
        )?;
        let selected = stmt.query_map((session.as_deref(), cwd.to_str().ok_or("working directory is not UTF-8")?), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if session.is_some() && selected.is_empty() {
            return Err("session ID does not exist in legacy history".into());
        }
        let mut sessions = Vec::new();
        for (id, title) in selected {
            if id.is_empty() || clean(&id) != id || id.chars().any(char::is_control) {
                return Err("legacy session ID is empty or contains control characters".into());
            }
            let mut messages = Vec::new();
            let mut stmt = tx.prepare("SELECT id, type, data FROM session_message WHERE session_id = ?1 AND type IN ('user', 'assistant') AND (?2 IS NULL OR id < ?2) ORDER BY seq, id")?;
            let mut rows = stmt.query((&id,boundary(&tx,&id)?))?;
            while let Some(row) = rows.next()? {
                let role: String = row.get(1)?;
                let data: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
                if data["summary"] == true || data["internal"] == true {
                    continue;
                }
                let text = if role == "user" {
                    clean(data["text"].as_str().ok_or("legacy user message has no text")?)
                } else {
                    let mut texts = Vec::new();
                    let mut parts = tx.prepare("SELECT data FROM session_part WHERE message_id = ?1 AND type = 'text' ORDER BY ordinal")?;
                    for part in parts.query_map([row.get::<_, String>(0)?], |r| r.get::<_, String>(0))? {
                        import_text(&serde_json::from_str::<Value>(&part?)?, &mut texts);
                    }
                    if let Some(parts) = data["content"].as_array() {
                        for part in parts {
                            import_text(part, &mut texts);
                        }
                    }
                    texts.join("\n")
                };
                if !text.is_empty() {
                    messages.push(serde_json::json!({"role":role,"content":text}));
                }
            }
            sessions.push(crate::store::ImportedSession { id, title: clean(&title).replace(['\n', '\t'], " "), messages });
        }
        Ok(sessions)
    }).await??;
    store.import_sessions(sessions).await
}

fn import_text(part: &Value, texts: &mut Vec<String>) {
    if part["type"] == "text"
        && part["synthetic"] != true
        && part["ignored"] != true
        && let Some(text) = part["text"].as_str()
    {
        texts.push(clean(text));
    }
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
    let end = boundary(&tx, &id)?;
    let start: Option<i64> = match limit {
        Some(n) => tx.query_row(
            "SELECT seq FROM session_message
            WHERE session_id = ?1 AND (?3 IS NULL OR id < ?3)
              AND (NOT json_valid(data) OR (json_type(data,'$.summary') IS NOT 'true' AND json_type(data,'$.internal') IS NOT 'true'))
            ORDER BY seq DESC LIMIT 1 OFFSET ?2",
            (&id, n - 1, &end),
            |r| r.get(0),
        )
        .optional()?,
        None => None,
    };
    let mut messages = tx.prepare(
        "SELECT id, type, data FROM session_message
        WHERE session_id = ?1 AND seq >= ?2 AND (?3 IS NULL OR id < ?3) ORDER BY seq",
    )?;
    let mut parts = tx.prepare(
        "SELECT data FROM session_part WHERE message_id = ?1 AND type = 'text' ORDER BY ordinal",
    )?;
    let mut rows = messages.query((&id, start.unwrap_or(i64::MIN), end))?;
    while let Some(row) = rows.next()? {
        let data: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        if data["summary"] == true || data["internal"] == true {
            continue;
        }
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
        && part["synthetic"] != true
        && part["ignored"] != true
        && let Some(text) = part["text"].as_str()
    {
        writeln!(out, "{}", clean(text))?;
    }
    Ok(())
}

#[cfg(test)]
mod import_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn imports_public_text_atomically_and_idempotently() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("lyon-import-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let result = exercise(&dir).await;
        std::fs::remove_dir_all(&dir)?;
        result
    }

    async fn exercise(dir: &Path) -> Result<()> {
        let path = dir.join("legacy.db");
        let db = Connection::open(&path)?;
        db.execute_batch(r#"
            CREATE TABLE session_v2(id, title, directory, parent_id, time_archived, time_updated);
            CREATE TABLE session_message(id, session_id, seq, type, data);
            CREATE TABLE session_part(message_id, ordinal, type, data);
            INSERT INTO session_message VALUES
                ('u','s',3,'user','{"text":"question\u001b\u0007"}'),
                ('a','s',20,'assistant','{"content":[{"type":"text","text":"tail"},{"type":"tool","text":"secret"}]}'),
                ('c','s',26,'compaction','{"summary":"internal"}'),
                ('summary','s',27,'assistant','{"summary":true,"content":[{"type":"text","text":"internal"}]}');
            INSERT INTO session_part VALUES
                ('a',2,'text','{"type":"text","text":"middle"}'),
                ('a',0,'reasoning','{"type":"reasoning","text":"internal"}'),
                ('a',1,'text','{"type":"text","text":"first\u0000"}'),
                ('a',3,'text','{"type":"text","text":"internal","synthetic":true}');
        "#)?;
        let cwd = std::env::current_dir()?.canonicalize()?;
        db.execute("INSERT INTO session_v2 VALUES ('s','title',?1,NULL,NULL,1),('child','child',?1,'s',NULL,2),('old','old',?1,NULL,1,3),('other','other','/elsewhere',NULL,NULL,4)", [cwd.to_str().unwrap()])?;
        drop(db);
        let before = std::fs::read(&path)?;
        let store = crate::store::Store::open(&dir.join("new.db"))?;
        assert_eq!(import(&path, &store, None).await?, 1);
        assert_eq!(store.list().await?, vec![("s".into(), "title".into())]);
        let expected = vec![
            json!({"role":"user","content":"question"}),
            json!({"role":"assistant","content":"first\nmiddle\ntail"}),
        ];
        assert_eq!(store.load("s").await?, expected);
        assert_eq!(import(&path, &store, None).await?, 0);
        assert_eq!(import(&path, &store, Some("child")).await?, 1);
        assert_eq!(import(&path, &store, Some("other")).await?, 1);
        assert!(import(&path, &store, Some("missing")).await.is_err());
        assert_eq!(std::fs::read(&path)?, before);
        let db = Connection::open(&path)?;
        db.execute(
            "INSERT INTO session_v2 VALUES ('before-conflict','new',?1,NULL,NULL,0)",
            [cwd.to_str().unwrap()],
        )?;
        db.execute(
            "UPDATE session_message SET data = '{\"text\":\"changed\"}' WHERE id = 'u'",
            [],
        )?;
        drop(db);
        assert!(import(&path, &store, None).await.is_err());
        assert!(store.load("before-conflict").await.is_err());
        assert_eq!(store.load("s").await?, expected);
        let missing = dir.join("missing.db");
        assert!(import(&missing, &store, None).await.is_err());
        assert!(!missing.exists());
        Ok(())
    }

    #[test]
    fn tri41_replay_limit_counts_only_visible_messages() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("lyon-show-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let result = tri41_exercise(&dir);
        std::fs::remove_dir_all(&dir)?;
        result
    }

    fn tri41_exercise(dir: &Path) -> Result<()> {
        let path = dir.join("legacy.db");
        let db = Connection::open(&path)?;
        db.execute_batch(r#"
            CREATE TABLE session_v2(id, title, directory, parent_id, time_archived, time_updated);
            CREATE TABLE session_message(id, session_id, seq, type, data);
            CREATE TABLE session_part(message_id, ordinal, type, data);
            INSERT INTO session_message VALUES
                ('u','s',3,'user','{"text":"question\u001b\u0007"}'),
                ('a','s',20,'assistant','{"content":[{"type":"text","text":"tail"},{"type":"tool","text":"secret"}]}'),
                ('c','s',26,'compaction','{"summary":"internal"}'),
                ('summary','s',27,'assistant','{"summary":true,"content":[{"type":"text","text":"internal"}]}'),
                ('internal','s',28,'assistant','{"internal":true,"content":[{"type":"text","text":"internal"}]}');
            INSERT INTO session_part VALUES
                ('a',2,'text','{"type":"text","text":"middle"}'),
                ('a',1,'text','{"type":"text","text":"first\u0000"}');
        "#)?;
        let cwd = std::env::current_dir()?.canonicalize()?;
        db.execute(
            "INSERT INTO session_v2 VALUES ('s','title',?1,NULL,NULL,1)",
            [cwd.to_str().unwrap()],
        )?;
        drop(db);
        let replay = |limit: Option<i64>| -> Result<String> {
            let mut out = Vec::new();
            show(&path, false, Some("s"), limit, false, &mut out)?;
            Ok(String::from_utf8(out)?)
        };
        assert_eq!(replay(Some(1))?, "正在压缩上下文\n");
        assert_eq!(
            replay(Some(2))?,
            "first\nmiddle\ntail\n正在压缩上下文\n"
        );
        let full = "› question\nfirst\nmiddle\ntail\n正在压缩上下文\n";
        assert_eq!(replay(Some(5))?, full);
        assert_eq!(replay(None)?, full);
        Ok(())
    }
}
