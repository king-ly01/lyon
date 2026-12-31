//! Opt-in semantic symbol search through a workspace-authorized LSP provider.
//! Configuration lives only in `<workspace>/.lyon/lsp.json` and every returned
//! location is checked against independently read workspace sources.
use super::Tools;
use crate::Result;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub(crate) enum Semantic {
    Hits(String),
    Unavailable(String),
}

struct Provider {
    name: String,
    command: PathBuf,
    args: Vec<String>,
    workspace: PathBuf,
}

fn config(tools: &Tools) -> Result<Option<Provider>> {
    if !tools.root_path().join(".lyon/lsp.json").is_file() {
        return Ok(None);
    }
    let Some(mut file) = tools.open(".lyon/lsp.json")? else {
        return Ok(None);
    };
    let mut raw = String::new();
    (&mut file).take(64 * 1024 + 1).read_to_string(&mut raw).map_err(|_| "invalid LSP config")?;
    if raw.len() > 64 * 1024 {
        return Err("LSP config exceeds limit".into());
    }
    let v: Value = serde_json::from_str(&raw).map_err(|_| "malformed .lyon/lsp.json")?;
    let command = v.get("command").and_then(Value::as_str).filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or("LSP config requires a command string")?;
    let args = match v.get("args") {
        None => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(|a| a.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>().ok_or("LSP config args must be strings")?,
        Some(_) => return Err("LSP config args must be a string array".into()),
    };
    if args.iter().any(|a| a.contains('\0')) {
        return Err("invalid LSP argument".into());
    }
    let workspace = tools.root_path().canonicalize().map_err(|_| "workspace root unavailable")?;
    let path = Path::new(command);
    let command = if path.is_absolute() { path.to_path_buf() } else { workspace.join(path) };
    Ok(Some(Provider {
        name: command.file_name().and_then(|s| s.to_str()).unwrap_or("lsp").to_owned(),
        command,
        args,
        workspace,
    }))
}

fn send(stdin: &mut impl Write, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len())?;
    stdin.write_all(&body)?;
    stdin.flush()?;
    Ok(())
}

fn read_message(reader: &mut impl BufRead) -> Result<Value> {
    let mut length = None;
    for _ in 0..32 {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err("LSP server closed the stream".into());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() { break; }
        if let Some(rest) = line.strip_prefix("Content-Length:") {
            let n = rest.trim().parse::<usize>().map_err(|_| "malformed LSP Content-Length")?;
            if n > 8 << 20 { return Err("LSP message exceeds limit".into()); }
            length = Some(n);
        }
    }
    let length = length.ok_or("missing LSP Content-Length")?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|_| "malformed LSP JSON".into())
}

struct Rpc {
    child: Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<Result<Value>>,
    next: u64,
}

impl Rpc {
    fn start(tools: &Tools, p: &Provider) -> Result<Self> {
        if !tools.can_shell() {
            return Err("shell permission is disabled".into());
        }
        if !tools.can_write() {
            return Err("workspace-configured semantic commands require workspace write permission".into());
        }
        if tools.sandbox() == crate::sandbox::SandboxPolicy::Off
            || tools.sandbox().backend() == "unavailable"
        {
            return Err("semantic provider requires an enforced shell sandbox".into());
        }
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        let line = std::iter::once(p.command.as_os_str().to_string_lossy().into_owned())
            .chain(p.args.iter().cloned())
            .map(|arg| quote(&arg))
            .collect::<Vec<_>>()
            .join(" ");
        let mut child = tools.shell_std(&line, crate::platform::ShellType::Auto)?
            .current_dir(&p.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "LSP provider failed to start")?;
        let stdin = child.stdin.take().ok_or("LSP stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("LSP stdout unavailable")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_message(&mut reader) {
                    Ok(v) => { if tx.send(Ok(v)).is_err() { break; } }
                    Err(e) => { let _ = tx.send(Err(e)); break; }
                }
            }
        });
        Ok(Self { child, stdin, rx, next: 0 })
    }
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        send(&mut self.stdin, &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        loop {
            let msg = self.rx.recv_timeout(Duration::from_secs(5))
                .map_err(|_| "LSP provider timed out")??;
            if msg.get("id").and_then(Value::as_u64) != Some(id) { continue; }
            if let Some(err) = msg.get("error") {
                return Err(format!("LSP error response: {err}").into());
            }
            return msg.get("result").cloned().ok_or_else(|| "malformed LSP response: missing result".into());
        }
    }
    fn finish(mut self) {
        let _ = self.request_shutdown();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
    fn request_shutdown(&mut self) -> Result<()> {
        let id = self.next + 1;
        send(&mut self.stdin, &json!({"jsonrpc":"2.0","id":id,"method":"shutdown","params":null}))?;
        Ok(())
    }
}
impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn utf16_to_byte(line: &str, units: usize) -> Option<usize> {
    let mut seen = 0;
    for (byte, ch) in line.char_indices() {
        if seen == units { return Some(byte); }
        seen += ch.len_utf16();
        if seen > units { return None; }
    }
    (seen == units).then_some(line.len())
}

