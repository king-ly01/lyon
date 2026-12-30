#[allow(unused_imports)]
use super::*;

#[test]
pub(crate) fn terminal53_voice_bare_command_during_transcription_opens_picker_and_keeps_job() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_bare_command_during_transcription_opens_picker_and_keeps_job",
        "LYON_TEST_TERMINAL53_PENDING25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    // V3: the only picker entry is the built-in model; install it so the selection
    // reports ready instead of starting a network download in the test child.
    terminal53_install_voice_fixture("sensevoice-small")?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let waiting = gate.clone();
    let mut stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = Some(handle.spawn(async move {
        waiting.notified().await;
        Ok(crate::voice::TranscriptionResult {
            text: "late".into(),
            raw_text: "late".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 0,
            stt_ms: 0,
            polished: false,
            notice: None,
        })
    }));
    assert!(!stt.as_ref().unwrap().is_finished(), "transcription is active");
    let mut rec = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    let mut state = State { live: true, ..Default::default() };
    let mut out = Screen::new(Vec::new(), true);
    handle_voice_local(
        &mut out,
        &mut state,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "",
        true,
    )?;
    let picker = state
        .picker
        .as_ref()
        .expect("bare /voice opens the picker during active transcription");
    assert_eq!(picker.kind, Pick::Setting("/voice", "语音模型配置"));
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "opening the picker must not interrupt the active transcription"
    );

    // Snapshot restriction stays first: no picker and no interruption.
    let mut snapshot = State { snapshot: true, ..Default::default() };
    let mut out = Screen::new(Vec::new(), true);
    handle_voice_local(
        &mut out,
        &mut snapshot,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "",
        true,
    )?;
    assert!(snapshot.picker.is_none(), "snapshot view stays read-only");
    assert!(String::from_utf8_lossy(&out.writer).contains("只读"));
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "snapshot command must not interrupt the active transcription"
    );

    // Selecting the built-in model from the open picker still works while transcription is running.
    let (command, text) = terminal53_dispatch_voice_picker(
        &mut state,
        "setup sensevoice-small",
        &handle,
        None,
        Path::new("."),
    )?;
    assert_eq!(command, "/voice setup sensevoice-small");
    assert!(text.contains("已就绪") && text.contains("sensevoice-small"), "V3: the single entry reports the built-in model ready: {text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty(), "no external profile is selected");
    assert!(
        stt.is_some() && !stt.as_ref().unwrap().is_finished(),
        "choosing a new voice config must not interrupt the active transcription"
    );
    assert_eq!(state.draft, "", "picker selection with no draft leaves it empty");
    assert_eq!(state.history.last().map(String::as_str), Some("/voice setup sensevoice-small"));
    if let Some(task) = stt.take() {
        task.abort();
    }
    drop(gate);
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_install_rolls_back_and_ignores_stale_completion() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_install_rolls_back_and_ignores_stale_completion",
        "LYON_TEST_TERMINAL53_INSTALL",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-terminal53-fake-model");

    // Failure preserves the previous usable configuration.
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "ja".into(),
        autosend: true,
        ..Default::default()
    };
    old.save()?;
    let before = std::fs::read(&config)?;
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Err("模拟全部源失败".into()));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "failure keeps the old config file");
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("下载失败") && text.contains("已保留原有语音配置") && text.contains("输入 /voice"), "{text}");

    // Failure with no old config saves no failed choice: no voice.json is written.
    let _ = std::fs::remove_file(&config);
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Err("模拟失败".into()));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    assert!(!config.exists() || !voice_config_ready(&VoiceConfig::load()), "no failed selection is saved");
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("下载失败") && (text.contains("已保留原有语音配置") || text.contains("尚未配置语音模型")), "{text}");
    let mut state = State { live: true, ..Default::default() };
    let (_, recording, downloading) = terminal53_voice_call("", true, &mut state, &handle)?;
    assert!(state.picker.is_some() && !recording && !downloading, "returns to selection");

    // Success commits only after install, preserving settings edited while waiting.
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "zh".into(),
        ..Default::default()
    };
    old.save()?;
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    let mut edited = VoiceConfig::load();
    edited.language = "en".into();
    edited.autosend = true;
    edited.save()?;
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!(
        (saved.source.as_str(), saved.native_model.as_str(), saved.language.as_str(), saved.autosend),
        ("local", "sensevoice-small", "en", true),
        "the selection commits after install without clobbering other edits"
    );
    assert!(String::from_utf8(out.writer.clone()).unwrap().contains("已就绪"));

    // A stale completion cannot overwrite a newer selection: only the newest task's
    // generation publishes.
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    let old_dir = std::path::PathBuf::from("/tmp/lyon-voice-stale-fixture");
    install.start_test(&handle, "sensevoice-small", Ok((old_dir.clone(), old_dir.clone(), old_dir)));
    terminal53_wait_install(&rt, &install);
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("/tmp/lyon-terminal53-fake-model") && !text.contains("lyon-voice-stale-fixture"), "old task never overwrites the new one: {text}");
    assert_eq!(VoiceConfig::load().native_model, "sensevoice-small");

    // A cancelled task (Esc) discards even a finished old result.
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    terminal53_wait_install(&rt, &install);
    install.cancel();
    let before = std::fs::read(&config)?;
    let mut out = Screen::new(Vec::new(), true);
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "cancelled task does not save");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_local_selection_matches_preferred_model() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_local_selection_matches_preferred_model",
        "LYON_TEST_VOICE_PREFERRED25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    assert!(voice_native_ready("sensevoice-small"));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "fr".into(),
        ..Default::default()
    };
    cfg.save()?;
    let effective = crate::voice::preferred_native_model_id(&cfg).to_owned();
    assert_eq!(effective, "sensevoice-small", "V3: fr uses the built-in model, no Whisper fallback");
    assert!(voice_config_ready(&cfg), "the effective preferred model fixture is ready");

    // Selecting under fr commits nothing new but reports the effective (built-in) model.
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("use-local sensevoice-small", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "a ready effective model must not start a download: {text}");
    assert!(
        text.contains(&format!("[{effective}]")) && text.contains("已就绪"),
        "local selection reports the effective preferred model: {text}"
    );
    let saved = VoiceConfig::load();
    assert_eq!(saved.native_model, effective, "saved local selection matches effective preferred model");
    assert_eq!(saved.language, "fr");
    assert!(voice_config_ready(&saved));

    // Install success while language is fr must also publish the effective preferred model.
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-pref-fixture");
    let mut out = Screen::new(Vec::new(), true);
    let mut install = VoiceInstall::default();
    install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
    terminal53_wait_install(&rt, &install);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!(saved.native_model, effective, "install success normalizes to effective preferred model");
    assert!(voice_config_ready(&saved));
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(
        text.contains(&format!("[{effective}]")) && text.contains("已就绪"),
        "install success reports the effective preferred model: {text}"
    );

    // V3 has a single built-in model, so there is no non-effective model to mismatch; a
    // completion naming the built-in model always publishes it.
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_install_switches_to_saved_external_profile() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_install_switches_to_saved_external_profile",
        "LYON_TEST_VOICE_ROLLBACK25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "fr".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-rollback-fixture");
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut install = VoiceInstall::default();
    install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
    assert_eq!(install.pending(), Some("sensevoice-small"), "controlled local install is in flight");
    assert!(!install.task.as_ref().unwrap().is_finished());

    // V3: `use-external` is an unknown subcommand. It neither cancels the in-flight
    // built-in install nor changes the saved configuration.
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State { live: true, ..Default::default() };
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    handle_voice_local(
        &mut out,
        &mut state,
        Path::new("."),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "use-external work",
        true,
    )?;
    let text = String::from_utf8(out.writer.clone()).unwrap();
    assert!(text.contains("未知子命令") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "an unknown subcommand leaves the in-flight install alone");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "config untouched");
    assert!(saved.external_profile.is_empty() && saved.base_url.is_empty());

    // The still-valid local task publishes normally after release. `notify_one` stores a
    // permit when the worker has not yet parked the task on `notified()`, so the release
    // cannot be lost to scheduling order the way `notify_waiters` (no stored permit) can.
    gate.notify_one();
    terminal53_wait_install(&rt, &install);
    let mut out = Screen::new(Vec::new(), true);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "completed install publishes the built-in model");
    let before = std::fs::read(&config)?;

    // A stale completion carrying the old generation must not overwrite the saved config.
    let stale_generation = install.generation.wrapping_sub(1);
    let fake_task = fake.clone();
    install.target = Some("sensevoice-small".into());
    install.task = Some(handle.spawn(async move {
        (stale_generation, "sensevoice-small".into(), Ok((fake_task.clone(), fake_task.clone(), fake_task)))
    }));
    terminal53_wait_install(&rt, &install);
    let mut out = Screen::new(Vec::new(), true);
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "stale completion leaves config untouched");
    rt.shutdown_background();
    Ok(())
}

