//! Anthropic Messages: `/v1/messages` over SSE (or one JSON document), extended
//! thinking with signed replay, one ephemeral cache breakpoint and paged `/models`.
use super::wire::Failure;
use super::{
    Api, Result,
    history::{self, CONTEXT_UPDATE, CONTINUED, Call, Group, Part},
    wire::{self, Options, Out, Reply, Secrets},
};
use crate::Effort;
use crate::progress::Event;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Instant};
use tokio::sync::mpsc::Sender;

pub(super) const VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;
const BLOCK_LIMIT: usize = 4096;
const CALL_LIMIT: usize = 256;

/// The required `max_tokens`: the configured value, else 8192 without thinking or
/// `max(8192, budget + 4096)` with it; a configured value at or below the budget
/// is refused rather than raised.
pub(crate) fn max_tokens(options: &Options, effort: Effort) -> Result<u32> {
    let configured = options.max_tokens;
    if effort == Effort::None {
        return Ok(configured.unwrap_or(DEFAULT_MAX_TOKENS));
    }
    let budget = wire::thinking_budget(effort);
    match configured {
        Some(value) if value <= budget => Err("max_tokens must exceed the thinking budget".into()),
        Some(value) => Ok(value),
        None => Ok(DEFAULT_MAX_TOKENS.max(budget + 4096)),
    }
}

/// The request body: leading system as text blocks, strict alternating turns, tools
/// with object schemas, thinking only on explicit effort, one cache marker.
pub(super) fn encode(
    model: &str,
    groups: &[Group],
    tools: &[Value],
    effort: Effort,
    options: &Options,
    source: &str,
) -> Result<Value> {
    let mut body =
        json!({"model": model, "stream": true, "max_tokens": max_tokens(options, effort)?});
    let mut system = Vec::new();
    if let Some(Group::Prefix(prefix)) = groups.first() {
        system.extend(prefix.iter().map(|text| json!({"type":"text","text":text})));
    }
    let tools = history::tools(tools)?;
    let mut tool_blocks: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let mut block = json!({"name": tool["name"]});
            if let Some(description) = tool.get("description") {
                block["description"] = description.clone();
            }
            block["input_schema"] = tool
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type":"object"}));
            block
        })
        .collect();
    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let cache = options.prompt_cache == Some(true);
    for group in groups {
        match group {
            Group::Prefix(_) => (),
            Group::Update(text) => turns.push((
                "user",
                vec![json!({"type":"text","text":format!("{CONTEXT_UPDATE}{text}")})],
            )),
            Group::User(parts) => turns.push(("user", user_blocks(parts)?)),
            Group::Assistant {
                text,
                calls,
                native,
                results,
                updates,
            } => {
                let parts = history::same_source(native.as_ref(), Api::Anthropic, source)
                    .filter(|parts| history::replay_matches(parts, text, calls));
                let mut blocks = Vec::new();
                match parts {
                    Some(parts) => {
                        for part in parts {
                            match part["kind"].as_str() {
                                Some("thinking") => blocks.push(json!({"type":"thinking","thinking":part["thinking"],"signature":part["signature"]})),
                                Some("redacted_thinking") => blocks.push(json!({"type":"redacted_thinking","data":part["data"]})),
                                Some("text") => blocks.push(json!({"type":"text","text":part["text"]})),
                                Some("call") => blocks.push(tool_use(&calls[call_index(calls, part["id"].as_str().unwrap_or(""))?])?),
                                _ => (),
                            }
                        }
                    }
                    None => {
                        if !text.is_empty() {
                            blocks.push(json!({"type":"text","text":text}));
                        }
                        for call in calls {
                            blocks.push(tool_use(call)?);
                        }
                    }
                }
                if !blocks.is_empty() {
                    turns.push(("assistant", blocks));
                }
                if !calls.is_empty() {
                    let mut results_blocks = results
                        .iter()
                        .map(|result| {
                            json!({"type":"tool_result","tool_use_id":calls[result.call].id,
                                "content":result.output,"is_error":result.failed})
                        })
                        .collect::<Vec<_>>();
                    results_blocks.extend(updates.iter().map(
                        |text| json!({"type":"text","text":format!("{CONTEXT_UPDATE}{text}")}),
                    ));
                    turns.push(("user", results_blocks));
                } else if !updates.is_empty() {
                    turns.push(("user", updates.iter().map(|text| json!({"type":"text","text":format!("{CONTEXT_UPDATE}{text}")})).collect()));
                }
            }
        }
    }
    let mut merged: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for (role, blocks) in turns {
        let blocks: Vec<Value> = blocks
            .into_iter()
            .filter(|b| b["type"] != "text" || b["text"].as_str().is_some_and(|t| !t.is_empty()))
            .collect();
        if blocks.is_empty() {
            continue;
        }
        match merged.last_mut() {
            Some((last_role, last_blocks)) if *last_role == role => last_blocks.extend(blocks),
            _ => merged.push((role, blocks)),
        }
    }
    if merged.first().is_some_and(|(role, _)| *role == "assistant") {
        merged.insert(0, ("user", vec![json!({"type":"text","text":CONTINUED})]));
    }
    if merged.is_empty() {
        return Err("empty inference history".into());
    }
    if cache {
        if let Some(last) = system.last_mut() {
            last["cache_control"] = json!({"type":"ephemeral"});
        } else if let Some(last) = tool_blocks.last_mut() {
            last["cache_control"] = json!({"type":"ephemeral"});
        } else if let Some(block) = merged
            .iter_mut()
            .find(|(role, _)| *role == "user")
            .and_then(|(_, blocks)| blocks.iter_mut().find(|b| b["type"] == "text"))
        {
            block["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if !tool_blocks.is_empty() {
        body["tools"] = Value::Array(tool_blocks);
    }
    if effort != Effort::None {
        body["thinking"] = json!({"type":"enabled","budget_tokens":wire::thinking_budget(effort)});
    }
    body["messages"] = Value::Array(
        merged
            .into_iter()
            .map(|(role, blocks)| json!({"role": role, "content": blocks}))
            .collect(),
    );
    Ok(body)
}

fn call_index(calls: &[Call], id: &str) -> Result<usize> {
    calls
        .iter()
        .position(|c| c.id == id)
        .ok_or_else(|| "invalid native history".into())
}

fn tool_use(call: &Call) -> Result<Value> {
    Ok(json!({"type":"tool_use","id":call.id,"name":call.name,
        "input":serde_json::from_str::<Value>(&call.arguments).unwrap_or(json!({}))}))
}

fn user_blocks(parts: &[Part]) -> Result<Vec<Value>> {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => Ok(json!({"type":"text","text":text})),
            Part::Image(image) => Ok(json!({"type":"image","source":{"type":"base64","media_type":image.media,"data":image.data}})),
        })
        .collect()
}

