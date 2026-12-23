//! Bedrock Converse Stream (plan §5): `/model/{id}/converse-stream` answering the
//! AWS event stream. The request is translated from the canonical history, the
//! verified frames are folded into one reply, and the reply is complete only at a
//! clean EOF after `messageStop`: the trailing `metadata` carries the usage.
use super::{
    Api, Result, Usage,
    eventstream::{Fault, Frame, Kind},
    history::{self, CONTEXT_UPDATE, CONTINUED, Call, Group, Part},
    wire::{self, Failure, Options, Out, Reply, Secrets},
};
use crate::progress::Event;
use crate::Effort;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Instant};
use tokio::sync::mpsc::Sender;

const DEFAULT_MAX_TOKENS: u32 = 8192;
const BLOCK_LIMIT: usize = 4096;
const CALL_LIMIT: usize = 256;
const CLAUDE: &str = "anthropic.claude-";
const NOVA: &str = "amazon.nova";

/// Whether the model is Claude, which takes extended thinking through
/// `additionalModelRequestFields` and the Anthropic `maxTokens` policy; an
/// inference profile ARN names it the same way.
pub(super) fn claude(model: &str) -> bool {
    model.to_ascii_lowercase().contains(CLAUDE)
}

/// Whether the model family takes `toolResult.status`: Claude and Nova. The
/// others get a failed output prefixed `Error: ` once and no status.
fn status_model(model: &str) -> bool {
    claude(model) || model.to_ascii_lowercase().contains(NOVA)
}

fn call_index(calls: &[Call], id: &str) -> Result<usize> {
    calls
        .iter()
        .position(|c| c.id == id)
        .ok_or_else(|| "invalid native history".into())
}

fn tool_use(call: &Call) -> Result<Value> {
    Ok(json!({"toolUse": {"toolUseId": call.id, "name": call.name,
        "input": serde_json::from_str::<Value>(&call.arguments).unwrap_or(json!({}))}}))
}

fn image_format(media: &str) -> Result<&'static str> {
    match media {
        "image/png" => Ok("png"),
        "image/jpeg" => Ok("jpeg"),
        "image/gif" => Ok("gif"),
        "image/webp" => Ok("webp"),
        _ => Err("invalid image data".into()),
    }
}

fn user_block(part: &Part) -> Result<Value> {
    match part {
        Part::Text(text) => Ok(json!({"text": text})),
        Part::Image(image) => Ok(json!({"image": {"format": image_format(image.media)?,
            "source": {"bytes": image.data}}})),
    }
}