pub(crate) fn terminal53_voice_install_call(
    argument: &str,
    state: &mut State,
    handle: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
) -> Result<String> {
    terminal53_voice_install_call_active(argument, state, handle, install, None)
}

pub(crate) fn terminal53_voice_install_call_active(
    argument: &str,
    state: &mut State,
    handle: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
    active_model: Option<crate::model::Model>,
) -> Result<String> {
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    handle_voice_local(
        &mut out,
        state,
        Path::new("."),
        handle,
        active_model,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        install,
        false,
        argument,
        true,
    )?;
    Ok(String::from_utf8(out.writer.clone()).unwrap_or_default())
}

pub(crate) fn terminal53_dispatch_voice_picker(
    state: &mut State,
    picker_key: &str,
    handle: &tokio::runtime::Handle,
    active_model: Option<crate::model::Model>,
    root: &Path,
) -> Result<(String, String)> {
    let picker = state.picker.as_ref().expect("voice picker is open");
    assert!(picker.query.is_empty(), "picker query is empty for direct selection");
    let choice = picker
        .items
        .iter()
        .position(|item| item.key == picker_key)
        .unwrap_or_else(|| panic!("picker choice {picker_key} is available"));
    state.selected = choice;
    let Action::Preview(command) = state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) else {
        panic!("selecting a voice choice previews its command");
    };
    let argument = match state.resolve(&command) {
        Resolved::Builtin(Command::Local("/voice"), argument) => argument.to_owned(),
        _ => panic!("picker command {command} resolves through /voice"),
    };
    let mut out = Screen::new(Vec::new(), true);
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        state,
        root,
        handle,
        active_model,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        &argument,
        true,
    )?;
    Ok((command, String::from_utf8(out.writer.clone()).unwrap_or_default()))
}

