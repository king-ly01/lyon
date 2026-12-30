//! Ollama native chat: `/api/chat` answering newline-delimited JSON, display-only
//! thinking, tool calls with synthesized ids and `/api/tags` for the model list.
#[cfg(test)]
use super::history::Call;
use super::{
    Api, EffortMode, Result, detect_effort_spec,
    history::{self, CONTEXT_UPDATE, CONTINUED, Group, Ids, Part},
    wire::{self, Options, Out, Reply, Secrets},
};
use crate::Effort;
use crate::progress::Event;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Instant};
use tokio::sync::mpsc::Sender;

const CALL_LIMIT: usize = 256;

/// The request body: one leading system, OpenAI-shaped messages, tools without
/// `strict`, thinking only on explicit effort.
pub(super) fn encode(
    model: &str,
    groups: &[Group],
    tools: &[Value],
    effort: Option<Effort>,
    options: &Options,
    probe_tokens: Option<u32>,
) -> Result<Value> {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(Group::Prefix(prefix)) = groups.first() {
        let joined = prefix.iter().filter(|text| !text.is_empty()).cloned().collect::<Vec<_>>().join("\n\n");
        if !joined.is_empty() { messages.push(json!({"role": "system", "content": joined})); }
    }
    for group in groups {
        match group {
            Group::Prefix(_) => (),
            Group::Update(text) => {
                messages.push(json!({"role": "user", "content": format!("{CONTEXT_UPDATE}{text}")}))
            }
            Group::User(parts) => {
                let content = parts
                    .iter()
                    .filter_map(|part| match part {
                        Part::Text(text) => Some(text.as_str()),
                        Part::Image(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let images: Vec<String> = parts
                    .iter()
                    .filter_map(|part| match part {
                        Part::Image(image) => Some(image.data.clone()),
                        Part::Text(_) => None,
                    })
                    .collect();
                if content.is_empty() && images.is_empty() { return Err("empty user input".into()); }
                let mut message = json!({"role": "user", "content": content});
                if !images.is_empty() {
                    message["images"] = Value::Array(images.into_iter().map(|data| json!(data)).collect());
                }
                messages.push(message);
            }
            Group::Assistant { text, calls, results, updates, .. } => {
                if !text.is_empty() || !calls.is_empty() {
                    let mut message = json!({"role": "assistant", "content": text});
                    if !calls.is_empty() {
                        message["tool_calls"] = Value::Array(
                            calls
                                .iter()
                                .map(|call| {
                                    json!({"function": {"name": call.name, "arguments": serde_json::from_str::<Value>(&call.arguments).unwrap_or(json!({}))}})
                                })
                                .collect(),
                        );
                    }
                    messages.push(message);
                }
                for result in results {
                    messages.push(json!({"role": "tool", "tool_name": calls[result.call].name, "content": result.output}));
                }
                for text in updates {
                    messages.push(json!({"role": "user", "content": format!("{CONTEXT_UPDATE}{text}")}));
                }
            }
        }
    }
    if messages.first().is_some_and(|m| m["role"] == "assistant") {
        messages.insert(0, json!({"role": "user", "content": CONTINUED}));
    }
    if messages.is_empty() { return Err("empty inference history".into()); }
    let mut body = json!({"model": model, "stream": true, "messages": messages});
    let definitions = history::tools(tools)?;
    if !definitions.is_empty() {
        body["tools"] =
            Value::Array(definitions.into_iter().map(|tool| json!({"type": "function", "function": tool})).collect());
    }
    if let Some(effort) = effort {
        let spec = detect_effort_spec(Api::Ollama, model, None, "");
        match spec.mode {
            EffortMode::Binary if spec.source == "family" || wire::thinking_on(effort) => {
                body["think"] = json!(wire::thinking_on(effort));
            }
            EffortMode::Levels if wire::thinking_on(effort) => {
                body["think"] = json!(spec.display_label(spec.clamp(effort)));
            }
            _ => {}
        }
    }
    let mut tuning = serde_json::Map::new();
    if let Some(num_ctx) = options.num_ctx { tuning.insert("num_ctx".to_owned(), json!(num_ctx)); }
    if let Some(num_predict) = probe_tokens {
        tuning.insert("num_predict".to_owned(), json!(num_predict));
    }
    if !tuning.is_empty() { body["options"] = Value::Object(tuning); }
    if let Some(keep_alive) = &options.keep_alive {
        body["keep_alive"] = match keep_alive.as_str() {
            "0" => json!(0),
            "-1" => json!(-1),
            other => json!(other),
        };
    }
    Ok(body)
}

/// One Ollama stream's state: records in order, calls by explicit index, `done`
/// once, then nothing but a clean EOF.
pub(super) struct State<'a> {
    pub out: Out<'a>,
    ids: Ids,
    calls: BTreeMap<usize, Value>,
    usage: wire::Counters<2>,
    done: bool,
    /// The model stopped at its output limit; the text it produced is kept.
    cut: bool,
    secrets: &'a Secrets,
}

impl<'a> State<'a> {
    pub(super) fn new(secrets: &'a Secrets, ids: Ids, progress: Option<bool>, requested: Instant) -> Self {
        Self {
            out: Out::new(secrets, progress, requested),
            ids,
            calls: BTreeMap::new(),
            usage: Default::default(),
            done: false,
            cut: false,
            secrets,
        }
    }

    pub(super) async fn record(&mut self, value: &Value, tx: &Sender<Event>) -> Result<Option<Reply>> {
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            let message = wire::error_message(self.secrets, &json!({"message": error}), &["/message"]);
            return Err(match message {
                Some(message) => format!("model stream error: {message}").into(),
                None => "model stream error".into(),
            });
        }
        if self.done { return Err("data after model stream end".into()); }
        if let Some(message) = value.get("message").and_then(Value::as_object) {
            if let Some(thinking) = message.get("thinking").and_then(Value::as_str) {
                self.out.thinking(thinking, tx).await?;
            }
            if let Some(content) = message.get("content").and_then(Value::as_str) {
                self.out.text(content, tx).await?;
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for call in calls { self.call(call, tx).await?; }
            }
        }
        self.usage.merge(value, ["prompt_eval_count", "eval_count"]);
        if value.get("done").and_then(Value::as_bool) == Some(true) {
            match value.get("done_reason").and_then(Value::as_str) {
                None | Some("stop") | Some("tool_calls") => self.done = true,
                Some("length") if !self.out.content.trim().is_empty() => {
                    self.cut = true;
                    self.done = true;
                }
                Some(_) => {
                    let code = wire::error_code(value, &["/done_reason"]).unwrap_or_default();
                    return Err(format!("model response incomplete or rejected ({code})").into());
                }
            }
        }
        if self.done { return self.finish(tx).await.map(Some); }
        Ok(None)
    }

    async fn call(&mut self, call: &Value, tx: &Sender<Event>) -> Result<()> {
        let function = call.get("function").and_then(Value::as_object).ok_or("invalid tool call")?;
        let name = function.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).ok_or("invalid tool call")?;
        // A complete object, or a complete JSON string of one; nothing partial.
        let args = match function.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(args) if args.is_object() => args.clone(),
            Some(Value::String(text)) => serde_json::from_str::<Value>(text)
                .ok()
                .filter(Value::is_object)
                .ok_or("invalid tool call arguments")?,
            Some(_) => return Err("invalid tool call arguments".into()),
        };
        self.out.secrets.reject(&args)?;
        let arguments = Value::String(args.to_string());
        self.out.end_thought(tx).await?;
        self.out.emitted = true;
        if self.calls.len() >= CALL_LIMIT { return Err("too many tool calls".into()); }
        let explicit = call.get("index").and_then(Value::as_u64).or_else(|| function.get("index").and_then(Value::as_u64));
        let (ordinal, upstream) = match explicit {
            Some(index) => {
                let index = usize::try_from(index).map_err(|_| "invalid tool call")?;
                if index >= CALL_LIMIT { return Err("too many tool calls".into()); }
                if let Some(seen) = self.calls.get(&index) {
                    // The final snapshot repeats a call exactly; a conflict is a
                    // partial argument we refuse.
                    let same =
                        seen["function"]["name"] == name && seen["function"]["arguments"] == arguments;
                    return if same { Ok(()) } else { Err("invalid tool call arguments".into()) };
                }
                (index, call.get("id").and_then(Value::as_str))
            }
            None => (self.calls.keys().next_back().map_or(0, |last| last + 1), call.get("id").and_then(Value::as_str)),
        };
        let (id, _) = self.ids.resolve(ordinal, upstream);
        // Repeated indexed snapshots were handled above. Different calls in
        // this reply must never dispatch with the same canonical id.
        if self.calls.values().any(|seen| seen["id"] == id) {
            return Err("invalid tool call".into());
        }
        self.calls.insert(ordinal, json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments}}));
        Ok(())
    }

    /// The reply once `done` arrived; the end of a stream without it is truncation.
    pub(super) async fn finish(&mut self, tx: &Sender<Event>) -> Result<Reply> {
        if !self.done { return Err("truncated model stream".into()); }
        let calls: Vec<Value> = self.calls.values().cloned().collect();
        if self.out.content.is_empty() && calls.is_empty() {
            return Err("empty model response".into());
        }
        self.out.end_thought(tx).await?;
        self.out.flush(tx).await?;
        let mut message = json!({"role": "assistant", "content": self.out.content});
        if self.cut { message["lyon_truncated"] = Value::Bool(true); }
        if !calls.is_empty() { message["tool_calls"] = Value::Array(calls); }
        self.secrets.reject(&message)?;
        self.out.emitted = true;
        let [prompt, completion] = self.usage.values();
        Ok(Reply {
            message,
            usage: super::Usage { prompt, completion, total: prompt.saturating_add(completion), cached: 0, reasoning: 0 },
            parts: Vec::new(),
        })
    }

    pub(super) fn usage(&self) -> super::Usage {
        let [prompt, completion] = self.usage.values();
        super::Usage { prompt, completion, total: prompt.saturating_add(completion), cached: 0, reasoning: 0 }
    }
}

