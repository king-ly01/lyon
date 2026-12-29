    use super::*;
    use std::collections::HashMap;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;

    fn which_in_path(bin: &str) -> Option<PathBuf> {
        #[allow(unused_mut)]
        let mut search_paths: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        {
            for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
                search_paths.push(PathBuf::from(extra));
            }
        }
        for dir in search_paths {
            let full = dir.join(bin);
            if full.is_file() {
                return Some(full);
            }
        }
        None
    }

    pub fn probe_capture_backend() -> Option<String> {
        let cands: &[&str] = if cfg!(target_os = "macos") {
            &["ffmpeg", "rec", "sox"]
        } else {
            &["pw-record", "parecord", "arecord", "ffmpeg", "rec"]
        };
        pick_capture_backend(cands, which_in_path, pw_record_streams_raw)
    }

    /// Selection step kept free of environment access so tests can drive it with fixture
    /// recorders: `which` resolves a candidate name, `raw_ok` tells whether a resolved
    /// pw-record can stream `--raw` PCM.
    fn pick_capture_backend(
        cands: &[&str],
        which: impl Fn(&str) -> Option<PathBuf>,
        raw_ok: impl Fn(&Path) -> bool,
    ) -> Option<String> {
        for cand in cands {
            let Some(exe) = which(cand) else { continue };
            // A pw-record without --raw cannot stream raw PCM (see pw_record_streams_raw):
            // skip it so parecord/arecord/ffmpeg are used instead of decoding a WAV/AU header.
            if *cand == "pw-record" && !raw_ok(&exe) {
                continue;
            }
            return Some((*cand).to_owned());
        }
        None
    }

    /// Whether the installed pw-record can write headerless PCM to stdout, which needs
    /// `--raw`.
    ///
    /// PipeWire added that flag in 1.4.0 (commit 19f4fac1 "pw-cat: add support for
    /// streaming"). Releases still shipped by Ubuntu 24.04 LTS (1.0.5), Ubuntu 25.04 /
    /// Fedora 40-41 / Debian 12 (1.0.7-1.2.7) reject it, and without it `pw-record -`
    /// wraps stdout in a libsndfile container: WAV (unusable for streaming, PipeWire
    /// #4629: doubled header + "Illegal seek") or, since 1.6.0 (commit dda60fb3), a
    /// big-endian AU file with a 24-byte header. Decoded as raw little-endian PCM16
    /// either one is full-scale noise. `--help` returns before pw-record connects to
    /// the sound server in every version, so probing it neither records nor touches
    /// the daemon; the version is never assumed, only the advertised option.
    fn pw_record_streams_raw(exe: &Path) -> bool {
        pw_record_streams_raw_within(exe, PW_RECORD_HELP_DEADLINE)
    }

    /// Time `pw-record --help` may take; a build that cannot answer within it is treated
    /// as unusable so the voice UI moves on to the next recorder.
    const PW_RECORD_HELP_DEADLINE: Duration = Duration::from_secs(3);

    /// Same probe with an explicit deadline, so fixture tests stay deterministic on a
    /// loaded machine (they answer immediately; the deadline itself is tested separately).
    fn pw_record_streams_raw_within(exe: &Path, deadline: Duration) -> bool {
        static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(known) = cache.lock().ok().and_then(|c| c.get(exe).copied()) {
            return known;
        }
        let ok = probe_help_lists_raw(exe, deadline);
        if let Ok(mut c) = cache.lock() {
            c.insert(exe.to_path_buf(), ok);
        }
        ok
    }

    /// Runs `exe --help` and reports whether it advertises `--raw`. The deadline only
    /// guards against a broken binary that would otherwise block the voice UI.
    fn probe_help_lists_raw(exe: &Path, timeout: Duration) -> bool {
        let Ok(mut child) = Command::new(exe)
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return false; // cannot run it at all: recording would fail the same way
        };
        let deadline = Instant::now() + timeout;
        while child.try_wait().ok().flatten().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let Ok(out) = child.wait_with_output() else {
            return false;
        };
        let mut text = out.stdout;
        text.extend_from_slice(&out.stderr);
        text.windows(b"--raw".len()).any(|w| w == b"--raw")
    }

    pub fn missing_capture_help() -> String {
        #[cfg(target_os = "macos")]
        {
            "未找到麦克风录音工具（ffmpeg / sox）。请运行 `brew install ffmpeg` 或 `brew install sox`，也可直接用 `/voice <音频路径>` 转写本地音频文件。".into()
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(exe) = which_in_path("pw-record")
                && !pw_record_streams_raw(&exe)
            {
                return "检测到 pw-record，但系统 PipeWire 版本过旧（< 1.4，不支持 --raw，stdout 只能输出 WAV/AU 容器而非原始 PCM）。请安装 pulseaudio-utils（parecord）、alsa-utils（arecord）或 ffmpeg 任一，或升级 PipeWire ≥ 1.4；若在无麦 SSH 服务器上，可直接用 `/voice <音频路径>` 转写本地音频文件。".into();
            }
            "未找到麦克风录音工具（pw-record / parecord / arecord / ffmpeg）。若在无麦 SSH 服务器上，可直接用 `/voice <音频路径>` 转写本地音频文件。".into()
        }
    }

    fn spawn_recorder(backend: &str) -> Result<std::process::Child> {
        let exe = which_in_path(backend).ok_or_else(|| format!("未找到录音程序 {backend}"))?;
        let mut cmd = recorder_command(&exe, backend)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(cmd.spawn()?)
    }

    /// Builds the command that makes `backend` stream headerless little-endian mono
    /// PCM16 @ 16 kHz on stdout.
    fn recorder_command(exe: &Path, backend: &str) -> Result<Command> {
        let mut cmd = Command::new(exe);
        match backend {
            "pw-record" => {
                // `--raw` is mandatory: without it pw-record wraps stdout in a container
                // (WAV before 1.6.0, big-endian AU since). probe_capture_backend only
                // picks pw-record when the installed build advertises this flag.
                cmd.args([
                    "--raw",
                    "--format",
                    "s16",
                    "--rate",
                    "16000",
                    "--channels",
                    "1",
                    "-",
                ]);
            }
            "parecord" => {
                cmd.args(["--raw", "--format=s16le", "--rate=16000", "--channels=1"]);
            }
            "arecord" => {
                cmd.args(["-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1"]);
            }
            "rec" => {
                cmd.args([
                    "-q",
                    "-t",
                    "raw",
                    "-b",
                    "16",
                    "-e",
                    "signed-integer",
                    "-r",
                    "16000",
                    "-c",
                    "1",
                    "-",
                ]);
            }
            "sox" => {
                cmd.args([
                    "-q",
                    "-d",
                    "-t",
                    "raw",
                    "-b",
                    "16",
                    "-e",
                    "signed-integer",
                    "-r",
                    "16000",
                    "-c",
                    "1",
                    "-",
                ]);
            }
            "ffmpeg" => {
                #[cfg(target_os = "macos")]
                cmd.args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "avfoundation",
                    "-i",
                    ":0",
                    "-ac",
                    "1",
                    "-ar",
                    "16000",
                    "-f",
                    "s16le",
                    "-",
                ]);
                #[cfg(not(target_os = "macos"))]
                {
                    let (input, env) = ffmpeg_linux_input(
                        detect_linux_pulse_server(),
                        has_linux_alsa_capture(),
                        pulse_server_is_explicit(),
                    )?;
                    if let Some((key, value)) = env {
                        cmd.env(key, value);
                    }
                    cmd.args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        input,
                        "-i",
                        "default",
                        "-ac",
                        "1",
                        "-ar",
                        "16000",
                        "-f",
                        "s16le",
                        "-",
                    ]);
                }
            }
            _ => return Err(format!("不支持的录音后端: {backend}").into()),
        }
        Ok(cmd)
    }

    #[cfg(not(target_os = "macos"))]
    fn pulse_server_is_explicit() -> bool {
        std::env::var_os("PULSE_SERVER")
            .is_some_and(|v| !v.as_encoded_bytes().iter().all(u8::is_ascii_whitespace))
    }

    /// Chooses ffmpeg's Linux input: a Pulse endpoint (plus the `PULSE_SERVER` to inject
    /// for it) or ALSA when none exists. A `PULSE_SERVER` the user set explicitly is left
    /// in the environment untouched, so it is never overridden by a discovered socket.
    #[cfg(not(target_os = "macos"))]
    fn ffmpeg_linux_input(
        pulse: Option<String>,
        alsa: bool,
        explicit_pulse: bool,
    ) -> Result<(&'static str, Option<(&'static str, String)>)> {
        let input = linux_input(pulse.as_deref(), alsa);
        let env = match (pulse, explicit_pulse) {
            (Some(server), false) => Some(("PULSE_SERVER", server)),
            _ => None,
        };
        Ok((input, env))
    }

    #[cfg(not(target_os = "macos"))]
    fn detect_linux_pulse_server() -> Option<String> {
        if let Ok(ps) = std::env::var("PULSE_SERVER")
            && !ps.trim().is_empty()
        {
            return Some(ps);
        }
        if Path::new("/mnt/wslg/PulseServer").exists() {
            return Some("unix:/mnt/wslg/PulseServer".into());
        }
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
            && !xdg.trim().is_empty()
        {
            return xdg_pulse_server(Path::new(&xdg));
        }
        None
    }

    /// The socket pipewire-pulse and PulseAudio both expose under `XDG_RUNTIME_DIR`.
    /// Only `pulse/native` speaks the Pulse protocol; the native `pipewire-0` socket
    /// does not and must never be handed to `ffmpeg -f pulse` as `PULSE_SERVER` (the
    /// handshake fails and, with a "server" detected, the ALSA fallback is skipped).
    #[cfg(not(target_os = "macos"))]
    fn xdg_pulse_server(xdg: &Path) -> Option<String> {
        let native = xdg.join("pulse").join("native");
        native
            .exists()
            .then(|| format!("unix:{}", native.display()))
    }

    #[cfg(not(target_os = "macos"))]
    fn linux_input(pulse: Option<&str>, alsa: bool) -> &'static str {
        if pulse.is_none() && alsa {
            "alsa"
        } else {
            "pulse"
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_input_allows_client_discovery() {
        assert_eq!(linux_input(None, false), "pulse");
        assert_eq!(linux_input(Some("tcp:server"), true), "pulse");
        assert_eq!(linux_input(None, true), "alsa");
    }

    #[cfg(not(target_os = "macos"))]
    fn has_linux_alsa_capture() -> bool {
        std::fs::read_to_string("/proc/asound/pcm")
            .map(|s| s.contains("capture"))
            .unwrap_or(false)
    }

    /// Fixture recorders (same shape as the Go twin `fakeRecorderScript`): `--help`
    /// prints the given usage before touching any sound server, raw invocations copy
    /// `pcm` to stdout, anything else prepends a container header like a recorder that
    /// was not asked for raw output. Every invocation is appended to `<dir>/<name>.log`.
    #[cfg(test)]
    mod fixtures {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        pub const PW_RECORD_NEW_HELP: &str = "pw-record [options] [<file>|-]\n  -a, --raw   RAW mode\n  --format   Sample format (default s16)\n";
        /// PipeWire 1.0.x / 1.2.x (Ubuntu 24.04, Ubuntu 25.04, Fedora 40-41, Debian 12).
        pub const PW_RECORD_OLD_HELP: &str = "pw-record [options] [<file>|-]\n  -R, --remote   Remote daemon name\n  --latency   Node latency\n  --format   Sample format (default s16)\n";

        pub fn temp_dir(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "lyon-voice-capture-{}-{}",
                std::process::id(),
                name
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A deterministic ramp in little-endian mono S16: plain bytes on disk, no audio
        /// is played or captured.
        pub fn pcm_fixture(dir: &Path) -> (PathBuf, Vec<i16>) {
            let samples: Vec<i16> = (0..600).map(|i| (i * 37) as i16 - 1000).collect();
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let path = dir.join("fixture.pcm");
            std::fs::write(&path, bytes).unwrap();
            (path, samples)
        }

        pub fn fake_recorder(dir: &Path, name: &str, help: &str, pcm: &Path) -> PathBuf {
            let log = dir.join(format!("{name}.log"));
            let script = format!(
                r#"#!/bin/sh
PATH=/usr/bin:/bin
printf '%s\n' "$0 $* | PULSE_SERVER=${{PULSE_SERVER-}}" >> "{}"
case " $* " in
  *" --help "*)
    printf '%s\n' "{help}"
    exit 0;;
esac
case " $* " in
  *" --raw "*|*" -t raw "*|*" --format=s16le "*|*" -f s16le "*)
    cat "{}"
    exit 0;;
esac
printf 'RIFFxxxxWAVEfmt '
cat "{}"
exit 1
"#,
                log.display(),
                pcm.display(),
                pcm.display()
            );
            let path = dir.join(name);
            std::fs::write(&path, script).unwrap();
            executable(&path);
            path
        }

        pub fn executable(path: &Path) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// The argv (and PULSE_SERVER) each invocation of `dir/name` received.
        pub fn invocations(dir: &Path, name: &str) -> Vec<String> {
            let prefix = format!("{}/{} ", dir.display(), name);
            std::fs::read_to_string(dir.join(format!("{name}.log")))
                .unwrap()
                .lines()
                .filter_map(|l| Some(l.strip_prefix(&prefix)?.to_owned()))
                .collect()
        }

        /// The production probe with a deadline generous enough to survive a test run on
        /// an oversubscribed machine; the fixtures answer `--help` immediately either way.
        pub fn raw_ok(exe: &Path) -> bool {
            pw_record_streams_raw_within(exe, Duration::from_secs(30))
        }
    }

    // LNX-P0-1: pw-record only streams raw PCM with --raw, and that flag exists solely
    // in PipeWire >= 1.4.0. An older build must be skipped rather than run with
    // (rejected) or without (WAV/AU header) the flag.
    #[test]
    fn pw_record_raw_probe_follows_advertised_options() {
        let dir = fixtures::temp_dir("probe");
        let (pcm, _) = fixtures::pcm_fixture(&dir);
        let new =
            fixtures::fake_recorder(&dir, "pw-record-new", fixtures::PW_RECORD_NEW_HELP, &pcm);
        let old =
            fixtures::fake_recorder(&dir, "pw-record-old", fixtures::PW_RECORD_OLD_HELP, &pcm);
        assert!(
            fixtures::raw_ok(&new),
            "pw-record advertising --raw must stream raw"
        );
        assert!(
            !fixtures::raw_ok(&old),
            "pw-record without --raw cannot stream raw"
        );
        assert!(!fixtures::raw_ok(&dir.join("missing")));
        // The probe may only ever ask for help: it must not start a recording.
        for line in fixtures::invocations(&dir, "pw-record-new") {
            assert!(line.starts_with("--help |"), "probe ran {line:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pw_record_raw_probe_gives_up_on_silent_help() {
        let dir = fixtures::temp_dir("silent");
        let stuck = dir.join("pw-record-stuck");
        std::fs::write(&stuck, "#!/bin/sh\nPATH=/usr/bin:/bin\nexec sleep 30\n").unwrap();
        fixtures::executable(&stuck);
        let started = Instant::now();
        assert!(!probe_help_lists_raw(&stuck, Duration::from_millis(100)));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "deadline was not enforced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pick_capture_backend_skips_pw_record_without_raw() {
        let dir = fixtures::temp_dir("pick");
        let (pcm, _) = fixtures::pcm_fixture(&dir);
        let new =
            fixtures::fake_recorder(&dir, "pw-record-new", fixtures::PW_RECORD_NEW_HELP, &pcm);
        let old =
            fixtures::fake_recorder(&dir, "pw-record-old", fixtures::PW_RECORD_OLD_HELP, &pcm);
        let parecord = fixtures::fake_recorder(&dir, "parecord", "", &pcm);
        let linux = ["pw-record", "parecord", "arecord", "ffmpeg", "rec"];

        // Resolves exactly the given candidates, so the host's real recorders never interfere.
        fn only(names: Vec<(&'static str, PathBuf)>) -> impl Fn(&str) -> Option<PathBuf> {
            move |cand: &str| {
                names
                    .iter()
                    .find(|(n, _)| *n == cand)
                    .map(|(_, p)| p.clone())
            }
        }
        // New pw-record (PipeWire >= 1.4): preferred.
        assert_eq!(
            pick_capture_backend(
                &linux,
                only(vec![("pw-record", new.clone())]),
                fixtures::raw_ok
            ),
            Some("pw-record".into())
        );
        // Old pw-record (Ubuntu 24.04 & co): yields to the next usable recorder.
        assert_eq!(
            pick_capture_backend(
                &linux,
                only(vec![
                    ("pw-record", old.clone()),
                    ("parecord", parecord.clone())
                ]),
                fixtures::raw_ok
            ),
            Some("parecord".into())
        );
        // Old pw-record alone: no usable backend.
        assert_eq!(
            pick_capture_backend(
                &linux,
                only(vec![("pw-record", old.clone())]),
                fixtures::raw_ok
            ),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// LNX-P0-1 end to end: the chosen pw-record receives `--raw` and its stdout decodes
    /// to exactly the fixture bytes.
    #[test]
    fn recorder_command_pw_record_gets_raw_flag() {
        let dir = fixtures::temp_dir("raw-flag");
        let (pcm, samples) = fixtures::pcm_fixture(&dir);
        let exe = fixtures::fake_recorder(&dir, "pw-record", fixtures::PW_RECORD_NEW_HELP, &pcm);
        let mut cmd = recorder_command(&exe, "pw-record").unwrap();
        assert_eq!(
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            [
                "--raw",
                "--format",
                "s16",
                "--rate",
                "16000",
                "--channels",
                "1",
                "-"
            ]
        );
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let decoded: Vec<i16> = out
            .stdout
            .as_chunks::<2>().0.iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(decoded, samples, "stdout was not raw little-endian PCM16");
        let calls = fixtures::invocations(&dir, "pw-record");
        assert_eq!(
            calls.len(),
            1,
            "pw-record must be started exactly once: {calls:?}"
        );
        assert!(
            calls[0].starts_with("--raw --format s16 --rate 16000 --channels 1 - |"),
            "pw-record argv was {:?}",
            calls[0]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// LNX-P0-2: ffmpeg input selection. A discovered Pulse socket is injected as
    /// PULSE_SERVER, an explicit one is left alone, and without any Pulse endpoint the
    /// input falls back to ALSA.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn ffmpeg_linux_input_prefers_pulse_and_keeps_explicit_server() {
        let socket = Some("unix:/run/user/1000/pulse/native".to_owned());
        assert_eq!(
            ffmpeg_linux_input(socket.clone(), true, false).unwrap(),
            (
                "pulse",
                Some((
                    "PULSE_SERVER",
                    "unix:/run/user/1000/pulse/native".to_owned()
                ))
            )
        );
        assert_eq!(
            ffmpeg_linux_input(socket, true, true).unwrap(),
            ("pulse", None)
        );
        assert_eq!(
            ffmpeg_linux_input(None, true, false).unwrap(),
            ("alsa", None)
        );
        assert_eq!(
            ffmpeg_linux_input(None, false, false).unwrap(),
            ("pulse", None)
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn xdg_pulse_server_ignores_native_pipewire_socket() {
        let dir = fixtures::temp_dir("xdg");
        std::fs::create_dir_all(dir.join("pipewire-0")).unwrap();
        assert_eq!(
            xdg_pulse_server(&dir),
            None,
            "pipewire-0 is not a Pulse server"
        );
        std::fs::create_dir_all(dir.join("pulse").join("native")).unwrap();
        assert_eq!(
            xdg_pulse_server(&dir),
            Some(format!(
                "unix:{}",
                dir.join("pulse").join("native").display()
            ))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_loop(
        backend: &str,
        stop_flag: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
        vad_done: Arc<AtomicBool>,
            level_milli: Arc<AtomicU32>,
        elapsed_ms: Arc<AtomicU32>,
        samples: Arc<Mutex<Vec<i16>>>,
        vad_auto: bool,
        vad_silence_ms: u32,
        max_ms: u32,
    ) -> Result<()> {
        let mut child = spawn_recorder(backend)?;
        let mut stdout = child.stdout.take().ok_or("无法打开录音输出流")?;
        let started = Instant::now();
        let mut vad = VadTracker::new(vad_auto, vad_silence_ms);
        // 40 ms chunks = 640 samples = 1280 bytes
        let mut buf = [0u8; 1280];
        let mut leftover: Option<u8> = None;

        // Watchdog thread kills the recorder cleanly once stop_flag is set so blocking read returns immediately.
        let pid = child.id();
        let watch_stop = stop_flag.clone();
        let watch_done = Arc::new(AtomicBool::new(false));
        let watch_done2 = watch_done.clone();
        let _watchdog = std::thread::spawn(move || {
            while !watch_done2.load(Ordering::Relaxed) {
                if watch_stop.load(Ordering::Relaxed) {
                    unsafe {
                        let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                    std::thread::sleep(Duration::from_millis(80));
                    if !watch_done2.load(Ordering::Relaxed) {
                        unsafe {
                            let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let ms = started.elapsed().as_millis() as u32;
            elapsed_ms.store(ms, Ordering::Relaxed);
            if ms >= max_ms {
                vad_done.store(true, Ordering::Relaxed);
                stop_flag.store(true, Ordering::SeqCst);
                break;
            }
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut chunk = Vec::with_capacity(n.div_ceil(2));
                    let mut idx = 0;
                    if let Some(lo) = leftover.take() {
                        chunk.push(i16::from_le_bytes([lo, buf[0]]));
                        idx = 1;
                    }
                    while idx + 1 < n {
                        chunk.push(i16::from_le_bytes([buf[idx], buf[idx + 1]]));
                        idx += 2;
                    }
                    if idx < n {
                        leftover = Some(buf[idx]);
                    }
                    let (rms, trigger) = vad.push(&chunk);
                    level_milli.store((rms * 1000.0).min(1000.0) as u32, Ordering::Relaxed);
                    if !cancel_flag.load(Ordering::Relaxed)
                        && let Ok(mut guard) = samples.lock()
                    {
                        guard.extend_from_slice(&chunk);
                    }
                    if trigger {
                        vad_done.store(true, Ordering::Relaxed);
                        stop_flag.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        watch_done.store(true, Ordering::SeqCst);
        let _ = child.kill();
        let out = child.wait_with_output();
        let has_samples = samples.lock().map(|g| !g.is_empty()).unwrap_or(false);
        if !has_samples && !cancel_flag.load(Ordering::Relaxed) {
            if let Ok(o) = out {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                if !stderr.is_empty() {
                    let first = stderr.lines().next().unwrap_or(&stderr);
                    return Err(format!("麦克风采集失败（{backend}）：{first}").into());
                }
            }
            return Err("未采集到麦克风音频（请检查麦克风设备与系统录音权限，或使用 `/voice <音频文件>`）。".into());
        }
        Ok(())
    }
