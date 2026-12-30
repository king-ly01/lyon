use super::*;
use std::{
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
};

/// A reply of the loopback server: the status line, extra header lines and the body.
type Reply = (&'static str, String, Vec<u8>);

/// Serves one connection per reply, in order, and records every request it received.
fn serve(
    listener: TcpListener,
    replies: Vec<Reply>,
) -> (Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let record = requests.clone();
    let handle = std::thread::spawn(move || {
        for (status, headers, body) in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let Some(request) = read_request(&mut socket) else {
                return;
            };
            record.lock().unwrap().push(request);
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(&body);
        }
    });
    (requests, handle)
}

/// The request head as text; `None` when the client hangs up first.
fn read_request(socket: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut byte = [0];
    while !request.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).ok()?;
        request.push(byte[0]);
    }
    String::from_utf8(request).ok()
}

/// A fresh, empty directory below the system temp directory, removed when
/// the `InstallDir` guard is dropped, so no test leaves a scratch directory
/// behind, not even when an assertion fails.
fn scratch() -> InstallDir {
    InstallDir(scratch_path())
}

fn scratch_path() -> PathBuf {
    scratch_path_with(None)
}

/// `lyon-update-<pid>-<serial>[-<tag>]`, created, below the system temp directory.
fn scratch_path_with(tag: Option<&str>) -> PathBuf {
    let mut name = format!("lyon-update-{}-{}", std::process::id(), crate::platform::serial());
    if let Some(tag) = tag {
        name.push('-');
        name.push_str(tag);
    }
    let dir = std::env::temp_dir().join(name);
    fs::create_dir(&dir).unwrap();
    dir
}

// These tests install a full copy of the test executable, even in debug builds.
struct InstallDir(PathBuf);

impl Drop for InstallDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The `LYON_SKIP_VOICE` setting a test wants `install_with` to observe. Tests
/// hand it to the function directly, so the process environment is never
/// mutated: that is unsound on Unix once other threads read it, and a mutex
/// only ever covered the tests that knew about it.
#[derive(Clone, Copy, Debug)]
enum SkipVoice {
    Unset,
    One,
}

impl SkipVoice {
    fn as_env(self) -> Option<&'static OsStr> {
        match self {
            Self::Unset => None,
            Self::One => Some(OsStr::new("1")),
        }
    }
}

/// `install_with_voice`'s observable behaviour with the network installer and
/// the opt-out setting replaced by explicit values.
fn install_under(
    dir: &Path,
    skip_voice: bool,
    skip_voice_env: SkipVoice,
    run_voice: impl FnOnce() -> Result<Option<(PathBuf, PathBuf, PathBuf)>>,
) -> Result<String> {
    install_with(dir, skip_voice, skip_voice_env.as_env(), run_voice)
}

#[test]
fn install_fixture_removes_its_files_on_drop() {
    let path = scratch_path();
    {
        let dir = InstallDir(path.clone());
        fs::write(dir.0.join("lyon"), b"installed").unwrap();
    }
    assert!(!path.try_exists().unwrap());
}

/// BZR-NEW-G1#2: every unit-test scratch directory is owned by an
/// `InstallDir`, so a passing test, a failing assertion and a panic all
/// leave the temp directory as they found it.
#[test]
fn bzr_new_g1_2_update_temp_cleanup() {
    // Only this probe's own directories are counted: sibling tests create and
    // drop `lyon-update-<pid>-*` scratch directories of their own concurrently.
    let tag = format!("probe-{}", crate::platform::serial());
    let leftovers = || -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(std::env::temp_dir()).into_iter().flatten() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("lyon-update-") && name.ends_with(&tag) {
                found.push(entry.path());
            }
        }
        found.sort();
        found
    };
    let probe = || scratch_path_with(Some(&tag));
    let before = leftovers();
    let dirs = (0..3).map(|_| InstallDir(probe())).collect::<Vec<_>>();
    assert!(dirs.iter().all(|dir| dir.0.is_dir()));
    for dir in &dirs {
        fs::write(dir.0.join("update-check.json"), b"{}").unwrap();
    }
    drop(dirs);
    assert_eq!(leftovers(), before, "dropped guards must remove their directories");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _dir = InstallDir(probe());
        panic!("a failing test must still clean up");
    }));
    assert!(result.is_err(), "the panic is the point of the probe");
    assert_eq!(leftovers(), before, "an unwinding test must remove its directory");
}

/// The PATH hint is only shown for a directory missing from the user `Path`.
#[test]
fn install_hint_only_when_missing_from_path() {
    #[cfg(windows)]
    assert!(!windows_path_contains(Path::new(r"C:\nowhere\bin")));
    #[cfg(not(windows))]
    assert!(windows_path_contains(Path::new("/nowhere/bin")));
}

/// `install` replaces an older file in place and leaves nothing else behind.
#[test]
fn install_replaces_stale_file_and_leaves_no_temp_files() {
    let fixture = scratch();
    let dir = fixture.0.as_path();
    let name = if cfg!(windows) { "lyon.exe" } else { "lyon" };
    let exe = dir.join(name);
    fs::write(&exe, b"old").unwrap();
    let first = install_with_voice(dir, true).unwrap();
    assert!(first.contains(&exe.display().to_string()));
    let installed = fs::read(&exe).unwrap();
    assert!(!installed.is_empty() && installed != b"old");
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    assert_eq!(install_with_voice(dir, true).unwrap(), first);
    let mut entries = fs::read_dir(dir).unwrap();
    assert_eq!(entries.next().unwrap().unwrap().file_name(), name.as_ref() as &std::ffi::OsStr);
    assert!(entries.next().is_none());
}

/// Windows sharing/lock violations from a scanner holding the file are retried like
/// access denied; genuine failures stop at once.
#[test]
fn rename_retry_treats_sharing_and_lock_violations_as_transient() {
    let mut errors = std::collections::VecDeque::from([
        std::io::Error::from_raw_os_error(32),
        std::io::Error::from_raw_os_error(33),
        std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    ]);
    let mut attempts = 0;
    let mut sleeps = Vec::new();
    crate::platform::retry_transient_with_policy(
        || {
            attempts += 1;
            match errors.pop_front() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        },
        |delay| sleeps.push(delay),
        crate::platform::windows_transient_io,
    )
    .unwrap();
    assert_eq!(attempts, 4);
    assert_eq!(sleeps.len(), 3);
}

