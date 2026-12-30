#[allow(unused_imports)]
use super::*;

#[test]
pub(crate) fn terminal53_voice_capture_follows_local_http_and_multimodal_routes() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_capture_follows_local_http_and_multimodal_routes",
        "LYON_TEST_VOICE_ROUTES25",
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
    assert!(!voice_native_ready("sensevoice-small"), "no sherpa assets are installed");

    // Legacy local HTTP STT and whisper-cli routes no longer exist: a saved
    // config naming them parses but is never capture-ready, and microphone audio
    // is never sent to any HTTP endpoint, even a loopback one.
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stt_listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let stt_addr = stt_listener.local_addr()?;
    let hits_srv = hits.clone();
    let stt_app = axum::Router::new().route(
        "/v1/audio/transcriptions",
        axum::routing::post(move || {
            let hits = hits_srv.clone();
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"text": "LOOPBACK-HTTP-STT", "language": "en"})),
                )
            }
        }),
    );
    let stt_server = rt.spawn(async move {
        let _ = axum::serve(stt_listener, stt_app).await;
    });
    for engine in ["http", " HTTP ", "whisper-cli", "auto"] {
        let legacy = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
            backend: "local".into(),
            local_engine: engine.into(),
            local_http_url: format!("http://{stt_addr}/v1/audio/transcriptions"),
            local_model_path: "/nonexistent/model.bin".into(),
            language: "en".into(),
            ..Default::default()
        };
        assert!(!crate::voice::voice_external_route_available(&legacy));
        assert!(
            !crate::voice::voice_local_capture_ready(&legacy),
            "legacy engine {engine:?} is never capture-ready without the native runtime"
        );
        assert!(!voice_capture_ready(&legacy, None), "capture readiness ignores legacy routes ({engine})");
        assert!(!voice_capture_ready_with(&legacy, |_| true, |_| false, false), "{engine}");
        legacy.save()?;
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call("record", &mut state, &handle, &mut install)?;
        assert!(state.picker.is_some(), "migrated legacy config opens built-in setup picker when unready: {text}");
        // Feeding PCM through the public API must fail (no native assets) without
        // touching the loopback HTTP endpoint.
        let sr = 16_000usize;
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            samples.push(((voice + 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin()) * 32767.0) as i16);
        }
        let outcome = rt.block_on(crate::voice::transcribe_pcm(samples, &legacy, None, None));
        assert!(outcome.is_err(), "legacy engine {engine:?} cannot transcribe");
        assert!(
            !outcome.unwrap_err().to_string().contains("LOOPBACK-HTTP-STT"),
            "audio must never reach the configured HTTP endpoint"
        );
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "no request ever reached the legacy HTTP endpoint");
    stt_server.abort();

    // Multimodal backend follows the active chat model, not external voice keys or sherpa.
    let mut mm_cfg = VoiceConfig {
        source: "external".into(),
        external_profile: "work".into(),
        model: "gpt-4o-transcribe".into(),
        api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
        backend: "multimodal".into(),
        language: "auto".into(),
        ..Default::default()
    };
    let model = crate::model::Model::new("http://127.0.0.1:1/v1", Some("sk-test".into()), "gpt-4o-audio")?;
    assert!(!voice_capture_ready(&mm_cfg, None), "multimodal capture needs an active chat model");
    assert!(voice_capture_ready(&mm_cfg, Some(&model)), "multimodal capture uses the active chat model");
    assert!(voice_capture_ready_with(&mm_cfg, |_| false, |_| false, true));
    let empty_mm = VoiceConfig {
        source: String::new(),
        base_url: String::new(),
        backend: "multimodal".into(),
        ..Default::default()
    };
    assert!(!voice_capture_ready(&empty_mm, None));
    assert!(
        voice_capture_ready(&empty_mm, Some(&model)),
        "explicit multimodal follows actual route before setup gate"
    );
    mm_cfg.save()?;
    // V3: only the built-in model survives a load; the legacy multimodal/external route is
    // normalized away, so capture opens configuration while the built-in model is absent.
    let mut state = State { live: true, ..Default::default() };
    let mut install = VoiceInstall::default();
    let text = terminal53_voice_install_call_active("record", &mut state, &handle, &mut install, Some(model))?;
    assert!(state.picker.is_some(), "missing built-in model opens configuration even with an active chat model: {text}");
    assert!(!text.contains("开始语音录音"), "{text}");
    let saved = VoiceConfig::load();
    assert_eq!((saved.source.as_str(), saved.backend.as_str(), saved.native_model.as_str()), ("local", "local", "sensevoice-small"));
    assert!(saved.external_profile.is_empty() && saved.api_key.is_empty());
    assert!(!voice_capture_ready(&saved, None), "no local route: the normalized config is not capture-ready");
    mm_cfg.backend = "auto".into();
    assert!(!voice_capture_ready(&mm_cfg, None), "auto backend with stale external route and no local assets is not ready");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn fs_p1_050_trust_revoke_refreshes_catalog_and_agent() -> Result<()> {
    let marker = "LYON_TEST_TRUST50";
    if voice_isolated_child("fs_p1_050_trust_revoke_refreshes_catalog_and_agent", marker)? {
        return Ok(());
    }
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let workspace = root.join("workspace");
    let config_root = crate::platform::config_root()?;
    let global_commands = config_root.join("commands");
    let global_agents = config_root.join("agents");
    let project_commands = workspace.join(".lyon/commands");
    let project_agents = workspace.join(".lyon/agents");
    for dir in [&global_commands, &global_agents, &project_commands, &project_agents] {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        global_commands.join("shared.md"),
        "---\ndescription: global command\n---\nGLOBAL-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(
        project_commands.join("shared.md"),
        "---\ndescription: project command\n---\nPROJECT-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(
        global_agents.join("writer.md"),
        "---\ndescription: global agent\n---\nGLOBAL-PROMPT\n",
    )?;
    std::fs::write(
        project_agents.join("writer.md"),
        "---\ndescription: project agent\n---\nPROJECT-PROMPT\n",
    )?;
    std::fs::write(
        config_root.join("trusted.json"),
        serde_json::to_vec(&vec![workspace.canonicalize()?])?,
    )?;
    let tools = crate::tools::Tools::new(&workspace, false, false)?;
    let mut state = State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&workspace, Some(&tools)),
        ..Default::default()
    };
    let (_rt, mut chat) =
        crate::commands::fixture_chat(&workspace, &workspace.join("sessions.db"), "http://127.0.0.1:1")?;
    let project_dir = tools.open_dir(".lyon/agents")?;
    let agents = crate::agents::load(crate::agents::global_dir().ok().as_deref(), Some(&project_dir))?;
    let active = agents.into_iter().find(|agent| agent.name == "writer").expect("project writer");
    assert_eq!(active.prompt, "PROJECT-PROMPT");
    chat.settings.agent = Some(active.clone());
    chat.engine = chat.engine.clone().with_agent(Some(active));
    let prompt = |state: &State, text: &str| match state.resolve(text) {
        Resolved::Custom(command, argument) => command.prompt(argument),
        Resolved::Skill(..) | Resolved::Builtin(..) | Resolved::Unknown(..) => {
            panic!("{text} did not resolve to a custom command")
        }
    };
    assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
    assert_eq!(chat.engine.agent().expect("project agent active").prompt, "PROJECT-PROMPT");

    // Revoking trust must immediately refresh the cached command catalog and
    // re-read the selected agent (the global same-name definition now wins).
    let mut out = Screen::new(Vec::new(), true);
    handle_trust_command(&mut out, &mut chat, &mut state, "revoke", false)?;
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.contains("未信任工作区"), "{text}");
    assert_eq!(
        prompt(&state, "/shared 任务"),
        "GLOBAL-CMD 任务",
        "trust revoke invalidates the cached same-name project command immediately"
    );
    assert_eq!(
        chat.engine.agent().expect("global same-name agent selected").prompt,
        "GLOBAL-PROMPT",
        "trust revoke refreshes the selected agent"
    );
    assert_eq!(chat.settings.agent.as_ref().expect("settings agent refreshed").prompt, "GLOBAL-PROMPT");

    // Allowing trust again refreshes both back to the project definitions.
    let mut out = Screen::new(Vec::new(), true);
    handle_trust_command(&mut out, &mut chat, &mut state, "allow", false)?;
    let text = String::from_utf8(out.writer).unwrap();
    assert!(text.contains("已信任工作区"), "{text}");
    assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
    assert_eq!(chat.engine.agent().expect("project agent active again").prompt, "PROJECT-PROMPT");

    // A failed revoke (corrupt trust file) still tightens state; refresh must
    // invalidate the cached project command and agent despite returning Err.
    std::fs::write(config_root.join("trusted.json"), "not json")?;
    let mut out = Screen::new(Vec::new(), true);
    assert!(handle_trust_command(&mut out, &mut chat, &mut state, "revoke", false).is_err());
    assert_eq!(prompt(&state, "/shared 任务"), "GLOBAL-CMD 任务");
    assert_eq!(chat.engine.agent().expect("global agent after failed revoke").prompt, "GLOBAL-PROMPT");
    Ok(())
}

