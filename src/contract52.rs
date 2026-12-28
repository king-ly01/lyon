use serde_json::json;

#[test]
fn preview_and_short_output() {
    for text in ["token count", "cookie policy", "password reset instructions", "authorization flow", "密码修改页面"] {
        assert_eq!(crate::progress::prose_line(text, None), text);
    }
    for text in ["cookie: session=value", "password: value", "password value", "token count: secret", "authorization: Bearer value", "密码：value"] {
        assert!(crate::progress::prose_line(text, None).is_empty());
    }
}

#[test]
fn short_secrets() {
    let root = std::env::temp_dir().join(format!("lyon-52-test-{}",std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let store = crate::store::Store::open(&root.join("test.db")).unwrap();
    for size in [0, 16330, 16384] {
        let raw = format!("password=canary52 {}", "a".repeat(size));
        let result = store.summarize_output("test", &raw);
        assert!(!result.contains("canary52"));
    }
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os="linux")]
#[test]
fn privacy_and_proxy() {
    let run = |root:&std::path::Path, mode:&str| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "contract52::isolated_child"])
            .env_clear().env("HOME",root).env("PATH",root).env("LYON_52_CASE",mode)
            .env("LYON_LOG_FILE",root.join("lyon.jsonl")).env("DISPLAY",":7")
            .env("XDG_CONFIG_HOME",root).output().unwrap()
    };
    let root = std::env::temp_dir().join(format!("lyon-52-child-{}",std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let log=root.join("lyon.jsonl");let victim=root.join("victim");
    std::fs::write(&victim,"unchanged").unwrap();
    std::os::unix::fs::symlink(&victim,&log).unwrap();
    assert!(run(&root,"log").status.success());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(),"unchanged");
    std::fs::remove_file(&log).unwrap();
    assert!(run(&root,"log").status.success());
    let raw=std::fs::read_to_string(&log).unwrap();
    assert!(raw.contains("fixture52") && !raw.contains("canary52"));
    let script=root.join("gsettings");
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(&script,"#!/bin/sh\ncase $3 in mode) echo manual;; host) echo 2001:db8::52;; port) echo 1080;; esac\n").unwrap();
    std::fs::set_permissions(&script,std::fs::Permissions::from_mode(0o700)).unwrap();
    let out=run(&root,"ipv6");assert!(out.status.success(),"{:?}",out);
    std::fs::write(&script,"#!/bin/sh\nexec /bin/sleep 3\n").unwrap();
    let start=std::time::Instant::now();assert!(run(&root,"blocked").status.success());
    assert!(start.elapsed()<std::time::Duration::from_secs(1));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn isolated_child(){
    match std::env::var("LYON_52_CASE").as_deref(){
        Ok("log")=>crate::log::info("fixture52",json!({"authorization":"canary52","detail":["password=canary52"]})),
        Ok("ipv6")=>assert_eq!(crate::platform::system_proxy_url().as_deref(),Some("http://[2001:db8::52]:1080")),
        Ok("blocked")=>assert!(crate::platform::system_proxy_url().is_none()),
        _=>(),
    }
}

#[test]
fn profile_rollback() {
    let root = std::env::temp_dir().join(format!("profile52-{}",std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "contract52::rollback_child"]).env_clear()
        .env("LYON_TEST_REJECT_PROFILE52","1").env("HOME",&root).env("USERPROFILE",&root)
        .env("APPDATA",&root).env("XDG_CONFIG_HOME",&root).output().unwrap();
    assert!(child.status.success(),"{child:?}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn rollback_child() {
    if std::env::var_os("LYON_TEST_REJECT_PROFILE52").is_none(){return;}
    let preset=crate::profiles::PROVIDERS.iter().find(|p| p.id=="custom").unwrap();
    let err=crate::profiles::prepare(preset,"http://127.0.0.1:1/v1","key52-test").unwrap().save("fixture").err().unwrap();
    assert!(err.to_string().contains("injected profile write failure"));
    let config=crate::profiles::config_path().unwrap();
    assert!(!config.exists());
    for entry in std::fs::read_dir(config.parent().unwrap()).unwrap().flatten(){
        if entry.path().is_dir(){assert_eq!(std::fs::read_dir(entry.path()).unwrap().count(),0)}
    }
}
