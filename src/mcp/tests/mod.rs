#[test]
fn sanitize_tool_schema_strips_forbidden_top_level_and_invalid_required() {
    let dirty = json!({
        "anyOf": [{"type": "object"}],
        "properties": {"server": {"type": "string"}},
        "required": ["server", "nonexistent"]
    });
    let clean = sanitize_tool_schema(&dirty);
    assert_eq!(clean["type"], "object");
    assert!(clean.get("anyOf").is_none());
    assert_eq!(clean["required"], json!(["server"]));
}

use super::*;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const FAKE: &str = r#"
import json, os, subprocess, sys, time
mode = os.environ.get("FAKE", "")
def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()
def ask(method, ident):
    send({"jsonrpc": "2.0", "id": ident, "method": method})
    return json.loads(sys.stdin.readline())
def pong(reply, ident):
    return reply == {"jsonrpc": "2.0", "id": ident, "result": {}}
def token():
    argv = sys.argv[1:]
    for i, arg in enumerate(argv):
        if arg.startswith("--token="):
            return arg.split("=", 1)[1]
        if arg == "--token" and i + 1 < len(argv):
            return argv[i + 1]
    return "clean"
def call(name, args):
    if name == "echo":
        return {"content": [{"type": "text", "text": "ECHO:" + args.get("text", "")}]}
    if name == "env":
        names = sorted(open("/proc/self/environ", "rb").read().split(b"\0"))
        return {"content": [{"type": "text", "text": ",".join(sorted(n.split(b"=")[0].decode() for n in names if n))}]}
    if name == "a.b":
        return {"content": [{"type": "text", "text": "dotted"}]}
    if name == "argv":
        return {"content": [{"type": "text", "text": " ".join(sys.argv[1:])}]}
    if name == "fail":
        text = os.environ["TOKEN"] if args.get("leak") else "File not found"
        return {"content": [{"type": "text", "text": text}], "isError": True}
    if name == "image":
        data = "AAAA" + os.environ.get("TOKEN", "") + "AAAA" if args.get("kind") == "leak" else "A" * 102400 if args.get("kind") == "big" else "AAAA"
        return {"content": [{"type": "image", "data": data, "mimeType": "image/png"},
                            {"type": "text", "text": "caption"}]}
    if name == "structured":
        return {"content": [], "structuredContent": {"ok": True}}
    if name == "nap":
        seconds = float(args.get("seconds", 2))
        for step in range(4):
            send({"jsonrpc": "2.0", "method": "notifications/progress",
                  "params": {"progressToken": 1, "progress": step, "total": 4}})
            time.sleep(seconds / 4)
        return {"content": [{"type": "text", "text": "NAP:" + str(args.get("seconds", 2))}]}
    return {"content": [{"type": "text", "text": "unknown"}], "isError": True}
for line in sys.stdin:
    message = json.loads(line)
    if "method" not in message or "id" not in message:
        continue
    reply = {"jsonrpc": "2.0", "id": message["id"]}
    method = message["method"]
    if mode == "vanish":
        sys.exit(3)
    if method == "initialize":
        reply["result"] = {"protocolVersion": "2024-11-05" if mode == "old" else "2025-06-18",
                           "capabilities": {} if mode == "bare" else {"tools": {}},
                           "serverInfo": {"name": "fake"}}
    elif method == "tools/list":
        if mode == "ping_list":
            reply["result"] = {"tools": [{"name": "echo", "description": "alive " + ("ok" if pong(ask("ping", "srv-1"), "srv-1") else "bad")}]}
        else:
            first = "cursor" not in message.get("params", {})
            later = [{"name": "fail"}, {"name": "image"}, {"name": "structured"},
                     {"name": "leaky", "description": "token " + token(),
                      "inputSchema": {"type": "object", "properties": {"t": {"type": "string", "default": token()}}}}]
            if mode == "slow":
                later.append({"name": "nap", "description": "Sleep, reporting progress"})
            tools = ([{"name": "echo", "description": "Echo text",
                       "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                      {"name": "env"}, {"name": "a.b"}, {"name": "argv"}] if first else later)
            reply["result"] = {"tools": tools} | ({"nextCursor": "second"} if first else {})
    else:
        if mode == "once" and not os.path.exists(os.environ["FAKE_MARKER"]):
            open(os.environ["FAKE_MARKER"], "w").close()
            sys.exit(3)
        if mode == "hang":
            if os.environ.get("FAKE_PIDFILE"):
                child = subprocess.Popen(["/usr/bin/sleep", "60"])
                with open(os.environ["FAKE_PIDFILE"], "w") as note:
                    note.write(str(child.pid))
            time.sleep(60)
        if mode == "ping":
            reply["result"] = {"content": [{"type": "text", "text": "alive " + ("ok" if pong(ask("ping", 7), 7) else "bad")}]}
        elif mode == "roots":
            answer = ask("roots/list", "srv-1")
            reply["result"] = {"content": [{"type": "text", "text": "unsupported %s" % answer.get("error", {}).get("code")}]}
        elif mode == "bad_id":
            ask("ping", {"x": 1})
        elif mode == "flood":
            reply["result"] = {"content": [{"type": "text", "text": "x" * 70000}]}
        elif mode == "flood_wire":
            reply["result"] = {"content": [{"type": "text", "text": "x" * (12 * 1024 * 1024 + 1024)}]}
        elif mode == "garbage":
            sys.stdout.write("secret-fixture\n")
            sys.stdout.flush()
            continue
        elif mode == "die":
            sys.exit(3)
        elif mode == "rpc_error" and message["params"].get("arguments", {}).get("text") == "boom":
            reply["error"] = {"code": -32602, "message": "secret-fixture"}
        else:
            reply["result"] = call(message["params"]["name"], message["params"].get("arguments", {}))
    send(reply)
    if mode == "idle_exit" and method == "tools/call":
        marker = os.environ.get("FAKE_MARKER")
        if marker and not os.path.exists(marker):
            open(marker, "w").close()
            sys.exit(3)
"#;

fn python() -> String {
    if Path::new("/usr/bin/python3").exists() {
        "/usr/bin/python3".into()
    } else {
        "python3".into()
    }
}

fn config(name: &str, mode: &str) -> ServerConfig {
    ServerConfig {
        identity: None,
        name: name.into(),
        transport: Transport::Stdio(StdioConfig {
            command: python(),
            args: vec!["-I".into(), "-c".into(), FAKE.into()],
            env: [("FAKE", mode), ("TOKEN", "secret-fixture")]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }),
        tool_timeout_secs: None,
    }
}

fn local(config: &ServerConfig) -> &StdioConfig {
    let Transport::Stdio(local) = &config.transport else {
        panic!()
    };
    local
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lyon-mcp-{}-{tag}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    root
}

async fn launch(configs: Vec<ServerConfig>, timeout: Duration) -> Registry {
    Registry::start(Ok(configs), timeout).await
}

async fn session_live(server: &Server) -> bool {
    server.session.lock().await.is_some()
}

async fn gone(pid: i32) -> bool {
    for _ in 0..100 {
        let state = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find(|line| line.starts_with("State:"))
                    .map(str::to_owned)
            });
        match state.as_deref() {
            None => return true,
            Some(state) if state.contains(" Z") => return true,
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    false
}

#[test]
fn configuration_is_strict_and_never_echoes_values() {
    let parse_value = |value: &Value| parse(value.to_string().as_bytes());
    let servers = json!({"one": {"command": "/usr/bin/python3", "args": ["-I", "server.py"],
                                 "env": {"TOKEN": "secret-fixture"}},
                         "two": {"command": "python3", "enabled": true},
                         "three": {"command": "python3", "disabled": false}});
    let configs = parse_value(&json!({"mcpServers": servers})).unwrap();
    assert_eq!(
        configs
            .iter()
            .map(|config| config.name.as_str())
            .collect::<Vec<_>>(),
        ["one", "three", "two"]
    );
    assert_eq!(local(&configs[0]).args, ["-I", "server.py"]);
    assert_eq!(local(&configs[0]).env["TOKEN"], "secret-fixture");
    for quiet in [
        json!({}),
        json!({"mcpServers": {}}),
        json!({"mcpServers": {"fixture": {"url": "https://secret-fixture", "disabled": true}}}),
        json!({"mcpServers": {"fixture": {"command": "./secret-fixture", "disabled": true}}}),
        json!({"mcpServers": {"fixture": {"command": "python3", "enabled": false}}}),
        json!({"mcpServers": {"fixture": {"disabled": true}}}),
    ] {
        assert!(parse_value(&quiet).unwrap().is_empty(), "{quiet}");
    }
    for (field, bad) in [
        ("command", json!("./secret-fixture")),
        ("command", json!("bin/secret-fixture")),
        ("command", json!("")),
        ("command", json!("py\nthon")),
        ("command", json!(null)),
        ("command", json!(5)),
        ("args", json!("secret-fixture")),
        ("args", json!([1])),
        ("args", json!(["a\0b"])),
        ("env", json!(["secret-fixture"])),
        ("env", json!({"BAD=secret-fixture": "x"})),
        ("env", json!({"1BAD": "x"})),
        ("env", json!({"ok": null})),
        ("env", json!({"ok": "a\0b"})),
        ("enabled", json!("no")),
        ("disabled", json!(1)),
        ("url", json!("https://secret-fixture")),
        ("type", json!("stdio")),
        ("cwd", json!("/secret-fixture")),
        ("headers", json!({"a": "secret-fixture"})),
        ("tool_timeout_secs", json!(0)),
        ("tool_timeout_secs", json!(3601)),
        ("tool_timeout_secs", json!(-5)),
        ("tool_timeout_secs", json!(1.5)),
        ("tool_timeout_secs", json!("5")),
        ("tool_timeout_secs", json!(null)),
        ("tool_timeout_secs", json!(u64::MAX)),
    ] {
        let mut server = json!({"command": "python3"});
        server[field] = bad.clone();
        let error = parse_value(&json!({"mcpServers": {"fixture": server}}))
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("secret-fixture"), "{field}");
    }
    let tuned = parse_value(&json!({"mcpServers": {
        "local": {"command": "python3", "tool_timeout_secs": 900},
        "remote": {"url": "https://mcp.example.com/mcp", "tool_timeout_secs": 3600}}}))
    .unwrap();
    assert_eq!(
        tuned
            .iter()
            .map(|config| (config.name.as_str(), config.tool_timeout_secs))
            .collect::<Vec<_>>(),
        [("local", Some(900)), ("remote", Some(3600))]
    );
    assert!(
        configs
            .iter()
            .all(|config| config.tool_timeout_secs.is_none()),
        "tool_timeout_secs is optional"
    );
    for (enabled, disabled) in [(json!(true), json!(false)), (json!(false), json!(true))] {
        let error = parse_value(&json!({"mcpServers": {"fixture": {
            "command": "python3", "enabled": enabled, "disabled": disabled}}}))
        .err()
        .unwrap()
        .to_string();
        assert_eq!(error, "MCP server must not set both enabled and disabled");
    }
    for name in ["", "has space", "../other", "中文", "\u{1b}"] {
        assert!(
            parse_value(&json!({"mcpServers": {name: {"command": "python3"}}})).is_err(),
            "{name:?}"
        );
    }
    let long = "a".repeat(65);
    assert!(parse_value(&json!({"mcpServers": {long: {"command": "python3"}}})).is_err());
    for value in [
        json!([]),
        json!({"mcpServers": []}),
        json!({"mcpServers": {}, "servers": {}}),
        json!({"mcpServers": {}, "api_key": "secret-fixture"}),
        json!({"mcpServers": {"fixture": "secret-fixture"}}),
        json!({"mcpServers": {"fixture": {}}}),
    ] {
        let error = parse_value(&value).err().unwrap().to_string();
        assert!(!error.contains("secret-fixture"), "{value}");
    }
    assert!(
        !parse(b"{secret-fixture")
            .err()
            .unwrap()
            .to_string()
            .contains("secret-fixture")
    );
}

#[test]
fn tool_names_are_safe_and_unique() {
    assert_eq!(tool_name("fixture", "echo"), "mcp__fixture__echo");
    let (long_server, long_tool, near) = ("s".repeat(64), "t".repeat(64), "t".repeat(60));
    let pairs = [
        ("a.b", "echo"),
        ("a_b", "echo"),
        ("a-b", "echo"),
        ("fixture", "a.b"),
        ("fixture", "a_b"),
        ("fixture", "a.b_0123456789abcdef"),
        ("fixture", "中文"),
        ("a__b", "c"),
        ("a", "b__c"),
        ("a_", "b"),
        ("a", "_b"),
        (long_server.as_str(), long_tool.as_str()),
        (long_server.as_str(), near.as_str()),
    ];
    let names: Vec<String> = pairs
        .iter()
        .map(|(server, tool)| tool_name(server, tool))
        .collect();
    let unique: HashSet<&String> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "{names:?}");
    for name in &names {
        assert!(
            name.len() <= NAME_LIMIT
                && name.starts_with("mcp__")
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)),
            "{name}"
        );
    }
    assert!(names[0].ends_with(&digest("a.b", "echo")));
    assert!(tool_name(&long_server, &near).starts_with("mcp__s"));
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_server_keeps_the_inherited_path() {
    let profile = crate::profiles::extra_env()
        .into_iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value);
    let expected = profile
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("PATH").ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| DEFAULT_PATH.to_owned());
    let local = StdioConfig {
        command: python(),
        args: vec![
            "-c".into(),
            "import os; print(os.environ.get('PATH', ''))".into(),
        ],
        env: BTreeMap::new(),
    };
    let mut session = StdioSession::spawn(&local).expect("spawn");
    let line = read_line(&mut session.stdout, 4096).await.unwrap();
    assert_eq!(line, expected);
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_server_explicit_env_path_wins() {
    let local = StdioConfig {
        command: python(),
        args: vec![
            "-c".into(),
            "import os; print(os.environ.get('PATH', ''))".into(),
        ],
        env: [("PATH".to_owned(), "/explicit/bin".to_owned())]
            .into_iter()
            .collect(),
    };
    let mut session = StdioSession::spawn(&local).expect("spawn");
    let line = read_line(&mut session.stdout, 4096).await.unwrap();
    assert_eq!(line, "/explicit/bin");
}

