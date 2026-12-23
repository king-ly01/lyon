//! One idle worker per workspace. Taking ownership across await makes cancellation
//! discard the process group, without replaying a possibly executed command.
use super::*;
use std::{ffi::OsString, sync::Mutex};
use tokio::{io::AsyncWriteExt, process::Child};

pub(super) type Pool = Arc<Mutex<Option<Worker>>>;

#[derive(Debug)]
pub(super) struct Worker {
    _group: platform::Group,
    child: Child,
    env: Vec<(OsString, Option<OsString>)>,
    cwd: PathBuf,
    identity: (u64, u64),
}

// Background jobs, PID-sensitive scripts, multiline input and detached GUIs need
// the original process lifetime. Never reuse across a network-policy change.
pub(super) fn eligible(script: &str) -> bool {
    matches!(SandboxPolicy::network_policy(), "default" | "allow")
        && !script.contains(['\0', '\n', '`'])
        && !script.contains("$$")
        && !script.match_indices('&').any(|(i, _)| !script[..i].ends_with('>'))
        && !script.contains("$(")
        && !script.contains("/dev/fd")
        && !script.contains("/proc/")
        && !script.contains("$BASHPID")
        && !script.contains("$PPID")
        && !script.contains("$0")
        && !script.contains("<(")
        && !script.contains(">(")
        && script.len() < 65536
}

// Only literal, stateless builtins can run in the parent. In particular printf
// -v, redirections, expansions and shell assignments must never persist.
fn literal(script: &str) -> bool {
    matches!(
        script.split_ascii_whitespace().next(),
        Some("printf" | "echo" | "pwd" | "true" | "false" | ":")
    ) && script
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" ._/:".contains(&b))
}

pub(super) async fn run(tools: &Tools, script: &str, limit: usize) -> crate::Result<(PipeCapture, PipeCapture, i32)> {
    // Build through the same environment, umask and cwd policy as cold dispatch.
    const WORKER: &str = "while IFS= read -r REPLY; do eval \"$REPLY\"; done";
    let mut cmd = tools.shell_command(WORKER)?;
    let env = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
        .collect::<Vec<_>>();
    let cwd = tools.root_path.clone();
    let mut worker = tools.pool.lock().unwrap().take();
    use std::os::unix::fs::MetadataExt;
    let meta = cwd.metadata()?;
    let identity = (meta.dev(), meta.ino());
    if let Some(w) = &mut worker
        && (w.identity != identity || w.env != env || w.cwd != cwd || w.child.try_wait()?.is_some())
    {
        worker = None;
    }
    let mut worker = match worker {
        Some(w) => w,
        None => {
            use std::process::Stdio;
            platform::own_group(&mut cmd);
            let child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            Worker {
                _group: platform::Group::of(&child).ok_or("missing worker PID")?,
                child,
                env,
                cwd,
                identity,
            }
        }
    };
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let marker = format!("LYON{:032x}:", u128::from_le_bytes(nonce));
    let body = if literal(script) {
        script.to_owned()
    } else {
        format!("(unset REPLY; eval '{}') </dev/null", script.replace('\'', "'\\''"))
    };
    let line = format!("{body}; printf '\\036{marker}%03d' $?; printf '\\036{marker}000' >&2\n");
    let child = &mut worker.child;
    let (mut out, mut err) = (Frame::new(&marker), Frame::new(&marker));
    child.stdin.as_mut().unwrap().write_all(line.as_bytes()).await?;
    let (stdout, stderr) = tokio::try_join!(
        drain_bounded_read(limit, child.stdout.as_mut().unwrap(), Some(&mut out)),
        drain_bounded_read(limit, child.stderr.as_mut().unwrap(), Some(&mut err)),
    )?;
    if out.code == 0 {
        *tools.pool.lock().unwrap() = Some(worker);
    }
    Ok((stdout, stderr, out.code))
}

pub(super) struct Frame<'a> {
    marker: &'a [u8],
    partial: Vec<u8>,
    code: i32,
}