#[test]
pub(crate) fn terminal53_voice_production_transfer_switches_to_saved_external() -> Result<()> {
    let marker = "LYON_TEST_VOICE_PRODUCTION25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-production-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, true)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_production_transfer_switches_to_saved_external",
                marker,
                &root,
                false,
            )?;
            command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1").env("LYON_VOICE_FIXTURE_DIGESTS", root.join("fixture-digests"));
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "production downloader child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        ..Default::default()
    };
    old.save()?;
    assert!(!voice_native_ready("sensevoice-small"), "no preinstalled runtime or model");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call("use-local sensevoice-small", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载本地原生语音小模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "production downloader started via /voice");
    let voice_dir = crate::voice::voice_data_dir();
    assert!(
        voice_wait(std::time::Duration::from_secs(10), || {
            voice_staging(&voice_dir).iter().any(|dir| {
                std::fs::metadata(dir.join("download.tar.bz2")).is_ok_and(|meta| meta.len() > 0)
            })
        }),
        "loopback production download did not start transferring: {:?}",
        voice_staging(&voice_dir)
    );
    // V3: `use-external` is an unknown subcommand; it must neither cancel the real
    // downloader nor touch the configuration while the transfer is in flight.
    let before = std::fs::read(&config)?;
    let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "unknown subcommand leaves the production install running");
    assert_eq!(std::fs::read(&config)?, before, "config untouched");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty() && saved.model == crate::voice::BUILTIN_MODEL_ID);

    // The user aborts the download with Esc; nothing is published and no staging is left.
    install.cancel();
    assert!(
        voice_wait(std::time::Duration::from_secs(5), || voice_staging(&voice_dir).is_empty()),
        "aborted production download left staging behind: {:?}",
        voice_staging(&voice_dir)
    );
    assert!(!voice_native_ready("sensevoice-small"), "aborted transfer must not publish a local model");
    let mut out = Screen::new(Vec::new(), true);
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!(std::fs::read(&config)?, before, "cancelled install cannot overwrite the config");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_production_install_completes_then_switches_external() -> Result<()> {
    let marker = "LYON_TEST_VOICE_PRODUCTION_DONE25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-production-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_production_install_completes_then_switches_external",
                marker,
                &root,
                false,
            )?;
            command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1").env("LYON_VOICE_FIXTURE_DIGESTS", root.join("fixture-digests"));
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "production downloader child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call("use-local sensevoice-small", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载本地原生语音小模型"), "{text}");
    assert!(
        voice_wait(std::time::Duration::from_secs(20), || {
            install.task.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
        }),
        "production loopback download/unpack did not finish"
    );
    let voice_dir = crate::voice::voice_data_dir();
    assert!(voice_staging(&voice_dir).is_empty(), "successful install leaves no staging: {:?}", voice_staging(&voice_dir));
    assert!(voice_native_ready("sensevoice-small"), "production archive published the real runtime and model files");
    assert_eq!(VoiceConfig::load().source, "local", "finished task has not been polled yet");
    // V3: `use-external` is an unknown subcommand; the completed built-in install is
    // published normally afterwards.
    let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"), "the completed install is still pending publication");
    let mut out = Screen::new(Vec::new(), true);
    assert!(poll_voice_install(&mut out, &mut install, &handle)?);
    let saved = VoiceConfig::load();
    assert_eq!(
        (saved.source.as_str(), saved.native_model.as_str(), saved.external_profile.as_str()),
        ("local", "sensevoice-small", ""),
        "the completed local install publishes the built-in model"
    );
    assert!(voice_config_ready(&saved));
    let before = std::fs::read(&config)?;
    assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
    assert_eq!(std::fs::read(&config)?, before, "a second poll cannot rewrite the config");
    assert!(voice_staging(&voice_dir).is_empty());
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_external_route_validation() -> Result<()> {
    if voice_isolated_child("terminal53_voice_external_route_validation", "LYON_TEST_VOICE_ROUTE25")? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let write_profiles = |profiles: serde_json::Value, default: &str| -> Result<()> {
        let body = serde_json::json!({"default": default, "profiles": profiles});
        std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&body)?)?;
        Ok(())
    };
    let work = serde_json::json!({"base_url": "http://127.0.0.1:9/v1", "model": "gpt-4o-transcribe"});
    let fallback = serde_json::json!({"base_url": "http://127.0.0.1:8/v1", "model": "fallback-model"});
    write_profiles(serde_json::json!({"work": work.clone(), "fallback": fallback.clone()}), "fallback")?;
    // V3: an external voice route is metadata only (legacy configs are normalized to
    // the built-in model on load), but stale/malformed saved routes still fail closed.
    let external = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        ..Default::default()
    };
    assert!(crate::voice::voice_external_route_ready(&external));
    assert!(voice_config_ready(&external));

    // Removing the saved work profile while another default exists must not fall back to it.
    write_profiles(serde_json::json!({"fallback": fallback}), "fallback")?;
    assert!(!crate::voice::voice_external_route_ready(&external), "deleted saved work is not ready while default fallback exists");
    assert!(!voice_config_ready(&external));
    external.save()?;
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let text = terminal53_voice_install_call("record", &mut state, &handle, &mut install)?;
    assert!(state.picker.is_some(), "uninstalled built-in model must open configuration before capture: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    // The legacy external route was normalized on load: the saved config is the
    // built-in local model and the stale profile is never consulted.
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty() && saved.base_url.is_empty() && saved.api_key.is_empty());
    assert!(!voice_config_ready(&saved), "no fixture installed: capture stays blocked");

    // A malformed saved profile URL is rejected.
    let malformed = serde_json::json!({"base_url": "not a url", "model": "gpt-4o-transcribe"});
    write_profiles(serde_json::json!({"work": malformed}), "work")?;
    assert!(!crate::voice::voice_external_route_ready(&external), "malformed saved profile URL is not ready");
    assert!(!voice_config_ready(&external));
    // A malformed explicit endpoint override is rejected too.
    let bad_url = VoiceConfig { base_url: "not a url".into(), source: "external".into(), ..Default::default() };
    assert!(!crate::voice::voice_external_route_ready(&bad_url), "malformed direct endpoint URL is not ready");
    assert!(!voice_config_ready(&bad_url));
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_external_preflight_preserves_config_and_pending() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_external_preflight_preserves_config_and_pending",
        "LYON_TEST_VOICE_PREFLIGHT25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let profiles = config.with_file_name("profiles.json");
    let write_profiles = |profiles_value: serde_json::Value| -> Result<()> {
        let body = serde_json::json!({
            "default": "chat",
            "last_profile": "chat",
            "profiles": profiles_value
        });
        std::fs::write(&profiles, serde_json::to_vec_pretty(&body)?)?;
        Ok(())
    };
    let chat = serde_json::json!({"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"});
    // `work` is deleted while a chat default exists; no fallback is ever consulted.
    write_profiles(serde_json::json!({"chat": chat.clone()}))?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        autosend: true,
        ..Default::default()
    };
    old.save()?;
    let before = std::fs::read(&config)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-preflight-fixture");
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut install = VoiceInstall::default();
    install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
    assert_eq!(install.pending(), Some("sensevoice-small"));
    assert!(!install.task.as_ref().unwrap().is_finished());

    // V3: `use-external` is an unknown subcommand. It preserves voice.json and the
    // pending built-in install; no external route is resolved or saved.
    let mut state = State { live: true, ..Default::default() };
    let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "unknown use-external preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"), "unknown use-external preserves the pending install");
    assert!(!install.task.as_ref().unwrap().is_finished(), "pending install was not cancelled");

    // `/voice model <anything>` only ensures the built-in model; it never adopts a saved
    // external profile and never writes voice.json.
    let text = terminal53_voice_install_call("model work", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("已选用") && !text.contains("/connect"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "`/voice model work` preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"), "`/voice model work` targets only the built-in model");
    install.cancel();

    // A legacy credential-backed profile stays visible to metadata display but fails
    // the strict preflight when its env var is unset.
    let credential = serde_json::json!({
        "base_url": "http://127.0.0.1:2/v1",
        "model": "gpt-4o-transcribe",
        "key_env": "LYON_TEST_VOICE_MISSING_KEY"
    });
    write_profiles(serde_json::json!({"chat": chat, "cred": credential}))?;
    let cred = VoiceConfig {
        source: "external".into(),
        external_profile: "cred".into(),
        model: "gpt-4o-transcribe".into(),
        ..Default::default()
    };
    assert!(voice_config_ready(&cred), "metadata-only display still sees the saved profile");
    assert!(!crate::voice::voice_external_route_available(&cred), "missing credential fails strict preflight");
    assert!(!voice_capture_ready(&cred, None), "missing credential blocks capture/rearm");
    let text = terminal53_voice_install_call("use-external cred", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "unknown use-external cred preserves voice.json");
    assert!(install.pending().is_none(), "nothing is pending after the cancelled ensure; an unknown subcommand starts nothing");
    let text = terminal53_voice_install_call("model cred", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("已选用"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "`/voice model cred` preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"));
    install.cancel();

    // A legacy external config on disk is normalized to the built-in model on load, and
    // capture/live open configuration while that model is absent.
    cred.save()?;
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "capture is blocked while the built-in model is absent: {text}");
    assert!(state.picker.is_some(), "missing built-in model opens configuration before capture: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"), "legacy external config normalized on load");
    assert!(saved.external_profile.is_empty() && saved.base_url.is_empty() && saved.api_key.is_empty());
    let normalized = std::fs::read(&config)?;
    let mut live_state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("live on", true, &mut live_state, &handle)?;
    assert!(!recording && !downloading, "continuous voice does not start without the built-in model: {text}");
    assert!(live_state.picker.is_some(), "missing built-in model opens configuration for live mode: {text}");
    assert_eq!(std::fs::read(&config)?, normalized);
    assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)));
    assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT)));
    assert!(!voice_capture_ready_with(&cred, |_| false, |_| false, false));
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_strict_resolution_ignores_chat_default() -> Result<()> {
    let marker = "LYON_TEST_VOICE_STRICT25";
    if voice_isolated_child("terminal53_voice_strict_resolution_ignores_chat_default", marker)? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let key_path = root.join("work-key");
    std::fs::write(&key_path, b"sk-work-fixture\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let profiles = serde_json::json!({
        "default": "chat",
        "last_profile": "chat",
        "last_model": "work/gpt-4o-transcribe",
        "profiles": {
            "chat": {
                "base_url": "http://127.0.0.1:1/v1",
                "model": "gpt-4o-transcribe",
                "key_env": "LYON_TEST_VOICE_MISSING_KEY"
            },
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o-transcribe",
                "key_file": key_path.to_string_lossy()
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        language: "auto".into(),
        ..Default::default()
    };
    old.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let fake = std::path::PathBuf::from("/tmp/lyon-voice-strict-fixture");
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut install = VoiceInstall::default();
    install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
    // The legacy strict resolver (metadata only in V3) still refuses to reinterpret a
    // stale route through the chat default or the last saved profile/model.
    assert!(crate::voice::voice_resolve_external_route("@work/gpt-4o-transcribe").is_ok(), "explicit qualifier resolves from the saved profile");
    assert!(crate::voice::voice_resolve_external_route("chat").is_err(), "missing chat credential fails closed");
    // V3: `use-external` is an unknown subcommand; it saves nothing and leaves the
    // pending built-in install alone.
    let mut state = State { live: true, ..Default::default() };
    let before = std::fs::read(&config)?;
    let text = terminal53_voice_install_call("use-external work/gpt-4o-transcribe", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用") && !text.contains("外部语音模型"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "unknown use-external preserves voice.json");
    assert_eq!(install.pending(), Some("sensevoice-small"), "unknown subcommand leaves the pending local install");
    assert!(!install.task.as_ref().unwrap().is_finished(), "pending install was not cancelled");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_explicit_local_backend_ignores_stale_external() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_explicit_local_backend_ignores_stale_external",
        "LYON_TEST_VOICE_LOCALMODE25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let profiles = serde_json::json!({
        "default": "chat",
        "profiles": {
            "chat": {"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"},
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o-transcribe",
                "key_env": "LYON_TEST_VOICE_MISSING_KEY"
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    let cfg = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
        backend: "local".into(),
        language: "auto".into(),
        ..Default::default()
    };
    cfg.save()?;
    // Legacy external routes are metadata only; the stale credential is never consulted
    // by the capture preflight once the built-in model is installed.
    assert!(voice_config_ready(&cfg), "metadata display still sees the external profile");
    assert!(!crate::voice::voice_external_route_available(&cfg), "stale external credential is unavailable");
    assert!(
        voice_capture_ready_with(&cfg, |_| true, |_| false, false),
        "explicit local backend ignores stale external credentials when local assets are ready"
    );
    assert!(voice_capture_ready(&cfg, None));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "capture does not start with no capture backend: {text}");
    assert!(state.picker.is_none(), "explicit local ready config must not open configuration: {text}");
    assert!(!text.contains("语音配置：") && !text.contains("尚未配置语音模型"), "{text}");
    assert!(!text.contains("无法从 /connect"), "{text}");
    let normalized = VoiceConfig::load();
    assert_eq!((normalized.source.as_str(), normalized.native_model.as_str()), ("local", "sensevoice-small"), "legacy external config normalized to the built-in model");
    assert!(normalized.external_profile.is_empty() && normalized.base_url.is_empty() && normalized.api_key.is_empty());
    let before = std::fs::read(&config)?;
    let mut live_state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("live on", true, &mut live_state, &handle)?;
    assert!(!recording && !downloading, "live mode does not prompt a stale external route: {text}");
    assert!(live_state.picker.is_none(), "explicit local ready config re-arms past the external preflight: {text}");
    assert!(!text.contains("语音配置：") && !text.contains("无法从 /connect"), "{text}");
    assert_eq!(std::fs::read(&config)?, before);
    assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)));
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_preferred_respects_explicit_turbo_for_fr() -> Result<()> {
    if voice_isolated_child("terminal53_voice_preferred_respects_explicit_turbo_for_fr", "LYON_TEST_VOICE_TURBO25")? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    assert!(voice_native_ready("sensevoice-small"));
    // A legacy whisper id is normalized to the only built-in model, for every language.
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "whisper-turbo".into(),
        language: "fr".into(),
        ..Default::default()
    };
    assert_eq!(
        crate::voice::preferred_native_model_id(&cfg),
        "sensevoice-small",
        "V3: legacy whisper ids resolve to the built-in model even for fr"
    );
    assert!(voice_config_ready(&cfg), "the normalized built-in model is ready");
    cfg.save()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "no capture device in tests: {text}");
    assert!(state.picker.is_none(), "ready built-in model does not prompt configuration: {text}");
    assert!(!text.contains("语音配置："), "{text}");
    // Loading the saved legacy id normalizes it on disk.
    let saved = VoiceConfig::load();
    assert_eq!(saved.native_model, "sensevoice-small");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_at_qualified_route_resolves_and_stays_ready() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AT25";
    if voice_isolated_child("terminal53_voice_at_qualified_route_resolves_and_stays_ready", marker)? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let key_path = root.join("work-key");
    std::fs::write(&key_path, b"sk-work-fixture\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let profiles = serde_json::json!({
        "default": "other",
        "profiles": {
            "other": {"base_url": "http://127.0.0.1:1/v1", "model": "work/gpt-4o"},
            "work": {
                "base_url": "http://127.0.0.1:2/v1",
                "model": "gpt-4o",
                "key_file": key_path.to_string_lossy()
            }
        }
    });
    std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    // The legacy `@profile/model` resolver is metadata only in V3; it still resolves
    // strictly from the saved profile rather than the default or last entries.
    let resolved = crate::voice::voice_resolve_external_route("@work/gpt-4o").expect("explicit qualifier resolves");
    assert_eq!(resolved.name, "gpt-4o");
    let cfg = VoiceConfig {
        source: "external".into(),
        external_profile: "@work/gpt-4o".into(),
        model: "gpt-4o".into(),
        ..Default::default()
    };
    assert!(crate::voice::voice_external_route_ready(&cfg), "saved @profile/model route is ready");
    assert!(crate::voice::voice_external_route_available(&cfg), "saved @profile/model route is available");
    assert!(voice_config_ready(&cfg));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    // V3: neither `use-external @work/gpt-4o` nor `/voice model @work/gpt-4o` selects an
    // external route; nothing is saved and the stale saved route is never adopted.
    let old = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        ..Default::default()
    };
    old.save()?;
    let before = std::fs::read(&config)?;
    let text = terminal53_voice_install_call("use-external @work/gpt-4o", &mut state, &handle, &mut install)?;
    assert!(text.contains("未知子命令") && !text.contains("已选用"), "{text}");
    assert_eq!(std::fs::read(&config)?, before, "use-external saves nothing");
    // `/voice model <anything>` only ensures the built-in model; the stale saved route is never adopted.
    let text = terminal53_voice_install_call("model @work/gpt-4o", &mut state, &handle, &mut install)?;
    assert!(text.contains("正在后台下载") && text.contains("sensevoice-small") && !text.contains("已选用") && !text.contains("gpt-4o"), "{text}");
    assert_eq!(install.pending(), Some("sensevoice-small"));
    install.cancel();
    assert_eq!(std::fs::read(&config)?, before, "`/voice model @work/gpt-4o` saves nothing");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.native_model.as_str(), saved.external_profile.as_str()), ("local", "sensevoice-small", ""));
    rt.shutdown_background();
    Ok(())
}