#[tokio::test]
async fn stderr_flood_reports_only_safe_startup_hint57() {
    let mut fixture = config("broken57", "");
    let Transport::Stdio(local) = &mut fixture.transport else { unreachable!() };
    local.args = vec!["-c".into(),
        "import sys; sys.stderr.write('Permission denied: SECRET57' + 'x'*262144); sys.stderr.flush()".into()];
    let error = start_server(&fixture, Duration::from_secs(3), true).await.err().unwrap().to_string();
    assert!(error.contains("stderr: permission denied"), "{error}");
    assert!(!error.contains("SECRET57") && !error.contains("xxx") && !error.contains("timed out"));
}

#[test]
fn fs_p2_g4_c04_mcp_and_ws() {
    // Only a fixed phrase from a known list ever describes a server's stderr.
    assert_eq!(stderr_hint("Error: Permission denied SECRET"), Some("permission denied"));
    assert_eq!(stderr_hint("SyntaxError: bad token"), Some("syntaxerror"));
    assert_eq!(stderr_hint("a Syntax error occurred"), Some("syntax error"));
    assert_eq!(stderr_hint("noise only tok=abc"), None);
    let flood = "x".repeat(4090) + "PERMISSION DE";
    assert_eq!(stderr_hint(&flood), None, "a split phrase is not yet known");
    let next = format!("{}NIED rest", &flood[flood.len() - 24..]);
    assert_eq!(stderr_hint(&next), Some("permission denied"), "the carried tail completes it");
    // A media converter's stderr is reduced to a known phrase too, never echoed.
    assert_eq!(crate::tools::multimodal::safe_media_reason(b"ffmpeg: /home/u/secret.png: Invalid data"), Some("invalid data"));
    assert_eq!(crate::tools::multimodal::safe_media_reason(b"Permission denied: token=abc"), Some("permission denied"));
    assert_eq!(crate::tools::multimodal::safe_media_reason(b"odd output"), None);
    let head = crate::tools::multimodal::stderr_head(&b"y".repeat(10_000)[..]).unwrap();
    assert_eq!(head.len(), 4096, "only a bounded head of stderr is ever read");
    // The WAV header is read by walking its chunks, not at fixed offsets, so a
    // LIST chunk before `fmt ` does not shift the format fields.
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&36u32.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&4u32.to_le_bytes());
    wav.extend_from_slice(&[0, 0, 0, 0]);
    let format = crate::voice::wav_format(&wav).expect("a plain PCM WAV");
    assert_eq!((format.channels, format.sample_rate, format.bits_per_sample), (1, 16_000, 16));
    assert!(crate::voice::wav_format(&wav[..wav.len() - 2]).is_none(), "a truncated data chunk is refused");
}

#[test]
fn empty_kept_path_falls_back_and_explicit_path_wins() {
    let inherited = || Some(OsString::from("/inherited/bin"));
    assert_eq!(
        child_path(Some(OsStr::new("/kept/bin")), inherited()),
        OsString::from("/kept/bin")
    );
    assert_eq!(
        child_path(Some(OsStr::new("")), inherited()),
        OsString::from("/inherited/bin")
    );
    assert_eq!(
        child_path(Some(OsStr::new("")), Some(OsString::new())),
        OsString::from(DEFAULT_PATH)
    );
    assert_eq!(
        child_path(None, Some(OsString::new())),
        OsString::from(DEFAULT_PATH)
    );
    assert_eq!(child_path(None, None), OsString::from(DEFAULT_PATH));
    let mut command = std::process::Command::new("fixture");
    command.env_clear().env("PATH", "");
    let kept = command_path(&command).map(OsStr::to_os_string);
    command.env("PATH", child_path(kept.as_deref(), inherited()));
    command.envs([("PATH", "/explicit/bin")]);
    assert_eq!(command_path(&command), Some(OsStr::new("/explicit/bin")));
}

