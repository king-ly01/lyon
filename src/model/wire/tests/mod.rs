use super::*;
use crate::model::Model;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

/// R48 §7: a provider diagnostic naming a native vendor key, a SigV4 value or a
/// session token is dropped whatever its wording; an ordinary message survives.
#[test]
fn r48_provider_text_with_a_native_key_shape_is_dropped() {
    let secrets = Secrets::new(Some("sk-fixture-key"));
    let shaped = [
        "invalid key AIzaSyA1234567890abcdefghijklmnopqrstuv",
        "access denied for AKIAIOSFODNN7EXAMPLE",
        "token ABSKabc123def456ghi7890jkl",
        "AWS4-HMAC-SHA256 Credential=AKIA/20260101/us-east-1/bedrock/aws4_request",
        "session x-amz-security-token: IQoJb3JpZ2lu",
    ];
    for text in shaped {
        assert!(credential_shape(text), "{text}");
        assert_eq!(
            error_message(
                &secrets,
                &serde_json::json!({"error": {"message": text}}),
                &["/error/message"]
            ),
            None,
            "{text}"
        );
    }
    let plain = "max_tokens must be at least 1; the model akia-small is unknown";
    assert!(!credential_shape(plain));
    assert_eq!(
        error_message(
            &secrets,
            &serde_json::json!({"error": {"message": plain}}),
            &["/error/message"]
        )
        .as_deref(),
        Some(plain)
    );
    assert!(secrets.reject(&serde_json::json!({"a": ["b"]})).is_ok());
    assert!(Secrets::default().is_empty() && !secrets.is_empty());
}

/// R48 §2: an Azure version is a real calendar date, optionally `-preview`;
/// a region is an AWS region id.
#[test]
fn r48_azure_versions_are_real_dates_and_regions_are_ids() {
    for good in [
        "2024-10-21",
        "2025-03-01-preview",
        "2024-02-29",
        "2000-02-29",
        "1999-12-31",
    ] {
        assert!(valid_api_version(good), "{good}");
    }
    for bad in [
        "2024-13-01",
        "2024-00-10",
        "2024-02-30",
        "2023-02-29",
        "1900-02-29",
        "2024-04-31",
        "2024-10-00",
        "2024-10-21-preview-preview",
        "2024-10-21-preview ",
        "20241021",
        "preview",
        "2024/10/21",
        "1969-12-31",
    ] {
        assert!(!valid_api_version(bad), "{bad:?}");
    }
    for good in [
        "us-east-1",
        "eu-west-2",
        "ap-south-1",
        "cn-north-1",
        "us-gov-west-1",
        "il-central-1",
    ] {
        assert!(valid_region(good), "{good}");
    }
    for bad in [
        "us-east",
        "us_east_1",
        "US-EAST-1",
        "useast1",
        "us-east-1-",
        "u-east-1",
        "x",
    ] {
        assert!(!valid_region(bad), "{bad:?}");
    }
}

/// tri28: a leading BOM split across chunks is stripped exactly like a whole
/// chunk's, and a BOM lookalike is kept byte-for-byte.
#[test]
fn tri28_split_bom_sse_matches_whole_chunk() {
    let mut whole = b"\xEF\xBB\xBF".to_vec();
    whole.extend_from_slice("data: {\"text\":\"中文\"}\r\n\r\n".as_bytes());
    let text = "{\"text\":\"中文\"}";
    let expected = vec![(None, text.to_owned())];
    let mut whole_sse = Sse::default();
    assert_eq!(whole_sse.push(&whole).unwrap(), vec![(None, text.to_owned())]);
    assert_eq!(whole_sse.finish().unwrap(), None);
    for split in 0..=whole.len() {
        let mut sse = Sse::default();
        let mut got = sse.push(&whole[..split]).unwrap();
        got.extend(sse.push(&whole[split..]).unwrap());
        got.extend(sse.finish().unwrap());
        assert_eq!(got, expected, "split at {split}");
    }
    for third in 2..=whole.len() {
        let mut sse = Sse::default();
        let mut got = sse.push(&whole[..2]).unwrap();
        got.extend(sse.push(&whole[2..third]).unwrap());
        got.extend(sse.push(&whole[third..]).unwrap());
        got.extend(sse.finish().unwrap());
        assert_eq!(got, expected, "EF BB | BF split at {third}");
    }
    let mut lookalike = Sse::default();
    assert_eq!(lookalike.push(b"\xEFx").unwrap(), vec![]);
    assert_eq!(
        lookalike.finish().unwrap_err().to_string(),
        "invalid UTF-8 in model stream"
    );
    let mut partial = Sse::default();
    assert_eq!(partial.push(b"\xEF\xBB").unwrap(), vec![]);
    assert_eq!(
        partial.finish().unwrap_err().to_string(),
        "invalid UTF-8 in model stream"
    );
    let mut plain = Ndjson::default();
    assert_eq!(plain.push(b"\"data\"\n").unwrap(), vec![b"\"data\"".to_vec()]);
    assert_eq!(plain.finish(), None);
}

