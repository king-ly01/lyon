//! Portable path boundary guard shared by the Windows trial worker and the apply manifest.
//!
//! Containment checks that compare two canonical paths are only as good as the text they
//! compare. Windows still hands out 8.3 short names (`C:\Users\RUNNER~1\...`,
//! `REPORT~1.TXT`), device paths (`\\.\pipe\x`) and verbatim paths (`\\?\C:\...`) that
//! name the same object as a long path but do not textually start with it, and a UNC
//! share names a different host entirely. [`guard`] refuses device, UNC and parent forms
//! before any comparison and expands 8.3 segments first, so what reaches the comparison
//! is a long, ordinary, local path or an error naming the refused form. [`trusted`]
//! accepts the verbatim-disk spelling our own `canonicalize()` produces on Windows and
//! nothing else. The pure checks run on every platform; only the expansion needs
//! `GetLongPathNameW`.
use crate::Result;
use std::path::{Component, Path, PathBuf};

/// Refusal prefixes, so a caller can tell an untrusted form apart from a tool failure.
pub(crate) const DEVICE_PATH: &str = "device path refused";
pub(crate) const UNC_PATH: &str = "UNC path refused";
pub(crate) const SHORT_NAME: &str = "8.3 short-name segment refused";
pub(crate) const PARENT: &str = "parent traversal refused";

/// True for an 8.3 short-name segment such as `RUNNER~1` or `REPORT~1.TXT`: the base
/// name is at most 8 characters, the `~` sits at position 1..=6 and is followed by
/// digits up to the end of the base name. A plain `~`, a `~` inside a longer name
/// (`budget~2024.txt`) or a 9-character base (`LONGNA~12.TXT`, which no 8.3 alias can
/// be) is an ordinary name.
pub(crate) fn is_short_segment(segment: &str) -> bool {
    let base = match segment.rfind('.') {
        Some(at) if at > 0 => &segment[..at],
        _ => segment,
    };
    match base.rfind('~') {
        Some(at) => (1..=6).contains(&at) && base.len() <= 8 && !base[at + 1..].is_empty() && base[at + 1..].bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Which textual forms [`textual`] refuses. Short names are refused only after the
/// expansion had its chance, so the first pass skips them and the second does not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Forms {
    DeviceUncParent,
    All,
}

/// The textual form of `path`: what kind of path it is and whether any segment is a
/// short name. Everything here is pure string work on the components, so a Linux test
/// can exercise every Windows shape through a verbatim-free spelling.
pub(crate) fn textual(path: &Path) -> std::result::Result<(), &'static str> {
    textual_forms(path, Forms::All)
}

fn textual_forms(path: &Path, forms: Forms) -> std::result::Result<(), &'static str> {
    let text = path.to_string_lossy().replace('/', "\\");
    let trimmed = text.trim_start_matches('\\');
    if text.starts_with("\\\\?\\") || text.starts_with("\\\\.\\") || text.starts_with("\\\\?\\UNC") {
        return Err(DEVICE_PATH);
    }

    if text.starts_with("\\\\") && !trimmed.is_empty() && !text.starts_with("\\\\?") {
        // `\\host\share` (and `//host/share` after the slash normalisation): a UNC path.
        return Err(UNC_PATH);
    }
    for segment in text.split('\\') {
        // The device and UNC heads were handled above; a `..` anywhere and a
        // short-name segment are refused on the normalised text, which Linux
        // splits identically to Windows (Path::components cannot, because it
        // only knows the host separator).
        if segment == ".." {
            return Err(PARENT);
        }
        if forms == Forms::All && is_short_segment(segment) {
            return Err(SHORT_NAME);
        }
    }
    // The host-native walk still runs, so a `..` or short segment that only the
    // OsStr components can see (a Windows host) is refused as well.
    for component in path.components() {
        match component {
            Component::ParentDir => return Err(PARENT),
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..) => return Err(UNC_PATH),
                std::path::Prefix::VerbatimDisk(_) | std::path::Prefix::Verbatim(_) | std::path::Prefix::DeviceNS(_) => {
                    return Err(DEVICE_PATH)
                }
                _ => (),
            },
            Component::RootDir | Component::CurDir => (),
            Component::Normal(part) => {
                if forms == Forms::All && is_short_segment(&part.to_string_lossy()) {
                    return Err(SHORT_NAME);
                }
            }
        }
    }
    Ok(())
}