/// Failures other than a transient hold are returned without retrying.
#[test]
fn rename_retry_stops_on_non_transient_error() {
    let mut attempts = 0;
    let error = retry_rename(|| {
        attempts += 1;
        Err(std::io::Error::from_raw_os_error(2))
    })
    .unwrap_err();
    assert_eq!(attempts, 1);
    assert_eq!(error.raw_os_error(), Some(2));
}

/// A `--dir` ending in a separator still resolves to a directory.
#[test]
fn install_accepts_trailing_separator() {
    let fixture = scratch();
    let dir = fixture.0.as_path();
    let mut text = dir.display().to_string();
    text.push(std::path::MAIN_SEPARATOR);
    let _ = install_with_voice(Path::new(&text), true).unwrap();
    assert!(dir.join(if cfg!(windows) { "lyon.exe" } else { "lyon" }).is_file());
}

/// F3: `lyon install` run from inside a current-thread Tokio runtime (where
/// `block_in_place` panics) must not panic: the voice step runs on a private
/// runtime and its outcome is still folded into the report, executable intact.
#[test]
fn voice_step_inside_a_current_thread_runtime_does_not_panic() {
    let fixture = scratch();
    let dir = fixture.0.as_path();
    let name = if cfg!(windows) { "lyon.exe" } else { "lyon" };
    #[allow(clippy::type_complexity)]
    fn refused() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<(PathBuf, PathBuf, PathBuf)>>> + Send>> {
        Box::pin(async { Err::<_, Box<dyn std::error::Error + Send + Sync>>("download refused".into()) })
    }
    #[allow(clippy::type_complexity)]
    fn accepted() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<(PathBuf, PathBuf, PathBuf)>>> + Send>> {
        Box::pin(async { Ok(Some((PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")))) })
    }
    let owned_dir = dir.to_path_buf();
    let report = {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            assert_eq!(tokio::runtime::Handle::current().runtime_flavor(), tokio::runtime::RuntimeFlavor::CurrentThread);
            super::install_with(&owned_dir, false, None, || super::run_voice_installer(refused)).expect("install succeeds despite the voice failure")
        })
    };
    assert!(report.contains("download refused") && report.contains("稍后可在 /voice 中重试"), "{report}");
    let installed = fs::read(dir.join(name)).unwrap();
    assert!(!installed.is_empty(), "the executable was installed before the voice step");
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1, "nothing half-installed is left behind");
    let accepted = {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async { super::run_voice_installer(accepted) })
    };
    assert!(accepted.unwrap().is_some(), "a successful installer still returns its value");
    // The multi-thread flavour is served the same way: no panic, result intact.
    let multi = {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        rt.block_on(async {
            assert_eq!(tokio::runtime::Handle::current().runtime_flavor(), tokio::runtime::RuntimeFlavor::MultiThread);
            super::run_voice_installer(refused).err().unwrap().to_string()
        })
    };
    assert!(multi.contains("download refused"), "{multi}");
    // No runtime entered at all (the plain CLI path): still no panic.
    assert!(super::run_voice_installer(refused).err().unwrap().to_string().contains("download refused"));
}

/// `LYON_SKIP_VOICE=1` is the documented opt-out: the voice installer never runs
/// and the report says so, even without `--skip-voice`. The setting is passed in
/// explicitly, so the process environment is never mutated. Only `1` opts out;
/// `true`, `0` and an empty value leave the add-on on.
#[test]
fn skip_voice_env_opts_out_of_the_voice_installer() {
    for env in [SkipVoice::Unset, SkipVoice::One] {
        let fixture = scratch();
        let mut ran = false;
        let report = install_under(
            fixture.0.as_path(),
            false,
            env,
            || {
                ran = true;
                Ok(None)
            },
        )
        .unwrap();
        let name = if cfg!(windows) { "lyon.exe" } else { "lyon" };
        assert!(fs::read(fixture.0.join(name)).is_ok(), "the executable is installed anyway ({env:?})");
        if env as u8 == SkipVoice::One as u8 {
            assert!(!ran, "the opt-out must not run the installer ({env:?})");
            assert!(report.contains("已跳过离线语音模型"), "{report}");
        } else {
            assert!(ran, "without the opt-out the installer runs ({env:?})");
            assert!(report.contains("暂无预编译语音运行时"), "{report}");
        }
    }
    for other in ["true", "0", "", "yes"] {
        let fixture = scratch();
        let report = install_with(fixture.0.as_path(), false, Some(OsStr::new(other)), || Ok(None)).unwrap();
        assert!(report.contains("暂无预编译语音运行时"), "{other:?} is not the opt-out: {report}");
    }
    let fixture = scratch();
    let report = install_under(fixture.0.as_path(), true, SkipVoice::Unset, || {
        unreachable!("--skip-voice must not run the installer")
    })
    .unwrap();
    assert!(report.contains("已跳过离线语音模型"), "{report}");
}

/// Voice is an add-on: a runtime that fails to build, a download error or an
/// unsupported host never fails `lyon install` once the executable is in place;
/// each outcome is reported on its own line and the executable is intact.
#[test]
fn install_voice_failure_is_not_fatal_after_executable_is_installed() {
    let fixture = scratch();
    let dir = fixture.0.as_path();
    let name = if cfg!(windows) { "lyon.exe" } else { "lyon" };
    let runtime_build_failure = || -> Result<Option<(PathBuf, PathBuf, PathBuf)>> {
        Err(std::io::Error::other("无法启动下载运行时：no reactor").into())
    };
    let report = install_under(dir, false, SkipVoice::Unset, runtime_build_failure).expect("install succeeds despite the voice failure");
    let installed = fs::read(dir.join(name)).unwrap();
    assert!(!installed.is_empty(), "the executable was installed before the voice step");
    assert!(report.contains("无法启动下载运行时"), "{report}");
    assert!(report.contains("稍后可在 /voice 中重试"), "{report}");
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1, "nothing half-installed is left behind");

    let unsupported = install_under(dir, false, SkipVoice::Unset, || Ok(None)).unwrap();
    assert!(unsupported.contains("暂无预编译语音运行时"), "{unsupported}");
    assert!(fs::read(dir.join(name)).unwrap() == installed, "the executable is untouched");

    let ok = install_under(dir, false, SkipVoice::Unset, || {
        Ok(Some((PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c"))))
    })
    .unwrap();
    assert!(ok.contains("已安装离线语音模型"), "{ok}");
    assert!(fs::read(dir.join(name)).unwrap() == installed);
    // The runtime handle path (inside a tokio runtime) is exercised by the
    // production wrapper too: it must also fold the error into the report.
    let owned_dir = dir.to_path_buf();
    let report = {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(1).build().unwrap();
        rt.block_on(async {
            tokio::task::spawn_blocking(move || {
                install_under(&owned_dir, false, SkipVoice::Unset, || {
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(async { Err::<Option<(PathBuf, PathBuf, PathBuf)>, _>("download refused".into()) })),
                        Err(_) => unreachable!("spawn_blocking runs inside the runtime"),
                    }
                })
            })
            .await
            .unwrap()
        })
        .unwrap()
    };
    assert!(report.contains("download refused") && report.contains("稍后可在 /voice 中重试"), "{report}");
    assert!(fs::read(dir.join(name)).unwrap() == installed);
}


/// The names below `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A tarball holding the named files; a name ending in `/` is a directory entry. The
/// names go straight into the header because `tar` refuses to write the hostile ones.
fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for (name, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        if name.ends_with('/') {
            header.set_entry_type(tar::EntryType::Directory);
        }
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        tar.append(&header, *bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        zip.start_file(*name, zip::write::FileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// A release archive holding `bytes` as `name`, in the format `asset` names.
fn package(asset: &str, name: &str, bytes: &[u8]) -> Vec<u8> {
    if asset.ends_with(".zip") {
        zip(&[(name, bytes)])
    } else {
        tar_gz(&[(name, bytes)])
    }
}

const TEST_SEED: [u8; 32] = [
    0x7b,0xe4,0xb2,0xdf,0x7e,0x51,0x0e,0x73,0x93,0x47,0x41,0x57,0xc2,0x6b,0x22,0xa6,
    0x9f,0x31,0x73,0x50,0x4e,0x07,0xff,0x70,0xec,0xb2,0xa8,0x02,0x2a,0x86,0x8a,0x6d,
];

fn fixture_binary() -> Vec<u8> {
    let asset = asset_name().unwrap();
    if asset.contains("linux") {
        let mut bytes = vec![0u8; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        let machine: u16 = if asset.contains("arm64") { 183 } else { 62 };
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        bytes
    } else if asset.contains("macos") {
        let mut bytes = vec![0u8; 32];
        bytes[..4].copy_from_slice(b"\xcf\xfa\xed\xfe");
        let cpu: u32 = if asset.contains("arm64") { 0x0100_000c } else { 0x0100_0007 };
        bytes[4..8].copy_from_slice(&cpu.to_le_bytes());
        bytes
    } else {
        let mut bytes = vec![0u8; 0x100];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        bytes
    }
}

/// A release document naming the assets this server serves.
fn release(base: &str, tag: &str) -> Vec<u8> {
    let asset = asset_name().unwrap();
    json!({"tag_name": tag, "assets": [
        {"name": MANIFEST, "browser_download_url": format!("{base}/{MANIFEST}")},
        {"name": MANIFEST_SIG, "browser_download_url": format!("{base}/{MANIFEST_SIG}")},
        {"name": "SHA256SUMS", "browser_download_url": format!("{base}/SHA256SUMS")},
        {"name": asset, "browser_download_url": format!("{base}/{asset}")},
    ]})
    .to_string()
    .into_bytes()
}

fn manifest_fixture(tag: &str, archive: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let asset = asset_name().unwrap();
    let version = parse_version(tag).unwrap();
    let version = format!("{}.{}.{}", version.0, version.1, version.2);
    let body = json!({
        "schema": 1,
        "tag": tag,
        "version": version,
        "platforms": { asset: format!("{:x}", Sha256::digest(archive)) }
    })
    .to_string()
    .into_bytes();
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&TEST_SEED).unwrap();
    let sig = pair.sign(&body).as_ref().to_vec();
    (body, sig)
}

fn sums(asset: &str, archive: &[u8]) -> Vec<u8> {
    format!("{:x}  {asset}\n", Sha256::digest(archive)).into_bytes()
}

#[test]
fn startup_opt_out_requires_nonempty_ci_or_exact_one() {
    assert!(!disabled(None, None));
    assert!(!disabled(Some("".into()), Some("true".into())));
    assert!(disabled(Some("false".into()), None));
    assert!(disabled(None, Some("1".into())));
}

#[tokio::test]
async fn startup_cache_expires_after_an_hour_and_honors_skip_unless_below_minimum() {
    let dir = scratch();
    let path = dir.0.join("update-check.json");
    let no_request = || async { panic!("unexpected release request") };
    let notice = startup_at(&path, 5000, async {
        Some(json!({"tag_name":"v9.0.0", "body":"Changes\r\nmin_version: 0.0.1"}))
    })
    .await
    .unwrap();
    assert_eq!(notice.latest_version, "9.0.0");
    assert!(!notice.recommended);
    assert_eq!(
        startup_at(&path, 8599, no_request())
            .await
            .unwrap()
            .latest_version,
        "9.0.0"
    );
    save_skip(&path, "9.0.0").unwrap();
    assert!(startup_at(&path, 8599, no_request()).await.is_none());
    let cache = read_cache(&path).unwrap();
    assert_eq!(cache["checked_at"], 5000);
    assert_eq!(cache["notice"], "Changes");
    assert_eq!(cache["skipped_version"], "9.0.0");
    assert!(startup_at(&path, 8600, async { None }).await.is_none());
    assert_eq!(read_cache(&path).unwrap(), cache);
    let notice = startup_at(&path, 8600, async {
        Some(json!({"tag_name":"9.0.0", "body":"Fixes\nmin_version: v8.0.0"}))
    })
    .await
    .unwrap();
    assert!(notice.recommended);
    assert!(
        startup_at(&path, 8601, no_request())
            .await
            .unwrap()
            .recommended
    );
    assert_eq!(read_cache(&path).unwrap()["skipped_version"], "9.0.0");
    assert!(
        startup_at(&path, 12200, async { Some(json!({"tag_name":CURRENT})) })
            .await
            .is_none()
    );
    assert!(startup_at(&path, 12201, no_request()).await.is_none());
}

#[tokio::test]
async fn startup_preserves_a_skip_saved_during_the_request() {
    let dir = scratch();
    let path = dir.0.join("update-check.json");
    let notice = startup_at(&path, 5000, async {
        save_skip(&path, "9.0.0").unwrap();
        Some(json!({"tag_name":"v9.0.0"}))
    })
    .await;
    assert!(notice.is_none());
    assert_eq!(read_cache(&path).unwrap()["skipped_version"], "9.0.0");
}

#[cfg(unix)]
#[tokio::test]
async fn startup_and_skip_refuse_symbolic_and_hard_links() {
    let dir = scratch();
    let path = dir.0.join("update-check.json");
    let target = dir.0.join("target");
    fs::write(&target, b"untouched").unwrap();
    for link in [
        std::os::unix::fs::symlink::<&PathBuf, &PathBuf>,
        fs::hard_link,
    ] {
        link(&target, &path).unwrap();
        assert!(
            startup_at(&path, 5000, async { panic!("unexpected release request") })
                .await
                .is_none()
        );
        assert!(save_skip(&path, "9.0.0").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn parse_version_reads_three_components_and_newer_compares_them() {
    assert_eq!(parse_version("v0.10.0"), Some((0, 10, 0)));
    assert_eq!(parse_version("0.9.1"), Some((0, 9, 1)));
    for tag in [
        "v0.10",
        "nightly",
        "v0.10.0-rc1",
        "",
        "v1.2.3.4",
        "1.2.",
        "v+1.2.3",
        " v1.2.3",
    ] {
        assert_eq!(parse_version(tag), None, "{tag:?}");
    }
    assert!(newer((0, 10, 1), (0, 10, 0)));
    assert!(!newer((0, 9, 1), (0, 10, 0)));
    assert!(newer((1, 0, 0), (0, 9, 9)));
    assert!(!newer((0, 10, 0), (0, 10, 0)));
}

#[test]
fn parse_release_reads_the_tag_and_the_assets_in_order() {
    let release = parse_release(
        br#"{"tag_name":"v0.10.0","assets":[
                {"name":"lyon-linux-x86_64.tar.gz","browser_download_url":"https://github.com/king-ly01/lyon/releases/download/v0.10.0/lyon-linux-x86_64.tar.gz","size":1},
                {"name":"SHA256SUMS","browser_download_url":"https://github.com/king-ly01/lyon/releases/download/v0.10.0/SHA256SUMS"},
                {"name":"lyon-windows-x86_64.zip","browser_download_url":"https://github.com/king-ly01/lyon/releases/download/v0.10.0/lyon-windows-x86_64.zip"},
                {"name":"no address"}
            ]}"#,
    )
    .unwrap();
    assert_eq!(release.tag, "v0.10.0");
    assert_eq!(release.version, Some((0, 10, 0)));
    assert_eq!(release.assets.len(), 3);
    assert_eq!(release.assets[0].0, "lyon-linux-x86_64.tar.gz");
    assert_eq!(release.assets[1].0, "SHA256SUMS");
    assert_eq!(release.assets[2].0, "lyon-windows-x86_64.zip");
    assert!(release.assets[1].1.ends_with("/v0.10.0/SHA256SUMS"));
    for body in [
        &b"{}"[..],
        &b"[]"[..],
        &br#"{"tag_name":42,"fixture-secret":1}"#[..],
        &b"not json fixture-secret"[..],
        &br#"{"tag_name":"fixture-secret"#[..],
        &[0xff, 0xfe, b'x'][..],
    ] {
        let error = parse_release(body).unwrap_err().to_string();
        assert!(!error.contains("fixture-secret"), "{error}");
    }
    let release = parse_release(br#"{"tag_name":"nightly","assets":"none"}"#).unwrap();
    assert_eq!(release.version, None);
    assert!(release.assets.is_empty());
}

#[test]
fn asset_name_matches_the_platform() {
    let expected = if cfg!(all(target_os = "linux", target_arch = "x86_64", target_env = "musl")) {
        "lyon-linux-x86_64-musl.tar.gz"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64", target_env = "musl")) {
        "lyon-linux-arm64-musl.tar.gz"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "lyon-linux-x86_64.tar.gz"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "lyon-linux-arm64.tar.gz"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "lyon-macos-arm64.tar.gz"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "lyon-macos-x86_64.tar.gz"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "lyon-windows-x86_64.zip"
    } else {
        panic!("no asset for this platform")
    };
    assert_eq!(asset_name().unwrap(), expected);
}

#[test]
fn musl_builds_update_from_their_own_pure_static_archive() {
    // A musl build must never pick the glibc archive: it would not run there.
    assert_eq!(
        asset_name_for("linux", "x86_64", "musl").unwrap(),
        "lyon-linux-x86_64-musl.tar.gz"
    );
    assert_eq!(
        asset_name_for("linux", "aarch64", "musl").unwrap(),
        "lyon-linux-arm64-musl.tar.gz"
    );
    // glibc builds keep the plain names, and other systems ignore the libc.
    assert_eq!(
        asset_name_for("linux", "x86_64", "gnu").unwrap(),
        "lyon-linux-x86_64.tar.gz"
    );
    assert_eq!(
        asset_name_for("linux", "aarch64", "gnu").unwrap(),
        "lyon-linux-arm64.tar.gz"
    );
    assert_eq!(
        asset_name_for("macos", "aarch64", "").unwrap(),
        "lyon-macos-arm64.tar.gz"
    );
    assert_eq!(
        asset_name_for("windows", "x86_64", "msvc").unwrap(),
        "lyon-windows-x86_64.zip"
    );
    assert!(asset_name_for("linux", "arm", "musl").is_err());
}

#[test]
fn verify_matches_the_asset_line_case_insensitively() {
    let archive = b"archive bytes";
    let digest = format!("{:x}", Sha256::digest(archive));
    let asset = "lyon-linux-x86_64.tar.gz";
    for sums in [
        format!("{digest}  {asset}\n"),
        format!("{digest} *{asset}\r\n"),
        format!("{}  {asset}\n", digest.to_uppercase()),
        format!("{digest}  lyon-windows-x86_64.zip\n{digest}  {asset}\n"),
        format!("{digest}  {asset}"),
    ] {
        verify(sums.as_bytes(), asset, archive).unwrap();
    }
    let error = verify(
        format!("{digest}  {asset}\n").as_bytes(),
        asset,
        b"other bytes",
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("校验和不匹配，已放弃更新并删除下载文件")
            && error.contains("SHA256SUMS"),
        "{error}"
    );
    let error = verify(format!("{digest}  other.zip\n").as_bytes(), asset, archive)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("SHA256SUMS") && error.contains(asset),
        "{error}"
    );
    assert!(verify(b"", asset, archive).is_err());
    assert!(verify(&[0xff, 0xfe], asset, archive).is_err());
    assert!(
        verify(
            format!("{}  {asset}\n", &digest[..63]).as_bytes(),
            asset,
            archive
        )
        .is_err()
    );
}

#[test]
fn extract_reads_one_file_and_refuses_anything_else() {
    let tar_gz_asset = "lyon-linux-x86_64.tar.gz";
    let archive = tar_gz(&[("lyon-rust", b"new binary")]);
    assert_eq!(extract(&archive, tar_gz_asset).unwrap(), b"new binary");
    assert_eq!(
        extract(
            &tar_gz(&[("./", b""), ("./lyon-rust", b"new binary")]),
            tar_gz_asset
        )
        .unwrap(),
        b"new binary"
    );
    for entries in [
        &[("a", b"1".as_slice()), ("b", b"2")] as &[(&str, &[u8])],
        &[("../evil", b"1")],
        &[("lyon/../../evil", b"1")],
        &[("/usr/bin/lyon-rust", b"1")],
        &[("C:\\evil", b"1")],
        &[("..\\evil", b"1")],
        &[("D:/evil", b"1")],
        &[("", b"1")],
        &[],
    ] {
        let error = extract(&tar_gz(entries), tar_gz_asset)
            .unwrap_err()
            .to_string();
        assert!(!error.is_empty(), "{entries:?}");
    }
    assert!(extract(&archive[..archive.len() / 2], tar_gz_asset).is_err());
    assert!(extract(b"not an archive", tar_gz_asset).is_err());

    let zip_asset = "lyon-windows-x86_64.zip";
    let archive = zip(&[("lyon.exe", b"new binary")]);
    assert_eq!(extract(&archive, zip_asset).unwrap(), b"new binary");
    let mut with_directory = zip::ZipWriter::new(Cursor::new(Vec::new()));
    with_directory
        .add_directory("lyon", zip::write::FileOptions::default())
        .unwrap();
    with_directory
        .start_file("lyon/lyon.exe", zip::write::FileOptions::default())
        .unwrap();
    with_directory.write_all(b"new binary").unwrap();
    let archive = with_directory.finish().unwrap().into_inner();
    assert_eq!(extract(&archive, zip_asset).unwrap(), b"new binary");
    for entries in [
        &[("a", b"1".as_slice()), ("b", b"2")] as &[(&str, &[u8])],
        &[("..\\evil.exe", b"1")],
        &[("../evil.exe", b"1")],
        &[("/lyon.exe", b"1")],
        &[],
    ] {
        let error = extract(&zip(entries), zip_asset).unwrap_err().to_string();
        assert!(!error.is_empty(), "{entries:?}");
    }
    assert!(extract(&archive, tar_gz_asset).is_err());
    assert!(extract(&tar_gz(&[("lyon-rust", b"x")]), zip_asset).is_err());
    assert!(extract(&archive, "lyon-linux-x86_64.7z").is_err());
}

#[cfg(unix)]
#[test]
fn replace_swaps_the_executable_and_leaves_nothing_behind() {
    let dir = scratch();
    let exe = dir.0.join("lyon");
    fs::write(&exe, b"old").unwrap();
    replace(&exe, b"new").unwrap();
    assert_eq!(fs::read(&exe).unwrap(), b"new");
    let mode = fs::metadata(&exe).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    assert_eq!(names(&dir.0), ["lyon"]);
}

#[tokio::test]
async fn run_installs_the_new_release_and_leaves_nothing_behind() {
    let dir = scratch();
    let exe = dir.0.join("lyon");
    fs::write(&exe, b"old").unwrap();
    let asset = asset_name().unwrap();
    let binary = fixture_binary();
    let archive = package(asset, "executable", &binary);
    let (manifest, signature) = manifest_fixture("9.9.9", &archive);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![
            ("200 OK", String::new(), release(&base, "9.9.9")),
            ("200 OK", String::new(), manifest),
            ("200 OK", String::new(), signature),
            ("200 OK", String::new(), sums(asset, &archive)),
            ("200 OK", String::new(), archive.clone()),
        ],
    );
    let releases = format!("{base}/releases/latest");
    let message = run(client(false).unwrap(), false, &releases, &exe, true)
        .await
        .unwrap();
    assert_eq!(message, "已更新至 Lyon v9.9.9，重启 lyon 后生效");
    assert_eq!(fs::read(&exe).unwrap(), binary);
    let names = names(&dir.0);
    assert!(
        names.iter().all(|name| !name.starts_with(".lyon-update-")),
        "{names:?}"
    );
    #[cfg(unix)]
    assert_eq!(names, ["lyon"]);
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    for (request, path) in requests.iter().zip(["/releases/latest", "/RELEASE_MANIFEST.json", "/RELEASE_MANIFEST.sig", "/SHA256SUMS", ""]) {
        if !path.is_empty() {
            assert!(
                request.starts_with(&format!("GET {path} HTTP/1.1")),
                "{request}"
            );
        }
    }
    assert!(requests[4].starts_with("GET ") && requests[4].contains(asset));
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains(&format!("user-agent: lyon-rust/{CURRENT}\r\n")),
        "{}",
        requests[0]
    );
    handle.join().unwrap();

    // The current version is the latest: nothing is downloaded.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![(
            "200 OK",
            String::new(),
            release(&base, &format!("v{CURRENT}")),
        )],
    );
    let message = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        &exe,
        true,
    )
    .await
    .unwrap();
    assert_eq!(message, format!("当前已是最新版本 Lyon {CURRENT}"));
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.join().unwrap();

    // Only a check: the new version is reported, not installed.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![("200 OK", String::new(), release(&base, "v9.9.9"))],
    );
    let message = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        &exe,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        message,
        format!("发现新版本 Lyon v9.9.9（当前 {CURRENT}），使用 /update 更新")
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.join().unwrap();
    assert_eq!(fs::read(&exe).unwrap(), binary);
}