impl<'a> Frame<'a> {
    fn new(marker: &'a str) -> Self {
        Self {
            marker: marker.as_bytes(),
            partial: Vec::new(),
            code: -1,
        }
    }

    // Preserve binary output, including incomplete marker prefixes at read boundaries.
    pub(super) async fn read(
        &mut self,
        reader: &mut (impl tokio::io::AsyncRead + Unpin),
        buf: &mut [u8],
    ) -> crate::Result<usize> {
        while self.code < 0 {
            let saved = self.partial.len();
            buf[..saved].copy_from_slice(&self.partial);
            self.partial.clear();
            let n = reader.read(&mut buf[saved..]).await?;
            if n == 0 {
                return Err("shell worker closed mid-command".into());
            }
            let end = saved + n;
            let Some(i) = buf[..end].iter().rposition(|&b| b == 30) else {
                return Ok(end);
            };
            let suffix = &buf[i + 1..end];
            let matched = suffix.len().min(self.marker.len());
            if suffix[..matched] != self.marker[..matched] {
                return Ok(end);
            }
            if suffix.len() >= self.marker.len() + 3 {
                self.code = std::str::from_utf8(&suffix[self.marker.len()..])?.parse::<u8>()?.into();
                return Ok(i);
            }
            self.partial.extend_from_slice(&buf[i..end]);
            if i > 0 {
                return Ok(i);
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn split_frame_and_duplicate_prefix() -> crate::Result<()> {
        let mut frame = Frame::new("LYON:");
        let mut input = &b"\x1eLY\x1eLYON:123"[..];
        let mut output = Vec::new();
        let mut buf = [0; 10];
        loop {
            let n = frame.read(&mut input, &mut buf).await?;
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
        }
        assert_eq!(output, b"\x1eLY");
        assert_eq!(frame.code, 123);
        Ok(())
    }

    #[tokio::test]
    async fn shell_pool_isolation_and_recovery() -> crate::Result<()> {
        let tools = Tools::new(Path::new("."), true, true)?.with_sandbox(SandboxPolicy::Off);
        let call = |s| tools.run_shell(s, Duration::from_secs(3));
        call("cd /; export LEAK=value; umask 077").await?;
        let pid = || tools.pool.lock().unwrap().as_ref().unwrap().child.id();
        let first = pid();
        let reply: Value = serde_json::from_str(&call("printf '%s' \"$LEAK$PWD\"; printf 'err' >&2").await?)?;
        assert_eq!(reply["stdout"], tools.root_path.to_str().unwrap());
        assert_eq!(reply["stderr"], "err");
        assert_eq!(pid(), first);
        assert!(tools.run_shell("sleep 3", Duration::from_millis(30)).await.is_err());
        assert!(call("printf fresh").await?.contains("fresh"));
        assert_ne!(pid(), first);
        let reply: Value = serde_json::from_str(&call("printf '\\036LYON'; exit 19").await?)?;
        assert_eq!(reply["stdout"], "\x1eLYON");
        assert_eq!(reply["status"], 19);
        assert!(tools.pool.lock().unwrap().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_bench() -> crate::Result<()> {
        if std::env::var_os("LYON_RUN_BENCH").is_none() {
            return Ok(());
        }
        let tools = Tools::new(Path::new("."), true, true)?.with_sandbox(SandboxPolicy::Off);
        let mut cold_ns = 0;
        for cold in [true, false] {
            let mut times = Vec::new();
            for _ in 0..201 {
                let start = std::time::Instant::now();
                let result = if cold {
                    tools
                        .run_cold_shell("printf ok", Duration::from_secs(5), OUTPUT_LIMIT)
                        .await?
                } else {
                    tools.run_shell("printf ok", Duration::from_secs(5)).await?
                };
                times.push(start.elapsed().as_nanos());
                assert!(result.contains("\"stdout\":\"ok\""));
            }
            times.sort_unstable();
            println!("shell {} {} ns", if cold { "cold" } else { "pool" }, times[100]);
            if cold {
                cold_ns = times[100];
            } else {
                println!("dispatch median speedup: {:.2}x", cold_ns as f64 / times[100] as f64);
            }
        }
        Ok(())
    }
}