fn verify_location(
    p: &Provider,
    loc: &Value,
    query: &str,
    scope: Option<&Path>,
) -> Result<(String, u64, u64)> {
    let uri = loc.get("uri").and_then(Value::as_str)
        .or_else(|| loc.pointer("/targetUri").and_then(Value::as_str))
        .ok_or("malformed LSP location: missing uri")?;
    let raw = uri.strip_prefix("file://").ok_or("LSP location is not a workspace file URI")?;
    let path = PathBuf::from(percent_decode(raw).ok_or("malformed LSP URI")?);
    let path = path.canonicalize().map_err(|_| "LSP location file does not exist")?;
    if !path.starts_with(&p.workspace) {
        return Err("LSP location escapes the workspace".into());
    }
    if scope.is_some_and(|scope| !path.starts_with(scope)) {
        return Err("LSP location escapes the requested path scope".into());
    }
    let range = loc.get("range").or_else(|| loc.pointer("/targetSelectionRange"))
        .or_else(|| loc.pointer("/targetRange")).ok_or("malformed LSP location: missing range")?;
    let num = |v: Option<&Value>| v.and_then(Value::as_u64).ok_or_else(|| "malformed LSP range".to_owned());
    let sl = num(range.pointer("/start/line"))?;
    let sc = num(range.pointer("/start/character"))?;
    let el = num(range.pointer("/end/line"))?;
    let ec = num(range.pointer("/end/character"))?;
    if (el, ec) < (sl, sc) {
        return Err("malformed LSP range: end precedes start".into());
    }
    let text = std::fs::read_to_string(&path).map_err(|_| "LSP location is not UTF-8 source")?;
    let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let line = *lines.get(sl as usize).ok_or("LSP range line out of bounds")?;
    let col = utf16_to_byte(line, sc as usize).ok_or("LSP range character out of bounds")?;
    if (el as usize) < lines.len() {
        let end_line = lines[el as usize];
        utf16_to_byte(end_line, ec as usize).ok_or("LSP range end out of bounds")?;
    } else if el as usize >= lines.len() {
        return Err("LSP range end line out of bounds".into());
    }
    if el != sl {
        return Err("LSP identifier range spans lines".into());
    }
    let end_col = utf16_to_byte(line, ec as usize).ok_or("LSP range character out of bounds")?;
    if end_col <= col || &line[col..end_col] != query || !query.chars().all(|c| !c.is_whitespace()) {
        return Err("LSP location does not point at the queried identifier in source".into());
    }
    let identifier = |c: char| c.is_alphanumeric() || c == '_';
    if line[..col].chars().next_back().is_some_and(identifier)
        || line[end_col..].chars().next().is_some_and(identifier)
    {
        return Err("LSP location range is not the exact queried identifier".into());
    }
    let rel = path.strip_prefix(&p.workspace).unwrap_or(&path).to_string_lossy().replace('\\', "/");
    Ok((rel, sl + 1, sc + 1))
}