/// tri23: a reverse-proxy segment like `/openai-proxy` is not the `/openai`
/// Azure segment; the proxy prefix and an explicit `v1` survive `root` →
/// `route`, with exactly one `api-version`.
#[test]
fn tri23_azure_proxy_prefix_survives_root_and_route() {
    fn resolved(api: Api, base: &str, model: &str, options: &Options) -> (String, Vec<String>) {
        let root = root(api, base).unwrap();
        let route = route(api, &root, model, options, None).unwrap();
        let versions = route
            .url
            .query_pairs()
            .filter(|(key, _)| key == "api-version")
            .map(|(_, value)| value.into_owned())
            .collect();
        (route.url.path().to_owned(), versions)
    }
    let cases = [
        (Api::AzureResponses, "/openai-proxy/openai/v1", "gpt-5", "/openai-proxy/openai/v1/responses"),
        (Api::AzureResponses, "/openai-proxy/openai/v1/responses", "gpt-5", "/openai-proxy/openai/v1/responses"),
        (Api::AzureResponses, "/openai-proxy", "gpt-5", "/openai-proxy/openai/responses"),
        (
            Api::Azure,
            "/openai-proxy/openai/deployments/old/chat/completions",
            "gpt-4o",
            "/openai-proxy/openai/deployments/gpt-4o/chat/completions",
        ),
    ];
    for (api, base_path, model, expected) in cases {
        let base = format!("https://proxy.example.com{base_path}");
        let default = if api == Api::AzureResponses { "2025-03-01-preview" } else { "2024-10-21" };
        let custom = Options::default().override_version(api, Some("2025-04-01-preview".to_owned())).unwrap();
        for (options, version) in [(Options::default(), default), (custom, "2025-04-01-preview")] {
            let (path, versions) = resolved(api, &base, model, &options);
            assert_eq!(path, expected, "{base_path} {version}");
            assert_eq!(versions, [version], "{base_path}");
        }
    }
    for api in [Api::Azure, Api::AzureResponses] {
        assert!(root(api, "https://proxy.example.com/openai-proxy/openai/v1?api-version=2024-01-01").is_err());
    }
}

/// tri28: an empty chunk between `\r` and `\n` must not split one CRLF into two
/// line breaks, whichever way the rest of the stream is cut.
#[test]
fn tri28_empty_chunk_keeps_crlf_across_pieces() {
    let whole = "data: 中\r\ndata: 文\r\n\r\n".as_bytes();
    let expected = vec![(None, "中\n文".to_owned())];
    let mut whole_sse = Sse::default();
    assert_eq!(whole_sse.push(whole).unwrap(), expected);
    assert_eq!(whole_sse.finish().unwrap(), None);
    for cut in 0..=whole.len() {
        let mut sse = Sse::default();
        let mut got = sse.push(&whole[..cut]).unwrap();
        got.extend(sse.push(b"").unwrap());
        got.extend(sse.push(&whole[cut..]).unwrap());
        got.extend(sse.finish().unwrap());
        assert_eq!(got, expected, "cut at {cut}");
    }
    for cut in 0..=whole.len() {
        for rest in cut..=whole.len() {
            let mut sse = Sse::default();
            let mut got = sse.push(&whole[..cut]).unwrap();
            got.extend(sse.push(b"").unwrap());
            got.extend(sse.push(&whole[cut..rest]).unwrap());
            got.extend(sse.push(&whole[rest..]).unwrap());
            got.extend(sse.finish().unwrap());
            assert_eq!(got, expected, "empty chunk at {cut}, split at {rest}");
        }
    }
}