enum Block {
    Text(String),
    Thinking {
        thinking: String,
        signature: String,
    },
    Redacted(String),
    Tool {
        id: String,
        name: String,
        input: String,
        initial: Value,
    },
}

/// One Anthropic stream's state: indexed blocks opened and closed once, usage
/// merged by replacement, the terminal `message_stop` required.
pub(super) struct State<'a> {
    pub out: Out<'a>,
    blocks: BTreeMap<usize, Block>,
    open: Option<usize>,
    usage: BTreeMap<&'static str, u64>,
    started: bool,
    stop: Option<String>,
    stopped: bool,
    secrets: &'a Secrets,
}

impl<'a> State<'a> {
    pub(super) fn new(secrets: &'a Secrets, progress: Option<bool>, requested: Instant) -> Self {
        Self {
            out: Out::new(secrets, progress, requested),
            blocks: BTreeMap::new(),
            open: None,
            usage: BTreeMap::new(),
            started: false,
            stop: None,
            stopped: false,
            secrets,
        }
    }

    /// One SSE event; `Some` once `message_stop` closed a complete reply.
    pub(super) async fn event(
        &mut self,
        name: Option<&str>,
        value: &Value,
        tx: &Sender<Event>,
    ) -> Result<Option<Reply>> {
        let kind = value["type"].as_str().or(name).unwrap_or("");
        if let Some(declared) = name.filter(|n| *n != "error")
            && value["type"].as_str().is_some_and(|t| t != declared)
        {
            return Err("model stream event mismatch".into());
        }
        match kind {
            "error" => return Err(self.error(value)),
            "ping" => Ok(None),
            "message_start" => {
                if self.started || self.stopped {
                    return Err("invalid model stream sequence".into());
                }
                self.started = true;
                self.merge_usage(&value["message"]["usage"])?;
                Ok(None)
            }
            "content_block_start" => {
                self.require_started()?;
                if self.stopped {
                    return Err("data after model stream end".into());
                }
                let index = self.index(value)?;
                if self.blocks.contains_key(&index) || self.open.is_some() {
                    return Err("invalid model stream sequence".into());
                }
                let block = &value["content_block"];
                let kind = block["type"].as_str();
                self.blocks.insert(
                    index,
                    match kind {
                        Some("text") => {
                            Block::Text(block["text"].as_str().unwrap_or("").to_owned())
                        }
                        Some("thinking") => Block::Thinking {
                            thinking: block["thinking"].as_str().unwrap_or("").to_owned(),
                            signature: block["signature"].as_str().unwrap_or("").to_owned(),
                        },
                        Some("redacted_thinking") => {
                            Block::Redacted(block["data"].as_str().unwrap_or("").to_owned())
                        }
                        Some("tool_use") => Block::Tool {
                            id: block["id"].as_str().ok_or("invalid tool call")?.to_owned(),
                            name: block["name"]
                                .as_str()
                                .ok_or("invalid tool call")?
                                .to_owned(),
                            input: String::new(),
                            initial: block
                                .get("input")
                                .filter(|v| v.is_object())
                                .cloned()
                                .unwrap_or_else(|| json!({})),
                        },
                        _ => return Err("invalid model stream block".into()),
                    },
                );
                if matches!(kind, Some("text" | "tool_use")) {
                    self.out.end_thought(tx).await?;
                }
                if let Block::Text(text) = &self.blocks[&index]
                    && !text.is_empty()
                {
                    let text = text.clone();
                    self.out.text(&text, tx).await?;
                }
                self.open = Some(index);
                Ok(None)
            }
            "content_block_delta" => {
                self.require_started()?;
                let index = self.index(value)?;
                if self.open != Some(index) {
                    return Err("model stream delta before block start".into());
                }
                let delta = &value["delta"];
                let kind = delta["type"].as_str().ok_or("invalid model stream delta")?;
                {
                    let block = self
                        .blocks
                        .get(&index)
                        .ok_or("invalid model stream sequence")?;
                    let compatible = matches!(
                        (block, kind),
                        (Block::Text(_), "text_delta")
                            | (Block::Thinking { .. }, "thinking_delta" | "signature_delta")
                            | (Block::Tool { .. }, "input_json_delta")
                    );
                    if !compatible {
                        return Err("invalid model stream delta".into());
                    }
                    if let Block::Tool { initial, .. } = block
                        && kind == "input_json_delta"
                        && initial.as_object().is_some_and(|o| !o.is_empty())
                    {
                        return Err("invalid tool call arguments".into());
                    }
                }
                match kind {
                    "text_delta" => {
                        let piece = delta["text"]
                            .as_str()
                            .ok_or("invalid model stream text")?
                            .to_owned();
                        self.out.text(&piece, tx).await?;
                        if let Some(Block::Text(text)) = self.blocks.get_mut(&index) {
                            text.push_str(&piece);
                        }
                    }
                    "thinking_delta" => {
                        let piece = delta["thinking"]
                            .as_str()
                            .ok_or("invalid model stream thinking")?
                            .to_owned();
                        if let Some(Block::Thinking { thinking, .. }) = self.blocks.get_mut(&index)
                        {
                            thinking.push_str(&piece);
                        }
                        self.out.thinking(&piece, tx).await?;
                    }
                    "signature_delta" => {
                        let piece = delta["signature"]
                            .as_str()
                            .ok_or("invalid model stream signature")?;
                        if let Some(Block::Thinking { signature, .. }) = self.blocks.get_mut(&index)
                        {
                            signature.push_str(piece);
                        }
                    }
                    _ => {
                        let piece = delta["partial_json"]
                            .as_str()
                            .ok_or("invalid tool call arguments")?;
                        if let Some(Block::Tool { input, .. }) = self.blocks.get_mut(&index) {
                            input.push_str(piece);
                        }
                    }
                }
                Ok(None)
            }
            "content_block_stop" => {
                let index = self.index(value)?;
                if self.open.take() != Some(index) {
                    return Err("invalid model stream sequence".into());
                }
                if let Some(Block::Tool { input, initial, .. }) = self.blocks.get_mut(&index)
                    && input.is_empty()
                {
                    *input = initial.to_string();
                }
                Ok(None)
            }
            "message_delta" => {
                self.require_started()?;
                if self.open.is_some() || self.stopped {
                    return Err("invalid model stream sequence".into());
                }
                if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                    self.stop = Some(reason.to_owned());
                }
                self.merge_usage(&value["usage"])?;
                Ok(None)
            }
            "message_stop" => {
                self.require_started()?;
                if self.open.is_some() || self.stopped {
                    return Err("invalid model stream sequence".into());
                }
                self.stopped = true;
                self.finish(tx).await.map(Some)
            }
            _ => Err("invalid model stream event".into()),
        }
    }

    /// A whole JSON message feeds the same blocks and checks as the stream would.
    pub(super) async fn whole(&mut self, value: &Value, tx: &Sender<Event>) -> Result<Reply> {
        if value.get("error").is_some_and(|e| !e.is_null())
            || value["type"].as_str() == Some("error")
        {
            return Err(self.error(value));
        }
        if value["role"].as_str() != Some("assistant") || !value["content"].is_array() {
            return Err("invalid model response".into());
        }
        self.started = true;
        self.merge_usage(&value["usage"])?;
        self.stop = value["stop_reason"].as_str().map(str::to_owned);
        let blocks = value["content"].as_array().unwrap().clone();
        for (index, block) in blocks.iter().enumerate() {
            if index >= BLOCK_LIMIT {
                return Err("too many model stream blocks".into());
            }
            match block["type"].as_str() {
                Some("text") => {
                    let text = block["text"].as_str().ok_or("invalid model response")?;
                    self.out.text(text, tx).await?;
                    self.blocks.insert(index, Block::Text(text.to_owned()));
                }
                Some("thinking") => {
                    let thinking = block["thinking"].as_str().unwrap_or("");
                    let signature = block["signature"].as_str().unwrap_or("");
                    self.out.thinking(thinking, tx).await?;
                    self.blocks.insert(
                        index,
                        Block::Thinking {
                            thinking: thinking.to_owned(),
                            signature: signature.to_owned(),
                        },
                    );
                }
                Some("redacted_thinking") => {
                    self.out.emitted = true;
                    self.blocks.insert(
                        index,
                        Block::Redacted(block["data"].as_str().unwrap_or("").to_owned()),
                    );
                }
                Some("tool_use") => {
                    self.out.end_thought(tx).await?;
                    self.out.emitted = true;
                    let input = block["input"].clone();
                    self.blocks.insert(
                        index,
                        Block::Tool {
                            id: block["id"].as_str().ok_or("invalid tool call")?.to_owned(),
                            name: block["name"]
                                .as_str()
                                .ok_or("invalid tool call")?
                                .to_owned(),
                            input: input.to_string(),
                            initial: Value::Null,
                        },
                    );
                }
                _ => return Err("invalid model response".into()),
            }
        }
        self.stopped = true;
        self.finish(tx).await
    }

    pub(super) async fn finish(&mut self, tx: &Sender<Event>) -> Result<Reply> {
        if !self.stopped {
            return Err("truncated model stream".into());
        }
        let (text, calls, parts) = self.assemble()?;
        match (self.stop.as_deref(), calls.is_empty()) {
            (Some("end_turn" | "stop_sequence"), true) => (),
            (Some("tool_use"), false) => (),
            _ => return Err("model response incomplete or rejected".into()),
        }
        if text.is_empty() && calls.is_empty() {
            return Err("empty model response".into());
        }
        self.out.end_thought(tx).await?;
        self.out.flush(tx).await?;
        let mut message = json!({"role":"assistant","content":text});
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls);
        }
        self.secrets.reject(&message)?;
        self.out.emitted = true;
        Ok(Reply {
            message,
            usage: self.usage(),
            parts,
        })
    }

    fn assemble(&self) -> Result<(String, Vec<Value>, Vec<Value>)> {
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut parts = Vec::new();
        for (index, block) in &self.blocks {
            if *index >= BLOCK_LIMIT {
                return Err("too many model stream blocks".into());
            }
            match block {
                Block::Text(piece) => {
                    text.push_str(piece);
                    parts.push(json!({"kind":"text","text":piece}));
                }
                Block::Thinking {
                    thinking,
                    signature,
                } => {
                    if signature.is_empty() {
                        return Err("model thinking block without signature".into());
                    }
                    parts
                        .push(json!({"kind":"thinking","thinking":thinking,"signature":signature}));
                }
                Block::Redacted(data) => {
                    parts.push(json!({"kind":"redacted_thinking","data":data}))
                }
                Block::Tool {
                    id,
                    name,
                    input,
                    initial,
                } => {
                    let arguments = if input.is_empty() {
                        initial.to_string()
                    } else {
                        input.clone()
                    };
                    let parsed = serde_json::from_str::<Value>(&arguments)
                        .ok()
                        .filter(Value::is_object)
                        .ok_or("invalid tool call arguments")?;
                    self.out.secrets.reject(&parsed)?;
                    if calls.len() >= CALL_LIMIT {
                        return Err("too many tool calls".into());
                    }
                    calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}}));
                    parts.push(json!({"kind":"call","id":id}));
                }
            }
        }
        let signed = parts
            .iter()
            .any(|p| matches!(p["kind"].as_str(), Some("thinking" | "redacted_thinking")));
        Ok((text, calls, if signed { parts } else { Vec::new() }))
    }

    fn index(&self, value: &Value) -> Result<usize> {
        value["index"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n < BLOCK_LIMIT)
            .ok_or_else(|| "invalid model stream index".into())
    }

    fn require_started(&self) -> Result<()> {
        if !self.started {
            return Err("model stream data before message start".into());
        }
        Ok(())
    }

    /// Usage merges by replacement: a field only changes when a report carries it.
    fn merge_usage(&mut self, usage: &Value) -> Result<()> {
        for field in [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ] {
            if let Some(n) = usage[field].as_u64() {
                self.usage.insert(field, n);
            }
        }
        Ok(())
    }

    fn usage(&self) -> super::Usage {
        let get = |field: &str| self.usage.get(field).copied().unwrap_or(0);
        let prompt = get("input_tokens")
            .saturating_add(get("cache_creation_input_tokens"))
            .saturating_add(get("cache_read_input_tokens"));
        super::Usage {
            prompt,
            completion: get("output_tokens"),
            total: 0,
            cached: get("cache_read_input_tokens"),
            reasoning: 0,
        }
    }

    fn error(&self, value: &Value) -> Failure {
        let message = wire::error_message(self.secrets, value, &["/error/message", "/message"]);
        let code = wire::error_code(value, &["/error/type", "/type"]);
        match (message, code) {
            (Some(message), Some(code)) => format!("model stream error ({code}): {message}").into(),
            (Some(message), None) => format!("model stream error: {message}").into(),
            (None, Some(code)) => format!("model stream error ({code})").into(),
            (None, None) => "model stream error".to_owned(),
        }
        .into()
    }
}

