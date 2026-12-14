use rusqlite::Connection;
use std::{fs, process::Command};

#[test]
fn replay_is_read_only_and_only_shows_public_text() {
    let dir = std::env::temp_dir().join(format!("lyon-rust-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("fixture.db");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lyon-rust"))
            .current_dir(&dir)
            .env("LYON_RUST_DB", &path)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&["-c"]).status.success());
    assert!(!path.exists());
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        r#"
        CREATE TABLE session_v2(id, title, directory, parent_id, time_archived, time_updated);
        CREATE TABLE session_message(id, session_id, seq, type, data);
        CREATE TABLE session_part(message_id, ordinal, type, data);
        INSERT INTO session_message VALUES
            ('a','s',20,'assistant','{"content":[{"type":"text","text":"尾"}]}'),
            ('b','s',3,'user','{"text":"问题\u001b[2J"}'),
            ('c','s',26,'compaction','{"status":"completed","summary":"internal"}');
        INSERT INTO session_part VALUES
            ('a',2,'text','{"type":"text","text":"中"}'),
            ('a',0,'reasoning','{"type":"reasoning","text":"internal"}'),
            ('a',1,'text','{"type":"text","text":"首"}');
    "#,
    )
    .unwrap();
    db.execute("INSERT INTO session_v2 VALUES ('s','测试',?1,NULL,NULL,1),('child','子任务',?1,'s',NULL,2),('old','归档',?1,NULL,1,3)", [dir.canonicalize().unwrap().to_str().unwrap()]).unwrap();
    drop(db);
    let original = fs::read(&path).unwrap();
    assert_eq!(run(&["--list"]).stdout, "s\t测试\n".as_bytes());
    assert_eq!(
        run(&["-c"]).stdout,
        "› 问题[2J\n首\n中\n尾\n✓ 上下文已压缩\n".as_bytes()
    );
    assert_eq!(
        run(&["-s", "s", "--replay-limit", "2"]).stdout,
        "首\n中\n尾\n✓ 上下文已压缩\n".as_bytes()
    );
    assert!(!run(&["-s", "missing"]).status.success());
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_dir_all(dir).unwrap();
}
