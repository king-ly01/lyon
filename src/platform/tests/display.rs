use super::*;

#[test]
fn verbatim_prefixes_are_not_shown() {
    assert_eq!(plain(r"\\?\UNC\server\share\dir"), r"\\server\share\dir");
    assert_eq!(plain(r"\\?\C:\Users\x"), r"C:\Users\x");
    assert_eq!(plain("/home/me"), "/home/me");
    assert_eq!(plain(r"\\?\"), r"\\?\", "a prefix alone stays");
    assert_eq!(plain(""), "");
    assert_eq!(plain(r"\\server\share\dir"), r"\\server\share\dir");
}

#[test]
fn paths_display_the_same_way_on_every_platform() {
    assert_eq!(
        display_path(Path::new(r"\\?\UNC\server\share\dir")),
        r"\\server\share\dir"
    );
    assert_eq!(display_path(Path::new(r"\\?\C:\Users\x")), r"C:\Users\x");
    assert_eq!(display_path(Path::new("/home/me")), "/home/me");
    assert_eq!(display_path(Path::new("")), "");
}

#[test]
fn windows_proxy_server_parses_plain_and_protocol_forms() {
    assert_eq!(
        parse_windows_proxy_server("127.0.0.1:7890").as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(
        parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
        Some("http://127.0.0.1:7891")
    );
    assert_eq!(
        parse_windows_proxy_server("socks=127.0.0.1:1080").as_deref(),
        Some("socks5h://127.0.0.1:1080")
    );
    assert_eq!(parse_windows_proxy_server(""), None);
    assert_eq!(
        parse_macos_scutil_proxy(
            "<dictionary> {\n  HTTPSEnable : 1\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 7890\n}\n"
        )
        .as_deref(),
        Some("http://127.0.0.1:7890")
    );
}

#[cfg(unix)]
#[test]
fn home_anchor_allows_system_prefix_link_but_no_descendant_links() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let base = std::env::temp_dir().join(format!("lyon-anchor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let data = base.join("data/home");
    let linked = base.join("home-link");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&base).unwrap();
    // Host umask may be 0002 (group-writable); pin fixture dirs to 0700.
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(base.join("data"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink(base.join("data/home"), &linked).unwrap();
    let target = linked.join(".config/lyon-rust/settings.json");
    let (anchor, parts) = trusted_anchor_with_candidates(&target, vec![linked.clone()]).unwrap();
    assert_eq!(parts, vec![".config", "lyon-rust", "settings.json"]);
    // Missing suffix is created below the pinned anchor.
    let dir = descend(anchor, &parts[..2], true).unwrap();
    assert!(dir.file.metadata().unwrap().is_dir());
    // A descendant symlink is still refused.
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let cfg = linked.join(".config/lyon-rust");
    std::fs::remove_dir_all(&cfg).unwrap();
    symlink(&outside, &cfg).unwrap();
    let (anchor2, parts2) = trusted_anchor_with_candidates(&target, vec![linked.clone()]).unwrap();
    assert!(descend(anchor2, &parts2[..2], false).is_err());
    // Writable anchor target is rejected.
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(trusted_anchor_with_candidates(&target, vec![linked.clone()]).is_err());
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Symlink loop and missing anchor are not trusted.
    let loop_root = base.join("loop");
    symlink(&loop_root, &loop_root).unwrap();
    assert!(trusted_anchor_with_candidates(&loop_root.join("x"), vec![loop_root.clone()]).is_err());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn windows_proxy_policy_routes_bypasses_and_rejects_malformed() {
    let policy = windows_proxy_policy(
        true,
        Some("http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:1080"),
        Some(
            "<local>;*.internal;EXAMPLE.com;example.org:8080;[2001:db8::1];10.0.0.5;.corp.example;bad:port",
        ),
    )
    .unwrap();
    assert_eq!(
        policy.proxy_for("http", "example.net", Some(80)),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(
        policy.proxy_for("https", "example.net", Some(443)),
        Some("http://127.0.0.1:7891")
    );
    assert_eq!(policy.proxy_for("http", "example.net", None), Some("http://127.0.0.1:7890"));
    assert_eq!(policy.proxy_for("http", "api.internal", Some(80)), None);
    assert_eq!(policy.proxy_for("https", "SUB.EXAMPLE.COM", Some(443)), None);
    assert_eq!(policy.proxy_for("http", "example.org", Some(8080)), None);
    assert_eq!(
        policy.proxy_for("http", "example.org", Some(80)),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(policy.proxy_for("https", "[2001:db8::1]", Some(443)), None);
    assert_eq!(policy.proxy_for("https", "10.0.0.5", Some(443)), None);
    assert_eq!(policy.proxy_for("https", "db.corp.example", Some(443)), None);
    assert_eq!(policy.proxy_for("http", "intranet", Some(80)), None);
    assert_eq!(policy.proxy_for("http", "localhost", Some(80)), None);
    assert_eq!(policy.proxy_for("http", "127.0.0.1", Some(80)), None);

    let socks = windows_proxy_policy(true, Some("socks=127.0.0.1:1080"), None).unwrap();
    assert_eq!(
        socks.proxy_for("http", "example.net", Some(80)),
        Some("socks5h://127.0.0.1:1080")
    );
    assert_eq!(
        socks.proxy_for("https", "example.net", Some(443)),
        Some("socks5h://127.0.0.1:1080")
    );
    let plain = windows_proxy_policy(true, Some("127.0.0.1:7890"), None).unwrap();
    assert_eq!(
        plain.proxy_for("https", "example.net", Some(443)),
        Some("http://127.0.0.1:7890")
    );
    let http_only =
        windows_proxy_policy(true, Some("http=127.0.0.1:7890"), None).unwrap();
    assert_eq!(http_only.proxy_for("https", "example.net", Some(443)), None);
    assert_eq!(
        http_only.proxy_for("http", "example.net", Some(80)),
        Some("http://127.0.0.1:7890")
    );

    let bypassed = http_only.with_bypass("internal.example, 10.1.2.3;[2001:db8::2]");
    assert_eq!(bypassed.proxy_for("http", "internal.example", Some(80)), None);
    assert_eq!(bypassed.proxy_for("http", "10.1.2.3", Some(80)), None);
    assert_eq!(bypassed.proxy_for("http", "[2001:db8::2]", Some(80)), None);
    assert_eq!(
        bypassed.proxy_for("http", "public.example", Some(80)),
        Some("http://127.0.0.1:7890")
    );

    for malformed in [
        "",
        " ",
        "http=",
        "http= bad value",
        "socks5h://",
        "http=127.0.0.1:99999",
        "ftp=127.0.0.1:21",
    ] {
        assert!(
            windows_proxy_policy(true, Some(malformed), None).is_none(),
            "{malformed:?}"
        );
    }
    assert!(windows_proxy_policy(false, Some("127.0.0.1:7890"), None).is_none());
    assert!(windows_proxy_policy(true, None, None).is_none());
    assert!(
        windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("bad\0override")).is_none()
    );
    assert!(proxy_env_set(|name| name == "HTTPS_PROXY"));
    assert!(proxy_env_set(|name| name == "all_proxy"));
    assert!(!proxy_env_set(|name| name == "NO_PROXY"));
}

async fn read_http_head(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).await.unwrap();
        if read == 0 {
            break;
        }
        bytes.push(byte[0]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn test_policy(http: Option<&str>, https: Option<&str>, socks: Option<&str>) -> ProxyPolicy {
    ProxyPolicy {
        http: http.map(str::to_owned),
        https: https.map(str::to_owned),
        socks: socks.map(str::to_owned),
        bypass: Vec::new(),
    }
}

#[tokio::test]
async fn http_proxy_fixture_handles_redirects() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_head(&mut stream).await;
            let response = if request.starts_with("GET http://example.invalid/start ") {
                "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone"
            };
            tx.send(request).unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let policy = test_policy(Some(&format!("http://{addr}")), None, None);
    let client = reqwest::Client::builder()
        .proxy(policy.into_reqwest_proxy())
        .build()
        .unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get("http://example.invalid/start").send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.text().await.unwrap(), "done");
    let first = rx.recv().await.unwrap();
    let second = rx.recv().await.unwrap();
    assert!(
        first.starts_with("GET http://example.invalid/start HTTP/1.1"),
        "{first}"
    );
    assert!(
        second.starts_with("GET http://example.invalid/final HTTP/1.1"),
        "{second}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn bypassed_destination_connects_directly_without_proxy_hit() {
    use tokio::io::AsyncWriteExt;
    let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct_addr = direct.local_addr().unwrap();
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = direct.accept().await.unwrap();
        let request = read_http_head(&mut stream).await;
        assert!(request.starts_with("GET / HTTP/1.1"), "{request}");
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect")
            .await
            .unwrap();
    });
    let policy = test_policy(Some(&format!("http://{proxy_addr}")), None, None)
        .with_bypass("example.invalid");
    let client = reqwest::Client::builder()
        .resolve("example.invalid", direct_addr)
        .proxy(policy.into_reqwest_proxy())
        .build()
        .unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get("http://example.invalid/").send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.text().await.unwrap(), "direct");
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(250),
            proxy.accept()
        )
        .await
        .is_err(),
        "a bypassed destination must not reach the proxy"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn https_proxy_fixture_receives_connect_without_credentials() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_http_head(&mut stream).await;
        tx.send(request).unwrap();
        stream
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    let policy = test_policy(None, Some(&format!("http://{addr}")), None);
    let client = reqwest::Client::builder()
        .proxy(policy.into_reqwest_proxy())
        .build()
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client
            .get("https://example.invalid/private")
            .bearer_auth("top-secret-token")
            .send(),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        request.starts_with("CONNECT example.invalid:443 HTTP/1.1"),
        "{request}"
    );
    assert!(!request.to_ascii_lowercase().contains("authorization"), "{request}");
    assert!(!request.contains("top-secret-token"), "{request}");
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn socks_proxy_fixture_resolves_destination_and_carries_request() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut greeting = [0u8; 2];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting[0], 5);
        let mut methods = vec![0u8; usize::from(greeting[1])];
        stream.read_exact(&mut methods).await.unwrap();
        stream.write_all(&[5, 0]).await.unwrap();
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).await.unwrap();
        assert_eq!(&head[..3], &[5, 1, 0]);
        let host = match head[3] {
            3 => {
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).await.unwrap();
                let mut host = vec![0u8; usize::from(len[0])];
                stream.read_exact(&mut host).await.unwrap();
                String::from_utf8(host).unwrap()
            }
            1 => {
                let mut host = [0u8; 4];
                stream.read_exact(&mut host).await.unwrap();
                std::net::Ipv4Addr::from(host).to_string()
            }
            other => panic!("unexpected SOCKS address type {other}"),
        };
        let mut port = [0u8; 2];
        stream.read_exact(&mut port).await.unwrap();
        let port = u16::from_be_bytes(port);
        stream
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        let request = read_http_head(&mut stream).await;
        assert!(request.starts_with("GET /path HTTP/1.1"), "{request}");
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        tx.send((host, port)).unwrap();
    });
    let policy = test_policy(None, None, Some(&format!("socks5h://{addr}")));
    let client = reqwest::Client::builder()
        .proxy(policy.into_reqwest_proxy())
        .build()
        .unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get("http://example.invalid/path").send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    let (host, port) = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host, "example.invalid");
    assert_eq!(port, 80);
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn desktop_http_only_policy_carries_https_and_windows_stays_protocol_specific() {
    let raw = "HTTPEnable : 1\nHTTPProxy : 127.0.0.1\nHTTPPort : 7890\nHTTPSEnable : 0\n";
    let mac = parse_macos_scutil_proxy_policy(raw).unwrap();
    assert_eq!(mac.http.as_deref(), Some("http://127.0.0.1:7890"));
    assert_eq!(mac.https.as_deref(), Some("http://127.0.0.1:7890"));

    let win = windows_proxy_policy(true, Some("http=127.0.0.1:7890"), None).unwrap();
    assert_eq!(win.http.as_deref(), Some("http://127.0.0.1:7890"));
    assert!(win.https.is_none());
    assert!(win.proxy_for("https", "example.invalid", None).is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn gnome_http_only_fallback_routes_https() {
    let policy = gnome_proxy_policy(
        Some("manual"),
        Some("http://127.0.0.1:7890".into()),
        None,
        None,
    )
    .unwrap();
    assert_eq!(policy.https.as_deref(), Some("http://127.0.0.1:7890"));
    assert!(gnome_proxy_policy(Some("none"), Some("http://127.0.0.1:7890".into()), None, None).is_none());
}

#[test]
fn bypass_compares_ip_literals_and_cidr_numerically() {
    let literal = windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("2001:db8::1")).unwrap();
    assert!(literal.proxy_for("https", "2001:0db8:0:0:0:0:0:1", None).is_none());
    assert!(literal.proxy_for("https", "2001:db8::2", None).is_some());

    let cidr = windows_proxy_policy(
        true,
        Some("127.0.0.1:7890"),
        Some("10.0.0.0/8,2001:db8::/32"),
    )
    .unwrap();
    assert!(cidr.proxy_for("https", "10.2.3.4", None).is_none());
    assert!(cidr.proxy_for("https", "11.2.3.4", None).is_some());
    assert!(cidr.proxy_for("https", "2001:0db8:ffff::1", None).is_none());
    assert!(cidr.proxy_for("https", "2001:db9::1", None).is_some());
}

#[test]
fn bypass_preserves_address_family_for_ipv4_mapped_cidr() {
    let mapped = windows_proxy_policy(
        true,
        Some("127.0.0.1:7890"),
        Some("::ffff:192.0.2.0/120"),
    )
    .unwrap();
    assert!(mapped.proxy_for("https", "::ffff:192.0.2.1", None).is_none());
    assert!(mapped.proxy_for("https", "::ffff:c000:201", None).is_none());
    assert!(mapped.proxy_for("https", "::ffff:192.0.3.1", None).is_some());
    assert!(mapped.proxy_for("https", "192.0.2.1", None).is_some());

    let v4 = windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("192.0.2.0/24")).unwrap();
    assert!(v4.proxy_for("https", "192.0.2.1", None).is_none());
    assert!(v4.proxy_for("https", "::ffff:192.0.2.1", None).is_some());

    let literal = windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("::ffff:192.0.2.1")).unwrap();
    assert!(literal.proxy_for("https", "192.0.2.1", None).is_none());
}