/// FS-P1-032: a copied Gemini endpoint with either generate method strips the
/// whole `/models/{id}:method` tail so the request route does not 404.
#[test]
fn gemini_root_strips_generate_and_stream_generate_content_routes() {
    let cases = [
        (
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            "https://generativelanguage.googleapis.com/v1beta",
        ),
        (
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent",
            "https://generativelanguage.googleapis.com/v1beta",
        ),
        (
            "https://generativelanguage.googleapis.com/models/gemini-2.5-pro:streamGenerateContent",
            "https://generativelanguage.googleapis.com/v1beta",
        ),
        (
            "https://proxy.example.org/google/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            "https://proxy.example.org/google/v1beta",
        ),
        (
            "https://proxy.example.org/gateway:streamGenerateContent",
            "https://proxy.example.org/gateway:streamGenerateContent/v1beta",
        ),
    ];
    for (base, expected) in cases {
        let actual = root(Api::Gemini, base).unwrap();
        assert_eq!(actual.as_str().trim_end_matches('/'), expected, "{base}");
    }
}

struct TestServer {
    base: String,
    hits: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn new(replies: Vec<(&'static str, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let thread = std::thread::spawn(move || {
            for (content_type, body) in replies {
                let Ok((mut socket, _)) = listener.accept() else { return };
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).is_err() { return; }
                    request.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&request);
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut data = vec![0; length];
                if socket.read_exact(&mut data).is_err() { return; }
                count.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if socket.write_all(head.as_bytes()).is_ok() {
                    let _ = socket.write_all(&body);
                }
            }
        });
        Self { base, hits, thread: Some(thread) }
    }

    fn hits_after_join(mut self) -> usize {
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
        self.hits.load(Ordering::SeqCst)
    }
}

fn test_content_type(api: Api) -> &'static str {
    match api {
        Api::Anthropic | Api::Gemini => SSE,
        Api::Ollama => NDJSON,
        Api::Bedrock => EVENT_STREAM,
        _ => unreachable!(),
    }
}

fn test_model(base: &str, api: Api) -> Model {
    match api {
        Api::Anthropic => Model::configure_with(
            &format!("{base}/v1"),
            Some("sk-ant-fixture".into()),
            "claude-sonnet-4-5",
            true,
            api,
            Options::default(),
        )
        .unwrap(),
        Api::Gemini => Model::configure_with(
            &format!("{base}/v1beta"),
            Some("AIza-fixture-0123456789".into()),
            "gemini-2.5-pro",
            true,
            api,
            Options::default(),
        )
        .unwrap(),
        Api::Ollama => {
            Model::configure_with(base, None, "llama3", true, api, Options::default()).unwrap()
        }
        Api::Bedrock => Model::configure_with(
            base,
            None,
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
            true,
            api,
            Options {
                region: Some("us-east-1".into()),
                auth: Some(AuthMode::Sigv4),
                ..Default::default()
            },
        )
        .unwrap(),
        _ => unreachable!(),
    }
}

async fn test_turn(model: &Model) -> (Result<(Value, Usage)>, String, Vec<(usize, String)>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let result =
        model.complete_with_usage(&[json!({"role": "user", "content": "hi"})], &[], &tx).await;
    let mut text = String::new();
    let mut retries = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Delta(part) => text.push_str(&part),
            Event::Retry { attempt, reason, .. } => retries.push((attempt, reason)),
            _ => (),
        }
    }
    (result, text, retries)
}

fn test_anthropic_stream(text: &str) -> String {
    let event = |name: &str, value: Value| format!("event: {name}\ndata: {value}\n\n");
    [
        event(
            "message_start",
            json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        ),
        event("content_block_stop", json!({"type":"content_block_stop","index":0})),
        event(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        ),
        event("message_stop", json!({"type":"message_stop"})),
    ]
    .concat()
}

fn test_gemini_stream(text: &str) -> String {
    [
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"index":0}]}),
        json!({"candidates":[{"content":{"parts":[]},"finishReason":"STOP","index":0}]}),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .collect()
}

fn test_ollama_stream(text: &str) -> String {
    [
        json!({"message":{"role":"assistant","content":text},"done":false}),
        json!({"done":true,"done_reason":"stop","prompt_eval_count":1,"eval_count":1}),
    ]
    .iter()
    .map(|record| format!("{record}\n"))
    .collect()
}

fn test_crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn test_aws_header(name: &str, value: &str) -> Vec<u8> {
    let mut out = vec![name.len() as u8];
    out.extend_from_slice(name.as_bytes());
    out.push(7);
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out
}