#[tokio::test]
async fn messages_follow_the_interface_language() {
    let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![
            ("200 OK", String::new(), release(&base, "v9.9.9")),
            (
                "200 OK",
                String::new(),
                release(&base, &format!("v{CURRENT}")),
            ),
        ],
    );
    let message = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        Path::new("lyon"),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        message,
        format!("new Lyon version v9.9.9 available (current {CURRENT}); use /update to update")
    );
    let message = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        Path::new("lyon"),
        false,
    )
    .await
    .unwrap();
    assert_eq!(message, format!("already the latest Lyon {CURRENT}"));
    assert_eq!(requests.lock().unwrap().len(), 2);
    handle.join().unwrap();

    let error = run(
        client(true).unwrap(),
        true,
        "http://example.invalid/releases/latest",
        Path::new("lyon"),
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(error, "automatic updates only accept HTTPS addresses");
    let error = parse_release(b"not json").unwrap_err().to_string();
    assert_eq!(error, "cannot parse release information");
    let error = verify(&[0xff], "asset.tar.gz", b"bytes")
        .unwrap_err()
        .to_string();
    assert!(error.contains("invalid SHA256SUMS format"), "{error}");
    let error = verify(b"", "asset.tar.gz", b"bytes")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("SHA256SUMS has no checksum for asset.tar.gz"),
        "{error}"
    );
}

