use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct SherpaLaunchPlan {
    pub cwd: PathBuf,
    pub relative: Vec<String>,
}

pub(crate) fn resolve_native_path(path: &Path) -> std::result::Result<PathBuf, String> {
    let absolute = std::path::absolute(path)
        .map_err(|error| format!("无法解析绝对路径 {}：{error}", path.display()))?;
    if !cfg!(windows) {
        return Ok(absolute);
    }
    let mut clean: Vec<Component<'_>> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(clean.last(), Some(Component::Normal(_))) {
                    clean.pop();
                } else if !matches!(
                    clean.last(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    clean.push(component);
                }
            }
            _ => clean.push(component),
        }
    }
    let mut resolved = PathBuf::new();
    for component in clean {
        resolved.push(component.as_os_str());
    }
    Ok(resolved)
}

#[cfg_attr(not(test), allow(dead_code))]
fn relative_ascii(from: &Path, to: &Path) -> Option<String> {
    let from_components: Vec<Component<'_>> = from.components().collect();
    let to_components: Vec<Component<'_>> = to.components().collect();
    let mut common = 0;
    while common < from_components.len()
        && common < to_components.len()
        && from_components[common] == to_components[common]
    {
        common += 1;
    }
    if common == 0 {
        return None;
    }
    // Moving up from the working directory only needs `..`; the skipped
    // directory names may be Unicode because they never enter argv.
    for component in &from_components[common..] {
        if !matches!(component, Component::Normal(_)) {
            return None;
        }
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in &from_components[common..] {
        parts.push("..".into());
    }
    for component in &to_components[common..] {
        let Component::Normal(name) = component else {
            return None;
        };
        let text = name.to_str()?;
        if text.is_empty() || !text.is_ascii() {
            return None;
        }
        parts.push(text.to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn common_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
    let first = paths.first()?;
    let mut common: Vec<Component<'_>> = first.components().collect();
    for path in &paths[1..] {
        let components: Vec<Component<'_>> = path.components().collect();
        let mut same = 0;
        while same < common.len()
            && same < components.len()
            && common[same] == components[same]
        {
            same += 1;
        }
        common.truncate(same);
    }
    if common.is_empty() {
        return None;
    }
    let mut ancestor = PathBuf::new();
    for component in common {
        ancestor.push(component.as_os_str());
    }
    Some(ancestor)
}

#[cfg_attr(not(test), allow(dead_code))]
fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn plan_sherpa_launch(
    targets: &[&Path],
    extra_cwd_candidates: &[&Path],
) -> std::result::Result<SherpaLaunchPlan, String> {
    if targets.is_empty() {
        return Err("原生语音引擎启动计划缺少文件参数".into());
    }
    let resolved = targets
        .iter()
        .map(|path| resolve_native_path(path))
        .collect::<std::result::Result<Vec<PathBuf>, String>>()?;
    let mut candidates = Vec::new();
    for target in &resolved {
        if let Some(parent) = target.parent() {
            push_unique(&mut candidates, parent.to_path_buf());
        }
    }
    for extra in extra_cwd_candidates {
        push_unique(&mut candidates, resolve_native_path(extra)?);
    }
    if let Some(ancestor) = common_ancestor(&resolved) {
        push_unique(&mut candidates, ancestor);
    }
    let mut rejected = Vec::new();
    for candidate in candidates {
        if !candidate.is_dir() {
            rejected.push(format!("{}（不是目录）", candidate.display()));
            continue;
        }
        let mut relative = Vec::with_capacity(resolved.len());
        let mut ok = true;
        for target in &resolved {
            match relative_ascii(&candidate, target) {
                Some(path) => relative.push(path),
                None => {
                    rejected.push(format!(
                        "{} 相对 {} 含非 ASCII 分量或不在同一根目录",
                        target.display(),
                        candidate.display()
                    ));
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return Ok(SherpaLaunchPlan {
                cwd: candidate,
                relative,
            });
        }
    }
    Err(format!(
        "无法为原生语音引擎构造纯 ASCII 相对参数路径（不依赖 8.3 短名或 ANSI 转换）：{}",
        rejected.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lyon-sherpa-plan-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn win_p1_16_planner_uses_unicode_cwd_and_ascii_relative_paths() {
        let root = test_root("unicode");
        let voice = root.join("张三 with space").join("voice");
        let model_dir = voice.join("models").join("sensevoice-small");
        std::fs::create_dir_all(&model_dir).unwrap();
        let model = model_dir.join("model.int8.onnx");
        let tokens = model_dir.join("tokens.txt");
        let wav = voice.join(".lyon-recording-1.wav");
        std::fs::write(&model, b"m").unwrap();
        std::fs::write(&tokens, b"t").unwrap();
        std::fs::write(&wav, b"w").unwrap();

        let plan = plan_sherpa_launch(&[&model, &tokens, &wav], &[]).unwrap();
        assert!(plan.cwd.ends_with("sensevoice-small"));
        assert!(plan.cwd.to_string_lossy().contains("张三 with space"));
        assert_eq!(
            plan.relative,
            [
                "model.int8.onnx".to_owned(),
                "tokens.txt".to_owned(),
                "../../.lyon-recording-1.wav".to_owned()
            ]
        );
        assert!(plan.relative.iter().all(|arg| arg.is_ascii()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn win_p1_16_planner_fails_explicitly_when_both_roots_need_non_ascii_names() {
        let root = test_root("nonascii");
        let model_dir = root.join("模型目录");
        let wav_dir = root.join("临时目录");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::create_dir_all(&wav_dir).unwrap();
        let model = model_dir.join("model.int8.onnx");
        let wav = wav_dir.join("record.wav");
        std::fs::write(&model, b"m").unwrap();
        std::fs::write(&wav, b"w").unwrap();

        let error = plan_sherpa_launch(&[&model, &wav], &[]).unwrap_err();
        assert!(error.contains("ASCII"), "{error}");
        assert!(error.contains("8.3"), "{error}");
        assert!(error.contains("ANSI"), "{error}");

        // A writable private directory inside the model dir would still work:
        // moving up out of a Unicode cwd only needs `..`.
        let local_wav = root.join("临时目录").join("记录.wav");
        assert!(plan_sherpa_launch(&[&model, &local_wav], &[]).is_err());
        let inside = model_dir.join("record.wav");
        std::fs::write(&inside, b"w").unwrap();
        let plan = plan_sherpa_launch(&[&model, &inside], &[]).unwrap();
        assert_eq!(plan.cwd, model_dir);
        assert_eq!(plan.relative, ["model.int8.onnx", "record.wav"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn win_p1_16_relative_paths_resolve_before_planning() {
        let root = test_root("relative");
        let model_dir = root.join("models").join("sensevoice-small");
        std::fs::create_dir_all(&model_dir).unwrap();
        let model = model_dir.join("model.onnx");
        let tokens = model_dir.join("tokens.txt");
        std::fs::write(&model, b"m").unwrap();
        std::fs::write(&tokens, b"t").unwrap();

        let resolved = resolve_native_path(Path::new("some/../relative/model.onnx")).unwrap();
        assert!(resolved.is_absolute());
        #[cfg(windows)]
        assert_eq!(
            resolved,
            std::env::current_dir().unwrap().join("relative/model.onnx")
        );
        #[cfg(not(windows))]
        assert_eq!(
            resolved,
            std::path::absolute(Path::new("some/../relative/model.onnx")).unwrap()
        );

        #[cfg(windows)]
        {
            let cwd = std::env::current_dir().unwrap();
            let depth = cwd
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count();
            let mut relative = PathBuf::new();
            for _ in 0..depth {
                relative.push("..");
            }
            let absolute_model = std::path::absolute(&model).unwrap();
            let stripped = absolute_model.strip_prefix("/").unwrap();
            relative.push(stripped);
            let plan = plan_sherpa_launch(&[&relative, &tokens], &[]).unwrap();
            assert_eq!(plan.cwd, model_dir);
            assert_eq!(plan.relative, ["model.onnx", "tokens.txt"]);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn win_p1_16_unix_resolve_preserves_symlink_parent_component() {
        let root = test_root("symlink");
        let actual = root.join("actual");
        let selected = root.join("selected");
        std::fs::create_dir_all(actual.join("deep")).unwrap();
        std::fs::create_dir_all(&selected).unwrap();
        let validated = actual.join("model.onnx");
        let shadow = selected.join("model.onnx");
        std::fs::write(&validated, b"validated-model").unwrap();
        std::fs::write(&shadow, b"shadow-model").unwrap();
        std::os::unix::fs::symlink(actual.join("deep"), selected.join("link")).unwrap();

        let path = selected.join("link").join("..").join("model.onnx");
        let resolved = resolve_native_path(&path).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, std::path::absolute(&path).unwrap());
        assert!(
            resolved.to_string_lossy().contains("link/.."),
            "lexical parent collapse would bypass the symlink: {}",
            resolved.display()
        );
        assert_ne!(resolved, shadow, "the shadow model must not be selected");
        assert_eq!(std::fs::read(&resolved).unwrap(), b"validated-model");
        let _ = std::fs::remove_dir_all(&root);
    }
}