/// The request body: leading system as text blocks, strict alternating turns,
/// tools as specs with JSON schemas, Claude-only thinking, one cache point.
pub(super) fn encode(
    model: &str,
    groups: &[Group],
    tools: &[Value],
    effort: Effort,
    options: &Options,
    source: &str,
) -> Result<Value> {
    let claude = claude(model);
    let max = if claude {
        super::anthropic::max_tokens(options, effort)?
    } else {
        options.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)
    };
    let mut body = json!({"inferenceConfig": {"maxTokens": max}});
    if claude && effort != Effort::None {
        body["additionalModelRequestFields"] =
            json!({"thinking": {"type": "enabled", "budget_tokens": wire::thinking_budget(effort)}});
    }
    let mut system = Vec::new();
    if let Some(Group::Prefix(prefix)) = groups.first() {
        system.extend(prefix.iter().map(|text| json!({"text": text})));
    }
    let specs: Vec<Value> = history::tools(tools)?
        .iter()
        .map(|tool| {
            let mut spec = json!({"name": tool["name"]});
            if let Some(description) = tool.get("description") {
                spec["description"] = description.clone();
            }
            spec["inputSchema"] = json!({"json": tool
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}))});
            json!({"toolSpec": spec})
        })
        .collect();
    let with_status = status_model(model);
    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for group in groups {
        match group {
            Group::Prefix(_) => (),
            Group::Update(text) => turns.push((
                "user",
                vec![json!({"text": format!("{CONTEXT_UPDATE}{text}")})],
            )),
            Group::User(parts) => {
                let blocks = parts
                    .iter()
                    .map(user_block)
                    .collect::<Result<Vec<_>>>()?;
                turns.push(("user", blocks));
            }
            Group::Assistant {
                text,
                calls,
                native,
                results,
                updates,
            } => {
                let parts = history::same_source(native.as_ref(), Api::Bedrock, source)
                    .filter(|parts| history::replay_matches(parts, text, calls));
                let mut blocks = Vec::new();
                match parts {
                    Some(parts) => {
                        for part in parts {
                            match part["kind"].as_str() {
                                Some("reasoning") => {
                                    let mut reasoning = json!({"text": part["text"]});
                                    if let Some(signature) =
                                        part["signature"].as_str().filter(|s| !s.is_empty())
                                    {
                                        reasoning["signature"] = json!(signature);
                                    }
                                    blocks.push(json!({"reasoningContent": {"reasoningText": reasoning}}));
                                }
                                Some("redacted") => blocks.push(
                                    json!({"reasoningContent": {"redactedContent": part["data"]}}),
                                ),
                                Some("text") => blocks.push(json!({"text": part["text"]})),
                                Some("call") => {
                                    let index = call_index(
                                        calls,
                                        part["id"].as_str().unwrap_or_default(),
                                    )?;
                                    blocks.push(tool_use(&calls[index])?);
                                }
                                _ => (),
                            }
                        }
                    }
                    None => {
                        if !text.is_empty() {
                            blocks.push(json!({"text": text}));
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
                    let mut results_blocks: Vec<Value> = results
                        .iter()
                        .map(|result| {
                            let text = result.output.as_str();
                            let text = if result.failed && !with_status && !text.starts_with("Error: ")
                            {
                                format!("Error: {text}")
                            } else {
                                text.to_owned()
                            };
                            let mut block = json!({"toolResult": {"toolUseId": calls[result.call].id,
                                "content": [{"text": text}]}});
                            if with_status {
                                block["toolResult"]["status"] =
                                    json!(if result.failed { "error" } else { "success" });
                            }
                            block
                        })
                        .collect();
                    results_blocks.extend(
                        updates
                            .iter()
                            .map(|text| json!({"text": format!("{CONTEXT_UPDATE}{text}")})),
                    );
                    turns.push(("user", results_blocks));
                } else if !updates.is_empty() {
                    turns.push((
                        "user",
                        updates
                            .iter()
                            .map(|text| json!({"text": format!("{CONTEXT_UPDATE}{text}")}))
                            .collect(),
                    ));
                }
            }
        }
    }
    let mut merged: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for (role, blocks) in turns {
        let blocks: Vec<Value> = blocks
            .into_iter()
            .filter(|b| b.get("text").is_none_or(|t| t.as_str().is_some_and(|t| !t.is_empty())))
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
        merged.insert(0, ("user", vec![json!({"text": CONTINUED})]));
    }
    if merged.is_empty() {
        return Err("empty inference history".into());
    }
    if options.prompt_cache == Some(true) {
        let point = json!({"cachePoint": {"type": "default"}});
        if !system.is_empty() {
            system.push(point);
        } else if let Some(blocks) = merged
            .iter_mut()
            .find(|(role, _)| *role == "user")
            .map(|(_, blocks)| blocks)
        {
            let at = blocks
                .iter()
                .position(|b| b.get("text").is_some())
                .map_or(0, |at| at + 1);
            blocks.insert(at, point);
        }
    }
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if !specs.is_empty() {
        body["toolConfig"] = json!({"tools": specs});
    }
    body["messages"] = Value::Array(
        merged
            .into_iter()
            .map(|(role, blocks)| json!({"role": role, "content": blocks}))
            .collect(),
    );
    Ok(body)
}

enum Block {
    Text(String),
    Reasoning {
        text: String,
        signature: String,
    },
    Redacted(Vec<u8>),
    Tool {
        id: String,
        name: String,
        input: String,
    },
    /// Opened by a `contentBlockStart` that named no tool; the first delta says
    /// which kind it is.
    Pending,
}

/// One Converse stream's state: indexed blocks, the explicitly started block
/// closed by its `contentBlockStop`, usage merged by replacement, the stop
/// required before the trailing `metadata` and the clean EOF.
pub(super) struct State<'a> {
    pub out: Out<'a>,
    blocks: BTreeMap<usize, Block>,
    /// The block a `contentBlockStart` opened and no `contentBlockStop` closed.
    open: Option<usize>,
    closed: BTreeMap<usize, ()>,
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
            closed: BTreeMap::new(),
            usage: BTreeMap::new(),
            started: false,
            stop: None,
            stopped: false,
            secrets,
        }
    }

    /// One verified frame; the reply comes from [`Self::finish`] at EOF, so this
    /// never returns one. An exception or error frame fails the stream with the
    /// retry class the code name says.
    pub(super) async fn event(&mut self, frame: Frame, tx: &Sender<Event>) -> Result<Option<Reply>> {
        match frame.kind {
            Kind::Exception => {
                let message =
                    wire::error_message(self.secrets, &frame.payload, &["/message"]);
                return Err(self.exception(
                    frame.name.as_deref().unwrap_or("exception"),
                    message.as_deref(),
                ));
            }
            Kind::Error => {
                return Err(self.exception(
                    frame.name.as_deref().unwrap_or("error"),
                    frame.message.as_deref(),
                ));
            }
            Kind::Event => (),
        }
        let value = &frame.payload;
        match frame.name.as_deref().unwrap_or_default() {
            "messageStart" => {
                if self.started || self.stopped {
                    return Err("invalid model stream sequence".into());
                }
                if value["message"]["role"].as_str().is_some_and(|role| role != "assistant") {
                    return Err("invalid model stream start".into());
                }
                self.started = true;
                self.merge_usage(&value["message"]["usage"]);
                Ok(None)
            }
            "contentBlockStart" => {
                self.require_started()?;
                if self.stopped || self.open.is_some() {
                    return Err("invalid model stream sequence".into());
                }
                let index = self.index(value)?;
                if self.blocks.contains_key(&index) {
                    return Err("invalid model stream sequence".into());
                }
                let tool = &value["start"]["toolUse"];
                let block = match (tool["toolUseId"].as_str(), tool["name"].as_str()) {
                    (Some(id), Some(name)) if !id.is_empty() && !name.is_empty() => Block::Tool {
                        id: id.to_owned(),
                        name: name.to_owned(),
                        input: String::new(),
                    },
                    (Some(_), _) | (_, Some(_)) => return Err("invalid tool call".into()),
                    _ => Block::Pending,
                };
                let tool = matches!(block, Block::Tool { .. });
                self.blocks.insert(index, block);
                if tool {
                    self.out.end_thought(tx).await?;
                }
                self.open = Some(index);
                Ok(None)
            }
            "contentBlockDelta" => {
                self.require_started()?;
                if self.stopped {
                    return Err("data after model stream end".into());
                }
                let index = self.index(value)?;
                // A delta may open its block implicitly (no start, or an empty
                // `{}` start); it may never reopen one a stop has closed.
                if self.closed.contains_key(&index) {
                    return Err("invalid model stream sequence".into());
                }
                let delta = &value["delta"];
                if let Some(text) = delta["text"].as_str() {
                    self.block(index, || Block::Text(String::new()))?;
                    self.out.text(text, tx).await?;
                    if let Some(Block::Text(buffer)) = self.blocks.get_mut(&index) {
                        buffer.push_str(text);
                    }
                } else if let Some(piece) = delta["toolUse"]["input"].as_str() {
                    let block = self
                        .blocks
                        .get_mut(&index)
                        .ok_or("invalid model stream sequence")?;
                    match block {
                        Block::Tool { input, .. } if self.open == Some(index) => {
                            input.push_str(piece)
                        }
                        Block::Tool { .. } => return Err("invalid model stream sequence".into()),
                        _ => return Err("invalid model stream delta".into()),
                    }
                } else if let Some(reasoning) = delta.get("reasoningContent") {
                    if let Some(text) = reasoning["text"].as_str() {
                        self.block(index, || Block::Reasoning {
                            text: String::new(),
                            signature: String::new(),
                        })?;
                        self.out.thinking(text, tx).await?;
                        if let Some(Block::Reasoning { text: buffer, .. }) = self.blocks.get_mut(&index) {
                            buffer.push_str(text);
                        }
                    } else if let Some(signature) = reasoning["signature"].as_str() {
                        match self.blocks.get_mut(&index) {
                            Some(Block::Reasoning { signature: buffer, .. }) => buffer.push_str(signature),
                            Some(Block::Pending) => {
                                self.blocks.insert(index, Block::Reasoning { text: String::new(), signature: signature.to_owned() });
                            }
                            _ => return Err("invalid model stream delta".into()),
                        }
                    } else if let Some(fragment) = reasoning["redactedContent"].as_str() {
                        let bytes = crate::browser::base64_decode(fragment)
                            .map_err(|_| "invalid model stream redacted content")?;
                        let block = self.block(index, || Block::Redacted(Vec::new()))?;
                        if let Block::Redacted(buffer) = block {
                            buffer.extend_from_slice(&bytes);
                        }
                    } else {
                        return Err("invalid model stream delta".into());
                    }
                } else {
                    return Err("invalid model stream delta".into());
                }
                Ok(None)
            }
            "contentBlockStop" => {
                self.require_started()?;
                if self.stopped {
                    return Err("data after model stream end".into());
                }
                let index = self.index(value)?;
                let explicit = self.open == Some(index);
                if explicit {
                    self.open = None;
                }
                let Some(block) = self.blocks.get_mut(&index) else {
                    return Err("invalid model stream sequence".into());
                };
                if self.closed.contains_key(&index) {
                    return Err("invalid model stream sequence".into());
                }
                if !explicit && matches!(block, Block::Tool { .. } | Block::Pending) {
                    return Err("invalid model stream sequence".into());
                }
                if let Block::Tool { input, .. } = block
                    && input.is_empty()
                {
                    *input = "{}".to_owned();
                }
                self.closed.insert(index, ());
                Ok(None)
            }
            "messageStop" => {
                self.require_started()?;
                if self.open.is_some() || self.stopped {
                    return Err("invalid model stream sequence".into());
                }
                let reason = value["stopReason"].as_str().unwrap_or_default();
                if !matches!(reason, "end_turn" | "stop_sequence" | "tool_use") {
                    return Err("model response incomplete or rejected".into());
                }
                self.stop = Some(reason.to_owned());
                self.stopped = true;
                Ok(None)
            }
            "metadata" => {
                if !self.stopped {
                    return Err("invalid model stream sequence".into());
                }
                self.merge_usage(&value["usage"]);
                Ok(None)
            }
            // Latency and count metrics carry no tokens and no content.
            "metrics" => Ok(None),
            _ => Err("invalid model stream event".into()),
        }
    }

    /// The reply at a clean EOF: the stop must have arrived, every explicitly
    /// started block closed, and the stop reason and the calls agree.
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
        let mut message = json!({"role": "assistant", "content": text});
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
            match block {
                Block::Text(piece) => {
                    text.push_str(piece);
                    parts.push(json!({"kind": "text", "text": piece}));
                }
                Block::Reasoning { text: thought, signature } => {
                    parts.push(json!({"kind": "reasoning", "text": thought, "signature": signature}));
                }
                Block::Redacted(bytes) => parts.push(json!({
                    "kind": "redacted",
                    "data": crate::browser::base64_encode(bytes),
                })),
                Block::Tool { id, name, input } => {
                    let parsed = serde_json::from_str::<Value>(input)
                        .ok()
                        .filter(Value::is_object)
                        .ok_or("invalid tool call arguments")?;
                    self.out.secrets.reject(&parsed)?;
                    if calls.len() >= CALL_LIMIT {
                        return Err("too many tool calls".into());
                    }
                    calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": input}}));
                    parts.push(json!({"kind": "call", "id": id}));
                }
                Block::Pending => return Err("invalid model stream block".into()),
            }
            let _ = index;
        }
        let signed = parts
            .iter()
            .any(|p| matches!(p["kind"].as_str(), Some("reasoning" | "redacted")));
        Ok((text, calls, if signed { parts } else { Vec::new() }))
    }

    /// The block at `index` for a delta, opened implicitly by the first one;
    /// a block of another kind at the same index is a mixed block, refused.
    fn block(
        &mut self,
        index: usize,
        prototype: impl FnOnce() -> Block,
    ) -> Result<&mut Block> {
        if self.open.is_some_and(|open| open != index) {
            return Err("invalid model stream sequence".into());
        }
        let same = |block: &Block, prototype: &Block| {
            matches!(
                (block, prototype),
                (Block::Text(_), Block::Text(_))
                    | (Block::Reasoning { .. }, Block::Reasoning { .. })
                    | (Block::Redacted(_), Block::Redacted(_))
                    | (Block::Tool { .. }, Block::Tool { .. })
            )
        };
        let prototype = prototype();
        match self.blocks.entry(index) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(prototype);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => match entry.get() {
                Block::Pending => {
                    entry.insert(prototype);
                }
                block if same(block, &prototype) => (),
                Block::Tool { .. } => {
                    return Err("invalid model stream sequence".into());
                }
                _ => return Err("invalid model stream delta".into()),
            },
        }
        Ok(self.blocks.get_mut(&index).expect("inserted above"))
    }

    fn index(&self, value: &Value) -> Result<usize> {
        value["contentBlockIndex"]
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
    fn merge_usage(&mut self, usage: &Value) {
        for field in [
            "inputTokens",
            "outputTokens",
            "totalTokens",
            "cacheReadInputTokens",
            "cacheWriteInputTokens",
        ] {
            if let Some(n) = usage[field].as_u64() {
                self.usage.insert(field, n);
            }
        }
    }

    /// `inputTokens` excludes the cached tokens unless `totalTokens` says it
    /// already counts them: then the inclusive figure stays as it is.
    fn usage(&self) -> Usage {
        let get = |field: &str| self.usage.get(field).copied().unwrap_or(0);
        let (input, output, total) = (
            get("inputTokens"),
            get("outputTokens"),
            get("totalTokens"),
        );
        let cache = get("cacheReadInputTokens").saturating_add(get("cacheWriteInputTokens"));
        let prompt = if cache > 0 && total == input.saturating_add(output) {
            input
        } else {
            input.saturating_add(cache)
        };
        Usage {
            prompt,
            completion: output,
            total: if total > 0 {
                total
            } else {
                prompt.saturating_add(output)
            },
            cached: get("cacheReadInputTokens"),
            reasoning: 0,
        }
    }

    fn exception(&self, code: &str, message: Option<&str>) -> Failure {
        let code = wire::error_code(&json!({"code": code}), &["/code"]).unwrap_or_else(|| "exception".to_owned());
        let text = match message {
            Some(message) => format!("model stream error ({code}): {message}"),
            None => format!("model stream error ({code})"),
        };
        Fault {
            text,
            retryable: super::eventstream::retryable(&code),
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::history::ToolResult;
    use crate::model::wire::Secrets;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn text(index: u64, piece: &str) -> Frame {
        frame("contentBlockDelta", json!({"contentBlockIndex": index, "delta": {"text": piece}}))
    }

    fn frame(name: &str, payload: Value) -> Frame {
        Frame {
            kind: Kind::Event,
            name: Some(name.to_owned()),
            message: None,
            payload,
        }
    }

    async fn run(frames: &[Frame], secrets: &Secrets) -> Result<Option<Reply>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let mut state = State::new(secrets, None, Instant::now());
        for frame in frames {
            state.event(frame.clone(), &tx).await?;
        }
        drop(tx);
        while rx.recv().await.is_some() {}
        let (done, _rx) = tokio::sync::mpsc::channel(1);
        state.finish(&done).await.map(Some)
    }

    #[test]
    fn claude_takes_thinking_and_the_anthropic_max_tokens_policy() {
        assert!(claude("anthropic.claude-sonnet-4-5-20250929-v1:0"));
        assert!(claude(
            "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-5-20250929-v1:0"
        ));
        assert!(!claude("amazon.nova-pro-v1:0"));
        assert!(status_model("amazon.nova-lite-v1:0"));
        assert!(!status_model("meta.llama3-70b-instruct-v1"));
        let groups = vec![Group::User(vec![Part::Text("hi".to_owned())])];
        let claude_body = encode(
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            &groups,
            &[],
            Effort::Low,
            &Options::default(),
            "src",
        )
        .unwrap();
        assert_eq!(
            claude_body["additionalModelRequestFields"]["thinking"],
            json!({"type": "enabled", "budget_tokens": 1024})
        );
        assert_eq!(claude_body["inferenceConfig"]["maxTokens"], 8192);
        let nova = encode(
            "amazon.nova-pro-v1:0",
            &groups,
            &[],
            Effort::Low,
            &Options::default(),
            "src",
        )
        .unwrap();
        assert!(nova.get("additionalModelRequestFields").is_none());
        assert_eq!(nova["inferenceConfig"]["maxTokens"], 8192);
        let llama = encode(
            "meta.llama3-70b-instruct-v1",
            &groups,
            &[],
            Effort::Max,
            &Options {
                max_tokens: Some(500),
                ..Default::default()
            },
            "src",
        )
        .unwrap();
        assert_eq!(llama["inferenceConfig"]["maxTokens"], 500);
        assert!(
            encode(
                "anthropic.claude-sonnet-4-5-20250929-v1:0",
                &groups,
                &[],
                Effort::Low,
                &Options {
                    max_tokens: Some(1024),
                    ..Default::default()
                },
                "src",
            )
            .is_err()
        );
    }

    #[test]
    fn encode_projects_history_tools_images_and_cache_points() {
        let groups = vec![
            Group::Prefix(vec!["S1".to_owned(), "S2".to_owned()]),
            Group::User(vec![
                Part::Text("look".to_owned()),
                Part::Image(history::image(&format!(
                    "data:image/png;base64,{}",
                    crate::browser::base64_encode(b"\x89PNG\r\n\x1a\nxxxx")
                ))
                .unwrap()),
            ]),
            Group::Assistant {
                text: "calling".to_owned(),
                calls: vec![
                    Call {
                        id: "toolu_1".to_owned(),
                        name: "read_file".to_owned(),
                        arguments: r#"{"path":"notes.md"}"#.to_owned(),
                    },
                    Call {
                        id: "toolu_2".to_owned(),
                        name: "shell".to_owned(),
                        arguments: "{}".to_owned(),
                    },
                ],
                native: None,
                results: vec![
                    ToolResult {
                        call: 0,
                        output: "line1".to_owned(),
                        failed: false,
                    },
                    ToolResult {
                        call: 1,
                        output: "boom".to_owned(),
                        failed: true,
                    },
                ],
                updates: vec!["S3".to_owned()],
            },
            Group::User(vec![Part::Text("thanks".to_owned())]),
        ];
        let tools = vec![json!({"type": "function", "function": {"name": "read_file",
            "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}})];
        let body = encode(
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            &groups,
            &tools,
            Effort::None,
            &Options {
                prompt_cache: Some(true),
                ..Default::default()
            },
            "src",
        )
        .unwrap();
        assert_eq!(
            body["system"],
            json!([{"text": "S1"}, {"text": "S2"}, {"cachePoint": {"type": "default"}}])
        );
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"]["properties"]["path"]["type"],
            "string"
        );
        assert_eq!(body["toolConfig"]["tools"][0]["toolSpec"]["description"], "Read");
        let messages = body["messages"].as_array().unwrap();
        // Converse requires strict alternation: the tool results and the
        // trailing user text are both `user` turns, so they merge into one.
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][0], json!({"text": "look"}));
        assert_eq!(messages[0]["content"][1]["image"]["format"], "png");
        assert!(messages[0]["content"][1]["image"]["source"]["bytes"]
            .as_str()
            .is_some_and(|b| b.starts_with("iVBOR")));
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0], json!({"text": "calling"}));
        assert_eq!(
            messages[1]["content"][1]["toolUse"],
            json!({"toolUseId": "toolu_1", "name": "read_file", "input": {"path": "notes.md"}})
        );
        assert_eq!(messages[1]["content"][2]["toolUse"]["input"], json!({}));
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[2]["content"][0]["toolResult"],
            json!({"toolUseId": "toolu_1", "content": [{"text": "line1"}], "status": "success"})
        );
        assert_eq!(
            messages[2]["content"][1]["toolResult"],
            json!({"toolUseId": "toolu_2", "content": [{"text": "boom"}], "status": "error"})
        );
        assert_eq!(messages[2]["content"][2]["text"], format!("{CONTEXT_UPDATE}S3"));
        assert_eq!(messages[2]["content"][3], json!({"text": "thanks"}));
        for foreign in ["model", "stream", "max_tokens", "thinking", "messages"] {
            if foreign != "messages" {
                assert!(body.get(foreign).is_none(), "{foreign}");
            }
        }
        // A model of another family: no status, the failed output prefixed once.
        let llama = encode("meta.llama3-70b-instruct-v1", &groups, &tools, Effort::None, &Options::default(), "src")
            .unwrap();
        let results = &llama["messages"][2]["content"];
        assert_eq!(llama["messages"][2]["content"][3]["text"], "thanks");
        assert!(results[0]["toolResult"].get("status").is_none());
        assert_eq!(results[1]["toolResult"]["content"][0]["text"], "Error: boom");
        // Without a system the cache point follows the first user text; a
        // disabled cache leaves nothing behind, and a mid-history system is a
        // context update.
        let mut no_system = groups.clone();
        no_system.remove(0);
        let cached = encode(
            "amazon.nova-pro-v1:0",
            &no_system,
            &[],
            Effort::None,
            &Options {
                prompt_cache: Some(true),
                ..Default::default()
            },
            "src",
        )
        .unwrap();
        assert_eq!(cached["messages"][0]["content"][1], json!({"cachePoint": {"type": "default"}}));
        let plain = encode(
            "amazon.nova-pro-v1:0",
            &no_system,
            &[],
            Effort::None,
            &Options::default(),
            "src",
        )
        .unwrap();
        assert!(!plain.to_string().contains("cachePoint"));
        let updates = vec![
            Group::User(vec![Part::Text("a".to_owned())]),
            Group::Update("S3".to_owned()),
            Group::User(vec![Part::Text("b".to_owned())]),
        ];
        let merged = encode("amazon.nova-pro-v1:0", &updates, &[], Effort::None, &Options::default(), "src")
            .unwrap();
        assert_eq!(merged["messages"].as_array().unwrap().len(), 1);
        assert_eq!(merged["messages"][0]["content"][1]["text"], format!("{CONTEXT_UPDATE}S3"));
        assert_eq!(merged["messages"][0]["content"][2]["text"], "b");
    }

    /// Text without a start, a tool call in fragments, reasoning with its
    /// signature and redacted bytes, the stop, then the trailing metadata: the
    /// frozen numbers of plan §9 (10 in, 7 read, 3 written, 5 out, 25 total).
    #[test]
    fn decodes_the_converse_stream_to_a_reply() {
        runtime().block_on(async {
            let secrets = Secrets::new(Some("AKIDEXAMPLE"));
            let frames = vec![
                frame("messageStart", json!({"message": {"role": "assistant", "usage": {"inputTokens": 10, "cacheReadInputTokens": 7, "cacheWriteInputTokens": 3}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "thinking "}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "hard"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "si"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "g=="}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"reasoningContent": {"redactedContent": "AQID"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 1, "delta": {"reasoningContent": {"redactedContent": "BA=="}}})),
                text(2, "Hello "),
                text(2, "world"),
                frame("contentBlockStop", json!({"contentBlockIndex": 2})),
                frame("contentBlockStart", json!({"contentBlockIndex": 3, "start": {"toolUse": {"toolUseId": "toolu_9", "name": "read_file"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 3, "delta": {"toolUse": {"input": "{\"path\":"}}})),
                frame("contentBlockDelta", json!({"contentBlockIndex": 3, "delta": {"toolUse": {"input": "\"notes.md\"}"}}})),
                frame("contentBlockStop", json!({"contentBlockIndex": 3})),
                frame("contentBlockStart", json!({"contentBlockIndex": 4, "start": {"toolUse": {"toolUseId": "toolu_10", "name": "status"}}})),
                frame("contentBlockStop", json!({"contentBlockIndex": 4})),
                frame("messageStop", json!({"stopReason": "tool_use"})),
                frame("metadata", json!({"usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 25, "cacheReadInputTokens": 7, "cacheWriteInputTokens": 3}, "metrics": {"latencyMs": 42}})),
            ];
            let reply = run(&frames, &secrets).await.unwrap().unwrap();
            assert_eq!(reply.message["content"], "Hello world");
            let calls = reply.message["tool_calls"].as_array().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0]["function"]["arguments"], r#"{"path":"notes.md"}"#);
            assert_eq!(calls[1]["function"]["arguments"], "{}");
            assert_eq!(calls[0]["id"], "toolu_9");
            assert_eq!(reply.usage, Usage { prompt: 20, completion: 5, total: 25, cached: 7, reasoning: 0 });
            assert_eq!(reply.parts[0]["kind"], "reasoning");
            assert_eq!(reply.parts[0]["text"], "thinking hard");
            assert_eq!(reply.parts[0]["signature"], "sig==");
            assert_eq!(reply.parts[1]["kind"], "redacted");
            assert_eq!(reply.parts[1]["data"], crate::browser::base64_encode(&[1, 2, 3, 4]));
            assert_eq!(reply.parts[2], json!({"kind": "text", "text": "Hello world"}));
            assert_eq!(reply.parts[3], json!({"kind": "call", "id": "toolu_9"}));
            assert_eq!(reply.parts[4], json!({"kind": "call", "id": "toolu_10"}));
            // Inclusive counters: input already counts the cached tokens.
            let inclusive = vec![
                frame("messageStart", json!({"message": {"role": "assistant"}})),
                text(0, "ok"),
                frame("messageStop", json!({"stopReason": "end_turn"})),
                frame("metadata", json!({"usage": {"inputTokens": 20, "outputTokens": 5, "totalTokens": 25, "cacheReadInputTokens": 7, "cacheWriteInputTokens": 3}})),
            ];
            let reply = run(&inclusive, &secrets).await.unwrap().unwrap();
            assert_eq!(reply.usage, Usage { prompt: 20, completion: 5, total: 25, cached: 7, reasoning: 0 });
            assert!(reply.parts.is_empty(), "nothing signed, nothing to replay");
            // Without metadata the usage is what messageStart carried, summed.
            let bare = vec![
                frame("messageStart", json!({"message": {"role": "assistant", "usage": {"inputTokens": 3}}})),
                text(0, "ok"),
                frame("messageStop", json!({"stopReason": "end_turn"})),
            ];
            let reply = run(&bare, &secrets).await.unwrap().unwrap();
            assert_eq!(reply.usage, Usage { prompt: 3, completion: 0, total: 3, cached: 0, reasoning: 0 });
            // The same reply replays as reasoning blocks in provider order.
            let signed = json!({"v": 1, "api": "bedrock", "source": "src", "parts": [
                {"kind": "reasoning", "text": "thinking hard", "signature": "sig=="},
                {"kind": "redacted", "data": "AQIDBA=="},
                {"kind": "text", "text": "Hello world"},
                {"kind": "call", "id": "toolu_9"},
                {"kind": "call", "id": "toolu_10"},
            ]});
            let groups = vec![
                Group::User(vec![Part::Text("hi".to_owned())]),
                Group::Assistant {
                    text: "Hello world".to_owned(),
                    calls: vec![
                        Call { id: "toolu_9".to_owned(), name: "read_file".to_owned(), arguments: "{}".to_owned() },
                        Call { id: "toolu_10".to_owned(), name: "status".to_owned(), arguments: "{}".to_owned() },
                    ],
                    native: Some(signed),
                    results: vec![
                        ToolResult { call: 0, output: "ok".to_owned(), failed: false },
                        ToolResult { call: 1, output: "ok".to_owned(), failed: false },
                    ],
                    updates: vec![],
                },
                Group::User(vec![Part::Text("go on".to_owned())]),
            ];
            let body = encode("anthropic.claude-sonnet-4-5-20250929-v1:0", &groups, &[], Effort::None, &Options::default(), "src").unwrap();
            let assistant = &body["messages"][1]["content"];
            assert_eq!(assistant[0]["reasoningContent"]["reasoningText"], json!({"text": "thinking hard", "signature": "sig=="}));
            assert_eq!(assistant[1]["reasoningContent"]["redactedContent"], "AQIDBA==");
            assert_eq!(assistant[2], json!({"text": "Hello world"}));
            assert_eq!(assistant[3]["toolUse"]["toolUseId"], "toolu_9");
            assert_eq!(body["messages"][2]["content"][0]["toolResult"]["status"], "success");
        });
    }

    /// Sequence faults and exceptions: data before the start, deltas after the
    /// stop, a mixed block, a missing stop, a rejected stop reason, an
    /// exception before and after output.
    #[test]
    fn refuses_broken_sequences_and_classifies_exceptions() {
        runtime().block_on(async {
            let secrets = Secrets::new(None);
            let start = frame("messageStart", json!({"message": {"role": "assistant"}}));
            let stop = frame("messageStop", json!({"stopReason": "end_turn"}));
            let delta = text(0, "x");
            for (frames, message) in [
                (vec![delta.clone()], "model stream data before message start"),
                (vec![start.clone(), start.clone()], "invalid model stream sequence"),
                (vec![start.clone(), stop.clone(), delta.clone()], "data after model stream end"),
                (vec![start.clone(), delta.clone()], "truncated model stream"),
                (vec![start.clone(), delta.clone(), text(0, "")], "truncated model stream"),
                (
                    vec![start.clone(), delta.clone(), frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "mixed"}}}))],
                    "invalid model stream delta",
                ),
                (
                    vec![start.clone(), delta.clone(), frame("contentBlockDelta", json!({"contentBlockIndex": 0, "delta": {"toolUse": {"input": "{}"}}}))],
                    "invalid model stream delta",
                ),
                (
                    vec![start.clone(), delta.clone(), frame("contentBlockStop", json!({"contentBlockIndex": 0})), delta.clone()],
                    "invalid model stream sequence",
                ),
                (
                    vec![start.clone(), frame("contentBlockStart", json!({"contentBlockIndex": 0, "start": {"toolUse": {"toolUseId": "t", "name": "n"}}})), stop.clone()],
                    "invalid model stream sequence",
                ),
                (
                    vec![start.clone(), delta.clone(), frame("messageStop", json!({"stopReason": "max_tokens"}))],
                    "model response incomplete or rejected",
                ),
                (
                    vec![start.clone(), delta.clone(), frame("messageStop", json!({"stopReason": "end_turn"})), frame("metadata", json!({})), delta.clone()],
                    "data after model stream end",
                ),
                (
                    vec![start.clone(), frame("metadata", json!({}))],
                    "invalid model stream sequence",
                ),
                (
                    vec![start.clone(), delta.clone(), frame("ping", json!({}))],
                    "invalid model stream event",
                ),
                (
                    vec![start.clone(), frame("messageStop", json!({"stopReason": "tool_use"}))],
                    "model response incomplete or rejected",
                ),
            ] {
                let error = run(&frames, &secrets).await.unwrap_err();
                assert_eq!(error.to_string(), message, "{frames:?}");
            }
            // Metrics are ignorable; an empty text is not output but no fault.
            let ok = run(
                &[start.clone(), delta.clone(), stop.clone(), frame("metrics", json!({"latencyMs": 3}))],
                &secrets,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(ok.message["content"], "x");
            // Exceptions: retryable before output, final after, never shown raw.
            let throttled = Frame {
                kind: Kind::Exception,
                name: Some("throttlingException".to_owned()),
                message: None,
                payload: json!({"message": "Too many requests"}),
            };
            let error = run(&[start.clone(), throttled.clone()], &secrets).await.unwrap_err();
            assert_eq!(error.to_string(), "model stream error (throttlingException): Too many requests");
            assert!(error.downcast_ref::<Fault>().unwrap().retryable);
            let after = run(&[start.clone(), delta.clone(), throttled], &secrets).await.unwrap_err();
            assert!(after.downcast_ref::<Fault>().unwrap().retryable);
            let validation = Frame {
                kind: Kind::Exception,
                name: Some("ValidationException".to_owned()),
                message: None,
                payload: json!({"message": "bad"}),
            };
            let error = run(&[start.clone(), validation], &secrets).await.unwrap_err();
            assert!(!error.downcast_ref::<Fault>().unwrap().retryable);
            let error = run(
                &[Frame { kind: Kind::Error, name: Some("accessDeniedException".to_owned()), message: Some("no".to_owned()), payload: Value::Null }],
                &secrets,
            )
            .await
            .unwrap_err();
            assert_eq!(error.to_string(), "model stream error (accessDeniedException): no");
            assert!(!error.downcast_ref::<Fault>().unwrap().retryable);
            // A secret inside an exception message is redacted, never shown.
            let secrets = Secrets::new(Some("AKIDEXAMPLE"));
            let leak = Frame {
                kind: Kind::Exception,
                name: Some("validationException".to_owned()),
                message: None,
                payload: json!({"message": "key AKIDEXAMPLE rejected"}),
            };
            let error = run(&[start, leak], &secrets).await.unwrap_err();
            assert!(!error.to_string().contains("AKIDEXAMPLE"), "{}", error);
        });
    }
}
