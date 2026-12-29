use crate::{
    Chat, Result,
    permissions::{Level, rules},
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::PathBuf,
    process::{Command, Stdio},
};

fn check(chat: &Chat, command: &str) -> Result<()> {
    let s = &chat.settings;
    let policy = crate::execution_policy(s.permissions, s.execution);
    let root = Some(s.root.as_path());
    let args = serde_json::json!({"command":command}).to_string();
    let call = rules::Call::new("shell", &args, rules::target("shell", &args));
    if super::SandboxPolicy::network_policy() == "invalid"
        || policy.shell == Level::Deny
        || policy.read == Level::Deny
        || policy.effective_sandbox() == super::SandboxPolicy::ReadOnly
        || call.resolve(root)? == Some(Level::Deny)
    {
        return Err("sandbox trial denied by policy".into());
    }
    for scope in [None, root] {
        for level in [Level::Deny, Level::Ask] {
            if rules::list(scope, level)?.iter().any(|r| {
                r.starts_with("read_file(")
                    || r.starts_with("list_dir(")
                    || r.starts_with("view_image(")
            }) {
                return Err(
                    "workspace snapshot unavailable with per-file read restrictions".into(),
                );
            }
        }
    }
    Ok(())
}

fn export_target(chat: &Chat, name: &str) -> Result<PathBuf> {
    let s = &chat.settings;
    let policy = crate::execution_policy(s.permissions, s.execution);
    if name.len() > 120
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || !matches!(
            name.rsplit_once('.').map(|p| p.1),
            Some("txt" | "csv" | "json" | "log" | "stl" | "png")
        )
        || policy.effective_sandbox() != super::SandboxPolicy::WorkspaceWrite
    {
        return Err("export requires workspace-write and a new plain artifact name (.txt/.csv/.json/.log/.stl/.png)".into());
    }
    let tools = s.tools.as_ref().ok_or("no workspace")?;
    let args = serde_json::json!({"path":name}).to_string();
    let call = rules::Call::for_tools(
        "write_file",
        &args,
        rules::target("write_file", &args),
        Some(tools),
    );
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
    {
        return Err("reserved Windows device name".into());
    }
    if policy.write != Level::Allow
        || rules::protected(tools, name)
        || matches!(call.resolve(Some(&s.root))?, Some(Level::Deny | Level::Ask))
    {
        return Err("export denied by file policy".into());
    }
    let target = s.root.join(name);
    // The root itself must be an ordinary long path before anything is created below it.
    // It came from our own `canonicalize()`, whose Windows spelling is verbatim.
    super::boundary::trusted(&s.root)?;
    if !matches!(target.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Err("export conflict: target already exists or inaccessible".into());
    }
    Ok(target)
}

fn identity_key(file: &File, path: &std::path::Path) -> Result<String> {
    use std::os::windows::fs::MetadataExt;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err("trial worker must be a regular non-reparse file".into());
    }
    let (volume, index) = crate::platform::file_key(file)?;
    Ok(format!("{}:{volume}:{index}:{}", path.display(), meta.file_size()))
}

fn hash_handle(file: &mut File) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn current_identity(file: &mut File, path: &std::path::Path) -> Result<super::approval::Identity> {
    let key = identity_key(file, path)?;
    Ok(super::approval::Identity {
        key,
        digest: hash_handle(file)?,
    })
}

pub(super) fn pin_workspace(root: &std::path::Path) -> Result<Vec<File>> {
    use std::os::windows::fs::MetadataExt;
    let mut pins = Vec::new();
    for path in root.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let dir = File::options()
            .read(true)
            .share_mode(3)
            .custom_flags(0x02200000)
            .open(path)?;
        let meta = dir.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err("unsafe export root".into());
        }
        pins.push(dir);
    }
    Ok(pins)
}

#[derive(Clone, Copy)]
pub(crate) enum Mode<'a> {
    Trial,
    Export(&'a str),
    Apply,
}