#[tokio::test]
async fn desktop_http_only_https_request_selects_proxy_connect() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_http_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tx.send(request).unwrap();
    });
    let raw = format!("HTTPEnable : 1\nHTTPProxy : 127.0.0.1\nHTTPPort : {}\n", addr.port());
    let policy = parse_macos_scutil_proxy_policy(&raw).unwrap();
    let client = reqwest::Client::builder()
        .proxy(policy.into_reqwest_proxy())
        .build()
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get("https://example.invalid/update").send(),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap();
    assert!(request.starts_with("CONNECT example.invalid:443 HTTP/1.1"), "{request}");
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gnome_http_only_https_request_selects_proxy_connect() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_http_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tx.send(request).unwrap();
    });
    let policy = gnome_proxy_policy(
        Some("manual"),
        Some(format!("http://127.0.0.1:{}", addr.port())),
        None,
        None,
    )
    .unwrap();
    let client = reqwest::Client::builder()
        .proxy(policy.into_reqwest_proxy())
        .build()
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.get("https://example.invalid/update").send(),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap();
    assert!(request.starts_with("CONNECT example.invalid:443 HTTP/1.1"), "{request}");
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

async fn spawn_http_fixture(
    response: &'static str,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let hits_task = hits.clone();
    let logs_task = logs.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            hits_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let head = read_http_head(&mut stream).await;
            logs_task.lock().unwrap().push(head);
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), hits, logs, task)
}