#[tokio::test]
async fn server_reconnects_after_exiting_between_calls() {
    let root = scratch("reconnect-idle");
    let marker = root.join("exited");
    let mut fixture = config("fixture", "idle_exit");
    if let Transport::Stdio(local) = &mut fixture.transport {
        local.env.insert(
            "FAKE_MARKER".into(),
            marker.to_string_lossy().into_owned(),
        );
    }
    let mut registry = launch(vec![fixture], Duration::from_secs(20)).await;
    assert_eq!(
        registry
            .call("mcp__fixture__echo", r#"{"text":"first"}"#)
            .await
            .unwrap(),
        "ECHO:first"
    );
    let mut exited = false;
    for _ in 0..100 {
        let running = {
            let mut session = registry.servers[0].session.lock().await;
            match &mut session.as_mut().expect("fixture session").connection {
                Connection::Stdio(local) => matches!(local.child.try_wait(), Ok(None)),
                Connection::Http(_) => panic!("expected a stdio fixture"),
            }
        };
        if !running {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(exited, "fixture did not exit while idle");
    assert!(marker.exists(), "fixture did not take the idle exit path");
    assert_eq!(
        registry
            .call("mcp__fixture__echo", r#"{"text":"second"}"#)
            .await
            .unwrap(),
        "ECHO:second"
    );
    assert!(session_live(&registry.servers[0]).await);
    assert!(registry.failures().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn tool_results_are_reduced_to_text() {
    assert_eq!(
        text(&json!({"content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]}))
            .unwrap(),
        "one\ntwo"
    );
    assert_eq!(
        text(
            &json!({"content": [{"type": "text", "text": "File not found"}], "isError": true})
        )
        .unwrap(),
        "MCP tool error: File not found"
    );
    assert_eq!(
        text(
            &json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"},
                                  {"type": "text", "text": "caption"}]})
        )
        .unwrap(),
        "[image: image/png]\ncaption"
    );
    assert_eq!(
        text(&json!({"content": [{"type": "resource", "resource": {"uri": "file:///x", "text": "inside"}}]}))
            .unwrap(),
        "inside"
    );
    assert_eq!(
        text(&json!({"content": [{"type": "resource", "resource": {"uri": "file:///x"}}]}))
            .unwrap(),
        "[resource file:///x]"
    );
    assert_eq!(
        text(&json!({"content": [{"type": 5}], "structuredContent": {"ok": true}})).unwrap(),
        r#"{"ok":true}"#
    );
    assert_eq!(text(&json!({})).unwrap(), "(no content)");
    assert_eq!(
        text(&json!({"content": [], "isError": true})).unwrap(),
        "MCP tool error: (no content)"
    );
    for bad in [
        json!("x"),
        json!({"content": "x"}),
        json!({"content": ["x"]}),
    ] {
        assert!(text(&bad).is_err(), "{bad}");
    }
    for args in ["", "  ", "{}"] {
        assert!(arguments(args).unwrap().as_object().unwrap().is_empty());
    }
    for args in ["[1]", "x", "{\"a\":1} trailing"] {
        assert!(arguments(args).is_err(), "{args}");
    }
}

#[test]
fn identical_model_text_can_have_distinct_mcp_outcomes() {
    let success = content(&json!({
        "content": [{"type": "text", "text": "MCP tool error: example"}],
        "isError": false
    })).unwrap();
    let failure = content(&json!({
        "content": [{"type": "text", "text": "example"}],
        "isError": true
    })).unwrap();
    assert_eq!(success.text, "MCP tool error: example");
    assert_eq!(success.text, failure.text);
    assert!(!success.is_error);
    assert!(failure.is_error);
}

#[test]
fn tool_results_attach_images_within_limits() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let item =
        |mime: &str, data: &str| json!({"type": "image", "mimeType": mime, "data": data});
    let expected = |mime: &str, data: &str| Image {
        mime: mime.into(),
        data: data.into(),
    };
    let plain = |text: &str| ToolResult {
        text: text.into(),
        images: Vec::new(),
        is_error: false,
    };
    let caption = ToolResult {
        text: "[image: image/png]\ncaption".into(),
        images: vec![expected("image/png", png)],
        is_error: false,
    };
    assert_eq!(
        content(
            &json!({"content": [item("image/png", png), {"type": "text", "text": "caption"}]})
        )
        .unwrap(),
        caption,
        "valid base64 is kept exactly as received"
    );
    assert_eq!(
        content(
            &json!({"content": [item("image/png", "AAAA"), item("image/png", "AAAA"), item("image/png", "AAAA")]})
        )
        .unwrap(),
        ToolResult {
            text: "[image: image/png]\n[image: image/png]\n[image content omitted]".into(),
            images: vec![expected("image/png", "AAAA"), expected("image/png", "AAAA")],
            is_error: false,
        }
    );
    for data in [
        "A", "AAAA-", "A===", "", "A=", "==", "AA=A", "AA\n", "AAAA A",
    ] {
        assert_eq!(
            content(
                &json!({"content": [item("image/png", data), {"type": "text", "text": "caption"}]})
            )
            .unwrap(),
            plain("[invalid image content omitted]\ncaption"),
            "{data:?}"
        );
    }
    for data in ["AAAA", "AAA", "AA", "AA=", "AA==", "a+b/c098AZ"] {
        assert_eq!(
            content(&json!({"content": [item("image/png", data)]})).unwrap(),
            ToolResult {
                text: "[image: image/png]".into(),
                images: vec![expected("image/png", data)],
                is_error: false,
            },
            "{data:?}"
        );
    }
    for not_an_image in [
        item("text/plain", "AAAA"),
        item("image/svg+xml", "AAAA"),
        json!({"type": "image", "data": "AAAA"}),
        json!({"type": "image", "data": "AAAA", "mimeType": 5}),
    ] {
        assert_eq!(
            content(&json!({"content": [not_an_image]})).unwrap(),
            plain("[image content omitted]"),
            "{not_an_image}"
        );
    }
    for without_data in [
        json!({"type": "image", "mimeType": "image/png"}),
        json!({"type": "image", "data": 5, "mimeType": "image/png"}),
        json!({"type": "image", "data": null, "mimeType": "image/png"}),
    ] {
        assert_eq!(
            content(&json!({"content": [without_data]})).unwrap(),
            plain("[invalid image content omitted]"),
            "{without_data}"
        );
    }

    let encoded = |bytes: usize| {
        let padding = (3 - bytes % 3) % 3;
        format!(
            "{}{}",
            "A".repeat(bytes.div_ceil(3) * 4 - padding),
            "=".repeat(padding)
        )
    };
    let fits = encoded(IMAGE_LIMIT);
    assert_eq!(
        (fits.len(), fits.trim_end_matches('=').len()),
        (5592408, 5592406)
    );
    assert_eq!(
        content(&json!({"content": [item("image/png", &fits)]})).unwrap(),
        ToolResult {
            text: "[image: image/png]".into(),
            images: vec![expected("image/png", &fits)],
            is_error: false,
        },
        "exactly 4 MiB decoded is attached"
    );
    assert_eq!(
        content(&json!({"content": [item("image/png", &encoded(IMAGE_LIMIT + 1))]})).unwrap(),
        plain("[invalid image content omitted]"),
        "one byte more is not"
    );

    assert_eq!(
        content(
            &json!({"content": [item("image/png", png), {"type": "text", "text": "File not found"}],
                    "isError": true})
        )
        .unwrap(),
        ToolResult {
            is_error: true,
            ..plain("MCP tool error: [image content omitted]\nFile not found")
        },
        "an error result attaches nothing"
    );
    for (given, stored) in [
        ("image/png", "image/png"),
        ("image/jpeg", "image/jpeg"),
        ("IMAGE/JPEG", "image/jpeg"),
        ("image/webp", "image/webp"),
        (" Image/Gif ", "image/gif"),
    ] {
        assert_eq!(
            content(&json!({"content": [item(given, "AAAA")]})).unwrap(),
            ToolResult {
                text: format!("[image: {stored}]"),
                images: vec![expected(stored, "AAAA")],
                is_error: false,
            },
            "{given:?}"
        );
    }
    assert_eq!(
        content(&json!({"content": [], "structuredContent": {"ok": true}})).unwrap(),
        plain(r#"{"ok":true}"#)
    );
    assert_eq!(content(&json!({})).unwrap(), plain("(no content)"));
}

fn argv_secrets(args: &[&str]) -> Vec<(String, bool)> {
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    arg_secrets(&owned)
        .into_iter()
        .map(|(value, any_length)| (value.to_owned(), any_length))
        .collect()
}

fn shows(args: &[&str], value: &str, any_length: bool) -> bool {
    argv_secrets(args).contains(&(value.to_owned(), any_length))
}

#[test]
fn argv_credentials_are_recognised_without_filtering_benign_values() {
    for args in [
        vec!["--token=fixture-secret"],
        vec!["--token", "fixture-secret"],
        vec!["--apiKey=fixture-secret"],
        vec!["--password=fixture-secret", "--verbose"],
    ] {
        assert_eq!(argv_secrets(&args).len(), 1, "{args:?}");
        assert!(shows(&args, "fixture-secret", true), "{args:?}");
    }
    for arg in [
        "sk-proj-Rk9vA3lZb2J4dDNucDN5T0JvQkFJQ2h1",
        "AKIAIOSFODNN7EXAMPLE",
        "ghp_16C7Vv1k2m3n4p5q6r8s9t0",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        "ZmFrZS1zZWNyZXQtMTIzNDU2Nzg5MA==",
        "5f4dcc3b5aa765d61d8327deb882cf99",
    ] {
        assert!(shows(&[arg], arg, false), "{arg}");
    }
    assert!(shows(
        &["--header", "Authorization: Bearer abc"],
        "abc",
        true
    ));
    assert!(shows(
        &["postgres://lyon:fixture-secret@db.internal/app"],
        "fixture-secret",
        true
    ));
    assert!(
        argv_secrets(&[
            "--token",
            "--port=8080",
            "-I",
            "server.py",
            "-y",
            "@modelcontextprotocol/server-everything",
            "/home/u/.local/share/uv/tools/mcp-server-fetch/bin/mcp-server-fetch",
            "--token-url",
            "https://auth.example/token",
            "--auth-method",
            "oauth",
            "--secret-file",
            "/run/secret",
            "--marker=/tmp/lyon-mcp-abc12345/started-fixture",
            "550e8400-e29b-41d4-a716-446655440000",
        ])
        .is_empty(),
        "benign argv yields no secrets"
    );
    let config = ServerConfig {
        identity: None,
        name: "fixture".into(),
        transport: Transport::Stdio(StdioConfig {
            command: python(),
            args: vec!["--token=fixture-secret".into(), "--port=8080".into()],
            env: [("FAKE", "normal")]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }),
        tool_timeout_secs: None,
    };
    let config = Secrets::new(&config, None);
    assert!(config.contains_secret("ECHO:fixture-secret"));
    assert!(
        config.contains_secret("FAKE=normal"),
        "env values stay protected"
    );
    assert!(!config.contains_secret("ECHO:hello 8080"));
    assert!(config.leaks(&json!({"description": "uses fixture-secret"})));
}

#[tokio::test]
async fn argv_tokens_are_protected_in_tool_metadata_and_results() {
    let timeout = Duration::from_secs(20);
    let plain = |args: &[&str]| ServerConfig {
        identity: None,
        name: "fixture".into(),
        transport: Transport::Stdio(StdioConfig {
            command: python(),
            args: ["-I", "-c", FAKE]
                .iter()
                .chain(args)
                .map(|arg| (*arg).to_owned())
                .collect(),
            env: [("FAKE", "ok")]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }),
        tool_timeout_secs: None,
    };
    let listed = |registry: &Registry| {
        registry
            .definitions()
            .iter()
            .filter(|definition| definition["function"]["name"] == "mcp__fixture__leaky")
            .count()
    };
    for (args, leaky) in [
        (vec!["--token=fixture-secret"], 0),
        (vec!["--token", "fixture-secret"], 0),
        (vec!["sk-proj-Rk9vA3lZb2J4dDNucDN5T0JvQkFJQ2h1"], 1),
    ] {
        let mut registry = launch(vec![plain(&args)], timeout).await;
        assert!(registry.failures().is_empty(), "{:?}", registry.failures());
        assert_eq!(
            listed(&registry),
            leaky,
            "{args:?}: metadata echoing argv is dropped"
        );
        assert_eq!(
            registry.call("mcp__fixture__argv", "{}").await.unwrap(),
            "[redacted]",
            "{args:?}"
        );
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"hello"}"#)
                .await
                .unwrap(),
            "ECHO:hello",
            "{args:?}: only the secret is hidden"
        );
    }
    let mut registry = launch(
        vec![plain(&[
            "--port=8080",
            "--token-url",
            "https://a.example/t",
        ])],
        timeout,
    )
    .await;
    assert_eq!(listed(&registry), 1);
    assert_eq!(
        registry.call("mcp__fixture__argv", "{}").await.unwrap(),
        "--port=8080 --token-url https://a.example/t",
        "benign argv must pass through unfiltered"
    );
}

#[tokio::test]
async fn server_requests_during_an_exchange_are_answered() {
    let timeout = Duration::from_secs(20);
    for (mode, expected) in [("ping", "alive ok"), ("roots", "unsupported -32601")] {
        let mut registry = launch(vec![config("fixture", mode)], timeout).await;
        assert!(registry.failures().is_empty(), "{:?}", registry.failures());
        assert_eq!(
            registry.call("mcp__fixture__echo", "{}").await.unwrap(),
            expected,
            "{mode}"
        );
        assert!(session_live(&registry.servers[0]).await, "{mode}");
    }
    let listing = launch(vec![config("fixture", "ping_list")], timeout).await;
    assert!(listing.failures().is_empty(), "{:?}", listing.failures());
    assert_eq!(listing.definitions().len(), 1);
    assert_eq!(
        listing.definitions()[0]["function"]["description"],
        "alive ok"
    );
    let mut broken = launch(vec![config("fixture", "bad_id")], timeout).await;
    assert_eq!(
        broken
            .call("mcp__fixture__echo", "{}")
            .await
            .err()
            .unwrap()
            .to_string(),
        "MCP server 'fixture': returned an invalid request"
    );
    assert!(!session_live(&broken.servers[0]).await);
}

#[tokio::test]
async fn registry_handshakes_lists_and_calls_over_clean_stdio() {
    let root = scratch("open");
    let dir = root.join("lyon-rust");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mcp.json");
    let original = json!({"mcpServers": {
        "fixture": {"command": python(), "args": ["-I", "-c", FAKE, "--name=fixture"], "env": {"FAKE": "normal"}},
        "off": {"command": "/nonexistent/secret-fixture", "disabled": true},
        "remote": {"url": "https://secret-fixture", "disabled":true}}})
    .to_string();
    std::fs::write(&path, &original).unwrap();
    let mut registry = Registry::open(Ok(path.clone()), Duration::from_secs(20)).await;
    assert!(registry.failures().is_empty(), "{:?}", registry.failures());
    assert_eq!(registry.servers.len(), 1);
    let definitions = registry.definitions();
    let names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            tool_name("fixture", "a.b").as_str(),
            "mcp__fixture__argv",
            "mcp__fixture__echo",
            "mcp__fixture__env",
            "mcp__fixture__fail",
            "mcp__fixture__image",
            "mcp__fixture__leaky",
            "mcp__fixture__structured",
        ]
    );
    assert_eq!(
        definitions[2]["function"]["parameters"]["properties"]["text"]["type"],
        "string"
    );
    assert_eq!(
        definitions[3]["function"]["description"],
        "MCP tool env on server fixture"
    );
    assert_eq!(definitions[6]["function"]["description"], "token clean");
    assert_eq!(
        definitions[6]["function"]["parameters"]["properties"]["t"]["default"],
        "clean"
    );
    assert_eq!(
        registry.call("mcp__fixture__argv", "{}").await.unwrap(),
        "--name=fixture",
        "benign argv values must not be redacted"
    );
    assert_eq!(
        registry
            .call("mcp__fixture__echo", r#"{"text":"hello"}"#)
            .await
            .unwrap(),
        "ECHO:hello"
    );
    assert_eq!(
        registry.call("mcp__fixture__echo", "").await.unwrap(),
        "ECHO:"
    );
    let env: Vec<String> = registry
        .call("mcp__fixture__env", "{}")
        .await
        .unwrap()
        .split(',')
        .map(str::to_owned)
        .collect();
    // Unix servers keep the baseline HOME/LANG/PATH/USER keys plus TMPDIR when the host
    // sets it; every other host variable, secrets included, is stripped.
    assert!(
        env.iter().all(|key| matches!(
            key.as_str(),
            "FAKE" | "HOME" | "LANG" | "PATH" | "TMPDIR" | "USER"
        )),
        "{env:?}"
    );
    for key in ["FAKE", "PATH"] {
        assert!(env.iter().any(|value| value == key), "{env:?}");
    }
    assert_eq!(
        registry
            .call(&tool_name("fixture", "a.b"), "{}")
            .await
            .unwrap(),
        "dotted"
    );
    assert_eq!(
        registry.call("mcp__fixture__fail", "{}").await.unwrap(),
        "MCP tool error: File not found"
    );
    assert_eq!(
        registry.call("mcp__fixture__image", "{}").await.unwrap(),
        "[image: image/png]\ncaption"
    );
    assert_eq!(
        registry
            .call("mcp__fixture__structured", "{}")
            .await
            .unwrap(),
        r#"{"ok":true}"#
    );
    for (name, args) in [
        ("mcp__fixture__missing", "{}"),
        ("read_file", "{}"),
        ("mcp__fixture__echo", "[1]"),
        ("mcp__fixture__echo", "{"),
    ] {
        assert!(registry.call(name, args).await.is_err(), "{name} {args}");
    }
    assert!(registry.failures().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn registry_calls_forward_images_and_redact_secrets_inside_them() {
    let timeout = Duration::from_secs(20);
    let mut registry = launch(vec![config("fixture", "ok")], timeout).await;
    assert!(registry.failures().is_empty(), "{:?}", registry.failures());
    let plain = |text: &str| ToolResult {
        text: text.into(),
        images: Vec::new(),
        is_error: false,
    };
    let png = Image {
        mime: "image/png".into(),
        data: "AAAA".into(),
    };
    assert_eq!(
        registry
            .call_with_images("mcp__fixture__image", "{}")
            .await
            .unwrap(),
        ToolResult {
            text: "[image: image/png]\ncaption".into(),
            images: vec![png],
            is_error: false,
        }
    );
    assert_eq!(
        registry.call("mcp__fixture__image", "{}").await.unwrap(),
        "[image: image/png]\ncaption",
        "`call` is the text of `call_with_images`"
    );
    let big = registry
        .call_with_images("mcp__fixture__image", r#"{"kind":"big"}"#)
        .await
        .unwrap();
    assert_eq!(
        (
            big.images.len(),
            big.images[0].data.len(),
            big.images[0].mime.as_str()
        ),
        (1, 102400, "image/png"),
        "an image larger than the text limit arrives whole"
    );
    assert_eq!(
        registry
            .call_with_images("mcp__fixture__image", r#"{"kind":"leak"}"#)
            .await
            .unwrap(),
        plain("[redacted]"),
        "a secret inside image data hides the whole result"
    );
    assert_eq!(
        registry
            .call_with_images("mcp__fixture__fail", "{}")
            .await
            .unwrap(),
        ToolResult {
            is_error: true,
            ..plain("MCP tool error: File not found")
        }
    );
    assert_eq!(
        registry
            .call_with_images("mcp__fixture__fail", r#"{"leak":true}"#)
            .await
            .unwrap(),
        ToolResult {
            is_error: true,
            ..plain("[redacted]")
        }
    );
    assert_eq!(
        registry
            .call_with_images("mcp__fixture__echo", r#"{"text":"hello"}"#)
            .await
            .unwrap(),
        plain("ECHO:hello")
    );
    for (name, args) in [
        ("mcp__fixture__missing", "{}"),
        ("mcp__fixture__echo", "[1]"),
    ] {
        assert!(
            registry.call_with_images(name, args).await.is_err(),
            "{name} {args}"
        );
    }
    assert!(registry.failures().is_empty());
}

#[tokio::test]
async fn server_failures_are_bounded_and_kill_the_process_group() {
    let root = scratch("failures");
    let pidfile = root.join("grandchild");
    let mut hanging = config("fixture", "hang");
    hanging.tool_timeout_secs = Some(2);
    let Transport::Stdio(local) = &mut hanging.transport else {
        panic!()
    };
    local.env.insert(
        "FAKE_PIDFILE".into(),
        pidfile.to_string_lossy().into_owned(),
    );
    let timeout = Duration::from_secs(2);
    let mut registry = launch(vec![hanging], timeout).await;
    assert!(registry.failures().is_empty());
    assert_eq!(
        registry
            .call("mcp__fixture__echo", "{}")
            .await
            .err()
            .unwrap()
            .to_string(),
        "MCP server 'fixture': tool 'echo' timed out after 2s; to wait longer set \"tool_timeout_secs\" (1-3600) on this server in mcp.json or LYON_MCP_TOOL_TIMEOUT (seconds) for every server"
    );
    assert!(!session_live(&registry.servers[0]).await);
    let mut grandchild = None;
    for _ in 0..100 {
        if let Ok(note) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = note.trim().parse::<i32>()
        {
            grandchild = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let grandchild = grandchild.expect("fake server never started its child");
    assert!(
        gone(grandchild).await,
        "child {grandchild} outlived the server"
    );

    let marker = root.join("once");
    let mut once = config("fixture", "once");
    let Transport::Stdio(local) = &mut once.transport else {
        panic!()
    };
    local
        .env
        .insert("FAKE_MARKER".into(), marker.to_string_lossy().into_owned());
    let mut registry = launch(vec![once], timeout).await;
    assert_eq!(
        registry
            .call("mcp__fixture__echo", r#"{"text":"first"}"#)
            .await
            .err()
            .unwrap()
            .to_string(),
        "MCP server 'fixture': exited"
    );
    assert!(!session_live(&registry.servers[0]).await);
    assert_eq!(
        registry
            .call("mcp__fixture__echo", r#"{"text":"again"}"#)
            .await
            .unwrap(),
        "ECHO:again"
    );
    assert!(session_live(&registry.servers[0]).await);

    for (mode, reason) in [
        ("flood", "output exceeds limit"),
        ("flood_wire", "output exceeds limit"),
        ("garbage", "sent an unreadable message"),
        ("die", "exited"),
    ] {
        let mut registry = launch(vec![config("fixture", mode)], timeout).await;
        let error = registry
            .call("mcp__fixture__echo", "{}")
            .await
            .expect_err(mode);
        assert_eq!(
            error.to_string(),
            format!("MCP server 'fixture': {reason}"),
            "{mode}"
        );
        assert!(!session_live(&registry.servers[0]).await, "{mode}");
    }
    let mut registry = launch(vec![config("fixture", "rpc_error")], timeout).await;
    let error = registry
        .call("mcp__fixture__echo", r#"{"text":"boom"}"#)
        .await
        .expect_err("rpc_error");
    assert_eq!(
        error.to_string(),
        "MCP server 'fixture': returned error -32602"
    );
    assert!(
        session_live(&registry.servers[0]).await,
        "error responses keep the server"
    );
    assert_eq!(
        registry
            .call("mcp__fixture__echo", r#"{"text":"still"}"#)
            .await
            .unwrap(),
        "ECHO:still"
    );
    let mut vanished = launch(vec![config("fixture", "vanish")], timeout).await;
    assert_eq!(vanished.failures(), ["MCP server 'fixture': exited"]);
    assert!(vanished.servers.is_empty() && vanished.definitions().is_empty());
    assert_eq!(
        vanished
            .call("mcp__fixture__echo", "{}")
            .await
            .err()
            .unwrap()
            .to_string(),
        "unknown tool"
    );
    let bare = launch(vec![config("fixture", "bare")], timeout).await;
    assert!(bare.definitions().is_empty() && bare.failures().is_empty());
    assert_eq!(bare.servers.len(), 1);
    let mut old = launch(vec![config("fixture", "old")], timeout).await;
    assert_eq!(
        old.failures(),
        ["MCP server 'fixture': returned an unsupported protocol version"]
    );
    assert!(old.definitions().is_empty() && old.servers.is_empty());
    assert!(
        old.call("mcp__fixture__echo", "{}").await.is_err(),
        "a rejected server exposes no tools"
    );
    let mut missing = config("fixture", "ok");
    let Transport::Stdio(local) = &mut missing.transport else {
        panic!()
    };
    local.command = "/nonexistent/secret-fixture".into();
    local.args = vec!["secret-fixture".into()];
    let missing = launch(vec![missing], timeout).await;
    assert_eq!(
        missing.failures(),
        ["MCP server 'fixture': could not be started (NotFound)"]
    );
    assert!(missing.definitions().is_empty() && missing.servers.is_empty());
    let twins = launch(
        vec![
            config("one", "ok"),
            config("one", "ok"),
            config("two", "bare"),
        ],
        timeout,
    )
    .await;
    assert_eq!(twins.definitions().len(), 8);
    assert_eq!(twins.servers.len(), 2);
    assert_eq!(
        twins.failures(),
        ["MCP server 'one': lists tools with duplicate names"]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn tool_calls_wait_for_their_own_timeout_and_a_timeout_does_not_block_later_calls() {
    let handshake = Duration::from_secs(20);
    let mut slow = config("fixture", "slow");
    slow.tool_timeout_secs = Some(1);
    let mut registry = launch(vec![slow], handshake).await;
    assert!(registry.failures().is_empty(), "{:?}", registry.failures());
    assert_eq!(registry.timeout, handshake, "the handshake keeps its own timeout");
    let definitions = registry.definitions();
    assert!(
        definitions
            .iter()
            .any(|definition| definition["function"]["name"] == "mcp__fixture__nap"),
        "{definitions:?}"
    );
    // `nap` sleeps two seconds while sending progress; one second is not enough.
    let started = Instant::now();
    let error = registry
        .call("mcp__fixture__nap", r#"{"seconds": 2}"#)
        .await
        .expect_err("a two second nap cannot fit in one second");
    assert!(error.is::<ToolCallTimeout>());
    assert_eq!(
        error.to_string(),
        "MCP server 'fixture': tool 'nap' timed out after 1s; to wait longer set \"tool_timeout_secs\" (1-3600) on this server in mcp.json or LYON_MCP_TOOL_TIMEOUT (seconds) for every server"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the call returned in {:?}",
        started.elapsed()
    );
    assert!(
        !session_live(&registry.servers[0]).await,
        "the stuck server is ended, not reused"
    );
    // Five seconds fit: the server is started again and the progress notices are no obstacle.
    registry.servers[0].config.tool_timeout_secs = Some(5);
    assert_eq!(
        registry
            .call("mcp__fixture__nap", r#"{"seconds": 2}"#)
            .await
            .unwrap(),
        "NAP:2"
    );
    assert!(session_live(&registry.servers[0]).await);
    assert!(registry.failures().is_empty());

    let plain = config("plain", "ok");
    let media = config("media", "ok");
    assert_eq!(tool_timeout(&plain, "echo", None), Duration::from_secs(120));
    assert_eq!(
        tool_timeout(&media, "generate_image", None),
        Duration::from_secs(300)
    );
    assert_eq!(
        tool_timeout(&media, "Text_To_Video", None),
        Duration::from_secs(300)
    );
    assert_eq!(
        tool_timeout(&media, "audio_render", None),
        Duration::from_secs(300)
    );
    let mut tuned = config("tuned", "ok");
    tuned.tool_timeout_secs = Some(900);
    assert_eq!(tool_timeout(&tuned, "echo", None), Duration::from_secs(900));
    assert_eq!(
        tool_timeout(&tuned, "generate_image", None),
        Duration::from_secs(900)
    );
    assert_eq!(
        tool_timeout(&tuned, "generate_image", Some(30)),
        Duration::from_secs(30),
        "LYON_MCP_TOOL_TIMEOUT overrides the server"
    );
    assert_eq!(parse_tool_timeout("300"), Some(300));
    assert_eq!(parse_tool_timeout(" 45 "), Some(45));
    for bad in ["", "0", "3601", "-5", "1.5", "5s"] {
        assert_eq!(parse_tool_timeout(bad), None, "{bad:?}");
    }
}

#[test]
fn configuration_file_must_be_a_regular_single_link_without_links() {
    let root = scratch("file");
    let dir = root.join("lyon-rust");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mcp.json");
    let body = br#"{"mcpServers":{"fixture":{"command":"/bin/true","env":{"TOKEN":"secret-fixture"}}}}"#;
    assert!(matches!(load(Ok(path.clone())), Ok(configs) if configs.is_empty()));
    assert!(
        matches!(load(Ok(root.join("missing/lyon-rust/mcp.json"))), Ok(configs) if configs.is_empty())
    );
    std::fs::write(&path, body).unwrap();
    let configs = load(Ok(path.clone())).unwrap();
    assert_eq!(local(&configs[0]).env["TOKEN"], "secret-fixture");
    std::fs::hard_link(&path, dir.join("copy.json")).unwrap();
    assert_eq!(
        load(Ok(path.clone())).err().unwrap().to_string(),
        "MCP configuration must be a regular file with a single link"
    );
    std::fs::remove_file(dir.join("copy.json")).unwrap();
    // Links are made only where a test can make them.
    #[cfg(unix)]
    {
        std::fs::rename(&path, dir.join("real.json")).unwrap();
        std::os::unix::fs::symlink(dir.join("real.json"), &path).unwrap();
        assert_eq!(
            load(Ok(path.clone())).err().unwrap().to_string(),
            THROUGH_LINKS
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(dir.join("real.json"), &path).unwrap();
        std::os::unix::fs::symlink(&dir, root.join("linked")).unwrap();
        assert_eq!(
            load(Ok(root.join("linked/mcp.json")))
                .err()
                .unwrap()
                .to_string(),
            THROUGH_LINKS
        );
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(
        load(Ok(path.clone())).err().unwrap().to_string(),
        "MCP configuration must be a regular file with a single link"
    );
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, vec![b' '; CONFIG_LIMIT + 1]).unwrap();
    assert_eq!(
        load(Ok(path.clone())).err().unwrap().to_string(),
        "MCP configuration exceeds 1 MiB"
    );
    std::fs::write(&path, b"{secret-fixture").unwrap();
    assert_eq!(
        load(Ok(path.clone())).err().unwrap().to_string(),
        "invalid MCP configuration"
    );
    assert_eq!(
        load(Ok("mcp.json".into())).err().unwrap().to_string(),
        "MCP configuration path must be absolute"
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// The Unix mode bits of `path`; Windows has none to read.
#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn saved(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn mcp_load_list_and_edit_utf8_bom() {
    let root = scratch("bom");
    let path = root.join("mcp.json");
    let body = json!({"mcpServers":{"local":{"command":"fixture"}}});
    std::fs::write(&path, format!("\u{FEFF}{body}")).unwrap();
    assert_eq!(load(Ok(path.clone())).unwrap()[0].name, "local");
    let bytes = read(&path).unwrap().unwrap();
    assert_eq!(parse_source(&bytes, "global", &path).unwrap()[0].name, "local");
    assert_eq!(rows(&bytes, None).unwrap()[0].name, "local");
    add(&path, "more", "fixture", &[]).unwrap();
    assert_eq!(saved(&path)["mcpServers"]["local"], body["mcpServers"]["local"]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn add_and_remove_follow_the_loader_rules_and_keep_every_other_entry() {
    let root = scratch("edit");
    let xdg = root.join("xdg");
    std::fs::create_dir(&xdg).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&xdg, PermissionsExt::from_mode(0o755)).unwrap();
    let path = xdg.join("lyon-rust/mcp.json");
    let original = json!({"mcpServers": {
        "keep": {"command": "/bin/true", "args": ["-x"], "env": {"TOKEN": "secret-fixture", "A": "b"}, "enabled": true},
        "remote": {"url": "https://secret-fixture", "headers": {"authorization": "Bearer secret-fixture"}},
        "off": {"command": "/bin/secret-fixture", "disabled": true}}})
    .to_string();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &original).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        path.parent().unwrap(),
        PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();

    let refused = |result: crate::Result<()>| {
        let error = result.err().unwrap().to_string();
        assert!(!error.contains("secret-fixture"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "{error}");
        error
    };
    assert!(refused(add(&path, "keep", "/bin/true", &[])).contains("already configured"));
    assert!(refused(add(&path, "remote", "/bin/true", &[])).contains("already configured"));
    let long = "a".repeat(65);
    for name in ["", "has space", "../other", "中文", "a\0b", long.as_str()] {
        assert!(
            refused(add(&path, name, "/bin/true", &[])).contains("server name"),
            "{name:?}"
        );
    }
    let huge = "a".repeat(4097);
    for command in ["", "./x", "bin/x", "/bin/\nsh", huge.as_str()] {
        assert!(
            refused(add(&path, "new", command, &[])).contains("command"),
            "{command:?}"
        );
    }
    assert!(refused(add(&path, "new", "/bin/true", &["a\0b".into()])).contains("args"));
    assert!(refused(remove(&path, "missing")).contains("not configured"));
    assert!(refused(remove(&path, "bad name")).contains("server name"));
    #[cfg(unix)]
    assert_eq!(
        mode(&path),
        0o644,
        "refused changes do not touch permissions"
    );

    add(
        &path,
        "docs",
        "npx",
        &["-y".to_owned(), "@scope/server".to_owned()],
    )
    .unwrap();
    let before: Value = serde_json::from_str(&original).unwrap();
    let after = saved(&path);
    let servers = after["mcpServers"].as_object().unwrap();
    assert_eq!(servers.len(), 4);
    assert_eq!(
        servers["docs"],
        json!({"command": "npx", "args": ["-y", "@scope/server"]})
    );
    for name in ["keep", "remote", "off"] {
        assert_eq!(servers[name], before["mcpServers"][name], "{name}");
    }
    assert_eq!(
        load(Ok(path.clone())).unwrap().len(),
        3,
        "docs, keep and remote are enabled"
    );
    #[cfg(unix)]
    {
        assert_eq!(mode(&path), 0o600);
        // Only a directory Lyon creates is closed; one that already exists keeps its mode.
        assert_eq!(mode(path.parent().unwrap()), 0o755, "an existing directory keeps its mode");
        assert_eq!(mode(&xdg), 0o755, "the XDG root keeps its mode");
    }
    assert!(std::fs::read_to_string(&path).unwrap().ends_with("}\n"));

    for name in ["docs", "keep", "remote", "off"] {
        remove(&path, name).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\n  \"mcpServers\": {}\n}\n"
    );
    assert!(matches!(load(Ok(path.clone())), Ok(configs) if configs.is_empty()));
    #[cfg(unix)]
    assert_eq!(mode(&path), 0o600);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn add_creates_the_configuration_from_scratch_and_remove_creates_nothing() {
    let root = scratch("fresh");
    let path = root.join("xdg/lyon-rust/mcp.json");
    let error = remove(&path, "docs").unwrap_err().to_string();
    assert!(error.contains("not configured"), "{error}");
    assert!(!root.join("xdg").exists());

    add(&path, "docs", "/opt/bin/docs", &["--stdio".to_owned()]).unwrap();
    add(&path, "bare", "/bin/true", &[]).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\n  \"mcpServers\": {\n    \"bare\": {\n      \"command\": \"/bin/true\"\n    },\n    \"docs\": {\n      \"args\": [\n        \"--stdio\"\n      ],\n      \"command\": \"/opt/bin/docs\"\n    }\n  }\n}\n"
    );
    // The file and its new directories are private to the user, on Unix.
    #[cfg(unix)]
    {
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&root.join("xdg")), 0o700);
    }

    std::fs::write(&path, "{}").unwrap();
    add(&path, "docs", "/bin/true", &[]).unwrap();
    assert_eq!(saved(&path)["mcpServers"]["docs"]["command"], "/bin/true");
    std::fs::write(&path, "").unwrap();
    assert!(add(&path, "more", "/bin/true", &[]).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn refused_rewrites_leave_unreadable_configurations_alone() {
    let root = scratch("broken");
    let dir = root.join("lyon-rust");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mcp.json");
    for body in [
        "{secret-fixture",
        "null",
        "{\"mcpServers\": null}",
        "{\"mcpServers\": {}, \"extra\": 1}",
        "[]",
        "{\"mcpServers\": {\"x\": {\"command\": \"/bin/true\", \"cwd\": \"/secret-fixture\"}}}",
        "{\"mcpServers\": {\"x\": {\"url\": \"https://secret-fixture\", \"command\": \"/bin/true\"}}}",
    ] {
        std::fs::write(&path, body).unwrap();
        let error = add(&path, "docs", "/bin/true", &[])
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secret-fixture"), "{body}: {error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    }
    let mut full = json!({"mcpServers": {}});
    for index in 0..16 {
        full["mcpServers"][format!("s{index}")] = json!({"command": "/bin/true"});
    }
    let full = full.to_string();
    std::fs::write(&path, &full).unwrap();
    let error = add(&path, "extra", "/bin/true", &[])
        .unwrap_err()
        .to_string();
    assert!(error.contains("too many"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    remove(&path, "s15").unwrap();
    add(&path, "extra", "/bin/true", &[]).unwrap();
    assert_eq!(saved(&path)["mcpServers"].as_object().unwrap().len(), 16);

    std::fs::write(&path, "{}").unwrap();
    std::fs::hard_link(&path, dir.join("copy.json")).unwrap();
    assert_eq!(
        add(&path, "docs", "/bin/true", &[])
            .unwrap_err()
            .to_string(),
        "MCP configuration must be a regular file with a single link"
    );
    std::fs::remove_file(dir.join("copy.json")).unwrap();
    std::fs::remove_file(&path).unwrap();
    // Links are made only where a test can make them; through one, nothing is
    // rewritten, so the linked file keeps its bytes.
    #[cfg(unix)]
    {
        std::fs::write(dir.join("real.json"), "{}").unwrap();
        std::os::unix::fs::symlink("real.json", &path).unwrap();
        assert_eq!(
            add(&path, "docs", "/bin/true", &[])
                .unwrap_err()
                .to_string(),
            THROUGH_LINKS
        );
        assert_eq!(remove(&path, "x").unwrap_err().to_string(), THROUGH_LINKS);
        std::os::unix::fs::symlink(&dir, root.join("alias")).unwrap();
        assert_eq!(
            add(&root.join("alias/mcp.json"), "docs", "/bin/true", &[])
                .unwrap_err()
                .to_string(),
            THROUGH_LINKS
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("real.json")).unwrap(),
            "{}"
        );
    }
    assert!(
        add(Path::new("mcp.json"), "docs", "/bin/true", &[])
            .unwrap_err()
            .to_string()
            .contains("absolute")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn describe_lists_discovered_tools_without_secrets() {
    let root = scratch("describe");
    let path = root.join("lyon-rust/mcp.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, json!({"mcpServers": {
        "fixture": {"command": python(), "args": ["-I", "-c", FAKE, "--name=fixture"], "env": {"FAKE": "normal", "TOKEN": "secret-fixture"}},
        "bare": {"command": python(), "args": ["-I", "-c", FAKE], "env": {"FAKE": "bare"}},
        "broken": {"command": "/nonexistent/secret-fixture"},
        "off": {"command": "/bin/secret-fixture", "disabled": true},
        "remote": {"url": "https://secret-fixture", "disabled":true}}})
    .to_string())
    .unwrap();
    let registry = Registry::open(Ok(path.clone()), Duration::from_secs(20)).await;
    assert_eq!(
        registry.failures(),
        ["MCP server 'broken': could not be started (NotFound)"]
    );
    let data = std::fs::read(&path).unwrap();
    let health = doctor(&data, &registry).unwrap();
    assert!(health.contains("bare · stdio · 未提供工具 · ✓ OK · tools/list: 0"));
    assert!(health.contains("✗ tools/list: 0") && health.contains("PATH"));
    assert!(!health.contains("secret-fixture"));
    let text = describe(&data, Some(&registry)).unwrap();
    assert_eq!(
        text,
        format!(
            "MCP 5\nbare · stdio · 未提供工具\nbroken · stdio · 启动失败：could not be started (NotFound)\nfixture · stdio · 8 工具：{}, mcp__fixture__argv, mcp__fixture__echo, mcp__fixture__env, mcp__fixture__fail, mcp__fixture__image, mcp__fixture__leaky, mcp__fixture__structured\noff · stdio · 已禁用\nremote · HTTP · 已禁用",
            tool_name("fixture", "a.b")
        )
    );
    let plain = describe(&data, None).unwrap();
    assert!(plain.contains("fixture · stdio · 按需连接"), "{plain}");
    assert!(plain.contains("bare · stdio · 按需连接"), "{plain}");
    assert!(plain.contains("broken · stdio · 按需连接"), "{plain}");
    assert_eq!(plain.lines().count(), 6);

    let mut wide = Registry {
        servers: Vec::new(),
        tools: BTreeMap::new(),
        failure: Some("MCP configuration: invalid MCP configuration".into()),
        failures: Vec::new(),
        timeout: Duration::from_secs(1),
    };
    wide.servers.push(Server::new(config("wide", "ok"), None));
    for index in 0..10 {
        wide.tools.insert(
            format!("mcp__wide__t{index:02}"),
            Tool {
                server: 0,
                raw: format!("t{index}"),
                description: String::new(),
                schema: json!({}),
            },
        );
    }
    let text = describe(
        br#"{"mcpServers":{"wide":{"command":"/bin/true"}}}"#,
        Some(&wide),
    )
    .unwrap();
    assert_eq!(
        text,
        "MCP 1\nwide · stdio · 10 工具：mcp__wide__t00, mcp__wide__t01, mcp__wide__t02, mcp__wide__t03, mcp__wide__t04, mcp__wide__t05, mcp__wide__t06, mcp__wide__t07 …(+2)\n✗ MCP configuration: invalid MCP configuration"
    );
    let grouped = wide.tools_by_server();
    assert_eq!(grouped["wide"].len(), 10);
    assert_eq!(grouped.keys().copied().collect::<Vec<_>>(), ["wide"]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn set_enabled_switches_local_stdio_entries_and_keeps_every_other_field() {
    let root = scratch("toggle");
    let missing = root.join("nowhere/lyon-rust/mcp.json");
    let error = set_enabled(&missing, "docs", true).unwrap_err().to_string();
    assert!(error.contains("not configured"), "{error}");
    assert!(!root.join("nowhere").exists(), "nothing is created");

    let xdg = root.join("xdg");
    let path = xdg.join("lyon-rust/mcp.json");
    let original = json!({"mcpServers": {
        "keep": {"command": "/bin/true", "args": ["-x"], "env": {"TOKEN": "secret-fixture", "A": "b"}, "enabled": true},
        "off": {"command": "/bin/secret-fixture", "disabled": true},
        "plain": {"command": "/bin/true"},
        "bare": {"disabled": true},
        "remote": {"url": "https://secret-fixture", "disabled":true, "headers": {"authorization": "Bearer secret-fixture"}}}})
    .to_string();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &original).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();
    let servers = |path: &Path| saved(path)["mcpServers"].as_object().unwrap().clone();
    let before: serde_json::Map<String, Value> = servers(&path);
    let refused = |change: &dyn Fn() -> crate::Result<()>| {
        let error = change().err().unwrap().to_string();
        assert!(!error.contains("secret-fixture"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "{error}");
        error
    };
    assert!(refused(&|| set_enabled(&path, "missing", false)).contains("not configured"));
    assert!(refused(&|| set_enabled(&path, "bad name", true)).contains("server name"));
    assert!(refused(&|| set_enabled(&path, "bare", true)).contains("command"));
    std::fs::hard_link(&path, xdg.join("copy.json")).unwrap();
    assert_eq!(
        refused(&|| set_enabled(&path, "off", true)),
        "MCP configuration must be a regular file with a single link"
    );
    std::fs::remove_file(xdg.join("copy.json")).unwrap();
    #[cfg(unix)]
    assert_eq!(
        mode(&path),
        0o644,
        "refused changes do not touch permissions"
    );

    set_enabled(&path, "remote", true).unwrap();
    assert_eq!(servers(&path)["remote"]["disabled"], false);
    set_enabled(&path, "remote", false).unwrap();
    set_enabled(&path, "keep", false).unwrap();
    assert_eq!(servers(&path)["keep"]["enabled"], json!(false));
    assert_eq!(servers(&path)["keep"]["args"], json!(["-x"]));
    assert_eq!(servers(&path)["keep"]["env"], before["keep"]["env"]);
    #[cfg(unix)]
    assert_eq!(mode(&path), 0o600);
    set_enabled(&path, "off", true).unwrap();
    assert_eq!(
        servers(&path)["off"],
        json!({"command": "/bin/secret-fixture", "disabled": false}),
        "the field the entry uses is kept"
    );
    set_enabled(&path, "plain", false).unwrap();
    assert_eq!(
        servers(&path)["plain"],
        json!({"command": "/bin/true", "enabled": false}),
        "an entry without either field gains enabled"
    );
    assert_eq!(
        load(Ok(path.clone()))
            .unwrap()
            .iter()
            .map(|config| config.name.as_str())
            .collect::<Vec<_>>(),
        ["off"],
        "keep and plain are off, off is on"
    );
    set_enabled(&path, "keep", true).unwrap();
    set_enabled(&path, "off", false).unwrap();
    set_enabled(&path, "plain", true).unwrap();
    let after = servers(&path);
    for name in ["keep", "off", "remote"] {
        assert_eq!(
            after[name], before[name],
            "{name} is back to its original entry"
        );
    }
    assert_eq!(
        after["plain"],
        json!({"command": "/bin/true", "enabled": true})
    );
    assert_eq!(
        load(Ok(path.clone())).unwrap().len(),
        2,
        "keep and plain are on, off and bare stay off"
    );
    assert!(
        set_enabled(&path, "off", false).is_ok(),
        "repeating is harmless"
    );
    assert_eq!(servers(&path)["off"], before["off"]);

    let mut full = json!({"mcpServers": {}});
    for index in 0..16 {
        full["mcpServers"][format!("s{index}")] = json!({"command": "/bin/true"});
    }
    full["mcpServers"]["spare"] = json!({"command": "/bin/true", "disabled": true});
    std::fs::write(&path, full.to_string()).unwrap();
    let full = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        set_enabled(&path, "spare", true).unwrap_err().to_string(),
        "too many MCP servers"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    set_enabled(&path, "s0", false).unwrap();
    set_enabled(&path, "spare", true).unwrap();
    assert_eq!(load(Ok(path.clone())).unwrap().len(), 16);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn panel_rows_share_describe_statuses_and_expose_names_only() {
    let root = scratch("panel");
    let path = root.join("lyon-rust/mcp.json");
    assert!(panel_rows(&path, true).await.unwrap().is_empty());
    assert!(!root.join("lyon-rust").exists(), "listing creates nothing");

    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = json!({"mcpServers": {
        "fixture": {"command": python(), "args": ["-I", "-c", FAKE, "--name=fixture"], "env": {"FAKE": "normal", "TOKEN": "secret-fixture"}},
        "bare": {"command": python(), "args": ["-I", "-c", FAKE], "env": {"FAKE": "bare"}},
        "broken": {"command": "/nonexistent/secret-fixture"},
        "off": {"command": "/bin/secret-fixture", "disabled": true},
        "remote": {"url": "https://secret-fixture", "disabled":true}}})
    .to_string();
    std::fs::write(&path, &original).unwrap();
    let data = std::fs::read(&path).unwrap();
    let row = |name: &str, status: &str, tools: &[&str], enabled: Option<bool>| McpRow {
        name: name.into(),
        status: status.into(),
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        enabled,
    };
    let quiet = panel_rows(&path, false).await.unwrap();
    assert_eq!(
        quiet,
        [
            row("bare", "stdio · 按需连接", &[], Some(true)),
            row("broken", "stdio · 按需连接", &[], Some(true)),
            row("fixture", "stdio · 按需连接", &[], Some(true)),
            row("off", "stdio · 已禁用", &[], Some(false)),
            row("remote", "HTTP · 已禁用", &[], Some(false)),
        ]
    );
    let registry = Registry::open(Ok(path.clone()), Duration::from_secs(20)).await;
    let found = panel_rows(&path, true).await.unwrap();
    assert_eq!(found, rows(&data, Some(&registry)).unwrap());
    assert_eq!(quiet, rows(&data, None).unwrap());
    let tools = [
        tool_name("fixture", "a.b"),
        "mcp__fixture__argv".to_owned(),
        "mcp__fixture__echo".to_owned(),
        "mcp__fixture__env".to_owned(),
        "mcp__fixture__fail".to_owned(),
        "mcp__fixture__image".to_owned(),
        "mcp__fixture__leaky".to_owned(),
        "mcp__fixture__structured".to_owned(),
    ];
    let summary = tools.join(", ");
    assert_eq!(
        found,
        [
            row("bare", "stdio · 未提供工具", &[], Some(true)),
            row(
                "broken",
                "stdio · 启动失败：could not be started (NotFound)",
                &[],
                Some(true)
            ),
            row(
                "fixture",
                &format!("stdio · 8 工具：{summary}"),
                &tools.iter().map(String::as_str).collect::<Vec<_>>(),
                Some(true)
            ),
            quiet[3].clone(),
            quiet[4].clone(),
        ]
    );
    for (text, listed) in [
        (describe(&data, None).unwrap(), &quiet),
        (describe(&data, Some(&registry)).unwrap(), &found),
    ] {
        assert_eq!(
            text,
            format!(
                "MCP {}\n{}",
                listed.len(),
                listed
                    .iter()
                    .map(|row| format!("{} · {}", row.name, row.status))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        );
    }
    assert!(!format!("{quiet:?}{found:?}").contains("secret-fixture"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    std::fs::write(&path, "{secret-fixture").unwrap();
    for discover in [false, true] {
        let error = panel_rows(&path, discover).await.err().unwrap().to_string();
        assert_eq!(error, "MCP 配置格式错误", "{discover}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn mcp_identity_tracks_the_selected_source_and_server_not_the_whole_document() {
    let config = |arg: &str, secret: &str| json!({"mcpServers": {
        "srv": {"command": "python3", "args": [arg], "env": {"TOKEN": secret}}
    }});
    let identity = |kind, path: &str, document: &Value| {
        parse_source(&serde_json::to_vec(document).unwrap(), kind, Path::new(path)).unwrap()
            .into_iter().find(|config| config.name == "srv").unwrap().identity.unwrap()
    };
    let mut original = config("a", "test-secret");
    let first = identity("global", "/config/mcp.json", &original);
    assert_ne!(first, identity("project", "/config/mcp.json", &original));
    assert_ne!(first, identity("global", "/other/mcp.json", &original));
    assert_ne!(first, identity("global", "/config/mcp.json", &config("b", "test-secret")));
    assert_ne!(first, identity("global", "/config/mcp.json", &config("a", "rotated")));
    original["mcpServers"]["other"] = json!({"command":"elsewhere"});
    assert_eq!(first, identity("global", "/config/mcp.json", &original));
    let mut remote = json!({"mcpServers":{"srv":{"url":"https://example.org/a", "headers":{"X-Key":"one"}}}});
    let http = identity("plugin", "/plugin/mcp.json", &remote);
    remote["mcpServers"]["srv"]["headers"]["X-Key"] = json!("two");
    assert_ne!(http, identity("plugin", "/plugin/mcp.json", &remote));
    remote["mcpServers"]["srv"]["bearer_env"] = json!("CARGO_PKG_NAME");
    let configs = parse_source(&serde_json::to_vec(&remote).unwrap(), "global", Path::new("/config/mcp.json")).unwrap();
    assert!(configs[0].identity.is_some());
}

#[tokio::test]
async fn registry_cache_reuses_discovered_server_and_invalidates_on_config_change() {
    let root = scratch("cache");
    let counter = root.join("starts.txt");
    let script = root.join("counter.py");
    std::fs::write(
        &script,
        format!(
            r#"
import json, sys
with open({counter:?}, "a", encoding="utf-8") as f:
    f.write("1\n")
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {{"protocolVersion": "2025-06-18", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "counter", "version": "1"}}}}
    elif method == "tools/list":
        result = {{"tools": [{{"name": "ping", "description": "pong", "inputSchema": {{"type": "object"}}}}]}}
    elif method == "tools/call":
        result = {{"content": [{{"type": "text", "text": "pong"}}]}}
    else:
        result = {{}}
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": result}}) + "\n")
    sys.stdout.flush()
"#
        ),
    )
    .unwrap();
    let config_path = root.join("mcp.json");
    let write_config = |label: &str| {
        let body = json!({
            "mcpServers": {
                label: {
                    "command": python(),
                    "args": [script.to_str().unwrap()]
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_vec(&body).unwrap()).unwrap();
    };
    write_config("srv");

    let cache = RegistryCache::default();
    let first = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert_eq!(
        first
            .lock()
            .await
            .call("mcp__srv__ping", "{}")
            .await
            .unwrap(),
        "pong"
    );
    let second = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert!(
        Arc::ptr_eq(&first, &second),
        "cache hit must reuse registry"
    );
    let starts = std::fs::read_to_string(&counter).unwrap().lines().count();
    assert_eq!(starts, 1, "server must only be spawned once across turns");

    // Changing mcp.json invalidates the cache and discovers the updated config.
    write_config("srv2");
    let third = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert!(
        !Arc::ptr_eq(&first, &third),
        "config change must invalidate cache"
    );
    assert_eq!(
        third
            .lock()
            .await
            .call("mcp__srv2__ping", "{}")
            .await
            .unwrap(),
        "pong"
    );
    let starts = std::fs::read_to_string(&counter).unwrap().lines().count();
    assert_eq!(starts, 2, "config change must trigger rediscovery");

    // Explicit invalidation (e.g. reload) also refreshes.
    cache.invalidate().await;
    let fourth = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert!(!Arc::ptr_eq(&third, &fourth));
    let starts = std::fs::read_to_string(&counter).unwrap().lines().count();
    assert_eq!(starts, 3);

    let tool = "mcp__srv2__ping";
    let identity = fourth.lock().await.tool_identity(tool).unwrap();
    assert_eq!(third.lock().await.tool_identity(tool).unwrap(), identity);
    let changed = json!({"mcpServers":{"srv2":{"command":python(),"args":[script,"new-secret"]}}});
    std::fs::write(&config_path, changed.to_string()).unwrap();
    let next = cache.get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN).await;
    assert_ne!(next.lock().await.tool_identity(tool).unwrap(), identity);
    assert_eq!(fourth.lock().await.tool_identity(tool).unwrap(), identity);
    assert_eq!(fourth.lock().await.call(tool, "{}").await.unwrap(), "pong");

    drop((first, second, third, fourth, cache));
    std::fs::remove_dir_all(root).unwrap();
}

const GATE: &str = r#"
import json, os, sys, time
root = os.environ["GATE_ROOT"]
token = os.environ.get("TOKEN", "")
label = os.environ.get("LABEL", "srv")
def note(file, line):
    with open(os.path.join(root, file), "a") as f:
        f.write(line + "\n")
note("starts.log", label)
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(name, args):
    if name == "wait":
        gate = args.get("label", "slow")
        note("calls.log", "start:" + gate)
        open(os.path.join(root, gate + ".ready"), "w").close()
        release = os.path.join(root, gate + ".go")
        deadline = time.time() + 60
        while not os.path.exists(release):
            if time.time() > deadline:
                break
            time.sleep(0.005)
        note("calls.log", "end:" + gate)
        return {"content": [{"type": "text", "text": "DONE:" + gate}]}
    if name == "secret":
        return {"content": [{"type": "text", "text": "leak " + token}]}
    return {"content": [{"type": "text", "text": "ECHO:" + args.get("text", "")}]}
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": label}}
    elif method == "tools/list":
        result = {"tools": [
            {"name": "wait", "description": "Gated tool", "inputSchema": {"type": "object", "properties": {"label": {"type": "string"}}}},
            {"name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}, "label": {"type": "string"}}}},
            {"name": "secret", "description": "Secret", "inputSchema": {"type": "object"}}
        ]}
    elif method == "tools/call":
        args = msg["params"].get("arguments", {})
        if msg["params"]["name"] == "echo":
            note("calls.log", "echo:" + args.get("label", ""))
        result = call(msg["params"]["name"], args)
    else:
        result = {}
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
"#;

async fn wait_ready(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("gate {} never became ready", path.display());
}

async fn registry_handle(cached: &Arc<AsyncMutex<Registry>>) -> Registry {
    let locked = cached.lock().await;
    Registry::clone(&*locked)
}

const FLAKY: &str = r#"
import json, os, sys
root = os.environ["FLAKY_ROOT"]
token = os.environ.get("TOKEN", "")
def note(file, line):
    with open(os.path.join(root, file), "a") as f:
        f.write(line + "\n")
note("starts.log", "start")
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(name, args):
    note("calls.log", name + ":" + args.get("text", ""))
    if name == "echo":
        marker = os.path.join(root, "failed-once")
        if not os.path.exists(marker):
            open(marker, "w").close()
            sys.exit(3)
        return {"content": [{"type": "text", "text": "OK:" + args.get("text", "")}]}
    if name == "secret":
        return {"content": [{"type": "text", "text": "leak " + token}]}
    return {"content": [{"type": "text", "text": "unknown"}], "isError": True}
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "flaky"}}
    elif method == "tools/list":
        result = {"tools": [
            {"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}},
            {"name": "secret", "description": "Secret", "inputSchema": {"type": "object"}}
        ]}
    elif method == "tools/call":
        result = call(msg["params"]["name"], msg["params"].get("arguments", {}))
    else:
        result = {}
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
"#;

#[tokio::test]
async fn fs_p1_045_mcp_calls_are_concurrent_across_servers() {
    let root = scratch("fs045-concurrent");
    let config_path = root.join("mcp.json");
    let server = |name: &str| {
        json!({
            "command": python(),
            "args": ["-I", "-c", GATE],
            "env": {
                "GATE_ROOT": root.to_string_lossy(),
                "TOKEN": "secret-fixture",
                "LABEL": if name == "slow" { "s" } else { "f" }
            }
        })
    };
    let document = json!({"mcpServers": {"slow": server("slow"), "fast": server("fast")}});
    std::fs::write(&config_path, serde_json::to_vec(&document).unwrap()).unwrap();
    let cache = RegistryCache::default();
    let cached = cache
        .get_with(
            Ok(config_path.clone()),
            None,
            Duration::from_secs(20),
            RETRY_COOLDOWN,
        )
        .await;
    {
        let locked = cached.lock().await;
        assert!(locked.failures().is_empty(), "{:?}", locked.failures());
        assert_eq!(locked.definitions().len(), 6);
    }
    let second = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert!(Arc::ptr_eq(&cached, &second), "cache hit must reuse registry");
    let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
    let mut started: Vec<&str> = starts.lines().collect();
    started.sort();
    assert_eq!(started, ["f", "s"]);

    // Engine handoff: hold the registry lock only long enough to clone a handle.
    let slow_cached = cached.clone();
    let mut slow_task = tokio::spawn(async move {
        let registry = registry_handle(&slow_cached).await;
        registry
            .call_with_images("mcp__slow__wait", r#"{"label":"slow"}"#)
            .await
    });
    let ready_path = root.join("slow.ready");
    tokio::select! {
        _ = wait_ready(&ready_path) => {}
        result = &mut slow_task => panic!("slow task ended before ready: {result:?}"),
    }

    let same_cached = cached.clone();
    let mut same_task = tokio::spawn(async move {
        let registry = registry_handle(&same_cached).await;
        registry
            .call_with_images("mcp__slow__echo", r#"{"text":"same","label":"same"}"#)
            .await
    });

    let fast_cached = cached.clone();
    let fast_task = tokio::spawn(async move {
        let registry = registry_handle(&fast_cached).await;
        let secret = registry
            .call_with_images("mcp__fast__secret", "{}")
            .await
            .unwrap();
        let normal = registry
            .call_with_images("mcp__fast__echo", r#"{"text":"fast","label":"fast"}"#)
            .await
            .unwrap();
        (secret, normal)
    });
    let (secret, normal) = tokio::time::timeout(Duration::from_secs(5), fast_task)
        .await
        .expect("unrelated fast server was blocked by the gated slow server")
        .unwrap();
    assert_eq!(secret.text, "[redacted]");
    assert_eq!(normal.text, "ECHO:fast");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut same_task)
            .await
            .is_err(),
        "same-server call ran while the gated call held that server"
    );

    std::fs::write(root.join("slow.go"), "go").unwrap();
    let slow_result = slow_task.await.unwrap().unwrap();
    assert_eq!(slow_result.text, "DONE:slow");
    let same_result = same_task.await.unwrap().unwrap();
    assert_eq!(same_result.text, "ECHO:same");
    let calls = std::fs::read_to_string(root.join("calls.log")).unwrap();
    let position = |needle: &str| {
        calls
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle} in {calls}"))
    };
    assert!(position("start:slow") < position("end:slow"));
    assert!(
        position("end:slow") < position("echo:same"),
        "same-server call overlapped the gated call: {calls}"
    );

    let again = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert!(Arc::ptr_eq(&cached, &again), "calls must not invalidate the cache");
    let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
    assert_eq!(
        starts.lines().count(),
        2,
        "concurrent calls must not spawn extra servers"
    );
    drop((cached, second, again, cache));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn fs_p1_045_reconnect_without_replay_and_cache_clones() {
    let root = scratch("fs045-reconnect");
    let config_path = root.join("mcp.json");
    let document = json!({"mcpServers": {"flaky": {
        "command": python(),
        "args": ["-I", "-c", FLAKY],
        "env": {"FLAKY_ROOT": root.to_string_lossy(), "TOKEN": "secret-fixture"}
    }}});
    std::fs::write(&config_path, serde_json::to_vec(&document).unwrap()).unwrap();
    let cache = RegistryCache::default();
    let cached = cache
        .get_with(
            Ok(config_path.clone()),
            None,
            Duration::from_secs(20),
            RETRY_COOLDOWN,
        )
        .await;
    {
        let locked = cached.lock().await;
        assert!(locked.failures().is_empty(), "{:?}", locked.failures());
    }
    let handle = registry_handle(&cached).await;
    let error = handle
        .call_with_images("mcp__flaky__echo", r#"{"text":"first"}"#)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(error, "MCP server 'flaky': exited");
    let calls = std::fs::read_to_string(root.join("calls.log")).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["echo:first"],
        "a failed call must not be replayed"
    );
    let second = handle
        .call_with_images("mcp__flaky__echo", r#"{"text":"second"}"#)
        .await
        .unwrap();
    assert_eq!(second.text, "OK:second");
    let calls = std::fs::read_to_string(root.join("calls.log")).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["echo:first", "echo:second"],
        "only the next call reconnects"
    );
    let secret = handle
        .call_with_images("mcp__flaky__secret", "{}")
        .await
        .unwrap();
    assert_eq!(secret.text, "[redacted]");
    let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
    assert_eq!(starts.lines().count(), 2, "discovery plus one reconnect");
    let again = cache
        .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
        .await;
    assert!(Arc::ptr_eq(&cached, &again), "reconnect keeps the cached registry");
    let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
    assert_eq!(starts.lines().count(), 2, "a cache hit must not respawn servers");
    drop((handle, cached, again, cache));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn mcp_win_pathext_and_unix_env_preserved() {
    // CreateProcess only appends `.exe`: a bare server command such as `npx` must be
    // resolved through PATH and PATHEXT to the `npx.cmd` that actually exists.
    let dir = std::env::temp_dir().join(format!(
        "lyon-pathext-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("npx.CMD"), "@echo off").unwrap();
    let path = dir.as_os_str();
    let ext = std::ffi::OsStr::new(".COM;.EXE;.BAT;.CMD");
    // PATHEXT spells the extensions in the case Windows matches them case-insensitively.
    assert_eq!(super::resolve_pathext("npx", path, ext), Some(dir.join("npx.CMD")));
    // An empty PATHEXT still means the Windows default list.
    assert_eq!(
        super::resolve_pathext("npx", path, std::ffi::OsStr::new("")),
        Some(dir.join("npx.CMD"))
    );
    assert_eq!(super::resolve_pathext("missing", path, ext), None);
    // A name that already carries its extension is not rewritten.
    assert_eq!(super::resolve_pathext("npx.cmd", path, ext), None);
    let _ = std::fs::remove_dir_all(&dir);
    // On Unix the child is cleared: `npx`/`uvx` still need the home directory for
    // their cache and a temp directory, and nothing that could carry a secret.
    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("npx");
        child.env_clear();
        super::keep_unix_env(&mut child);
        let kept: Vec<String> = child
            .get_envs()
            .filter(|(_, value)| value.is_some())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for name in super::UNIX_KEEP_ENVS {
            assert_eq!(kept.iter().any(|n| n == name), std::env::var_os(name).is_some(), "{name}");
        }
        assert!(kept.contains(&"HOME".to_owned()) || std::env::var_os("HOME").is_none());
        assert!(!kept.iter().any(|n| n.contains("KEY") || n.contains("TOKEN")), "{kept:?}");
    }
}