fn test_aws_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let headers: Vec<u8> =
        headers.iter().flat_map(|(name, value)| test_aws_header(name, value)).collect();
    let mut out = Vec::with_capacity(16 + headers.len() + payload.len());
    out.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    out.extend_from_slice(&test_crc32(&out).to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload);
    out.extend_from_slice(&test_crc32(&out).to_be_bytes());
    out
}

fn test_aws_event(event: &str, payload: &Value) -> Vec<u8> {
    test_aws_frame(
        &[
            (":message-type", "event"),
            (":event-type", event),
            (":content-type", "application/json"),
        ],
        payload.to_string().as_bytes(),
    )
}

fn test_aws_exception(kind: &str, message: &str) -> Vec<u8> {
    test_aws_frame(
        &[
            (":message-type", "exception"),
            (":exception-type", kind),
            (":content-type", "application/json"),
        ],
        json!({"message": message}).to_string().as_bytes(),
    )
}

fn test_bedrock_stream(text: &str) -> Vec<u8> {
    let mut out = test_aws_event("messageStart", &json!({"message":{"role":"assistant"}}));
    out.extend(test_aws_event(
        "contentBlockStart",
        &json!({"contentBlockIndex":0,"start":{"type":"text","text":""}}),
    ));
    out.extend(test_aws_event(
        "contentBlockDelta",
        &json!({"contentBlockIndex":0,"delta":{"text":text}}),
    ));
    out.extend(test_aws_event("contentBlockStop", &json!({"contentBlockIndex":0})));
    out.extend(test_aws_event("messageStop", &json!({"stopReason":"end_turn"})));
    out.extend(test_aws_event(
        "metadata",
        &json!({"usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}}),
    ));
    out
}

/// FS-P1-031: a native protocol whose first response ends cleanly before any
/// output retries and delivers the second attempt without duplicating anything.
#[tokio::test]
async fn fs_p1_031_native_zero_output_eof_retries_then_recovers() {
    for api in [Api::Anthropic, Api::Gemini, Api::Ollama, Api::Bedrock] {
        let _ambient = (api == Api::Bedrock).then(|| {
            super::super::sigv4::set_ambient(|name| match name {
                "AWS_ACCESS_KEY_ID" => Some("AKIAFIXTURE".to_owned()),
                "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret/never-shown".to_owned()),
                _ => None,
            })
        });
        let body = match api {
            Api::Anthropic => test_anthropic_stream("recovered").into_bytes(),
            Api::Gemini => test_gemini_stream("recovered").into_bytes(),
            Api::Ollama => test_ollama_stream("recovered").into_bytes(),
            Api::Bedrock => test_bedrock_stream("recovered"),
            _ => unreachable!(),
        };
        let mock = TestServer::new(vec![
            (test_content_type(api), Vec::new()),
            (test_content_type(api), body),
        ]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let (message, _) = match result {
            Ok(reply) => reply,
            Err(error) => panic!("{api:?}: {error}"),
        };
        assert_eq!(message["content"], "recovered", "{api:?}");
        assert_eq!(text, "recovered", "{api:?}: output must appear once");
        assert_eq!(
            retries,
            vec![(1, "truncated model stream".to_owned())],
            "{api:?}: one retry for the empty attempt"
        );
        assert_eq!(mock.hits_after_join(), 2, "{api:?}");
    }
}

/// FS-P1-031: the final terminal event arriving without a trailing newline is
/// finished once and emits its text exactly once.
#[tokio::test]
async fn fs_p1_031_eof_without_trailing_newline_finishes_once_without_double_output() {
    let cases = [
        (
            Api::Anthropic,
            test_anthropic_stream("once").trim_end_matches('\n').as_bytes().to_vec(),
        ),
        (
            Api::Ollama,
            test_ollama_stream("once").trim_end_matches('\n').as_bytes().to_vec(),
        ),
    ];
    for (api, body) in cases {
        let mock = TestServer::new(vec![(test_content_type(api), body)]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let (message, _) = match result {
            Ok(reply) => reply,
            Err(error) => panic!("{api:?}: {error}"),
        };
        assert_eq!(message["content"], "once", "{api:?}");
        assert_eq!(text, "once", "{api:?}: no duplicate output");
        assert!(retries.is_empty(), "{api:?}: {retries:?}");
        assert_eq!(mock.hits_after_join(), 1, "{api:?}");
    }
}

/// FS-P1-031 RETURN: a JSON value cut mid-value by a clean EOF on the tail
/// SSE event or NDJSON record retries when nothing was emitted yet.
#[tokio::test]
async fn fs_p1_031_return_truncated_json_at_clean_eof_retries_before_output() {
    let cases = [
        (
            Api::Anthropic,
            br#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cut"#.to_vec(),
            test_anthropic_stream("recovered").into_bytes(),
        ),
        (
            Api::Gemini,
            br#"data: {"candidates":[{"content":{"parts":[{"text":"cut"#.to_vec(),
            test_gemini_stream("recovered").into_bytes(),
        ),
        (
            Api::Ollama,
            br#"{"message":{"role":"assistant","content":"cut"#.to_vec(),
            test_ollama_stream("recovered").into_bytes(),
        ),
    ];
    for (api, truncated, recovered) in cases {
        let mock = TestServer::new(vec![
            (test_content_type(api), truncated),
            (test_content_type(api), recovered),
        ]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let (message, _) = match result {
            Ok(reply) => reply,
            Err(error) => panic!("{api:?}: {error}"),
        };
        assert_eq!(message["content"], "recovered", "{api:?}");
        assert_eq!(text, "recovered", "{api:?}");
        assert_eq!(
            retries,
            vec![(1, "truncated model stream".to_owned())],
            "{api:?}: {retries:?}"
        );
        assert_eq!(mock.hits_after_join(), 2, "{api:?}");
    }
}

/// FS-P1-031 RETURN: malformed JSON at the tail never retries.
#[tokio::test]
async fn fs_p1_031_return_malformed_json_never_retries() {
    let cases = [
        (Api::Anthropic, br#"data: {"type": nope}"#.to_vec()),
        (Api::Ollama, br#"{"message": nope}"#.to_vec()),
    ];
    for (api, malformed) in cases {
        let mock = TestServer::new(vec![(test_content_type(api), malformed)]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "invalid model stream JSON", "{api:?}");
        assert!(text.is_empty(), "{api:?}");
        assert!(retries.is_empty(), "{api:?}: {retries:?}");
        assert_eq!(mock.hits_after_join(), 1, "{api:?}");
    }
}

/// FS-P1-031 RETURN: a truncated JSON tail after output was already emitted
/// stays final and is never retried.
#[tokio::test]
async fn fs_p1_031_return_post_output_truncated_json_never_retries() {
    let anthropic = format!(
        "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"cut",
        json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown"}}),
    );
    let ollama = format!(
        "{}\n{}",
        json!({"message":{"role":"assistant","content":"shown"},"done":false}),
        "{\"message\":{\"content\":\"cut",
    );
    let cases = [(Api::Anthropic, anthropic.into_bytes()), (Api::Ollama, ollama.into_bytes())];
    for (api, body) in cases {
        let mock = TestServer::new(vec![(test_content_type(api), body)]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "invalid model stream JSON", "{api:?}");
        assert_eq!(text, "shown", "{api:?}");
        assert!(retries.is_empty(), "{api:?}: {retries:?}");
        assert_eq!(mock.hits_after_join(), 1, "{api:?}");
    }
}

/// FS-P1-031 RETURN: Bedrock frames sharing a chunk update the emitted state
/// after each frame, so a later retryable fault never repeats shown output.
#[tokio::test]
async fn fs_p1_031_return_bedrock_later_frame_in_chunk_respects_prior_output() {
    let _ambient = super::super::sigv4::set_ambient(|name| match name {
        "AWS_ACCESS_KEY_ID" => Some("AKIAFIXTURE".to_owned()),
        "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret/never-shown".to_owned()),
        _ => None,
    });
    let mut body = test_aws_event("messageStart", &json!({"message":{"role":"assistant"}}));
    body.extend(test_aws_event(
        "contentBlockStart",
        &json!({"contentBlockIndex":0,"start":{"type":"text","text":""}}),
    ));
    body.extend(test_aws_event(
        "contentBlockDelta",
        &json!({"contentBlockIndex":0,"delta":{"text":"shown"}}),
    ));
    body.extend(test_aws_exception("throttlingException", "slow down"));
    let mock = TestServer::new(vec![(EVENT_STREAM, body)]);
    let model = test_model(&mock.base, Api::Bedrock);
    let (result, text, retries) = test_turn(&model).await;
    let error = result.unwrap_err().to_string();
    assert_eq!(error, "model stream error (throttlingException): slow down");
    assert_eq!(text, "shown");
    assert!(retries.is_empty(), "{retries:?}");
    assert_eq!(mock.hits_after_join(), 1);
}

/// FS-P1-031 RETURN: a clean EOF cutting a UTF-8 codepoint in the tail SSE
/// event or NDJSON record retries when nothing was emitted yet.
#[tokio::test]
async fn fs_p1_031_return_truncated_utf8_at_clean_eof_retries_before_output() {
    let mut anthropic = b"data: {\"type\":\"content_block_delta\",\"text\":\"".to_vec();
    anthropic.extend_from_slice(&[0xE4, 0xB8]);
    let mut gemini = b"data: {\"candidates\":[{\"text\":\"".to_vec();
    gemini.extend_from_slice(&[0xF0, 0x9F, 0x98]);
    let mut ollama = b"{\"message\":{\"role\":\"assistant\",\"content\":\"".to_vec();
    ollama.push(0xC3);
    let cases = [
        (
            Api::Anthropic,
            anthropic,
            test_anthropic_stream("recovered").into_bytes(),
        ),
        (Api::Gemini, gemini, test_gemini_stream("recovered").into_bytes()),
        (Api::Ollama, ollama, test_ollama_stream("recovered").into_bytes()),
    ];
    for (api, truncated, recovered) in cases {
        let mock = TestServer::new(vec![
            (test_content_type(api), truncated),
            (test_content_type(api), recovered),
        ]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let (message, _) = match result {
            Ok(reply) => reply,
            Err(error) => panic!("{api:?}: {error}"),
        };
        assert_eq!(message["content"], "recovered", "{api:?}");
        assert_eq!(text, "recovered", "{api:?}");
        assert_eq!(
            retries,
            vec![(1, "truncated model stream".to_owned())],
            "{api:?}: {retries:?}"
        );
        assert_eq!(mock.hits_after_join(), 2, "{api:?}");
    }
}

/// FS-P1-031 RETURN: invalid UTF-8 bytes are not an incomplete suffix and
/// never retry.
#[tokio::test]
async fn fs_p1_031_return_invalid_utf8_never_retries() {
    let mut anthropic = b"data: {\"type\":\"x\",\"bad\":\"".to_vec();
    anthropic.extend_from_slice(&[0xE4, 0x41]);
    let mut gemini = b"data: {\"candidates\":[{\"text\":\"".to_vec();
    gemini.push(0x80);
    let mut ollama = b"{\"message\":{\"role\":\"assistant\",\"content\":\"".to_vec();
    ollama.push(0xFF);
    let cases = [
        (Api::Anthropic, anthropic),
        (Api::Gemini, gemini),
        (Api::Ollama, ollama),
    ];
    for (api, invalid) in cases {
        let mock = TestServer::new(vec![(test_content_type(api), invalid)]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "invalid UTF-8 in model stream", "{api:?}");
        assert!(text.is_empty(), "{api:?}");
        assert!(retries.is_empty(), "{api:?}: {retries:?}");
        assert_eq!(mock.hits_after_join(), 1, "{api:?}");
    }
}

/// FS-P1-031 RETURN: an incomplete UTF-8 suffix at clean EOF after output
/// was already emitted stays final and is never retried.
#[tokio::test]
async fn fs_p1_031_return_post_output_truncated_utf8_never_retries() {
    let mut anthropic = format!(
        "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\ndata: {{\"type\":\"content_block_delta\",\"text\":\"",
        json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown"}}),
    )
    .into_bytes();
    anthropic.extend_from_slice(&[0xE4, 0xB8]);
    let mut ollama = format!(
        "{}\n",
        json!({"message":{"role":"assistant","content":"shown"},"done":false})
    )
    .into_bytes();
    ollama.extend_from_slice(b"{\"message\":{\"content\":\"");
    ollama.extend_from_slice(&[0xE4, 0xB8]);
    let cases = [(Api::Anthropic, anthropic), (Api::Ollama, ollama)];
    for (api, body) in cases {
        let mock = TestServer::new(vec![(test_content_type(api), body)]);
        let model = test_model(&mock.base, api);
        let (result, text, retries) = test_turn(&model).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "invalid UTF-8 in model stream", "{api:?}");
        assert_eq!(text, "shown", "{api:?}");
        assert!(retries.is_empty(), "{api:?}: {retries:?}");
        assert_eq!(mock.hits_after_join(), 1, "{api:?}");
    }
}
