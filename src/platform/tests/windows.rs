use super::*;
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;

/// A fresh directory below the system temp, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "lyon-platform-{}-{}",
            std::process::id(),
            serial()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn windows_paths_keep_native_sharing_and_long_unicode_names() {
    let scratch = Scratch::new();
    let shared = scratch.0.join("shared.txt");
    std::fs::write(&shared, "one").unwrap();
    let mut compatible = std::fs::OpenOptions::new()
        .write(true)
        .open(&shared)
        .unwrap();
    compatible.write_all(b"!").unwrap();
    compatible.flush().unwrap();
    let opened = open_checked(&shared, false).unwrap();
    assert!(opened.metadata().unwrap().is_file());
    drop(opened);
    drop(compatible);

    let exclusive = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&shared)
        .unwrap();
    assert!(open_checked(&shared, false).is_err());
    drop(exclusive);

    let mut deep = scratch.0.clone();
    deep.push("语音-测试");
    for i in 0..8 {
        deep.push(format!("segment-{i}-0123456789abcdef"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    let file = deep.join("数据.txt");
    assert!(file.display().to_string().encode_utf16().count() > 260);
    std::fs::write(&file, "ok").unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ok");
    let prefixed = PathBuf::from(format!(r"\\?\{}", file.display()));
    assert_eq!(std::fs::read_to_string(&prefixed).unwrap(), "ok");
    let opened = open_checked(&file, false).unwrap();
    assert!(opened.metadata().unwrap().is_file());
    let opened = open_checked(&prefixed, false).unwrap();
    assert!(opened.metadata().unwrap().is_file());
    let opened = open_checked(&deep, true).unwrap();
    assert!(opened.metadata().unwrap().is_dir());
}