#[test]
pub(crate) fn fs_p1_050_permissions_panel_trust_grant_refreshes_next_model_request() -> Result<()> {
    let marker = "LYON_TEST_TRUST_PANEL50";
    if voice_isolated_child(
        "fs_p1_050_permissions_panel_trust_grant_refreshes_next_model_request",
        marker,
    )? {
        return Ok(());
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let workspace = root.join("workspace");
    let config_root = crate::platform::config_root()?;
    let global_agents = config_root.join("agents");
    let project_agents = workspace.join(".lyon/agents");
    let global_commands = config_root.join("commands");
    let project_commands = workspace.join(".lyon/commands");
    for dir in [&global_agents, &project_agents, &global_commands, &project_commands] {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        global_agents.join("shared.md"),
        "---\ndescription: global agent\nmodel: global-agent-model\n---\nGLOBAL-INSTRUCTION\n",
    )?;
    std::fs::write(
        project_agents.join("shared.md"),
        "---\ndescription: project agent\nmodel: project-agent-model\n---\nPROJECT-ACTIVE\n",
    )?;
    std::fs::write(
        global_commands.join("shared.md"),
        "---\ndescription: global command\n---\nGLOBAL-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(
        project_commands.join("shared.md"),
        "---\ndescription: project command\n---\nPROJECT-CMD $ARGUMENTS\n",
    )?;
    std::fs::write(config_root.join("trusted.json"), "[]")?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let seen_thread = seen.clone();
    let stopped = stop.clone();
    let server = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let mut bytes = Vec::new();
                    let mut end = None;
                    while end.is_none() {
                        let mut buf = [0u8; 1024];
                        match socket.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                bytes.extend_from_slice(&buf[..n]);
                                if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                    end = Some(pos + 4);
                                }
                            }
                        }
                    }
                    let Some(end) = end else { continue };
                    let header = String::from_utf8_lossy(&bytes[..end]).to_string();
                    let length = header
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while bytes.len() < end + length {
                        let mut buf = [0u8; 1024];
                        match socket.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => bytes.extend_from_slice(&buf[..n]),
                        }
                    }
                    if bytes.len() >= end + length
                        && let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes[end..end + length])
                    {
                        seen_thread.lock().unwrap().push(body);
                    }
                    let body = serde_json::json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
                    })
                    .to_string();
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let profiles = serde_json::json!({
        "default": "global-agent-model",
        "profiles": {
            "global-agent-model": {"base_url": format!("http://{addr}/v1"), "model": "global-agent-model"},
            "project-agent-model": {"base_url": format!("http://{addr}/v1"), "model": "project-agent-model"}
        }
    });
    std::fs::write(config_root.join("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
    let tools = crate::tools::Tools::new(&workspace, false, false)?;
    let (_rt, mut chat) =
        crate::commands::fixture_chat(&workspace, &workspace.join("db"), &format!("http://{addr}/v1"))?;
    let mut state = State {
        live: true,
        tools: Some(tools.clone()),
        catalog: Catalog::load(&workspace, Some(&tools)),
        ..Default::default()
    };
    let prompt = |state: &State, text: &str| match state.resolve(text) {
        Resolved::Custom(command, argument) => command.prompt(argument),
        _ => panic!("{text} did not resolve to a custom command"),
    };
    assert_eq!(prompt(&state, "/shared 任务"), "GLOBAL-CMD 任务");
    crate::commands::execute(&mut chat, "/agents", "shared", false)?;
    assert_eq!(
        chat.settings.agent.as_ref().expect("global same-name agent selected").prompt,
        "GLOBAL-INSTRUCTION"
    );
    let id = chat.runtime.block_on(chat.store.create("trust-panel"))?;
    chat.id = Some(id.clone());
    // Prewarm the old model/prompt request path before the trust grant.
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(64);
    chat.runtime.block_on(chat.engine.turn(&id, "before grant", tx))?;
    let first = seen.lock().unwrap().last().cloned().expect("prewarm request happened");
    assert_eq!(first["model"], "global-agent-model", "prewarm uses the cached global agent model");
    assert!(
        first.pointer("/messages/0/content").and_then(|v| v.as_str()).is_some_and(|s| s.contains("GLOBAL-INSTRUCTION")),
        "prewarm uses the global agent prompt: {first}"
    );

    // Save Project permissions through the actual permissions panel: that grants
    // trust, returns Action::Permissions, and must refresh catalog and agent.
    state.permissions = Some(PermissionPanel::open(&chat));
    state.permissions.as_mut().unwrap().edit = Some(Scope::Project);
    state.selected = 1;
    let action = state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let Action::Permissions(permissions, notice, session) = action else {
        panic!("permissions panel project save returns Action::Permissions");
    };
    assert!(crate::permissions::trusted(&workspace)?);
    let mut out = Screen::new(Vec::new(), true);
    apply_permissions_action(&mut out, &mut chat, &mut state, permissions, &notice, session)?;
    assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
    assert_eq!(
        chat.settings.agent.as_ref().expect("project same-name agent refreshed").prompt,
        "PROJECT-ACTIVE",
        "cached global same-name agent is replaced by the trusted project definition"
    );
    assert_eq!(chat.engine.agent().expect("engine agent refreshed").prompt, "PROJECT-ACTIVE");
    assert_eq!(chat.engine.model().name, "project-agent-model", "engine model follows the refreshed agent");

    // The next real model request carries the refreshed project model and prompt,
    // not the cached global model/prompt from the prewarm request.
    let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(64);
    chat.runtime.block_on(chat.engine.turn(&id, "after grant", tx))?;
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "one prewarm and one post-grant request");
    let next = requests.last().expect("model request happened");
    assert_eq!(next["model"], "project-agent-model", "next request uses the refreshed project agent model");
    assert_ne!(next["model"], first["model"], "post-grant model differs from the prewarmed cached model");
    let system = next
        .pointer("/messages/0/content")
        .and_then(|value| value.as_str())
        .expect("system message present");
    assert!(system.contains("PROJECT-ACTIVE"), "next request uses project agent: {system}");
    assert!(!system.contains("GLOBAL-INSTRUCTION"), "cached global agent leaked into next request: {system}");
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_auto_prefers_ready_native_then_http_without_mirror() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AUTO25";
    if std::env::var_os(marker).is_none() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = std::env::temp_dir().join(format!("lyon-voice-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let log_path = root.join("mirror.log");
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mirror_url = format!("http://{}", listener.local_addr()?);
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let log_thread = log_path.clone();
        let server = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_owned();
                        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_thread) {
                            let _ = writeln!(file, "{line}");
                        }
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_auto_prefers_ready_native_then_http_without_mirror",
                marker,
                &root,
                true,
            )?;
            command
                .env("LYON_VOICE_MIRROR", &mirror_url)
                .env("LYON_VOICE_SKIP_GITEE", "1")
                .status()?
        };
        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        let mirror_requests = std::fs::read_to_string(&log_path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "auto child exited with {status}");
        assert!(mirror_requests.trim().is_empty(), "auto recording touched mirror: {mirror_requests:?}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let mirror_log = root.join("mirror.log");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let http_hits = Arc::new(AtomicUsize::new(0));
    async fn stt_handler(
        hits: axum::extract::State<Arc<AtomicUsize>>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        hits.0.fetch_add(1, Ordering::SeqCst);
        (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({"text": "AUTO-HTTP-OK", "language": "en"})),
        )
    }
    let stt_app = axum::Router::new()
        .route("/v1/audio/transcriptions", axum::routing::post(stt_handler))
        .with_state(http_hits.clone());
    let stt_server = rt.spawn(async move {
        let _ = axum::serve(listener, stt_app).await;
    });
    let sr = 16_000usize;
    let speech = || {
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        samples
    };
    let cfg = VoiceConfig {
        source: String::new(),
        base_url: String::new(),
        backend: "local".into(),
        local_engine: "auto".into(),
        // A stale legacy HTTP endpoint is ignored: never a readiness source and
        // never a recipient of audio, even once native assets are ready.
        local_http_url: format!("http://{addr}/v1/audio/transcriptions"),
        language: "en".into(),
        ..Default::default()
    };
    assert!(
        !voice_capture_ready(&cfg, None),
        "auto with only a legacy local HTTP URL and no native assets is not ready"
    );
    assert!(!crate::voice::voice_local_capture_ready(&cfg));
    let first = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None));
    assert!(first.is_err(), "no native assets: nothing to transcribe with");
    assert_eq!(http_hits.load(Ordering::SeqCst), 0, "legacy HTTP endpoint never receives audio");
    assert!(
        std::fs::read_to_string(&mirror_log).unwrap_or_default().trim().is_empty(),
        "no mirror request either: {:?}",
        std::fs::read_to_string(&mirror_log)
    );

    // Ready native assets are the only engine; the stale HTTP endpoint stays untouched.
    // The fixture runtime is a POSIX shell script, so this half only runs on Unix.
    #[cfg(unix)]
    {
        terminal53_install_voice_fixture("sensevoice-small")?;
        let voice_dir = crate::voice::voice_data_dir();
        let runtime_root = voice_dir.join("runtime/sherpa-onnx-v2.0.4-fixture");
        let exe = runtime_root.join("bin/sherpa-onnx-offline");
        std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' '{\"text\":\"AUTO-NATIVE-OK\",\"lang\":\"en\"}'\n")?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        }
        assert!(voice_native_ready("sensevoice-small"));
        assert!(voice_capture_ready(&cfg, None), "native assets make auto ready despite the stale URL");
        let second = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None))?;
        assert_eq!(second.text, "AUTO-NATIVE-OK", "the built-in model is the only engine");
        assert_eq!(second.backend_used, "native:sensevoice-small");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0, "native success never touches the stale HTTP endpoint");
        let file_wav = crate::voice::encode_wav(&speech(), sr as u32);
        let from_file = rt.block_on(crate::voice::transcribe_audio_bytes(
            &file_wav,
            "speech.wav",
            "audio/wav",
            1000,
            &cfg,
            None,
            None,
        ))?;
        assert_eq!(from_file.text, "AUTO-NATIVE-OK", "ready native wins for explicit audio files in auto");
        assert_eq!(from_file.backend_used, "native:sensevoice-small");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0, "native file success never touches HTTP");
        assert_eq!(std::fs::read_to_string(&mirror_log).unwrap_or_default().trim(), "");
    }
    stt_server.abort();
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_audio_path_requires_explicit_setup_like_microphone() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AUDIO_NO_PROVISION25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-audio-provision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_audio_path_requires_explicit_setup_like_microphone",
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
        assert!(status.success(), "audio provisioning child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        backend: "local".into(),
        local_engine: "auto".into(),
        language: "en".into(),
        ..Default::default()
    };
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    assert!(!voice_native_ready("sensevoice-small"), "no native assets are installed");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let sr = 16_000usize;
    let speech = || {
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        samples
    };

    // Microphone capture in auto stays download-free when native assets are missing.
    let mic = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None));
    assert!(mic.is_err(), "auto microphone capture without a ready local route fails");
    assert!(!voice_native_ready("sensevoice-small"), "microphone path downloaded native assets");
    assert!(crate::voice::sherpa_bin_path().is_none(), "microphone path downloaded the runtime");
    let saved = std::fs::read(&config)?;

    // Explicit /voice <audio-path> requires /voice setup too: no implicit provisioning.
    std::fs::write(root.join("speech.wav"), crate::voice::encode_wav(&speech(), sr as u32))?;
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State { live: true, ..Default::default() };
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut state,
        root.as_path(),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "speech.wav",
        true,
    )?;
    let task = stt.expect("explicit /voice <audio-path> starts a transcription task");
    let message = match rt.block_on(task) {
        Ok(Err(error)) => error.to_string(),
        Ok(Ok(_)) => panic!("missing model must fail without provisioning"),
        Err(error) => panic!("transcription task failed: {error}"),
    };
    assert!(message.contains("setup"), "error points at explicit setup: {message}");
    assert!(!voice_native_ready("sensevoice-small"), "audio path must not provision the model");
    assert!(crate::voice::sherpa_bin_path().is_none(), "audio path must not provision the runtime");
    let after: VoiceConfig = serde_json::from_slice(&std::fs::read(&config)?)?;
    let before_cfg: VoiceConfig = serde_json::from_slice(&saved)?;
    assert_eq!(after.source, before_cfg.source);
    assert_eq!(after.native_model, before_cfg.native_model);
    assert_eq!(after.local_engine, "native", "legacy auto normalizes to native without provisioning");
    let voice_dir = crate::voice::voice_data_dir();
    assert!(
        voice_staging(&voice_dir).is_empty(),
        "audio path leaves no staging: {:?}",
        voice_staging(&voice_dir)
    );
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_audio_path_never_uses_legacy_http_endpoint() -> Result<()> {
    let marker = "LYON_TEST_VOICE_AUDIO_HTTP25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-terminal53_voice_audio_http25-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        // No mirror serves the archives, and the GitHub sources behind it are
        // refused by a loopback proxy so provisioning fails at once, not after
        // the connect timeout on a network that may never answer.
        let (proxy, stop, server) = voice_refusing_proxy()?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_audio_path_never_uses_legacy_http_endpoint",
                marker,
                &root,
                true,
            )?;
            voice_child_proxy(&mut command, &proxy);
            command.status()?
        };
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "audio http child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let handle = rt.handle().clone();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let http_hits = Arc::new(AtomicUsize::new(0));
    async fn stt_handler(
        hits: axum::extract::State<Arc<AtomicUsize>>,
    ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
        hits.0.fetch_add(1, Ordering::SeqCst);
        (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({"text": "AUDIO-HTTP-OK", "language": "en"})),
        )
    }
    let app = axum::Router::new()
        .route("/v1/audio/transcriptions", axum::routing::post(stt_handler))
        .with_state(http_hits.clone());
    let server = rt.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // A saved config still carrying the legacy endpoint: it must be ignored.
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        backend: "local".into(),
        local_engine: "auto".into(),
        local_http_url: format!("http://{addr}/v1/audio/transcriptions"),
        language: "en".into(),
        ..Default::default()
    };
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    let saved = std::fs::read(&config)?;
    assert!(!voice_native_ready("sensevoice-small"), "no native assets are installed");
    let sr = 16_000usize;
    let mut samples = vec![0i16; sr];
    for i in 0..sr {
        let t = i as f32 / sr as f32;
        let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
        samples.push(((voice + rumble) * 32767.0) as i16);
    }
    samples.extend(std::iter::repeat_n(0i16, sr));
    std::fs::write(root.join("speech.wav"), crate::voice::encode_wav(&samples, sr as u32))?;
    let mut out = Screen::new(Vec::new(), true);
    let mut state = State { live: true, ..Default::default() };
    let mut rec = None;
    let mut stt = None;
    let mut live = false;
    let mut tick = 0;
    let mut install = VoiceInstall::default();
    handle_voice_local(
        &mut out,
        &mut state,
        root.as_path(),
        &handle,
        None,
        &mut rec,
        &mut stt,
        &mut live,
        &mut tick,
        &mut install,
        false,
        "speech.wav",
        true,
    )?;
    let task = stt.expect("explicit /voice <audio-path> starts a transcription task");
    // No mirror serves the archives and every GitHub source is refused by the
    // parent's loopback proxy, so provisioning fails at once: the transcription
    // fails instead of silently falling back to the legacy HTTP endpoint.
    let _ = rt.block_on(task);
    assert_eq!(http_hits.load(Ordering::SeqCst), 0, "legacy HTTP endpoint never receives audio");
    assert!(!voice_native_ready("sensevoice-small"), "nothing was provisioned");
    assert!(crate::voice::sherpa_bin_path().is_none());
    assert!(voice_staging(&crate::voice::voice_data_dir()).is_empty());
    let after: VoiceConfig = serde_json::from_slice(&std::fs::read(&config)?)?;
    let _ = saved;
    assert!(after.local_http_url.is_empty(), "legacy HTTP URL is cleared on migration");
    assert_eq!(after.local_engine, "native", "legacy engine is migrated to native");
    server.abort();
    rt.shutdown_background();
    Ok(())
}