#[tokio::test]
async fn run_drops_the_downloads_when_the_checksum_does_not_match() {
    let dir = scratch();
    let exe = dir.0.join("lyon");
    fs::write(&exe, b"old").unwrap();
    let asset = asset_name().unwrap();
    let archive = package(asset, "executable", &fixture_binary());
    let (manifest, signature) = manifest_fixture("v9.9.9", &archive);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![
            ("200 OK", String::new(), release(&base, "v9.9.9")),
            ("200 OK", String::new(), manifest),
            ("200 OK", String::new(), signature),
            (
                "200 OK",
                String::new(),
                format!("{:x}  {asset}\n", Sha256::digest(b"other bytes")).into_bytes(),
            ),
            ("200 OK", String::new(), archive),
        ],
    );
    let error = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        &exe,
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("校验和不匹配"), "{error}");
    assert_eq!(requests.lock().unwrap().len(), 5);
    handle.join().unwrap();
    assert_eq!(fs::read(&exe).unwrap(), b"old");
    assert_eq!(names(&dir.0), ["lyon"]);
}

#[tokio::test]
async fn run_refuses_plain_http_releases_without_a_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let error = run(
        client(true).unwrap(),
        true,
        &format!("{base}/releases/latest"),
        Path::new("lyon"),
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(error, "自动更新只接受 HTTPS 地址");
    listener.set_nonblocking(true).unwrap();
    assert!(matches!(
        listener.accept(),
        Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[tokio::test]
async fn run_reports_a_failed_request_by_status_only() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![("403 Forbidden", String::new(), b"fixture-secret".to_vec())],
    );
    let error = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        Path::new("lyon"),
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(error, "更新服务器返回 HTTP 403");
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.join().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![("200 OK", String::new(), vec![b'x'; RELEASES_LIMIT + 1])],
    );
    let error = run(
        client(false).unwrap(),
        false,
        &format!("{base}/releases/latest"),
        Path::new("lyon"),
        false,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(error, "更新数据过大");
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.join().unwrap();

    for releases in ["not a url", "ftp:///releases", "http://"] {
        assert!(
            run(
                client(false).unwrap(),
                false,
                releases,
                Path::new("lyon"),
                false
            )
            .await
            .is_err(),
            "{releases}"
        );
    }
}

#[tokio::test]
async fn client_follows_five_redirects_at_most_and_only_to_https_when_asked() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let redirect = format!("Location: {base}/other\r\n");
    let (requests, handle) = serve(
        listener,
        vec![("302 Found", redirect.clone(), Vec::new()); 6],
    );
    let error = client(false)
        .unwrap()
        .get(format!("{base}/start"))
        .send()
        .await
        .unwrap_err();
    assert!(error.is_redirect(), "{error}");
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 6, "{requests:?}");
    handle.join().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let redirect = format!("Location: {base}/other\r\n");
    let (requests, handle) = serve(listener, vec![("302 Found", redirect, Vec::new())]);
    let error = client(true)
        .unwrap()
        .get(format!("{base}/start"))
        .send()
        .await
        .unwrap_err();
    assert!(error.is_redirect(), "{error}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.join().unwrap();
}