pub(crate) fn run(
    chat: &Chat,
    command: &str,
    mode: Mode<'_>,
    confirm: impl FnOnce(&str) -> Result<bool>,
) -> Result<String> {
    let attempt = crate::engine::next_attempt();
    let operation = crate::engine::short_prefix_hash(command);
    let session = chat.id.as_deref().map(crate::engine::short_prefix_hash);
    let audit = |stage: &str, outcome: &str| {
        chat.store.audit(&serde_json::json!({
            "time_ms":crate::log::now_ms(), "attempt":attempt, "operation":operation,
            "session":session, "tool":"appcontainer_trial", "stage":stage,
            "outcome":outcome, "network":"deny", "local_only":true,"reviewer_channel":"host_terminal",
            "export":match mode { Mode::Export(name) => Some(crate::engine::short_prefix_hash(name)), _ => None }
        }))
    };
    audit("preflight", "requested")?;
    let mut approved = false;
    let result = run_checked(
        chat,
        command,
        mode,
        |prompt| {
            let accepted = confirm(prompt)?;
            audit("review", if accepted { "confirmed" } else { "cancelled" })?;
            approved = accepted;
            Ok(accepted)
        },
        |stage| audit("export", stage),
        |mut event| {
            event["attempt"] = serde_json::json!(attempt);
            event["time_ms"] = serde_json::json!(crate::log::now_ms());
            chat.store.audit(&event)
        },
    );
    let outcome = match (&result, approved) {
        (Ok(_), true) => "exit_reported",
        (Ok(_), false) => "cancelled",
        (Err(_), false) => "blocked",
        (Err(_), true) => "trial_error",
    };
    if audit("result", outcome).is_err() {
        let detail = match result {
            Ok(text) => text,
            Err(error) => error.to_string(),
        };
        return Err(format!("{detail}; audit write failed, verify before retrying").into());
    }
    result
}