async fn run_proxy_child(
    mode: &str,
    proxy: Option<&str>,
    origin: Option<&str>,
    extra: &[(&str, &str)],
) {
    run_proxy_child_with(mode, proxy, None, origin, extra).await;
}

async fn run_os_proxy_child(
    mode: &str,
    os_policy: &str,
    origin: Option<&str>,
    extra: &[(&str, &str)],
) {
    run_proxy_child_with(mode, None, Some(os_policy), origin, extra).await;
}

async fn run_proxy_child_with(
    mode: &str,
    proxy: Option<&str>,
    os_policy: Option<&str>,
    origin: Option<&str>,
    extra: &[(&str, &str)],
) {
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .arg("--exact")
        .arg("platform::display_tests::proxy_production_child")
        .arg("--nocapture");
    for key in [
        "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
        "http_proxy", "https_proxy", "all_proxy", "no_proxy",
        "AWS_BEARER_TOKEN_BEDROCK", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN", "AWS_REGION", "AWS_DEFAULT_REGION", "LYON_AWS_REGION",
        "LYON_MCP_TOKEN", "LYON_TEST_OS_PROXY_POLICY",
    ] {
        command.env_remove(key);
    }
    command.env("LYON_TEST_PROXY_CHILD", mode);
    if let Some(proxy) = proxy {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            command.env(key, proxy);
        }
    }
    if let Some(os_policy) = os_policy {
        command.env("LYON_TEST_OS_PROXY_POLICY", os_policy);
    }
    if let Some(origin) = origin {
        command.env("LYON_TEST_ORIGIN_URL", origin);
    }
    for (key, value) in extra {
        command.env(key, value);
    }
    let output = command.output().await.unwrap();
    assert!(
        output.status.success(),
        "proxy child {mode} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn proxy_production_child() {
    let Ok(mode) = std::env::var("LYON_TEST_PROXY_CHILD") else { return };
    if let Ok(url) = std::env::var("LYON_TEST_OS_PROXY_POLICY") {
        let policy = ProxyPolicy::from_parts(Some(url), None, None)
            .expect("injected OS proxy URL")
            .desktop_fallback();
        set_injected_os_proxy_policy(Some(policy));
    }
    let origin = std::env::var("LYON_TEST_ORIGIN_URL").ok();
    match mode.as_str() {
        "update_https_proxy" => {
            let client = crate::update::client(true).unwrap();
            assert!(client.get("https://example.invalid/update").send().await.is_err());
        }
        "update_redirect" => {
            let client = crate::update::client(true).unwrap();
            assert!(client.get("http://example.invalid/start").send().await.is_err());
        }
        "model_bearer" | "model_sigv4" => {
            let model = crate::model::Model::configure_with(
                origin.as_deref().unwrap(),
                None,
                "bedrock-test",
                false,
                crate::model::Api::Bedrock,
                crate::model::Options::default(),
            )
            .unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                model.complete(&[serde_json::json!({"role":"user","content":"hi"})], &[], &tx),
            )
            .await;
        }
        "mcp_proxy" => {
            assert!(crate::mcp::http_test_probe("https://example.invalid/mcp", Some("LYON_MCP_TOKEN")).await.is_err());
        }
        "mcp_direct" => {
            let status = crate::mcp::http_test_probe(origin.as_deref().unwrap(), Some("LYON_MCP_TOKEN")).await.unwrap();
            assert_eq!(status, 302);
        }
        "voice_download_proxy" => {
            let client = crate::voice::download_client().unwrap();
            assert!(client.get("https://example.invalid/model.bin").send().await.is_err());
        }
        "voice_transcription_proxy" => {
            let client = crate::voice::transcription_client(None).unwrap();
            assert!(client.get("https://example.invalid/audio").send().await.is_err());
        }
        "voice_active_model_direct" => {
            let model = crate::model::Model::configure_with(
                origin.as_deref().unwrap(),
                None,
                "bedrock-test",
                false,
                crate::model::Api::Bedrock,
                crate::model::Options::default(),
            )
            .unwrap();
            let client = crate::voice::transcription_client(Some(&model)).unwrap();
            let status = client.get(format!("{}/audio", origin.as_deref().unwrap())).send().await.unwrap().status();
            assert_eq!(status, 400);
        }
        other => panic!("unknown proxy child mode {other}"),
    }
}