#[tokio::test]
async fn connect_timeouts_and_request_timeouts_are_told_apart() {
    // A listener nobody accepts from: once its queue is full the next handshake
    // never completes, so the client gives up at its connect timeout, not the
    // request one. The message must say 15 seconds, the connect limit, not 180.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let mut queued = Vec::new();
    while let Ok(stream) = TcpStream::connect_timeout(&endpoint, Duration::from_millis(200)) {
        queued.push(stream);
        assert!(queued.len() < 4096, "the accept queue never filled");
    }
    let stalled = Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .unwrap();
    let error = send(
        &stalled,
        &address(&format!("http://{endpoint}/lyon")).unwrap(),
        DOWNLOAD_TIMEOUT,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with(&format!("更新连接超时（{} 秒", CONNECT_TIMEOUT.as_secs())),
        "{error}"
    );
    assert!(
        !error.contains(&format!("{} 秒", DOWNLOAD_TIMEOUT.as_secs())),
        "{error}"
    );
    drop(queued);
    drop(listener);

    // A server that accepts and never answers is a request timeout: the connect
    // succeeded, so the message names the request limit.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = read_request(&mut socket);
        // Hold the connection open without answering, past the client's read timeout.
        std::thread::sleep(Duration::from_millis(1200));
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let error = send(
        &client,
        &address(&format!("{base}/start")).unwrap(),
        DOWNLOAD_TIMEOUT,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        format!("更新请求超时（{} 秒）", DOWNLOAD_TIMEOUT.as_secs())
    );
    handle.join().unwrap();

    // Anything that is not a timeout stays a plain failure.
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = probe.local_addr().unwrap();
    drop(probe);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let error = send(
        &client,
        &address(&format!("http://{closed}/")).unwrap(),
        DOWNLOAD_TIMEOUT,
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(error, "更新请求失败", "a closed port is not a timeout");
}

#[test]
fn cleanup_preserves_user_old_backup_and_only_removes_marked_update_backup() {
    let dir = scratch();
    let exe = dir.0.join("lyon");
    let user_old = dir.0.join("lyon.old");
    fs::write(&exe, b"new").unwrap();
    fs::write(&user_old, b"manual backup").unwrap();

    // Startup cleanup must never remove a user's `.old` backup file.
    cleanup(&exe);
    assert!(user_old.exists());

    // Even an updater-named backup without a marker is left untouched.
    let update_old = previous(&exe);
    fs::write(&update_old, b"unmarked").unwrap();
    cleanup_pending(&exe);
    assert!(update_old.exists());
    assert!(user_old.exists());

    // Once the updater writes its pending-cleanup marker, cleanup removes only
    // the updater backup and marker, leaving the user's `.old` file intact.
    mark_pending_cleanup(&exe).unwrap();
    cleanup_pending(&exe);
    assert!(!update_old.exists());
    assert!(!cleanup_marker(&exe).exists());
    assert!(user_old.exists());

    // Repeated cleanup and missing executables are harmless.
    cleanup_pending(&exe);
    cleanup(&dir.0.join("missing"));
}

#[tokio::test]
async fn forged_missing_wrong_target_and_duplicate_manifest_are_rejected() {
    let asset = asset_name().unwrap();
    let archive = package(asset, "executable", &fixture_binary());
    let (manifest, signature) = manifest_fixture("v9.9.9", &archive);
    let release = Release {
        tag: "v9.9.9".into(),
        version: parse_version("v9.9.9"),
        assets: vec![],
    };
    assert!(verify_manifest(&manifest, &signature, &release, asset).is_ok());
    let mut forged = manifest.clone();
    forged.push(b' ');
    assert!(verify_manifest(&forged, &signature, &release, asset).is_err());
    assert!(verify_manifest(&manifest, b"bad", &release, asset).is_err());
    assert!(verify_manifest(&manifest, &signature, &release, "wrong-target.tar.gz").is_err());
    let wrong_release = Release {
        tag: "v9.9.8".into(),
        version: parse_version("v9.9.8"),
        assets: vec![],
    };
    assert!(verify_manifest(&manifest, &signature, &wrong_release, asset).is_err());
    let digest = format!("{:x}", Sha256::digest(&archive));
    let duplicate = format!("{digest}  {asset}\n{digest}  {asset}\n");
    assert!(verify(duplicate.as_bytes(), asset, &archive).is_err());

    let dir = scratch();
    let exe = dir.0.join("lyon");
    fs::write(&exe, b"old").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (requests, handle) = serve(
        listener,
        vec![
            ("200 OK", String::new(), release_doc(&base, "v9.9.9", &[])),
            ("200 OK", String::new(), forged),
            ("200 OK", String::new(), signature),
        ],
    );
    let err = run(client(false).unwrap(), false, &format!("{base}/releases/latest"), &exe, true)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("签名"), "{err}");
    assert_eq!(requests.lock().unwrap().len(), 3);
    handle.join().unwrap();
    assert_eq!(fs::read(&exe).unwrap(), b"old");
}