/// One page of `GET /api/tags`: model names in order, checked; no paging.
pub(super) fn list_ids(body: &[u8]) -> Result<(Vec<String>, Option<String>)> {
    let invalid = || -> super::wire::Failure { "invalid model list response".into() };
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let models = value.get("models").and_then(Value::as_array).ok_or_else(invalid)?;
    let mut ids = Vec::new();
    for model in models.iter().take(512) {
        if let Some(name) = model.get("name").and_then(Value::as_str)
            && wire::safe_list_id(name)
            && !ids.iter().any(|known| known == name)
        {
            ids.push(name.to_owned());
        }
    }
    Ok((ids, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn effort_wire_distinguishes_explicit_off_from_no_setting() {
        let groups = [Group::User(vec![Part::Text("hi".into())])];
        for (model, effort, expect) in [
            ("qwen3:8b", None, None),
            ("qwen3:8b", Some(Effort::None), Some(json!(false))),
            ("qwen3:8b", Some(Effort::High), Some(json!(true))),
            ("llama3", Some(Effort::High), None),
            ("custom", Some(Effort::None), None),
            ("gpt-oss:20b", Some(Effort::None), None),
            ("gpt-oss:20b", Some(Effort::Max), Some(json!("high"))),
        ] {
            let body = encode(model, &groups, &[], effort, &Options::default(), None).unwrap();
            assert_eq!(body.get("think"), expect.as_ref(), "{model} {effort:?}");
        }
    }

    #[test]
    fn body_carries_tuning_only_when_asked() {
        let groups = vec![
            Group::Prefix(vec!["S1".into(), "S2".into()]),
            Group::User(vec![
                Part::Text("look".into()),
                Part::Image(history::Image {
                    media: "image/png",
                    data: "AAAA".into(),
                }),
            ]),
            Group::Assistant {
                text: "".into(),
                calls: vec![Call {
                    id: "c".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
                native: None,
                results: vec![history::ToolResult {
                    call: 0,
                    output: "x".into(),
                    failed: true,
                }],
                updates: vec!["late".into()],
            },
            Group::User(vec![Part::Text("go".into())]),
        ];
        let tools = vec![
            json!({"type": "function", "function": {"name": "read", "description": "d", "parameters": {"type": "object"}, "strict": true}}),
        ];
        let options = Options {
            num_ctx: Some(8192),
            keep_alive: Some("10m".into()),
            ..Default::default()
        };
        let body = encode("qwen3", &groups, &tools, Some(Effort::High), &options, Some(1)).unwrap();
        assert_eq!(body["model"], "qwen3");
        assert_eq!(body["stream"], true);
        assert_eq!(body["think"], true);
        assert_eq!(body["options"], json!({"num_ctx": 8192, "num_predict": 1}));
        assert_eq!(body["keep_alive"], "10m");
        assert_eq!(body["tools"][0]["function"]["name"], "read");
        assert!(body["tools"][0]["function"].get("strict").is_none());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[0],
            json!({"role": "system", "content": "S1\n\nS2"})
        );
        assert_eq!(messages[1]["content"], "look");
        assert_eq!(messages[1]["images"], json!(["AAAA"]));
        assert_eq!(
            messages[2]["tool_calls"][0]["function"],
            json!({"name": "read", "arguments": {}})
        );
        assert_eq!(
            messages[3],
            json!({"role": "tool", "tool_name": "read", "content": "x"})
        );
        assert_eq!(messages[4]["content"], "[Context update]\nlate");
        let plain = encode(
            "llama3",
            &groups,
            &[],
            None,
            &Options::default(),
            None,
        )
        .unwrap();
        assert!(
            plain.get("think").is_none()
                && plain.get("options").is_none()
                && plain.get("keep_alive").is_none()
                && plain.get("tools").is_none()
        );
        assert_eq!(
            encode(
                "llama3",
                &groups,
                &[],
                Some(Effort::None),
                &Options {
                    keep_alive: Some("0".into()),
                    ..Default::default()
                },
                None
            )
            .unwrap()["keep_alive"],
            0
        );
    }

    #[test]
    fn duplicate_upstream_id_on_distinct_calls_is_rejected() {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(None);
        let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
        let call = json!({"id":"same","function":{"name":"read","arguments":{"path":"x"}}});
        let rt = runtime();
        rt.block_on(state.call(&call, &tx)).unwrap();
        assert!(rt.block_on(state.call(&call, &tx)).is_err());
        assert_eq!(state.calls.len(), 1);
    }

    #[test]
    fn records_feed_text_calls_and_a_single_done() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(None);
        let records = vec![
            json!({"message": {"role": "assistant", "thinking": "hmm"}, "done": false}),
            json!({"message": {"role": "assistant", "content": "Hel"}, "done": false}),
            json!({"message": {"role": "assistant", "content": "lo", "tool_calls": [{"function": {"name": "read", "arguments": {"path": "x"}, "index": 0}, "id": "real1"}]}, "done": false}),
            json!({"message": {"role": "assistant", "tool_calls": [{"function": {"name": "read", "arguments": {"path": "x"}, "index": 0}, "id": "real1"}, {"function": {"name": "ls", "arguments": "{}", "index": 1}}]}, "done": false}),
            json!({"done": true, "done_reason": "tool_calls", "prompt_eval_count": 12, "eval_count": 3}),
        ];
        let reply = runtime()
            .block_on(async {
                let mut state = State::new(
                    &secrets,
                    Ids::new(Api::Ollama, &[json!({"role": "assistant"})]),
                    Some(true),
                    Instant::now(),
                );
                let mut reply = None;
                for record in &records {
                    if let Some(found) = state.record(record, &tx).await.unwrap() {
                        reply = Some(found);
                    }
                }
                reply
            })
            .unwrap();
        assert_eq!(reply.message["content"], "Hello");
        let calls = reply.message["tool_calls"].as_array().unwrap();
        assert_eq!(calls[0]["id"], "real1");
        assert_eq!(calls[1]["id"], "call_ollama_1_1");
        assert_eq!(
            reply.usage,
            super::super::Usage {
                prompt: 12,
                completion: 3,
                total: 15,
                cached: 0,
                reasoning: 0
            }
        );
        while rx.try_recv().is_ok() {}

        let late = runtime().block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
            assert_eq!(
                state
                    .record(&json!({"done": true}), &tx)
                    .await
                    .unwrap_err()
                    .to_string(),
                "empty model response"
            );
            state
                .record(&json!({"message": {"content": "x"}}), &tx)
                .await
        });
        assert_eq!(late.unwrap_err().to_string(), "data after model stream end");
        let empty = runtime().block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
            state.record(&json!({"done": true}), &tx).await
        });
        assert_eq!(empty.unwrap_err().to_string(), "empty model response");
        let conflict = runtime().block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
            state.record(&json!({"message": {"tool_calls": [{"function": {"name": "f", "arguments": "{\"a\":", "index": 0}}]}}), &tx).await
        });
        assert_eq!(
            conflict.unwrap_err().to_string(),
            "invalid tool call arguments"
        );
        let length = runtime().block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
            state
                .record(
                    &json!({"message": {"content": "x"}, "done": true, "done_reason": "length"}),
                    &tx,
                )
                .await
        });
        let cut = length.expect("MODEL-09 keeps truncated reply").expect("final reply");
        assert_eq!(cut.message["content"], "x");
        assert_eq!(cut.message["lyon_truncated"], true);
        let error = runtime().block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
            state
                .record(&json!({"error": "model 'x' not found"}), &tx)
                .await
        });
        assert_eq!(
            error.unwrap_err().to_string(),
            "model stream error: model 'x' not found"
        );
        let cut = runtime().block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Ollama, &[]), None, Instant::now());
            state
                .record(&json!({"message": {"content": "x"}}), &tx)
                .await?;
            state.finish(&tx).await
        });
        assert_eq!(cut.unwrap_err().to_string(), "truncated model stream");
    }

    #[test]
    fn tags_list_names() {
        let (ids, next) = list_ids(
            br#"{"models":[{"name":"llama3:latest","size":1},{"name":"qwen3:8b"},{"model":"x"}]}"#,
        )
        .unwrap();
        assert_eq!(ids, vec!["llama3:latest", "qwen3:8b"]);
        assert!(next.is_none());
        assert!(list_ids(b"{}").is_err());
    }
}