#[tokio::test]
async fn production_clients_use_proxy_direct_exclusions_and_reject_redirects() {
    let (proxy_url, proxy_hits, proxy_logs, proxy) = spawn_http_fixture(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    for mode in ["update_https_proxy", "mcp_proxy", "voice_download_proxy", "voice_transcription_proxy"] {
        proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
        proxy_logs.lock().unwrap().clear();
        let extra: &[(&str, &str)] = if mode == "mcp_proxy" {
            &[("LYON_MCP_TOKEN", "mcp-secret-value")]
        } else {
            &[]
        };
        run_proxy_child(mode, Some(&proxy_url), None, extra).await;
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "{mode}");
        let logs = proxy_logs.lock().unwrap();
        let head = logs.first().expect("proxy request");
        assert!(head.starts_with("CONNECT example.invalid:443 HTTP/1.1"), "{mode}: {head}");
        assert!(!head.contains("mcp-secret-value"), "{mode}: {head}");
    }
    proxy.abort();

    let (proxy_url, proxy_hits, proxy_logs, proxy) = spawn_http_fixture(
        "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    run_proxy_child("update_redirect", Some(&proxy_url), None, &[]).await;
    assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(proxy_logs.lock().unwrap()[0].starts_with("GET http://example.invalid/start HTTP/1.1"));
    proxy.abort();

    let (origin_url, origin_hits, origin_logs, origin) = spawn_http_fixture(
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (proxy_url, proxy_hits, _, proxy) = spawn_http_fixture(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    run_proxy_child(
        "mcp_direct",
        Some(&proxy_url),
        Some(&origin_url),
        &[("LYON_MCP_TOKEN", "mcp-secret-value")],
    )
    .await;
    assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(origin_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let head = origin_logs.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.contains("authorization: bearer mcp-secret-value"), "{head}");
    proxy.abort();
    origin.abort();

    let (origin_url, origin_hits, origin_logs, origin) = spawn_http_fixture(
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (proxy_url, proxy_hits, _, proxy) = spawn_http_fixture(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    for (mode, extra, needle) in [
        (
            "model_bearer",
            vec![("AWS_BEARER_TOKEN_BEDROCK", "ambient-bearer-secret")],
            "authorization: bearer ambient-bearer-secret".to_owned(),
        ),
        (
            "model_sigv4",
            vec![
                ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
                ("AWS_SECRET_ACCESS_KEY", "sigv4-secret"),
                ("AWS_REGION", "us-east-1"),
            ],
            "authorization: aws4-hmac-sha256 credential=akidexample/".to_owned(),
        ),
    ] {
        origin_hits.store(0, std::sync::atomic::Ordering::SeqCst);
        origin_logs.lock().unwrap().clear();
        proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
        run_proxy_child(mode, Some(&proxy_url), Some(&origin_url), &extra).await;
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "{mode}");
        assert_eq!(origin_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "{mode}");
        let head = origin_logs.lock().unwrap()[0].to_ascii_lowercase();
        assert!(head.contains(&needle), "{mode}: {head}");
    }
    proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
    run_proxy_child(
        "voice_active_model_direct",
        Some(&proxy_url),
        Some(&origin_url),
        &[("AWS_BEARER_TOKEN_BEDROCK", "ambient-bearer-secret")],
    )
    .await;
    assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    proxy.abort();
    origin.abort();
}

#[tokio::test]
async fn production_clients_use_injected_os_policy_without_proxy_env() {
    let (proxy_url, proxy_hits, _, proxy) = spawn_http_fixture(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    for (mode, extra) in [
        ("update_https_proxy", vec![]),
        ("mcp_proxy", vec![("LYON_MCP_TOKEN", "mcp-secret")]),
        ("voice_download_proxy", vec![]),
        ("voice_transcription_proxy", vec![]),
    ] {
        proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
        run_os_proxy_child(mode, &proxy_url, None, &extra).await;
        assert_eq!(
            proxy_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{mode} must reach the OS-policy proxy without proxy env"
        );
    }
    proxy.abort();

    let (proxy_url, proxy_hits, proxy_logs, proxy) = spawn_http_fixture(
        "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    run_os_proxy_child("update_redirect", &proxy_url, None, &[]).await;
    assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(proxy_logs.lock().unwrap()[0].starts_with("GET http://example.invalid/start HTTP/1.1"));
    proxy.abort();
}