#[test]
fn executable_format_and_arch_are_validated() {
    let binary = fixture_binary();
    assert!(validate_executable(&binary, asset_name().unwrap()).is_ok());
    assert!(validate_executable(b"not an executable", asset_name().unwrap()).is_err());
    let wrong = if asset_name().unwrap().contains("arm64") {
        "lyon-linux-x86_64.tar.gz"
    } else {
        "lyon-macos-arm64.tar.gz"
    };
    assert!(validate_executable(&binary, wrong).is_err());
    assert!(validate_executable(&binary, "lyon-windows-x86_64.zip").is_err() || asset_name().unwrap().contains("windows"));
}

#[test]
fn replace_transaction_reports_rollback_and_keeps_recovery_copy() {
    let dir = scratch();
    let exe = dir.0.join("lyon.exe");
    let old = dir.0.join("lyon.exe.lyon-update-old-7-9");
    let new = dir.0.join(".lyon-update-new");
    fs::write(&exe, b"old").unwrap();
    fs::write(&new, b"new").unwrap();

    // Successful replacement moves old aside, installs new, leaves backup for cleanup.
    replace_files(
        &exe,
        &old,
        &new,
        |from, to| fs::rename(from, to),
        |from, to| fs::rename(from, to),
    )
    .unwrap();
    assert_eq!(fs::read(&exe).unwrap(), b"new");
    assert_eq!(fs::read(&old).unwrap(), b"old");
    assert!(!new.exists());

    // Exhausted transient retries roll back with a non-overwriting move.
    fs::write(&exe, b"old").unwrap();
    fs::write(&new, b"new").unwrap();
    fs::remove_file(&old).unwrap();
    let mut install_attempts = 0;
    let mut sleeps = Vec::new();
    let fail = replace_files(
        &exe,
        &old,
        &new,
        |from, to| {
            if from == new.as_path() {
                crate::platform::retry_transient_with_policy(
                    || {
                        install_attempts += 1;
                        Err::<(), _>(std::io::Error::from_raw_os_error(32))
                    },
                    |delay| sleeps.push(delay),
                    crate::platform::windows_transient_io,
                )
            } else {
                fs::rename(from, to)
            }
        },
        |from, to| fs::rename(from, to),
    )
    .unwrap_err();
    assert_eq!(install_attempts, 6, "all bounded transient retries ran");
    assert_eq!(sleeps.len(), 5);
    assert!(fail.rollback.is_none());
    assert_eq!(fs::read(&exe).unwrap(), b"old");
    assert!(!old.exists());
    assert!(new.exists());
    let mut names: Vec<_> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [".lyon-update-new", "lyon.exe"]);

    // Failed rollback reports both errors and retains the backup; a concurrently
    // created destination is never overwritten by restoration.
    fs::remove_file(&new).unwrap();
    fs::write(&new, b"new").unwrap();
    let fail = replace_files(
        &exe,
        &old,
        &new,
        |from, to| {
            if from == new.as_path() {
                fs::write(&exe, b"winner").unwrap();
                Err(std::io::Error::from_raw_os_error(33))
            } else {
                fs::rename(from, to)
            }
        },
        |_from, to| {
            assert!(to.exists(), "rollback must not overwrite a new destination");
            Err(std::io::Error::from_raw_os_error(183))
        },
    )
    .unwrap_err();
    assert_eq!(fail.rollback.as_ref().unwrap().raw_os_error(), Some(183));
    assert!(fail.message().contains(&old.display().to_string()));
    assert_eq!(fs::read(&exe).unwrap(), b"winner");
    assert_eq!(fs::read(&old).unwrap(), b"old");
    assert_eq!(fs::read(&new).unwrap(), b"new");
}