/// One page of `GET /v1/models`: ids in order, checked, plus `last_id` when the
/// server says there is more.
pub(super) fn list_ids(body: &[u8]) -> Result<(Vec<String>, Option<String>)> {
    let invalid = || -> Failure { "invalid model list response".into() };
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut ids = Vec::new();
    for model in data.iter().take(1024) {
        if let Some(id) = model.get("id").and_then(Value::as_str)
            && wire::safe_list_id(id)
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_owned());
        }
    }
    let next = match value.get("has_more").and_then(Value::as_bool) {
        Some(true) => Some(
            value
                .get("last_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 256)
                .map(str::to_owned)
                .ok_or_else(invalid)?,
        ),
        _ => None,
    };
    Ok((ids, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::history::ToolResult;
    use crate::model::wire::{Options, Secrets, root, route};
    use reqwest::header;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn max_tokens_follow_the_thinking_policy() {
        assert_eq!(max_tokens(&Options::default(), Effort::None).unwrap(), 8192);
        assert_eq!(max_tokens(&Options::default(), Effort::Low).unwrap(), 8192);
        assert_eq!(
            max_tokens(&Options::default(), Effort::Medium).unwrap(),
            8192
        );
        assert_eq!(
            max_tokens(&Options::default(), Effort::High).unwrap(),
            12288
        );
        assert_eq!(max_tokens(&Options::default(), Effort::Max).unwrap(), 20480);
        assert_eq!(
            max_tokens(
                &Options {
                    max_tokens: Some(5000),
                    ..Default::default()
                },
                Effort::None
            )
            .unwrap(),
            5000
        );
        assert_eq!(
            max_tokens(
                &Options {
                    max_tokens: Some(5000),
                    ..Default::default()
                },
                Effort::Low
            )
            .unwrap(),
            5000
        );
        assert_eq!(
            max_tokens(
                &Options {
                    max_tokens: Some(1024),
                    ..Default::default()
                },
                Effort::Low
            )
            .unwrap_err()
            .to_string(),
            "max_tokens must exceed the thinking budget"
        );
    }

    #[test]
    fn route_and_headers_speak_messages() {
        let base = root(Api::Anthropic, "https://api.anthropic.com").unwrap();
        assert_eq!(base.as_str(), "https://api.anthropic.com/v1");
        assert_eq!(
            root(Api::Anthropic, "https://api.anthropic.com/v1/messages")
                .unwrap()
                .as_str(),
            "https://api.anthropic.com/v1"
        );
        assert_eq!(
            root(Api::Anthropic, "https://proxy.example.org/anthropic/v1")
                .unwrap()
                .as_str(),
            "https://proxy.example.org/anthropic/v1"
        );
        assert_eq!(
            root(Api::Anthropic, "https://proxy.example.org/anthropic")
                .unwrap()
                .as_str(),
            "https://proxy.example.org/anthropic/v1"
        );
        let built = route(
            Api::Anthropic,
            &base,
            "claude-sonnet-4-5",
            &Options::default(),
            None,
        )
        .unwrap();
        assert_eq!(built.url.as_str(), "https://api.anthropic.com/v1/messages");
        let headers = built.headers(Some("sk-ant-xyz")).unwrap();
        assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-xyz");
        assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
        assert_eq!(headers.get(header::ACCEPT).unwrap(), "text/event-stream");
        assert!(headers.get(header::AUTHORIZATION).is_none());
        assert!(headers.get("x-api-key").unwrap().is_sensitive());
        let bearer = route(
            Api::Anthropic,
            &base,
            "m",
            &Options {
                auth: Some(super::super::wire::AuthMode::Bearer),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(
            bearer
                .headers(Some("t"))
                .unwrap()
                .get(header::AUTHORIZATION)
                .unwrap(),
            "Bearer t"
        );
        assert!(
            bearer
                .headers(Some("t"))
                .unwrap()
                .get("x-api-key")
                .is_none()
        );
    }

    #[test]
    fn body_projects_system_tools_and_signed_replay() {
        let groups = vec![
            Group::Prefix(vec!["S1".into(), "S2".into()]),
            Group::User(vec![Part::Text("hi".into())]),
            Group::Assistant {
                text: "calling".into(),
                calls: vec![Call {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    arguments: "{\"path\":\"x\"}".into(),
                }],
                native: Some(json!({"v": 1, "api": "anthropic", "source": "s", "parts": [
                    {"kind": "thinking", "thinking": "t", "signature": "sig"},
                    {"kind": "text", "text": "calling"},
                    {"kind": "call", "id": "toolu_1"}
                ]})),
                results: vec![ToolResult {
                    call: 0,
                    output: "out".into(),
                    failed: false,
                }],
                updates: vec!["late".into()],
            },
            Group::User(vec![Part::Text("again".into())]),
        ];
        let tools = vec![
            json!({"type": "function", "function": {"name": "read", "description": "d", "parameters": {"type": "object"}, "strict": true}}),
        ];
        let body = encode(
            "claude-sonnet-4-5",
            &groups,
            &tools,
            Effort::High,
            &Options {
                prompt_cache: Some(true),
                ..Default::default()
            },
            "s",
        )
        .unwrap();
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 12288);
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 8192})
        );
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "S1"}, {"type": "text", "text": "S2", "cache_control": {"type": "ephemeral"}}])
        );
        assert_eq!(
            body["tools"][0],
            json!({"name": "read", "description": "d", "input_schema": {"type": "object"}})
        );
        assert!(body.get("temperature").is_none());
        let messages = body["messages"].as_array().unwrap();
        // The tool results and the user's next text share one user turn.
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1]["content"][0],
            json!({"type": "thinking", "thinking": "t", "signature": "sig"})
        );
        assert_eq!(
            messages[1]["content"][2],
            json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "x"}})
        );
        assert_eq!(
            messages[2]["content"][0],
            json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": "out", "is_error": false})
        );
        assert!(
            messages[2]["content"][1]["text"]
                .as_str()
                .unwrap()
                .starts_with("[Context update]\n")
        );
        // Another source: no thinking block survives.
        let foreign = encode(
            "claude-sonnet-4-5",
            &groups,
            &[],
            Effort::None,
            &Options::default(),
            "other",
        )
        .unwrap();
        assert_eq!(foreign["messages"][1]["content"][0]["type"], "text");
        assert!(foreign.get("thinking").is_none());
        assert!(foreign["system"][0].get("cache_control").is_none());
        // Without system, the breakpoint lands on the last tool.
        let no_system = encode(
            "claude-sonnet-4-5",
            &groups[1..],
            &tools,
            Effort::None,
            &Options {
                prompt_cache: Some(true),
                ..Default::default()
            },
            "x",
        )
        .unwrap();
        assert_eq!(
            no_system["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            encode(
                "claude-sonnet-4-5",
                &[groups[1].clone(), groups[2].clone()],
                &[],
                Effort::None,
                &Options::default(),
                "x"
            )
            .unwrap()["messages"][0]["role"]
                == "user"
        );
    }

    #[test]
    fn stream_requires_the_full_sequence() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(Some("sk-ant-secret"));
        let events = vec![
            (
                Some("message_start"),
                json!({"type": "message_start", "message": {"role": "assistant", "usage": {"input_tokens": 10, "output_tokens": 1}}}),
            ),
            (
                Some("content_block_start"),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            ),
            (
                Some("content_block_delta"),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "let me "}}),
            ),
            (
                Some("content_block_delta"),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "abc"}}),
            ),
            (
                Some("content_block_stop"),
                json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                Some("content_block_start"),
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            ),
            (
                Some("content_block_delta"),
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Hi the"}}),
            ),
            (
                Some("content_block_delta"),
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "re!"}}),
            ),
            (
                Some("content_block_stop"),
                json!({"type": "content_block_stop", "index": 1}),
            ),
            (
                Some("message_delta"),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
            ),
            (Some("message_stop"), json!({"type": "message_stop"})),
        ];
        let reply = runtime()
            .block_on(async {
                let mut state = State::new(&secrets, Some(true), Instant::now());
                let mut reply = None;
                for (name, value) in &events {
                    if let Some(found) = state.event(name.as_deref(), value, &tx).await.unwrap() {
                        reply = Some(found);
                    }
                }
                reply
            })
            .unwrap();
        assert_eq!(reply.message["content"], "Hi there!");
        assert_eq!(
            reply.usage,
            super::super::Usage {
                prompt: 10,
                completion: 5,
                total: 0,
                cached: 0,
                reasoning: 0
            }
        );
        assert_eq!(reply.parts[0]["kind"], "thinking");
        assert_eq!(reply.parts[0]["signature"], "abc");
        let mut shown = String::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::progress::Event::Delta(text) = event {
                shown.push_str(&text);
            }
        }
        assert_eq!(shown, "Hi there!");

        // A credential completed across two deltas is still refused, and nothing of
        // the second half reaches the UI.
        let mut leak = events.clone();
        leak[6].1["delta"]["text"] = json!("Hi sk-ant-sec");
        leak[7].1["delta"]["text"] = json!("ret!");
        let split = runtime().block_on(async {
            let mut state = State::new(&secrets, Some(true), Instant::now());
            for (name, value) in &leak {
                state.event(name.as_deref(), value, &tx).await?;
            }
            state.finish(&tx).await
        });
        assert_eq!(
            split.unwrap_err().to_string(),
            "model returned a credential"
        );
        let mut shown = String::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::progress::Event::Delta(text) = event {
                shown.push_str(&text);
            }
        }
        assert_eq!(shown, "Hi ");

        let mut cut = events.clone();
        cut.pop();
        let truncated = runtime().block_on(async {
            let mut state = State::new(&secrets, None, Instant::now());
            for (name, value) in &cut {
                state.event(name.as_deref(), value, &tx).await?;
            }
            state.finish(&tx).await
        });
        assert_eq!(truncated.unwrap_err().to_string(), "truncated model stream");

        let reflected = runtime().block_on(async {
            let mut state = State::new(&secrets, None, Instant::now());
            for (name, value) in &events[..4] {
                state.event(name.as_deref(), value, &tx).await?;
            }
            state.event(Some("content_block_delta"), &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "sk-ant-secret"}}), &tx).await
        });
        assert_eq!(
            reflected.unwrap_err().to_string(),
            "model returned a credential"
        );

        let mismatch = runtime().block_on(async {
            let mut state = State::new(&secrets, None, Instant::now());
            state
                .event(
                    Some("message_start"),
                    &json!({"type": "content_block_start", "index": 0}),
                    &tx,
                )
                .await
        });
        assert_eq!(
            mismatch.unwrap_err().to_string(),
            "model stream event mismatch"
        );
        let tool = runtime().block_on(async {
            let mut state = State::new(&secrets, None, Instant::now());
            let mut reply = None;
            for (name, value) in &[
                (Some("message_start"), json!({"type": "message_start", "message": {"usage": {}}})),
                (Some("content_block_start"), json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_9", "name": "read", "input": {}}})),
                (Some("content_block_delta"), json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}})),
                (Some("content_block_delta"), json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "\"x\"}"}})),
                (Some("content_block_stop"), json!({"type": "content_block_stop", "index": 0})),
                (Some("message_delta"), json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}})),
                (Some("message_stop"), json!({"type": "message_stop"})),
            ] {
                if let Some(found) = state.event(name.as_deref(), value, &tx).await? {
                    reply = Some(found);
                }
            }
            Result::Ok(reply.unwrap())
        })
        .unwrap();
        assert_eq!(
            tool.message["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"x\"}"
        );
        assert!(tool.parts.is_empty());
        let whole = runtime().block_on(async {
            let mut state = State::new(&secrets, None, Instant::now());
            state.whole(&json!({"role": "assistant", "content": [{"type": "text", "text": "whole"}], "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 1}}), &tx).await
        })
        .unwrap();
        assert_eq!(whole.message["content"], "whole");
    }

    #[test]
    fn model_pages_follow_last_id() {
        let (ids, next) = list_ids(br#"{"data":[{"id":"claude-sonnet-4-5","display_name":"Sonnet"}],"has_more":true,"last_id":"claude-sonnet-4-5"}"#).unwrap();
        assert_eq!(ids, vec!["claude-sonnet-4-5"]);
        assert_eq!(next.as_deref(), Some("claude-sonnet-4-5"));
        let (ids, next) = list_ids(br#"{"data":[{"id":"a"},{"id":"a"},{"id":" bad"}]}"#).unwrap();
        assert_eq!(ids, vec!["a"]);
        assert!(next.is_none());
        assert!(list_ids(br#"{"data":[],"has_more":true}"#).is_err());
        assert!(list_ids(b"{}").is_err());
    }
}