/// `path` with every 8.3 segment expanded through `GetLongPathNameW`. A missing file is
/// expanded segment by segment (the existing ancestors first, the leaf appended), so a
/// target that does not exist yet still becomes a long path; on non-Windows hosts the
/// path is returned unchanged.
#[cfg(windows)]
pub(crate) fn expand_short(path: &Path) -> Result<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    unsafe extern "system" {
        fn GetLongPathNameW(short: *const u16, long: *mut u16, size: u32) -> u32;
    }
    fn long_of(path: &Path) -> Option<PathBuf> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `short` is NUL-terminated; `long` is either null (size query) or a
        // buffer of `size` UTF-16 units, and the return value never exceeds that size.
        let needed = unsafe { GetLongPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        if needed == 0 {
            return None;
        }
        let mut out = vec![0u16; needed as usize + 1];
        let written = unsafe { GetLongPathNameW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
        (written > 0 && written <= needed).then(|| PathBuf::from(std::ffi::OsString::from_wide(&out[..written as usize])))
    }
    if let Some(long) = long_of(path) {
        // The API answers with the verbatim spelling; the comparison wants the ordinary one.
        return Ok(strip_verbatim_disk(&long).unwrap_or(long));
    }

    // The leaf may not exist yet: expand the deepest existing ancestor and append the rest.
    let mut ancestors: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    while !current.as_os_str().is_empty() {
        if let Some(long) = long_of(&current) {
            let long = strip_verbatim_disk(&long).unwrap_or(long);
            let mut result = long;
            for part in ancestors.into_iter().rev() {
                result.push(part);
            }
            return Ok(result);
        }
        let (parent, leaf) = (current.parent().map(Path::to_path_buf), current.file_name().map(std::ffi::OsString::from));
        let (Some(parent), Some(leaf)) = (parent, leaf) else { break };
        ancestors.push(leaf);
        current = parent;
    }
    Ok(path.to_path_buf())
}

#[cfg(not(windows))]
pub(crate) fn expand_short(path: &Path) -> Result<PathBuf> {
    Ok(path.to_path_buf())
}