#[test]
fn cleanup_accepts_only_exact_generated_backup_names_and_retries() {
    let dir = scratch();
    let exe = dir.0.join("lyon.exe");
    let valid = dir.0.join("lyon.exe.lyon-update-old-12-34");
    let legacy = previous(&exe);
    let malformed = dir.0.join("lyon.exe.lyon-update-old-evil");
    let extra = dir.0.join("lyon.exe.lyon-update-old-12-34-x");
    let user = dir.0.join("lyon.exe.old");
    for (path, bytes) in [
        (&valid, b"a".as_slice()),
        (&legacy, b"b"),
        (&malformed, b"c"),
        (&extra, b"d"),
        (&user, b"e"),
    ] {
        fs::write(path, bytes).unwrap();
    }
    let marker = cleanup_marker(&exe);
    let names = ["lyon.exe.lyon-update-old-12-34", "lyon.exe.lyon-update-old", "lyon.exe.lyon-update-old-evil", "../lyon.exe.lyon-update-old-12-34", "lyon.exe.lyon-update-old-12-34-x"];
    fs::write(&marker, names.join("\n")).unwrap();
    cleanup_pending(&exe);
    assert!(!valid.exists());
    assert!(!legacy.exists());
    assert!(malformed.exists());
    assert!(extra.exists());
    assert!(user.exists());
    assert!(!marker.exists());

    // A locked backup remains recorded and is removed on a later startup.
    fs::write(&valid, b"retry").unwrap();
    fs::write(&marker, "lyon.exe.lyon-update-old-12-34\n").unwrap();
    let mut fail_once = true;
    cleanup_pending_with(&exe, |path| {
        if fail_once {
            fail_once = false;
            Err(std::io::Error::from_raw_os_error(32))
        } else {
            fs::remove_file(path)
        }
    })
    .unwrap();
    assert!(valid.exists());
    assert!(marker.exists() && fs::read_to_string(&marker).unwrap().contains("12-34"));
    cleanup_pending(&exe);
    assert!(!valid.exists());
    assert!(!marker.exists());
    cleanup_pending(&exe);
}