fn run_checked(
    chat: &Chat,
    command: &str,
    mode: Mode<'_>,
    confirm: impl FnOnce(&str) -> Result<bool>,
    audit_export: impl Fn(&str) -> Result<()>,
    audit_apply: impl Fn(serde_json::Value) -> Result<()>,
) -> Result<String> {
    let model = chat.engine.model();
    let key = model.key.as_deref();
    if command.is_empty()
        || command.len() > 4096
        || command.chars().any(char::is_control)
        || crate::progress::redact(command, key) != command
    {
        return Err("expected a visible single-line command".into());
    }
    check(chat, command)?;
    let export = match mode {
        Mode::Export(name) => Some(name),
        _ => None,
    };
    let apply = matches!(mode, Mode::Apply);
    let s = &chat.settings;
    let policy = crate::execution_policy(s.permissions, s.execution);
    // Every pinned or exported path below is checked in its long form first; the root is
    // ours (canonicalised at startup, verbatim on Windows), the worker path is input.
    super::boundary::trusted(&s.root)?;
    // Every mode pins the workspace ancestors while the child can still be started.
    let _pins = pin_workspace(&s.root)?;
    if apply {
        super::apply::require_write(policy)?;
    }
    if let Some(name) = export {
        export_target(chat, name)?;
    }
    let path = PathBuf::from(
        env::var_os("LYON_TRIAL_WORKER")
            .ok_or("set LYON_TRIAL_WORKER to a trusted Lyonex executable")?,
    );
    if !path.is_absolute() {
        return Err("expected an absolute worker path".into());
    }
    // A device, verbatim, UNC or short-named spelling of the worker path never reaches
    // the kernel: only its long, ordinary form is compared against the workspace. The
    // root's own verbatim head is stripped first, and after canonicalisation both sides
    // carry the same verbatim prefix again, so the comparison below is on that form.
    let path = super::boundary::guard(&path)?;
    let root = super::boundary::trusted(&chat.settings.root)?;
    let path = path.canonicalize()?;
    let root = root.canonicalize()?;
    if path.starts_with(&root) {
        return Err("trial worker must be an absolute path outside the workspace".into());
    }
    // Worker ancestors are pinned for trial and export too, and the executable handle is
    // locked without write or delete sharing and held through spawn.
    let _worker_pins = pin_workspace(path.parent().ok_or("missing worker directory")?)?;
    let mut file = File::options()
        .read(true)
        .share_mode(1)
        .custom_flags(0x00200000)
        .open(&path)?;
    let worker_key = identity_key(&file, &path)?;
    let expected = super::approval::Identity {
        key: worker_key,
        digest: env::var("LYON_TRIAL_SHA256")?,
    };
    let requested = match mode {
        Mode::Trial => super::approval::Operation::Spawn,
        Mode::Export(_) => super::approval::Operation::Export,
        Mode::Apply => super::approval::Operation::Apply,
    };
    let mut gate = super::approval::Gate::new(expected, requested);
    let observed = current_identity(&mut file, &path)?;
    if let Err(reason) = gate.verify(&observed) {
        return Err(reason.into());
    }
    let action = export.map_or_else(
        || "discard changes".to_owned(),
        |n| {
            format!(
                "on exit 0 create ONLY {n:?} (up to 8 MiB, no overwrite), discard other changes"
            )
        },
    );
    let action = if apply {
        "on exit 0 apply up to 64 file changes INCLUDING overwrites and deletions"
    } else {
        &action
    };
    let prompt = format!(
        "Windows AppContainer: copy {:?} except repository metadata and common credential files, run {:?}, {action}. Type confirm + Enter, Esc to cancel.",
        chat.settings.root, command
    );
    if !confirm(&prompt)? {
        let _ = gate.confirm(false);
        return Ok("Trial cancelled".into());
    }
    if let Err(reason) = gate.confirm(true) {
        return Err(reason.into());
    }
    check(chat, command)?;
    if let Some(name) = export {
        export_target(chat, name)?;
    }
    let current = current_identity(&mut file, &path)?;
    if let Err(reason) = gate.approve_handshake(true, &current) {
        return Err(reason.into());
    }
    if let Err(reason) = gate.execute(super::approval::Operation::Spawn) {
        return Err(reason.into());
    }
    let mut worker = Command::new(&path);
    if apply {
        worker.args(["--internal-container-apply-v4", command]);
    } else if let Some(name) = export {
        worker.args(["--internal-container-export-v3", command, name]);
    } else {
        worker.args(["--internal-container-trial-v2", command]);
    }
    let mut child = worker
        .current_dir(&chat.settings.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = child.stderr.take().unwrap();
    let diagnostics = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.by_ref().take(16384).read_to_end(&mut bytes);
        let _ = io::copy(&mut stderr, &mut io::sink());
        bytes
    });
    let mut stdout = child.stdout.take().unwrap();
    let review = (|| -> Result<()> {
        let mut ready = [0; b"snapshot ready v2\n".len()];
        stdout.read_exact(&mut ready)?;
        if &ready
            != if apply {
                super::apply::READY
            } else if export.is_some() {
                b"snapshot ready v3\n"
            } else {
                b"snapshot ready v2\n"
            }
        {
            return Err("snapshot failed".into());
        }
        check(chat, command)?;
        if let Some(name) = export {
            export_target(chat, name)?;
        }
        let current = current_identity(&mut file, &path)?;
        if let Err(reason) = gate.recheck(&current) {
            return Err(reason.into());
        }
        child.stdin.as_mut().unwrap().write_all(&[1])?;
        Ok(())
    })();
    drop(child.stdin.take());
    let mut bytes = Vec::new();
    let limit = if apply {
        super::apply::FRAME_LIMIT
    } else if export.is_some() {
        (8 << 20) + 65544
    } else {
        65540
    };
    let read = stdout.by_ref().take(limit + 1).read_to_end(&mut bytes);
    let drain = io::copy(&mut stdout, &mut io::sink());
    let status = child.wait()?;
    let diag = diagnostics.join().unwrap_or_default();
    let reason = crate::progress::redact(&crate::tools::decode_shell_bytes(&diag), key);
    if let Err(err) = review {
        return Err(format!("{err}: {reason:?}").into());
    }
    read?;
    drain?;
    if !status.success() || bytes.len() < 4 || bytes.len() > limit as usize {
        return Err(format!("AppContainer worker failed ({status}): {reason:?}").into());
    }
    if apply {
        check(chat, command)?;
        if let Err(reason) = gate.execute(super::approval::Operation::Apply) {
            return Err(reason.into());
        }
        let (code, output) = super::apply::run(
            &bytes,
            &s.root,
            s.tools.as_ref().ok_or("no workspace")?,
            policy,
            audit_apply,
        )?;
        let visible = crate::progress::redact(&crate::tools::decode_shell_bytes(output), key);
        return Ok(format!(
            "AppContainer apply exit={code}: {visible:?} {reason:?}"
        ));
    }
    let code = u32::from_le_bytes(bytes[..4].try_into()?);
    let mut offset = 4;
    let mut receipt = String::new();
    if let Some(name) = export {
        let size = u32::from_le_bytes(bytes.get(4..8).ok_or("missing export length")?.try_into()?)
            as usize;
        if size > 8 << 20 || bytes.len() < 8 + size || bytes.len() - 8 - size > 65536 {
            return Err("invalid export frame".into());
        }
        offset = 8 + size;
        if code == 0 {
            check(chat, command)?;
            let target = export_target(chat, name)?;
            if let Err(reason) = gate.execute(super::approval::Operation::Export) {
                return Err(reason.into());
            }
            audit_export("creating")?;
            let mut output = File::options()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(target)?;
            output
                .write_all(&bytes[8..offset])
                .and_then(|_| output.sync_all())
                .map_err(|e| format!("partial export possible: {e}; inspect before retrying"))?;
            audit_export("created")
                .map_err(|_| "file created but audit failed; verify before retrying")?;
            receipt = format!(" created {name} ({size} bytes)");
        }
    }
    let visible = crate::progress::redact(&crate::tools::decode_shell_bytes(&bytes[offset..]), key);
    Ok(format!(
        "AppContainer trial exit={code}{receipt}: {visible:?} {reason:?}"
    ))
}