/// `path` without the `\\?\C:\` verbatim-disk head that `std::fs::canonicalize`
/// returns on Windows, as the ordinary `C:\` spelling. Only that head is stripped: a
/// device (`\\.\`), UNC (`\\?\UNC\`) or any other verbatim form stays `None`, so the
/// caller keeps refusing it. Pure string work, so every host can test it.
pub(crate) fn strip_verbatim_disk(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    let rest = text.strip_prefix(r"\\?\")?;
    let bytes = rest.as_bytes();
    match bytes {
        [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic() => Some(PathBuf::from(rest)),
        [drive, b':'] if drive.is_ascii_alphabetic() => Some(PathBuf::from(rest)),
        _ => None,
    }
}

/// The path a containment check may compare: an ordinary local path, long-form, without
/// `..`, device or UNC prefixes and with no 8.3 segment left over. Errors name the
/// refused form. Expansion runs before a short name is refused, so a Windows host
/// resolves `RUNNER~1` to its long name; where nothing resolves it, it is refused.
pub(crate) fn guard(path: &Path) -> Result<PathBuf> {
    guard_with(expand_short, path)
}

fn guard_with(expand: impl Fn(&Path) -> Result<PathBuf>, path: &Path) -> Result<PathBuf> {
    // The refusal rules run first: an untrusted form is named as such, not as an
    // ordinary "not absolute" failure, and Windows spellings parse the same on
    // every host because `textual` normalises separators itself.
    textual_forms(path, Forms::DeviceUncParent).map_err(str::to_owned)?;
    if !path.is_absolute() {
        return Err("path must be absolute".into());
    }
    let long = expand(path)?;
    // Expansion may reveal a `..`, leave a short name unresolved or hand back a
    // verbatim spelling: the result is checked again in full.
    textual_forms(&long, Forms::All).map_err(str::to_owned)?;
    Ok(long)
}

/// The same comparison path for a root whose provenance is this process (built by us or
/// produced by `std::fs::canonicalize`): on Windows that canonical form is the verbatim
/// `\\?\C:\...` spelling, which is accepted here and only here. A device or UNC root is
/// still refused; an untrusted worker-supplied path goes through [`guard`] instead.
pub(crate) fn trusted(path: &Path) -> Result<PathBuf> {
    let plain = strip_verbatim_disk(path).map_or_else(|| path.to_path_buf(), |plain| plain);
    guard(&plain)
}

/// Whether `path` is `root` or below it after both passed [`guard`]. Both must be
/// absolute; the comparison is on components, so `C:\ws` does not contain `C:\ws2`.
pub(crate) fn contained(root: &Path, path: &Path) -> Result<bool> {
    let root = guard(root)?;
    let path = guard(path)?;
    Ok(path.starts_with(&root))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every shape is spelled as a Windows path; the device, UNC and short-name rules are
    // string work, so Linux exercises exactly what Windows runs before `GetLongPathNameW`.
    #[test]
    fn b15_device_and_verbatim_paths_are_refused_before_containment() {
        for device in [
            r"\\?\C:\ws\a.txt",
            r"\\.\C:\ws\a.txt",
            r"\\.\pipe\lyon",
            r"\\?\UNC\server\share\a.txt",
        ] {
            let error = guard(Path::new(device)).unwrap_err().to_string();
            assert!(error.contains(DEVICE_PATH), "{device}: {error}");
        }
    }

    #[test]
    fn b15_unc_paths_are_refused_in_every_spelling() {
        for unc in [r"\\server\share\a.txt", "//server/share/a.txt", r"\\?\UNC\server\share\a.txt"] {
            let error = guard(Path::new(unc)).unwrap_err().to_string();
            assert!(error.contains(UNC_PATH) || error.contains(DEVICE_PATH), "{unc}: {error}");
        }
    }

    #[test]
    fn b15_unresolved_short_name_segments_and_parents_are_refused() {
        // No host without `GetLongPathNameW` can resolve these, so they are refused.
        assert_eq!(textual(Path::new(r"C:\Users\RUNNER~1\AppData\Roaming\a.txt")), Err(SHORT_NAME));
        assert_eq!(textual(Path::new(r"C:\PROGRA~1\a.txt")), Err(SHORT_NAME));
        assert_eq!(textual(Path::new(r"/tmp/ABC~12/x")), Err(SHORT_NAME));
        assert_eq!(textual(Path::new(r"/tmp/REPORT~1.TXT")), Err(SHORT_NAME));
        assert_eq!(textual(Path::new(r"C:\ws\..\secret.txt")), Err(PARENT));
        assert_eq!(textual(Path::new(r"C:\ws\a\..\..\b.txt")), Err(PARENT));
        // An ordinary tilde is a name, not a short form.
        assert_eq!(textual(Path::new(r"C:\ws\~notes\a~b.txt")), Ok(()));
        assert_eq!(textual(Path::new(r"C:\ws\a~.txt")), Ok(()));
        assert_eq!(textual(Path::new(r"C:\ws\a~x1.txt")), Ok(()));
        assert_eq!(textual(Path::new(r"C:\ws\budget~2024.txt")), Ok(()));
        // Through `guard` the same refusal arrives on a host-absolute spelling: the
        // device and UNC heads are refused before absoluteness, a short name after it.
        #[cfg(not(windows))]
        for unix in ["/home/RUNNER~1/a.txt", "/home/REPORT~1.TXT"] {
            let error = guard(Path::new(unix)).unwrap_err().to_string();
            assert!(error.contains(SHORT_NAME), "{unix}: {error}");
        }
        #[cfg(windows)]
        for win in [r"C:\Users\RUNNER~1\a.txt", r"C:\Users\REPORT~1.TXT"] {
            let error = guard(Path::new(win)).unwrap_err().to_string();
            assert!(error.contains(SHORT_NAME), "{win}: {error}");
        }
    }

    #[test]
    fn b15_is_short_segment_recognises_only_tilde_digits_at_the_end() {
        for (segment, short) in [
            ("RUNNER~1", true),
            ("PROGRA~2", true),
            ("A~1", true),
            ("REPORT~1.TXT", true),
            ("~1", false),
            ("a~", false),
            ("a~b", false),
            ("a~1b", false),
            ("~", false),
            ("plain", false),
            ("budget~2024.txt", false),
            ("LONGNA~12.TXT", false),
            (".hidden~1", false),
        ] {
            assert_eq!(is_short_segment(segment), short, "{segment}");
        }
    }

    // The expansion runs before a short name is refused: a resolved segment becomes the
    // long path, a `..` that only the expansion reveals is caught, and an unresolved
    // short name is still refused. The real expander needs Windows, so the order is
    // proven with a stand-in.
    #[test]
    fn b15_guard_expands_before_refusing_and_rechecks_the_result() {
        let sample = if cfg!(windows) { r"C:\home\RUNNER~1\a.txt" } else { "/home/RUNNER~1/a.txt" };
        let resolved = if cfg!(windows) { r"C:\home\Runner\a.txt" } else { "/home/Runner/a.txt" };
        let escaping = if cfg!(windows) { r"C:\home\Runner\..\etc\a.txt" } else { "/home/Runner/../etc/a.txt" };
        let expand = |path: &Path| Ok(PathBuf::from(path.to_string_lossy().replace("RUNNER~1", "Runner")));
        assert_eq!(guard_with(expand, Path::new(sample)).unwrap(), PathBuf::from(resolved));
        let expand = |_: &Path| Ok(PathBuf::from(escaping));
        assert_eq!(guard_with(expand, Path::new(sample)).unwrap_err().to_string(), PARENT);
        assert_eq!(
            guard_with(|p: &Path| Ok(p.to_path_buf()), Path::new(sample)).unwrap_err().to_string(),
            SHORT_NAME
        );
        // A device head is refused before any expansion is consulted.
        assert_eq!(
            guard_with(|p: &Path| Ok(p.to_path_buf()), Path::new(r"\\.\pipe\x")).unwrap_err().to_string(),
            DEVICE_PATH
        );
    }

    #[test]
    fn b15_trusted_accepts_only_the_verbatim_disk_head() {
        assert_eq!(strip_verbatim_disk(Path::new(r"\\?\C:\ws\a.txt")), Some(PathBuf::from(r"C:\ws\a.txt")));
        assert_eq!(strip_verbatim_disk(Path::new(r"\\?\d:\")), Some(PathBuf::from(r"d:\")));
        assert_eq!(strip_verbatim_disk(Path::new(r"C:\ws\a.txt")), None);
        assert_eq!(strip_verbatim_disk(Path::new(r"\\?\UNC\server\share\a.txt")), None);
        assert_eq!(strip_verbatim_disk(Path::new(r"\\.\C:\ws\a.txt")), None);
        assert_eq!(strip_verbatim_disk(Path::new(r"\\?\1:\ws")), None);
        // The head is accepted and what follows is still checked in full.
        assert_eq!(trusted(Path::new(r"\\?\UNC\server\share\a.txt")).unwrap_err().to_string(), DEVICE_PATH);
        assert!(trusted(Path::new("/home/RUNNER~1/a.txt")).unwrap_err().to_string().contains(SHORT_NAME));
        assert_eq!(trusted(Path::new(r"\\?\C:\ws\..\a.txt")).unwrap_err().to_string(), PARENT);
        // Where the drive spelling is absolute, the verbatim head is accepted and the
        // long path comes back; elsewhere it is an ordinary relative refusal.
        match trusted(Path::new(r"\\?\C:\ws\a.txt")) {
            Ok(long) => assert_eq!(long, PathBuf::from(r"C:\ws\a.txt")),
            Err(error) => assert_eq!(error.to_string(), "path must be absolute"),
        }
        let dir = std::env::temp_dir().join("lyon-b15-trusted");
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = dir.canonicalize().unwrap();
        let ordinary = strip_verbatim_disk(&canonical).unwrap_or_else(|| canonical.clone());
        assert_eq!(trusted(&canonical).unwrap(), ordinary);
        #[cfg(windows)]
        assert!(canonical.to_string_lossy().starts_with(r"\\?\"), "canonicalize is verbatim on Windows");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Acceptance uses a real host path; every refusal is a Windows spelling that
    // `textual` recognises on either host.
    #[test]
    fn b15_guard_returns_long_ordinary_paths_and_refuses_relative_ones() {
        let dir = std::env::temp_dir().join("lyon-b15-guard");
        std::fs::create_dir_all(&dir).unwrap();
        let inside = dir.join("a.txt");
        assert_eq!(guard(&inside).unwrap(), guard(&dir).unwrap().join("a.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(guard(Path::new("a.txt")).is_err());
        assert!(guard(Path::new("./a.txt")).is_err());
        assert!(guard(Path::new(r"ws\a.txt")).is_err());
        // A drive path is absolute only on Windows; it is accepted there and refused
        // as relative elsewhere, never accepted by accident.
        #[cfg(windows)]
        assert!(guard(Path::new(r"C:\ws\a.txt")).is_ok());
        #[cfg(not(windows))]
        assert!(guard(Path::new(r"C:\ws\a.txt")).is_err());
    }

    #[test]
    fn b15_contained_is_component_wise_and_rejects_short_or_device_escapes() {
        let root = std::env::temp_dir().join("lyon-b15-contained");
        std::fs::create_dir_all(&root).unwrap();
        assert!(contained(&root, &root.join("a/b.txt")).unwrap());
        assert!(contained(&root, &root).unwrap());
        assert!(!contained(&root, &root.with_file_name("lyon-b15-contained2/a.txt")).unwrap());
        assert!(!contained(&root, &std::env::temp_dir().join("other/a.txt")).unwrap());
        std::fs::remove_dir_all(&root).unwrap();
        assert!(contained(&root, Path::new(r"C:\Users\RUNNER~1\a.txt")).is_err());
        assert!(contained(&root, Path::new(r"\\?\C:\ws\a.txt")).is_err());
        assert!(contained(&root, Path::new(r"\\server\share\a.txt")).is_err());
        assert!(contained(&root, Path::new(r"C:\ws\..\other\a.txt")).is_err());
        // A root that is itself untrusted never contains anything.
        assert!(contained(Path::new(r"\\?\C:\ws"), Path::new("/ws/a.txt")).is_err());
    }

    // On Windows the real expansion runs against a directory that exists; elsewhere the
    // identity keeps the function total and the loop terminates at the drive root.
    #[test]
    fn b15_expand_short_is_total() {
        let dir = std::env::temp_dir().join("lyon-b15-expand");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("LYONB1~1").join("new.txt");
        let long = expand_short(&path).unwrap();
        assert!(long.is_absolute());
        assert_eq!(long.file_name().map(|f| f.to_string_lossy().to_string()), Some("new.txt".into()));
        #[cfg(windows)]
        assert!(!long.to_string_lossy().starts_with(r"\\?\"), "the expansion returns the ordinary spelling");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