#[test]
fn marker_write_errors_are_returned_and_unreadable_marker_preserved() {
    let dir = scratch();
    let exe = dir.0.join("lyon.exe");
    let old = dir.0.join("lyon.exe.lyon-update-old-1-2");
    let marker = cleanup_marker(&exe);
    fs::create_dir(&marker).unwrap();
    assert!(mark_pending_cleanup_path(&exe, &old).is_err());
    assert!(marker.is_dir(), "unreadable marker must not be replaced or removed");
    assert!(cleanup_pending_with(&exe, |path| fs::remove_file(path)).is_ok());
    assert!(marker.is_dir());
}

#[test]
fn atomic_write_never_deletes_a_preexisting_temporary_file() {
    let dir = scratch();
    let target = dir.0.join("lyon.exe.lyon-update-pending");
    let temporary = dir.0.join(".marker.tmp-preexisting");
    fs::write(&temporary, b"unowned bytes").unwrap();
    let error = atomic_write_named(&target, b"marker", &temporary).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&temporary).unwrap(), b"unowned bytes");
    assert!(!target.exists());

    fs::remove_file(&temporary).unwrap();
    atomic_write_named(&target, b"marker", &temporary).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"marker");
    assert!(!temporary.exists());
}

/// Whether another updater holds the marker lock for `exe` right now: the lock
/// `marker_lock` takes, tried without blocking, so contention is observed rather than
/// assumed.
fn marker_lock_held(exe: &Path) -> bool {
    crate::platform::Dir::open_absolute(exe.parent().unwrap())
        .unwrap()
        .try_lock()
        .unwrap()
        .is_none()
}

#[test]
fn concurrent_mark_and_cleanup_serialize_without_losing_newer_backups() {
    let dir = scratch();
    let exe = dir.0.join("lyon.exe");
    let marker = cleanup_marker(&exe);
    let older = dir.0.join("lyon.exe.lyon-update-old-1-1");
    let newer = dir.0.join("lyon.exe.lyon-update-old-1-2");
    fs::write(&older, b"older").unwrap();
    fs::write(&newer, b"newer").unwrap();

    // Hold a marker transaction open after its read, then let a second updater attempt
    // its own mark. The shared lock must keep the second record from being overwritten:
    // the contender proves with a non-blocking probe that it met that lock, so the
    // order of the two updaters never rests on how long a thread sleeps.
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let exe_b = exe.clone();
    let newer_b = newer.clone();
    let slot_b = slot.clone();
    let (contended_tx, contended_rx) = std::sync::mpsc::channel();
    mark_pending_cleanup_path_with(&exe, &older, || {
        let handle = std::thread::spawn(move || {
            contended_tx.send(marker_lock_held(&exe_b)).unwrap();
            mark_pending_cleanup_path(&exe_b, &newer_b)
        });
        assert!(
            contended_rx.recv().unwrap(),
            "the first updater holds the shared marker lock"
        );
        *slot_b.lock().unwrap() = Some(handle);
    })
    .unwrap();
    slot.lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let recorded = fs::read_to_string(&marker).unwrap();
    assert!(recorded.contains("lyon.exe.lyon-update-old-1-1"));
    assert!(recorded.contains("lyon.exe.lyon-update-old-1-2"));

    // A startup cleanup holding the lock while it removes the last old entry must not
    // remove a marker that a concurrent update records after reading an empty set.
    fs::remove_file(&marker).unwrap();
    fs::write(&older, b"older").unwrap();
    fs::write(&marker, "lyon.exe.lyon-update-old-1-1\n").unwrap();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let exe_b = exe.clone();
    let newer_b = newer.clone();
    let slot_b = slot.clone();
    let (contended_tx, contended_rx) = std::sync::mpsc::channel();
    cleanup_pending_with(&exe, |path| {
        let contended_tx = contended_tx.clone();
        let exe_b = exe_b.clone();
        let newer_b = newer_b.clone();
        let handle = std::thread::spawn(move || {
            contended_tx.send(marker_lock_held(&exe_b)).unwrap();
            mark_pending_cleanup_path(&exe_b, &newer_b)
        });
        assert!(
            contended_rx.recv().unwrap(),
            "the cleanup holds the shared marker lock"
        );
        *slot_b.lock().unwrap() = Some(handle);
        fs::remove_file(path)
    })
    .unwrap();
    slot.lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    assert!(!older.exists());
    assert!(newer.exists());
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "lyon.exe.lyon-update-old-1-2"
    );
}

fn release_doc(base: &str, tag: &str, extra: &[(&str, String)]) -> Vec<u8> {
    let mut assets = vec![
        json!({"name": MANIFEST, "browser_download_url": format!("{base}/{MANIFEST}")}),
        json!({"name": MANIFEST_SIG, "browser_download_url": format!("{base}/{MANIFEST_SIG}")}),
    ];
    for (name, url) in extra {
        assets.push(json!({"name": name, "browser_download_url": url}));
    }
    json!({"tag_name": tag, "assets": assets}).to_string().into_bytes()
}