pub(crate) fn search(tools: &Tools, query: &str, path: Option<&str>) -> Result<Semantic> {
    if !query.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Ok(Semantic::Unavailable("query is not an identifier".into()));
    }
    if !tools.can_shell() {
        return Ok(Semantic::Unavailable("shell permission is disabled".into()));
    }
    let Some(p) = config(tools)? else {
        return Ok(Semantic::Unavailable("no .lyon/lsp.json provider configured".into()));
    };
    if !tools.can_write() {
        return Ok(Semantic::Unavailable(
            "workspace-configured semantic commands require workspace write permission".into(),
        ));
    }
    if tools.sandbox() == crate::sandbox::SandboxPolicy::Off
        || tools.sandbox().backend() == "unavailable"
    {
        return Ok(Semantic::Unavailable(
            "workspace-configured semantic commands require an enforced shell sandbox".into(),
        ));
    }
    if !p.command.is_file() {
        // `config` turns a missing command into `None`-like unavailable below.
        return Ok(Semantic::Unavailable("configured LSP command is missing".into()));
    }
    let scope = match path {
        Some(path) if !path.is_empty() => {
            let candidate = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                p.workspace.join(path)
            };
            let candidate = match candidate.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    let mut normalized = PathBuf::new();
                    for component in candidate.components() {
                        match component {
                            std::path::Component::CurDir => {}
                            std::path::Component::ParentDir => { normalized.pop(); }
                            other => normalized.push(other.as_os_str()),
                        }
                    }
                    normalized
                }
            };
            if !candidate.starts_with(&p.workspace) {
                return Ok(Semantic::Unavailable("requested path escapes the workspace".into()));
            }
            Some(candidate)
        }
        _ => None,
    };
    let mut rpc = Rpc::start(tools, &p)?;
    let root_uri = format!("file://{}", p.workspace.display());
    let init = rpc.request("initialize", json!({"processId":null,"rootUri":root_uri,"capabilities":{"workspace":{"symbol":{}},"textDocument":{"references":{}}}}))?;
    if !init.is_object() {
        return Err("malformed LSP initialize response".into());
    }
    send(&mut rpc.stdin, &json!({"jsonrpc":"2.0","method":"initialized","params":{}}))?;
    let symbols = rpc.request("workspace/symbol", json!({"query":query}))?;
    let symbols = symbols.as_array().ok_or("malformed LSP workspace/symbol response: expected array")?;
    let mut declarations = Vec::new();
    let mut references = BTreeSet::new();
    for symbol in symbols {
        let name = symbol.get("name").and_then(Value::as_str).ok_or("malformed LSP symbol: missing name")?;
        if name != query { continue; }
        let loc = symbol.get("location").ok_or("malformed LSP symbol: missing location")?;
        let (rel, line, col) = verify_location(&p, loc, query, scope.as_deref())?;
        declarations.push(format!("{rel}:{line}:{col}: {name}"));
        let range = loc.get("range").ok_or("malformed LSP symbol: missing range")?;
        let id = format!("file://{}", p.workspace.join(&rel).display());
        let refs = rpc.request("textDocument/references", json!({
            "textDocument":{"uri":id},
            "position":{"line":range["start"]["line"],"character":range["start"]["character"]},
            "context":{"includeDeclaration":true}
        }))?;
        let refs = refs.as_array().ok_or("malformed LSP references response: expected array")?;
        for r in refs {
            let (rrel, rl, rc) = verify_location(&p, r, query, scope.as_deref())?;
            references.insert(format!("{rrel}:{rl}:{rc}"));
        }
    }
    rpc.finish();
    declarations.sort();
    declarations.dedup();
    let mut out = format!("Search: semantic LSP (provider: {})\n", p.name);
    if declarations.is_empty() {
        out += "No semantic declarations.\n";
    } else {
        out += &format!("Declarations:\n{}\n", declarations.join("\n"));
    }
    if !references.is_empty() {
        out += &format!("References:\n{}\n", references.into_iter().collect::<Vec<_>>().join("\n"));
    }
    Ok(Semantic::Hits(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lyon-sem-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn provider(root: &Path) -> Provider {
        Provider {
            name: "test".into(),
            command: root.join("unused"),
            args: vec![],
            workspace: root.to_path_buf(),
        }
    }

    fn location(root: &Path, rel: &str, sl: u64, sc: u64) -> Value {
        json!({
            "uri": format!("file://{}", root.join(rel).display()),
            "range": {"start": {"line": sl, "character": sc}, "end": {"line": sl, "character": sc + 5}}
        })
    }

    #[test]
    fn location_requires_identifier_at_verified_utf16_position() {
        let root = workspace("utf16");
        let p = provider(&root);
        std::fs::write(root.join("a.txt"), "// 中文 alpha = 1;\nlet shadow = \"alpha\";\nlet café = alpha;\n").unwrap();
        // UTF-16 columns: `// ` (3) + 中 (1) + 文 (1) + space (1) = 6.
        assert_eq!(verify_location(&p, &location(&root, "a.txt", 0, 6), "alpha", None).unwrap(), ("a.txt".into(), 1, 7));
        let mut off = location(&root, "a.txt", 0, 5);
        off["range"]["start"]["character"] = json!(5);
        assert!(verify_location(&p, &off, "alpha", None).is_err());
        // A range inside an accented identifier respects UTF-16 units (é is one unit).
        assert_eq!(verify_location(&p, &location(&root, "a.txt", 2, 11), "alpha", None).unwrap(), ("a.txt".into(), 3, 12));
        assert!(verify_location(&p, &location(&root, "a.txt", 0, 500), "alpha", None).is_err());
        assert!(verify_location(&p, &location(&root, "a.txt", 9, 0), "alpha", None).is_err());
        // A wider range that merely contains the identifier is rejected, as is an exact prefix.
        let mut wide = location(&root, "a.txt", 2, 11);
        wide["range"]["end"]["character"] = json!(17);
        assert!(verify_location(&p, &wide, "alpha", None).is_err());
        std::fs::write(root.join("b.txt"), "alphabet\n").unwrap();
        let prefix = json!({
            "uri": format!("file://{}", root.join("b.txt").display()),
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}}
        });
        assert!(verify_location(&p, &prefix, "alpha", None).is_err());
        assert!(verify_location(&p, &location(&root, "a.txt", 0, 6), "alpha", Some(root.join("a.txt").as_path())).is_ok());
        assert!(verify_location(&p, &location(&root, "a.txt", 0, 6), "alpha", Some(root.join("missing").as_path())).is_err());
    }

    #[test]
    fn malformed_and_escaping_locations_are_rejected() {
        let root = workspace("bad");
        let p = provider(&root);
        std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        for bad in [
            json!({}),
            json!({"uri": "http://example.com/a.txt", "range": {}}),
            json!({"uri": format!("file://{}", root.join("missing.txt").display()), "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}),
            json!({"uri": format!("file://{}/a.txt", root.display()), "range": {"start": {"line": 1, "character": 0}, "end": {"line": 0, "character": 1}}}),
            json!({"uri": format!("file://{}/a.txt", root.display()), "range": {"start": {"line": 0, "character": 0}, "end": {"line": 99, "character": 0}}}),
        ] {
            assert!(verify_location(&p, &bad, "alpha", None).is_err(), "{bad}");
        }
        let outside = root.parent().unwrap().join("outside-w4_05.txt");
        std::fs::write(&outside, "alpha\n").unwrap();
        let escaped = json!({"uri": format!("file://{}", outside.display()), "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}});
        assert!(verify_location(&p, &escaped, "alpha", None).unwrap_err().to_string().contains("escapes"));
        let _ = std::fs::remove_file(&outside);
        assert!(verify_location(&p, &location(&root, "a.txt", 0, 0), "beta", None).is_err());
    }

    #[test]
    fn framed_messages_reject_bad_lengths_and_json() {
        let mut ok = std::io::Cursor::new(b"Content-Length: 2\r\n\r\n{}");
        assert_eq!(read_message(&mut ok).unwrap(), json!({}));
        for bad in [
            &b"bad header\r\n\r\n"[..],
            b"Content-Length: x\r\n\r\n{}",
            b"Content-Length: 9000000\r\n\r\n",
            b"Content-Length: 4\r\n\r\n{bad",
            b"Content-Length: 4\r\n\r\n",
        ] {
            assert!(read_message(&mut std::io::Cursor::new(bad)).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn semantic_search_is_unavailable_without_authorized_provider() {
        let root = workspace("cfg");
        let tools = Tools::new(&root, false, true).unwrap();
        assert!(matches!(search(&tools, "alpha", None).unwrap(), Semantic::Unavailable(_)));
        assert!(matches!(search(&tools, "alpha beta", None).unwrap(), Semantic::Unavailable(_)));
        std::fs::create_dir_all(root.join(".lyon")).unwrap();
        std::fs::write(root.join(".lyon/lsp.json"), "{bad").unwrap();
        assert!(config(&tools).is_err());
        std::fs::write(root.join(".lyon/lsp.json"), r#"{"command":"/definitely/missing"}"#).unwrap();
        assert!(matches!(search(&tools, "alpha", None).unwrap(), Semantic::Unavailable(_)));
        let no_shell = Tools::new(&root, false, false).unwrap();
        assert!(matches!(search(&no_shell, "alpha", None).unwrap(), Semantic::Unavailable(_)));
        let marker = root.join("launched-marker");
        std::fs::write(root.join(".lyon/lsp.json"), json!({"command": "/bin/touch", "args": [marker.to_string_lossy()]}).to_string()).unwrap();
        let unsandboxed = Tools::new(&root, true, true).unwrap().with_sandbox(crate::sandbox::SandboxPolicy::Off);
        let Semantic::Unavailable(reason) = search(&unsandboxed, "alpha", None).unwrap() else { panic!("unsandboxed provider must be refused") };
        assert!(reason.contains("sandbox"), "{reason}");
        assert!(!marker.exists(), "workspace-configured command must not launch outside the sandbox");
        let readonly = Tools::new(&root, false, true).unwrap()
            .with_sandbox(crate::sandbox::SandboxPolicy::ReadOnly);
        let Semantic::Unavailable(reason) = search(&readonly, "alpha", None).unwrap() else {
            panic!("read-only provider must be refused")
        };
        assert!(reason.contains("write"), "{reason}");
        assert!(!marker.exists(), "workspace-configured command must not launch in read-only mode");
        let writable = Tools::new(&root, true, true).unwrap();
        let Semantic::Unavailable(reason) = search(&writable, "alpha", Some("../escape.txt")).unwrap() else {
            panic!("escaping scope must be refused")
        };
        assert!(reason.contains("escapes"), "{reason}");
    }

    #[test]
    fn fake_lsp_provider_results_are_checked_against_source() {
        let root = workspace("e2e");
        std::fs::write(root.join("src.txt"), "let alpha = 1;\nlet shadow = alpha;\n").unwrap();
        std::fs::create_dir_all(root.join(".lyon")).unwrap();
        let script = r#"import sys,json
def read():
    h={}
    while True:
        l=sys.stdin.buffer.readline()
        if not l: return None
        if l in (b'\r\n',b'\n'): break
        k,v=l.decode().split(':',1); h[k.lower()]=v.strip()
    return json.loads(sys.stdin.buffer.read(int(h['content-length'])))
def send(x):
    b=json.dumps(x).encode(); sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n'%len(b)+b); sys.stdout.buffer.flush()
while True:
    m=read()
    if m is None: break
    i=m.get('id')
    if m.get('method')=='initialize': send({'jsonrpc':'2.0','id':i,'result':{}})
    elif m.get('method')=='workspace/symbol':
        r={'start':{'line':0,'character':4},'end':{'line':0,'character':9}}
        send({'jsonrpc':'2.0','id':i,'result':[{'name':'alpha','location':{'uri':'file://'+ROOT+'/src.txt','range':r}}]})
    elif m.get('method')=='textDocument/references':
        r={'start':{'line':1,'character':13},'end':{'line':1,'character':18}}
        send({'jsonrpc':'2.0','id':i,'result':[{'uri':'file://'+ROOT+'/src.txt','range':r}]})
    elif m.get('method')=='shutdown': send({'jsonrpc':'2.0','id':i,'result':None})
"#.replace("ROOT", &format!("{:?}", root.to_string_lossy().as_ref()));
        std::fs::write(root.join(".lyon/lsp.py"), script).unwrap();
        std::fs::write(root.join(".lyon/lsp.json"), json!({"command": "/usr/bin/python3", "args": [root.join(".lyon/lsp.py").to_string_lossy()]}).to_string()).unwrap();
        let tools = Tools::new(&root, true, true).unwrap();
        let Semantic::Hits(out) = search(&tools, "alpha", None).unwrap() else { panic!("expected hits") };
        assert!(out.contains("src.txt:1:5: alpha"), "{out}");
        assert!(out.contains("src.txt:2:14"), "{out}");
        assert!(!out.contains("shadow"), "{out}");
    }
}