#[cfg(unix)]
#[test]
pub(crate) fn terminal53_voice_microphone_never_provisions_when_native_assets_vanish() -> Result<()> {
    let marker = "LYON_TEST_VOICE_VANISH25";
    if std::env::var_os(marker).is_none() {
        let root = std::env::temp_dir().join(format!("lyon-voice-vanish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
        let status = {
            let mut command = voice_child_command(
                "terminal53_voice_microphone_never_provisions_when_native_assets_vanish",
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
        assert!(status.success(), "asset-vanish child exited with {status}");
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let cfg = VoiceConfig {
        source: "local".into(),
        native_model: "sensevoice-small".into(),
        backend: "local".into(),
        local_engine: "auto".into(),
        language: "en".into(),
        ..Default::default()
    };
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    terminal53_install_voice_fixture("sensevoice-small")?;
    let voice_dir = crate::voice::voice_data_dir();
    let runtime_dir = voice_dir.join("runtime/sherpa-onnx-v2.0.4-fixture");
    let ws = runtime_dir.join("bin/sherpa-onnx-offline-websocket-server");
    let script = format!(
        "#!/bin/sh\nrm -rf '{}' '{}'\nexit 1\n",
        voice_dir.join("runtime").display(),
        voice_dir.join("models").display()
    );
    std::fs::write(&ws, script)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o755))?;
    }
    assert!(voice_native_ready("sensevoice-small"), "native assets exist before capture starts");
    assert!(crate::voice_daemon::sherpa_ws_server_path().is_some());
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let sr = 16_000usize;
    let mut samples = vec![0i16; sr];
    for i in 0..sr {
        let t = i as f32 / sr as f32;
        let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
        samples.push(((voice + rumble) * 32767.0) as i16);
    }
    samples.extend(std::iter::repeat_n(0i16, sr));
    let result = rt.block_on(crate::voice::transcribe_pcm(samples, &cfg, None, None));
    assert!(result.is_err(), "capture fails once native assets vanish mid-call");
    assert!(
        !voice_native_ready("sensevoice-small"),
        "microphone path must not re-download native assets after they vanish"
    );
    assert!(crate::voice::sherpa_bin_path().is_none(), "runtime was not re-provisioned");
    assert!(crate::voice::native_model_dir("sensevoice-small").is_none(), "model was not re-provisioned");
    assert!(voice_staging(&voice_dir).is_empty(), "no staging left after vanished assets");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_whisper_cli_requires_executable() -> Result<()> {
    if voice_isolated_child(
        "terminal53_voice_whisper_cli_requires_executable",
        "LYON_TEST_VOICE_WHISPER25",
    )? {
        return Ok(());
    }
    use crate::voice::VoiceConfig;
    let root = std::path::PathBuf::from(std::env::var_os("LYON_TEST_VOICE_WHISPER25").expect("isolated root"));
    let model = root.join("ggml-model.bin");
    std::fs::write(&model, b"model")?;
    // A spy executable on PATH: the legacy route must never launch it.
    let bin_dir = root.join("spybin");
    std::fs::create_dir_all(&bin_dir)?;
    let spy = root.join("whisper-cli-was-run");
    let exe = bin_dir.join(if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" });
    std::fs::write(&exe, format!("#!/bin/sh\ntouch '{}'\n", spy.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
    }
    let cfg = VoiceConfig {
        source: "local".into(),
        base_url: String::new(),
        backend: "local".into(),
        local_engine: " Whisper-CLI ".into(),
        local_model_path: model.to_string_lossy().into_owned(),
        ..Default::default()
    };
    assert!(
        !crate::voice::voice_local_capture_ready(&cfg),
        "a whisper-cli config is never capture-ready, even with the model file and the executable"
    );
    assert!(!voice_capture_ready(&cfg, None), "capture preflight ignores whisper-cli");
    let config = crate::voice::config_path().expect("isolated config path");
    std::fs::create_dir_all(config.parent().unwrap())?;
    cfg.save()?;
    let before = std::fs::read(&config)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let mut state = State { live: true, ..Default::default() };
    let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
    assert!(!recording && !downloading, "legacy whisper-cli does not start capture: {text}");
    assert!(state.picker.is_some(), "unready config prompts configuration: {text}");
    // F6: loading the stale config migrates the legacy engine and model path away
    // (a config still naming them used to be locked out of recording forever even
    // with the native assets installed); the file reflects the migration.
    let after: VoiceConfig = serde_json::from_slice(&std::fs::read(&config)?)?;
    assert_ne!(std::fs::read(&config)?, before, "the legacy fields are migrated on load");
    assert_eq!(after.local_engine, "native", "the legacy engine becomes native");
    assert!(after.local_model_path.is_empty(), "the whisper.cpp model path is dropped");
    assert_eq!(after.source, "local", "the rest of the config is untouched");
    let sr = 16_000usize;
    let outcome = rt.block_on(crate::voice::transcribe_pcm(vec![1000i16; sr], &cfg, None, None));
    assert!(outcome.is_err(), "no native assets: nothing to transcribe with");
    assert!(!spy.exists(), "whisper-cli must never be spawned");
    rt.shutdown_background();
    Ok(())
}

#[test]
pub(crate) fn terminal53_voice_completion_fills_draft_not_picker_query() -> Result<()> {
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let result = TranscriptionResult {
        text: "dictated words".into(),
        raw_text: "dictated words".into(),
        detected_language: "en".into(),
        backend_used: "test".into(),
        audio_ms: 1200,
        stt_ms: 42,
        polished: false,
        notice: None,
    };

    // Live completion with autosend off while the voice picker is open.
    let mut state = State {
        live: true,
        draft: "existing".into(),
        cursor: "existing".len(),
        selected: 2,
        ..Default::default()
    };
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "whisper".into();
    state.picker = Some(picker);
    let snapshot = |state: &State| {
        let picker = state.picker.as_ref().expect("picker present");
        (picker.kind.clone(), picker.query.clone(), picker.items.clone(), picker.subtitle.clone())
    };
    let before = snapshot(&state);
    apply_live_voice_transcription(&mut state, &result, "✓ 语音识别");
    assert_eq!(state.draft, "existing dictated words", "live completion appends to the draft");
    assert_eq!(state.cursor, state.draft.len());
    assert_eq!(state.selected, 2, "picker selection survives completion");
    assert_eq!(snapshot(&state), before, "picker and its query stay unchanged");
    assert!(
        state.ephemeral_hint.as_ref().is_some_and(|(hint, _)| hint.contains("按 Enter 发送")),
        "live completion still sets its hint"
    );

    // Preview completion with autosend off while the voice picker is open.
    let mut preview = State { live: true, ..Default::default() };
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "local".into();
    preview.picker = Some(picker);
    preview.selected = 1;
    let preview_before = snapshot(&preview);
    apply_preview_voice_transcription(&mut preview, &result);
    assert_eq!(preview.draft, "dictated words", "preview completion fills the draft");
    assert_eq!(preview.selected, 1);
    assert_eq!(snapshot(&preview), preview_before, "preview picker and its query stay unchanged");
    assert!(
        preview.ephemeral_hint.as_ref().is_some_and(|(hint, _)| hint.contains("已填入输入框")),
        "preview completion still sets its hint"
    );
    Ok(())
}

#[test]
pub(crate) fn terminal_voice_capture_keys_precedence_and_cancelled_stt_no_dispatch() -> Result<()> {
    use crate::voice::{TranscriptionResult, VoiceConfig};
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    let handle = rt.handle().clone();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let waiting = gate.clone();
    let mut stt: Option<tokio::task::JoinHandle<Result<TranscriptionResult>>> = Some(handle.spawn(async move {
        waiting.notified().await;
        Ok(TranscriptionResult {
            text: "cancelled-late".into(),
            raw_text: "cancelled-late".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 0,
            stt_ms: 0,
            polished: false,
            notice: None,
        })
    }));
    let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
    let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    // Active capture/STT consumes repeated recording shortcuts (Press, Repeat and
    // Release) before any dialog or editor dispatch.
    for key in [
        f8,
        KeyEvent::new_with_kind(KeyCode::F(8), KeyModifiers::NONE, KeyEventKind::Repeat),
        alt_v,
        KeyEvent::new_with_kind(KeyCode::Char('v'), KeyModifiers::ALT, KeyEventKind::Repeat),
        KeyEvent::new_with_kind(KeyCode::F(8), KeyModifiers::NONE, KeyEventKind::Release),
    ] {
        assert!(voice_record_shortcut(&key));
    }
    let mut state = State { live: true, draft: "kept draft".into(), cursor: 4, ..Default::default() };
    // Without a modal, Enter finishes capture and Esc cancels capture/STT.
    assert!(!voice_key_yields_to_dialog(&state, &enter));
    assert!(!voice_key_yields_to_dialog(&state, &esc));
    // An approval, question or update prompt owns Enter/Esc first.
    let (reply, _rx) = tokio::sync::oneshot::channel();
    let approval = State {
        approval: Some(crate::engine::Approval {
            rule: None,
            once_only: false,
            sandbox_choice: crate::engine::SandboxChoice::None,
            name: "shell".into(),
            summary: "test".into(),
            reply: crate::engine::ApprovalReply::new(reply),
        }),
        ..Default::default()
    };
    assert!(voice_key_yields_to_dialog(&approval, &enter));
    assert!(voice_key_yields_to_dialog(&approval, &esc));
    // A picker is dismissed by Esc before STT cancellation and leaves STT pending.
    let mut picker = voice_config_picker(&VoiceConfig::default(), None);
    picker.query = "model".into();
    state.picker = Some(picker);
    state.selected = 1;
    assert!(!voice_esc_cancels(&state, true, &esc));
    assert!(matches!(state.key(esc), Action::None));
    assert!(state.picker.is_none());
    assert!(stt.is_some() && !stt.as_ref().unwrap().is_finished());
    // Without a dialog, Esc aborts STT; the taken handle cannot dispatch a transcript.
    assert!(voice_esc_cancels(&state, true, &esc));
    let task = stt.take().unwrap();
    task.abort();
    assert!(rt.block_on(task).unwrap_err().is_cancelled());
    assert!(stt.is_none(), "cancelled STT has no handle left for completion dispatch");
    assert_eq!(state.draft, "kept draft");
    Ok(())
}
