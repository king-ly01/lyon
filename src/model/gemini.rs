//! Gemini GenerateContent: `/models/{id}:streamGenerateContent?alt=sse` over SSE (or
//! one JSON document), thought signatures replayed per part, the OpenAI subset of
//! JSON schema mapped onto Gemini's, and paged `/models`.
use super::wire::Failure;
use super::{
    Api, Result,
    history::{self, CONTEXT_UPDATE, CONTINUED, Call, Group, Ids, Part, ToolResult},
    wire::{self, Options, Out, Reply, Secrets},
};
use crate::Effort;
use crate::progress::Event;
use serde_json::{Map, Value, json};
use std::time::Instant;
use tokio::sync::mpsc::Sender;

const CALL_LIMIT: usize = 256;
const SCHEMA_DEPTH: usize = 32;
const TYPES: [&str; 6] = ["OBJECT", "ARRAY", "STRING", "INTEGER", "NUMBER", "BOOLEAN"];

/// Whether the model family signs every part and refuses unsigned tool history.
pub(crate) fn strict_signer(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("gemini-3")
}

/// The request body: prefix as `systemInstruction`, strict alternating `contents`,
/// function declarations with sanitized schemas, generation config without a model.
pub(super) fn encode(
    model: &str,
    groups: &[Group],
    tools: &[Value],
    effort: Effort,
    options: &Options,
    source: &str,
) -> Result<Value> {
    let mut body = json!({});
    if let Some(Group::Prefix(prefix)) = groups.first() {
        let parts: Vec<Value> = prefix.iter().filter(|text| !text.is_empty()).map(|text| json!({"text": text})).collect();
        if !parts.is_empty() { body["systemInstruction"] = json!({"parts": parts}); }
    }
    let declarations: Vec<Value> = history::tools(tools)?
        .into_iter()
        .map(|tool| {
            let mut flat = json!({"name": tool["name"]});
            if let Some(description) = tool.get("description") {
                flat["description"] = description.clone();
            }
            match tool.get("parameters") {
                None => (),
                Some(parameters) => {
                    let schema = sanitize_schema(parameters)?;
                    if schema.get("properties").is_some_and(|p| p.as_object().is_some_and(|o| !o.is_empty()))
                        || schema.get("required").is_some_and(Value::is_array)
                    {
                        flat["parameters"] = schema;
                    }
                }
            }
            Ok(flat)
        })
        .collect::<Result<Vec<_>>>()?;
    if !declarations.is_empty() { body["tools"] = json!([{ "functionDeclarations": declarations }]); }
    let mut config = json!({"candidateCount": 1});
    if let Some(max) = options.max_tokens { config["maxOutputTokens"] = json!(max); }
    if wire::thinking_on(effort) {
        config["thinkingConfig"] = if strict_signer(model) {
            let level = if model.to_ascii_lowercase().contains("flash") {
                match effort {
                    Effort::Minimal => "MINIMAL",
                    Effort::Low => "LOW",
                    Effort::Medium => "MEDIUM",
                    Effort::High | Effort::XHigh | Effort::Max => "HIGH",
                    Effort::None => "LOW",
                }
            } else if matches!(effort, Effort::High | Effort::XHigh | Effort::Max) {
                "HIGH"
            } else {
                "LOW"
            };
            json!({"includeThoughts": true, "thinkingLevel": level})
        } else {
            json!({"includeThoughts": true, "thinkingBudget": wire::thinking_budget(effort)})
        };
    }
    body["generationConfig"] = config;

    let strict = strict_signer(model);
    let mut turns: Vec<history::Turn> = Vec::new();
    for group in groups {
        match group {
            Group::Prefix(_) => (),
            Group::Update(text) => turns.push(update_turn(text)),
            Group::User(parts) => turns.push(("user", user_parts(parts)?)),
            Group::Assistant { text, calls, native, results, updates } => {
                let replay = history::same_source(native.as_ref(), Api::Gemini, source)
                    .filter(|parts| history::replay_matches(parts, text, calls))
                    .filter(|parts| {
                        parts
                            .iter()
                            .all(|part| part["kind"] != "call" || call_matches(calls, part))
                    });
                let updates_parts: Vec<Value> = updates
                    .iter()
                    .map(|text| json!({"text": format!("{CONTEXT_UPDATE}{text}")}))
                    .collect();
                match replay {
                    Some(parts) => {
                        let mut blocks: Vec<Value> = Vec::new();
                        for part in parts {
                            let signature =
                                part.get("thoughtSignature").filter(|s| s.as_str().is_some_and(|s| !s.is_empty()));
                            match part["kind"].as_str() {
                                Some("text") => {
                                    let mut block = json!({"text": part["text"]});
                                    if let Some(signature) = signature {
                                        block["thoughtSignature"] = signature.clone();
                                    }
                                    blocks.push(block);
                                }
                                Some("thought") => {
                                    // Display-only thought text is replayed only when signed.
                                    if let Some(signature) = signature {
                                        blocks.push(json!({"text": part["text"], "thoughtSignature": signature}));
                                    }
                                }
                                Some("call") => {
                                    let call = &calls[history::call_index(calls, part["id"].as_str().unwrap_or(""))?];
                                    let mut function = json!({"name": call.name, "args": serde_json::from_str::<Value>(&call.arguments).unwrap_or(json!({}))});
                                    if let Some(upstream) = part["upstream_id"].as_str().filter(|id| !id.is_empty()) {
                                        function["id"] = json!(upstream);
                                    }
                                    let mut block = json!({"functionCall": function});
                                    if let Some(signature) = signature {
                                        block["thoughtSignature"] = signature.clone();
                                    }
                                    blocks.push(block);
                                }
                                _ => (),
                            }
                        }
                        if !blocks.is_empty() { turns.push(("model", blocks)); }
                        if !calls.is_empty() {
                            turns.push(("user", responses(calls, results, parts, updates_parts)));
                        }
                    }
                    None => {
                        let mut blocks = Vec::new();
                        if !text.is_empty() { blocks.push(json!({"text": text})); }
                        if calls.is_empty() {
                            if !blocks.is_empty() { turns.push(("model", blocks)); }
                            if !updates_parts.is_empty() { turns.push(("user", updates_parts)); }
                        } else if strict {
                            // A strict signer refuses unsigned tool history: the
                            // completed exchange collapses to inert text.
                            if !blocks.is_empty() { turns.push(("model", blocks)); }
                            let mut inert = vec![json!({"text": history::prior_exchange(calls, results)})];
                            inert.extend(updates_parts);
                            turns.push(("user", inert));
                        } else {
                            for call in calls {
                                blocks.push(json!({"functionCall": {"name": call.name, "args": serde_json::from_str::<Value>(&call.arguments).unwrap_or(json!({}))}}));
                            }
                            turns.push(("model", blocks));
                            let unsigned: Vec<Value> = Vec::new();
                            turns.push(("user", responses(calls, results, &unsigned, updates_parts)));
                        }
                    }
                }
            }
        }
    }
    let merged = history::merge_turns(turns, |_| true, || json!({"text": CONTINUED}))?;
    body["contents"] =
        Value::Array(merged.into_iter().map(|(role, blocks)| json!({"role": role, "parts": blocks})).collect());
    Ok(body)
}

/// The user turn after a tool exchange: function responses first, grouped in call
/// order, then the context updates that arrived while the results came in.
fn responses(calls: &[Call], results: &[ToolResult], parts: &[Value], updates: Vec<Value>) -> Vec<Value> {
    let mut blocks: Vec<Value> = results
        .iter()
        .map(|result| {
            let call = &calls[result.call];
            let upstream = parts
                .iter()
                .find(|part| part["kind"] == "call" && part["id"] == call.id)
                .and_then(|part| part["upstream_id"].as_str())
                .filter(|id| !id.is_empty());
            let mut response = json!({"name": call.name, "response": if result.failed {
                json!({"error": result.output})
            } else {
                json!({"output": result.output})
            }});
            if let Some(upstream) = upstream { response["id"] = json!(upstream); }
            json!({"functionResponse": response})
        })
        .collect();
    blocks.extend(updates);
    blocks
}

fn update_turn(text: &str) -> (&'static str, Vec<Value>) {
    ("user", vec![json!({"text": format!("{CONTEXT_UPDATE}{text}")})])
}

/// Whether a replayed call still names the canonical call's function and arguments.
fn call_matches(calls: &[Call], part: &Value) -> bool {
    calls.iter().find(|c| c.id == part["id"]).is_some_and(|call| {
        let Some(args) = part["args"].as_object() else {
            return false;
        };
        call.name == part["name"]
            && serde_json::from_str::<Value>(&call.arguments).ok().is_some_and(|v| v.as_object() == Some(args))
    })
}

fn user_parts(parts: &[Part]) -> Result<Vec<Value>> {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => Ok(json!({"text": text})),
            Part::Image(image) => {
                Ok(json!({"inlineData": {"mimeType": image.media, "data": image.data}}))
            }
        })
        .collect()
}

/// Sanitizes a JSON schema into Gemini's subset on a copy: schema nodes only,
/// local references expanded with a cycle guard, the allowlist kept, the rest
/// dropped. The root must be an object.
pub(crate) fn sanitize_schema(schema: &Value) -> Result<Value> {
    let root = schema.as_object().ok_or_else(schema_error)?;
    let mut expander = Expander { root, stack: Vec::new() };
    let out = expander.node(schema, 0)?;
    if out["type"] != "OBJECT" { return Err(schema_error()); }
    Ok(out)
}

struct Expander<'a> {
    root: &'a Map<String, Value>,
    stack: Vec<String>,
}

/// The one error every schema problem maps to.
fn schema_error() -> Failure {
    "invalid tool schema".into()
}

/// `(min: 1, max: 6, default: 80)` for the numeric bounds and default a node carries,
/// in that order; `None` when it has none.
fn constraint_note(object: &Map<String, Value>) -> Option<String> {
    let mut parts = Vec::new();
    for (key, label) in [("minimum", "min"), ("maximum", "max"), ("default", "default")] {
        if let Some(value) = object.get(key).filter(|v| !v.is_null() && !v.is_object()) {
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            parts.push(format!("{label}: {text}"));
        }
    }
    (!parts.is_empty()).then(|| format!("({})", parts.join(", ")))
}

impl<'a> Expander<'a> {
    /// Resolves `#/definitions/…` and `#/$defs/…` with JSON Pointer unescaping;
    /// anything else, including a cyclic chain, is refused.
    fn resolve(root: &'a Map<String, Value>, reference: &str) -> Result<&'a Value> {
        let (kind, name) = reference
            .strip_prefix("#/definitions/")
            .map(|name| ("definitions", name))
            .or_else(|| {
                reference
                    .strip_prefix("#/$defs/")
                    .map(|name| ("$defs", name))
            })
            .ok_or_else(schema_error)?;
        let name = name.replace("~1", "/").replace("~0", "~");
        root.get(kind).and_then(|defs| defs.get(&name)).ok_or_else(schema_error)
    }

    fn node(&mut self, value: &Value, depth: usize) -> Result<Value> {
        if depth > SCHEMA_DEPTH { return Err(schema_error()); }
        let object = value.as_object().ok_or_else(schema_error)?;
        if let Some(Value::String(reference)) = object.get("$ref") {
            let resolved = Self::resolve(self.root, reference)?;
            if self.stack.iter().any(|seen| seen == reference) { return Err(schema_error()); }
            self.stack.push(reference.clone());
            let out = self.node(resolved, depth + 1);
            self.stack.pop();
            return out;
        }
        let compositions: Vec<&str> =
            ["allOf", "anyOf", "oneOf", "not"].into_iter().filter(|key| object.contains_key(*key)).collect();
        if compositions.len() > 1 { return Err(schema_error()); }
        let mut nullable = false;
        if let Some(key) = compositions.first().copied() {
            let alternatives = object[key].as_array().ok_or_else(schema_error)?;
            if matches!(key, "allOf" | "not") { return Err(schema_error()); }
            let mut real: Vec<&Value> = Vec::new();
            for alternative in alternatives {
                if is_null(alternative) {
                    nullable = true;
                } else { real.push(alternative); }
            }
            // `oneOf` is only ever the nullable pair with one real alternative.
            if key == "oneOf" && real.len() != 1 { return Err(schema_error()); }
            return match real.as_slice() {
                [] => Err(schema_error()),
                [single] => {
                    let mut out = self.node(single, depth + 1)?;
                    if nullable && !out["type"].is_null() { out["nullable"] = json!(true); }
                    Ok(out)
                }
                _ => {
                    let mut list = Vec::new();
                    for alternative in real { list.push(self.node(alternative, depth + 1)?); }
                    Ok(json!({"anyOf": list}))
                }
            };
        }
        let types: Vec<String> = match object.get("type") {
            Some(Value::String(text)) => vec![text.to_ascii_uppercase()],
            Some(Value::Array(list)) => list
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_ascii_uppercase)
                        .ok_or_else(schema_error)
                })
                .collect::<Result<Vec<_>>>()?,
            None => {
                if object.contains_key("properties") {
                    vec!["OBJECT".to_owned()]
                } else if object.contains_key("items") {
                    vec!["ARRAY".to_owned()]
                } else { vec!["STRING".to_owned()] }
            }
            Some(_) => return Err(schema_error()),
        };
        nullable |= types.iter().any(|t| t == "NULL");
        let non_null: Vec<&str> = types.iter().map(String::as_str).filter(|t| *t != "NULL").collect();
        if non_null.is_empty() || non_null.iter().any(|t| !TYPES.contains(t)) {
            return Err(schema_error());
        }
        if non_null.len() > 1 {
            // A union of simple types: an anyOf of each.
            let list: Vec<Value> = non_null.iter().map(|t| json!({"type": t})).collect();
            return Ok(json!({"anyOf": list}));
        }
        let kind = non_null[0];
        let mut out = Map::new();
        out.insert("type".to_owned(), json!(kind));
        if let Some(description) = object.get("description").and_then(Value::as_str) {
            out.insert("description".to_owned(), json!(description));
        }
        // Gemini takes no bounds or defaults: they are kept where the model still reads
        // them, at the end of the description, once.
        if let Some(note) = constraint_note(object) {
            let description = match out.get("description").and_then(Value::as_str) {
                Some(text) if text.contains(&note) => text.to_owned(),
                Some(text) => format!("{text} {note}"),
                None => note,
            };
            out.insert("description".to_owned(), json!(description));
        }
        if let Some(list) = object.get("enum").and_then(Value::as_array)
            && !list.is_empty()
            && list.iter().all(|item| item.is_string())
        {
            out.insert("enum".to_owned(), Value::Array(list.clone()));
        }
        match kind {
            "OBJECT" => {
                let mut out_properties = Map::new();
                for (name, property) in object.get("properties").and_then(Value::as_object).into_iter().flatten() {
                    out_properties.insert(name.clone(), self.node(property, depth + 1)?);
                }
                if !out_properties.is_empty() {
                    out.insert("properties".to_owned(), Value::Object(out_properties.clone()));
                }
                if let Some(required) = object.get("required").and_then(Value::as_array) {
                    let mut kept: Vec<&str> = Vec::new();
                    for name in required.iter().filter_map(Value::as_str) {
                        if out_properties.contains_key(name) && !kept.contains(&name) {
                            kept.push(name);
                        }
                    }
                    if !kept.is_empty() { out.insert("required".to_owned(), json!(kept)); }
                }
            }
            "ARRAY" => {
                if let Some(items) = object.get("items") {
                    out.insert("items".to_owned(), self.node(items, depth + 1)?);
                }
            }
            _ => (),
        }
        if nullable { out.insert("nullable".to_owned(), json!(true)); }
        Ok(Value::Object(out))
    }
}

fn is_null(value: &Value) -> bool {
    value["type"].as_str().is_some_and(|t| t.eq_ignore_ascii_case("null"))
}

// Check the declarations actually sent on this attempt. Missing args are
// valid for zero-argument functions, not for a call with required fields.
pub(super) fn validate_calls(request: &Value, parts: &[Value]) -> Result<()> {
    let declarations = request.pointer("/tools/0/functionDeclarations").and_then(Value::as_array);
    for call in parts.iter().filter(|p| p["kind"] == "call") {
        let declaration = declarations.and_then(|list| list.iter().find(|d| d["name"] == call["name"]));
        if let Some(required) = declaration.and_then(|d| d.pointer("/parameters/required")).and_then(Value::as_array)
            && required.iter().any(|key| key.as_str().is_none_or(|k| call["args"].get(k).is_none()))
        {
            return Err("incomplete tool call arguments".into());
        }
    }
    Ok(())
}

const PART_LIMIT: usize = 1024;

/// One Gemini stream's state: candidate 0's parts in provider order, usage merged
/// by replacement, STOP required before the stream ends and nothing but metadata
/// after it.
/// The arguments of a completed `partialArgs` stream: object fragments merge into one
/// object, anything else is the JSON text they spell, which must parse to an object.
fn assemble_fragments(fragments: Vec<Value>) -> Result<Value> {
    if fragments.iter().all(Value::is_object) {
        let mut merged = serde_json::Map::new();
        for fragment in fragments {
            merged.extend(fragment.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())));
        }
        return Ok(Value::Object(merged));
    }
    let text: String = fragments
        .iter()
        .map(|fragment| match fragment {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect();
    serde_json::from_str(&text).ok().filter(Value::is_object).ok_or_else(|| "invalid tool call arguments".into())
}

pub(super) struct State<'a> {
    pub out: Out<'a>,
    ids: Ids,
    parts: Vec<Value>,
    text: String,
    calls: Vec<Value>,
    /// Every id this reply allocated or kept, so a repeated upstream id is refused.
    allocated: Vec<String>,
    /// The call whose `partialArgs` are still streaming: its name and fragments so far.
    pending: Option<(String, Vec<Value>)>,
    usage: wire::Counters<5>,
    stopped: bool,
    /// The candidate stopped at its output limit; the text it produced is kept.
    cut: bool,
    secrets: &'a Secrets,
}

impl<'a> State<'a> {
    pub(super) fn new(secrets: &'a Secrets, ids: Ids, progress: Option<bool>, requested: Instant) -> Self {
        Self {
            out: Out::new(secrets, progress, requested),
            ids,
            parts: Vec::new(),
            text: String::new(),
            calls: Vec::new(),
            allocated: Vec::new(),
            pending: None,
            usage: Default::default(),
            stopped: false,
            cut: false,
            secrets,
        }
    }

    /// One SSE chunk. Never terminal on its own: usage metadata may follow STOP, so
    /// the reply is assembled at the clean end of the stream.
    pub(super) async fn event(&mut self, value: &Value, tx: &Sender<Event>) -> Result<Option<Reply>> {
        self.chunk(value, tx).await?;
        Ok(None)
    }

    /// A whole JSON response: one chunk that must carry its own STOP.
    pub(super) async fn whole(&mut self, value: &Value, tx: &Sender<Event>) -> Result<Reply> {
        self.chunk(value, tx).await?;
        if !self.stopped { return Err("model response incomplete or rejected".into()); }
        self.finish(tx).await
    }

    pub(super) async fn finish(&mut self, tx: &Sender<Event>) -> Result<Reply> {
        if !self.stopped { return Err("truncated model stream".into()); }
        if self.pending.is_some() { return Err("model tool call never completed".into()); }
        if self.text.is_empty() && self.calls.is_empty() { return Err("empty model response".into()); }
        self.out.end_thought(tx).await?;
        self.out.flush(tx).await?;
        // The reply is the engine's canonical assistant turn whatever the wire calls it.
        let mut message = json!({"role": "assistant", "content": self.text});
        if self.cut { message["lyon_truncated"] = Value::Bool(true); }
        if !self.calls.is_empty() { message["tool_calls"] = Value::Array(self.calls.clone()); }
        self.secrets.reject(&message)?;
        self.out.emitted = true;
        Ok(Reply { message, usage: self.usage(), parts: std::mem::take(&mut self.parts) })
    }

    async fn chunk(&mut self, value: &Value, tx: &Sender<Event>) -> Result<()> {
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            return Err(self.error(error));
        }
        if let Some(reason) = value.pointer("/promptFeedback/blockReason").and_then(Value::as_str) {
            let code = wire::error_code(&json!({"code": reason}), &["/code"]).unwrap_or_else(|| "UNKNOWN".to_owned());
            return Err(format!("model response blocked ({code})").into());
        }
        if let Some(usage) = value.get("usageMetadata").filter(|u| u.is_object()) {
            self.merge_usage(usage);
        }
        let Some(candidate) =
            value
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|candidates| {
                    candidates
                        .iter()
                        .find(|c| c["index"].as_u64().unwrap_or(0) == 0)
                })
        else {
            // Metadata-only chunks and other candidates carry nothing to show.
            return Ok(());
        };
        if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
            if self.stopped && !parts.is_empty() { return Err("data after model stream end".into()); }
            for part in parts { self.part(part, tx).await?; }
        }
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            if self.stopped { return Err("data after model stream end".into()); }
            if reason != "STOP" {
                if reason == "MAX_TOKENS" && !self.text.trim().is_empty() {
                    self.cut = true;
                } else {
                    let code = wire::error_code(&json!({"code": reason}), &["/code"]).unwrap_or_else(|| "UNKNOWN".to_owned());
                    return Err(format!("model response stopped ({code})").into());
                }
            }
            self.stopped = true;
        }
        Ok(())
    }

    /// One part of candidate 0: thought text is progress, text is the answer, a
    /// function call is one complete structured call. Signatures are kept beside
    /// every kind, exactly as they arrived.
    /// Gemini 3 streams long arguments as `partialArgs` chunks under `willContinue`:
    /// they accumulate per call until the chunk that says the call is complete, and
    /// only that chunk produces a call. A plain complete call passes through as is.
    fn complete_call<'c>(&mut self, call: &'c Value) -> Result<Option<std::borrow::Cow<'c, Value>>> {
        if call.get("id").is_some_and(|v| v.as_str().is_none_or(|id| id.trim().is_empty())) {
            return Err("invalid tool call".into());
        }
        let continues = call.get("willContinue").and_then(Value::as_bool);
        let fragments = match call.get("partialArgs") {
            None => Vec::new(),
            Some(Value::Array(fragments)) => fragments.clone(),
            Some(_) => return Err("invalid tool call".into()),
        };
        if continues.is_none() && call.get("willContinue").is_some() {
            return Err("invalid tool call".into());
        }
        if continues.is_none() && fragments.is_empty() {
            return Ok(Some(std::borrow::Cow::Borrowed(call)));
        }
        let name = call["name"].as_str().filter(|name| !name.is_empty()).ok_or("invalid tool call")?.to_owned();
        match &mut self.pending {
            None => self.pending = Some((name, fragments)),
            Some((known, seen)) if *known == name => seen.extend(fragments),
            Some(_) => return Err("invalid tool call".into()),
        }
        if continues != Some(false) {
            return Ok(None);
        }
        let (name, fragments) = self.pending.take().ok_or("invalid tool call")?;
        let args = assemble_fragments(fragments)?;
        Ok(Some(std::borrow::Cow::Owned(json!({"name": name, "args": args, "id": call["id"]}))))
    }

    async fn part(&mut self, part: &Value, tx: &Sender<Event>) -> Result<()> {
        if self.parts.len() >= PART_LIMIT { return Err("too many model stream parts".into()); }
        let signature = part.get("thoughtSignature").filter(|s| s.as_str().is_some_and(|s| !s.is_empty()));
        if let Some(call) = part.get("functionCall") {
            // Do not interpret an incomplete argument stream as a complete call,
            // or silently fall through to text on a malformed oneof.
            if !call.is_object() || part.get("text").is_some() {
                return Err("invalid tool call".into());
            }
            let Some(completed) = self.complete_call(call)? else { return Ok(()) };
            let call: &Value = &completed;
            self.out.end_thought(tx).await?;
            self.out.emitted = true;
            let name = call["name"].as_str().filter(|n| !n.trim().is_empty()).ok_or("invalid tool call")?;
            let args = match call.get("args") {
                None => json!({}),
                Some(args) if args.is_object() => args.clone(),
                Some(_) => return Err("invalid tool call arguments".into()),
            };
            self.secrets.reject(&args)?;
            if self.calls.len() >= CALL_LIMIT { return Err("too many tool calls".into()); }
            let (id, upstream) = self.ids.resolve(self.calls.len(), call["id"].as_str().filter(|id| !id.is_empty()));
            if self.allocated.iter().any(|known| known == &id) {
                return Err("invalid tool call".into());
            }
            self.allocated.push(id.clone());
            self.calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": serde_json::to_string(&args)?}}));
            let mut replay = json!({"kind": "call", "id": id, "upstream_id": upstream, "name": name, "args": args});
            if let Some(signature) = signature { replay["thoughtSignature"] = signature.clone(); }
            self.parts.push(replay);
            return Ok(());
        }
        let Some(text) = part.get("text").and_then(Value::as_str) else {
            return Err("invalid model stream part".into());
        };
        let mut replay = if part["thought"] == true {
            self.out.thinking(text, tx).await?;
            json!({"kind": "thought", "text": text})
        } else {
            self.out.text(text, tx).await?;
            self.text.push_str(text);
            json!({"kind": "text", "text": text})
        };
        if let Some(signature) = signature { replay["thoughtSignature"] = signature.clone(); }
        self.parts.push(replay);
        Ok(())
    }

    fn merge_usage(&mut self, usage: &Value) {
        self.usage.merge(usage, ["promptTokenCount", "candidatesTokenCount", "thoughtsTokenCount", "cachedContentTokenCount", "totalTokenCount"]);
    }

    pub(super) fn usage(&self) -> super::Usage {
        let [prompt, output, reasoning, cached, total] = self.usage.values();
        super::Usage { prompt, completion: output.saturating_add(reasoning), total, cached, reasoning }
    }

    fn error(&self, value: &Value) -> Failure {
        let message = match value {
            Value::String(text) => {
                wire::error_message(self.secrets, &json!({"message": text}), &["/message"])
            }
            _ => wire::error_message(self.secrets, value, &["/message", "/status"]),
        };
        let code = wire::error_code(value, &["/status", "/code"]);
        wire::stream_error(message, code)
    }
}

/// One page of `GET /models`: names without their one leading `models/`, only the
/// models that generate, plus `nextPageToken` when the server says there is more.
pub(super) fn list_ids(body: &[u8]) -> Result<(Vec<String>, Option<String>)> {
    let invalid = || -> Failure { "invalid model list response".into() };
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let models = value.get("models").and_then(Value::as_array).ok_or_else(invalid)?;
    let mut ids = Vec::new();
    for model in models.iter().take(1024) {
        let generates = model
            .get("supportedGenerationMethods")
            .and_then(Value::as_array)
            .is_none_or(|methods| {
                methods
                    .iter()
                    .any(|m| m == "generateContent" || m == "streamGenerateContent")
            });
        let id = model
            .get("name")
            .and_then(Value::as_str)
            .map(|name| name.strip_prefix("models/").unwrap_or(name))
            .filter(|id| generates && wire::safe_list_id(id));
        if let Some(id) = id
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_owned());
        }
    }
    let next = match value.get("nextPageToken").and_then(Value::as_str) {
        Some(token) if !token.is_empty() && token.len() <= 2048 => Some(token.to_owned()),
        Some(_) => return Err(invalid()),
        None => None,
    };
    Ok((ids, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_is_uppercased_pruned_and_references_expanded() {
        let schema = json!({
            "type": "object",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "T", "default": {}, "examples": [], "additionalProperties": false, "strict": true,
            "properties": {
                "path": {"type": "string", "description": "p", "format": "uri", "minLength": 1},
                "mode": {"type": ["string", "null"], "enum": ["r", "w"]},
                "nested": {"$ref": "#/definitions/nest"},
                "list": {"type": "array", "items": {"$ref": "#/$defs/item"}},
                "count": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
                "one": {"oneOf": [{"type": "boolean"}, {"type": "null"}]},
                "mixed": {"type": ["string", "integer"]},
                "flag": {}
            },
            "required": ["path", "missing", "path"],
            "definitions": {"nest": {"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": true}},
            "$defs": {"item": {"type": "string"}}
        });
        let out = sanitize_schema(&schema).unwrap();
        assert_eq!(out["type"], "OBJECT");
        assert_eq!(out["required"], json!(["path"]));
        assert_eq!(
            out["properties"]["path"],
            json!({"type": "STRING", "description": "p"})
        );
        assert_eq!(
            out["properties"]["mode"],
            json!({"type": "STRING", "enum": ["r", "w"], "nullable": true})
        );
        assert_eq!(
            out["properties"]["nested"]["properties"]["a"]["type"],
            "STRING"
        );
        assert!(
            out["properties"]["nested"]
                .get("additionalProperties")
                .is_none()
        );
        assert_eq!(out["properties"]["list"]["items"]["type"], "STRING");
        assert_eq!(
            out["properties"]["count"],
            json!({"type": "INTEGER", "nullable": true})
        );
        assert_eq!(
            out["properties"]["one"],
            json!({"type": "BOOLEAN", "nullable": true})
        );
        assert_eq!(
            out["properties"]["mixed"],
            json!({"anyOf": [{"type": "STRING"}, {"type": "INTEGER"}]})
        );
        assert_eq!(out["properties"]["flag"], json!({"type": "STRING"}));
        for key in [
            "$schema",
            "title",
            "default",
            "examples",
            "additionalProperties",
            "strict",
            "definitions",
            "$defs",
        ] {
            assert!(out.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn schema_rejects_unsupported_shapes() {
        let bad = |schema: Value| sanitize_schema(&schema).unwrap_err().to_string();
        assert_eq!(
            bad(json!({"type": "object", "allOf": [{"type": "object"}]})),
            "invalid tool schema"
        );
        assert_eq!(
            bad(json!({"type": "object", "not": {"type": "string"}})),
            "invalid tool schema"
        );
        assert_eq!(
            bad(json!({"oneOf": [{"type": "string"}, {"type": "integer"}]})),
            "invalid tool schema"
        );
        assert_eq!(
            bad(json!({"type": "object", "properties": {"r": {"$ref": "https://example.org/x"}}})),
            "invalid tool schema"
        );
        assert_eq!(
            bad(
                json!({"type": "object", "properties": {"a": {"$ref": "#/definitions/b"}}, "definitions": {"b": {"$ref": "#/definitions/a"}}})
            ),
            "invalid tool schema"
        );
        assert_eq!(bad(json!({"type": "string"})), "invalid tool schema");
        assert_eq!(bad(json!("x")), "invalid tool schema");
        assert_eq!(
            bad(json!({"type": "object", "properties": {"d": {"type": "datetime"}}})),
            "invalid tool schema"
        );
    }

    #[test]
    fn r64_stripped_bounds_and_defaults_survive_in_the_description() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit_lines": {"type": "integer", "minimum": 1, "default": 80},
                "max_results": {"type": "integer", "minimum": 1, "maximum": 10, "default": 5,
                                "description": "How many results to return."},
                "flag": {"type": "boolean"},
                "mode": {"type": "string", "enum": ["r", "w"], "default": "r"},
                "repeated": {"type": "integer", "minimum": 2, "maximum": 9, "default": 3,
                             "description": "Range (min: 2, max: 9, default: 3) of allowed values."},
                "text": {"type": "string", "default": {"$ref": "#/definitions/x"}},
                "path": {"type": "string", "minLength": 1},
            },
            "definitions": {"x": {"type": "object"}},
            "additionalProperties": false
        });
        let out = sanitize_schema(&schema).unwrap();
        let props = &out["properties"];
        assert_eq!(
            props["limit_lines"],
            json!({"type": "INTEGER", "description": "(min: 1, default: 80)"})
        );
        assert_eq!(
            props["max_results"]["description"],
            "How many results to return. (min: 1, max: 10, default: 5)"
        );
        for key in ["minimum", "maximum", "default"] {
            assert!(props["max_results"].get(key).is_none(), "{key}");
        }
        assert_eq!(props["flag"], json!({"type": "BOOLEAN"}), "no bounds, no note");
        assert_eq!(
            props["mode"],
            json!({"type": "STRING", "enum": ["r", "w"], "description": "(default: r)"})
        );
        // An already-mentioned constraint is not repeated.
        assert_eq!(
            props["repeated"]["description"],
            "Range (min: 2, max: 9, default: 3) of allowed values."
        );
        // A structured default is not a value a model could read as a bound.
        assert!(props["text"].get("description").is_none());
        assert!(props["path"].get("description").is_none(), "minLength is not a kept bound");
    }

    #[test]
    fn body_has_no_model_and_signatures_replay_only_for_the_same_source() {
        let groups = vec![
            Group::User(vec![Part::Text("hi".into())]),
            Group::Assistant {
                text: "calling".into(),
                calls: vec![Call {
                    id: "call_gemini_0_0".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
                native: Some(json!({"v": 1, "api": "gemini", "source": "s", "parts": [
                    {"kind": "thought", "text": "t", "thoughtSignature": "sig1"},
                    {"kind": "text", "text": "calling", "thoughtSignature": "sig2"},
                    {"kind": "call", "id": "call_gemini_0_0", "upstream_id": null, "name": "read", "args": {}, "thoughtSignature": "sig3"}
                ]})),
                results: vec![ToolResult {
                    call: 0,
                    output: "ok".into(),
                    failed: false,
                }],
                updates: vec![],
            },
            Group::User(vec![Part::Text("more".into())]),
        ];
        let body = encode(
            "gemini-3-pro",
            &groups,
            &[],
            Effort::High,
            &Options::default(),
            "s",
        )
        .unwrap();
        assert!(body.get("model").is_none());
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "HIGH"})
        );
        let contents = body["contents"].as_array().unwrap();
        // The function responses and the user's next text share one user turn.
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[2]["parts"][1], json!({"text": "more"}));
        assert_eq!(
            contents[1]["parts"][0],
            json!({"text": "t", "thoughtSignature": "sig1"})
        );
        assert_eq!(
            contents[1]["parts"][1],
            json!({"text": "calling", "thoughtSignature": "sig2"})
        );
        assert_eq!(
            contents[1]["parts"][2]["functionCall"],
            json!({"name": "read", "args": {}})
        );
        assert_eq!(contents[1]["parts"][2]["thoughtSignature"], "sig3");
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"],
            json!({"name": "read", "response": {"output": "ok"}})
        );

        // Another source: a strict signer collapses the completed exchange.
        let body = encode(
            "gemini-3-pro",
            &groups,
            &[],
            Effort::None,
            &Options::default(),
            "other",
        )
        .unwrap();
        let contents = body["contents"].as_array().unwrap();
        assert!(contents[2]["role"] == "user");
        assert!(contents[2]["parts"][0]["text"].as_str().unwrap().starts_with("[Prior tool exchange]\n[{\"arguments\":{},\"failed\":false,\"name\":\"read\",\"output\":\"ok\"}]"));
        assert!(
            body.get("generationConfig")
                .unwrap()
                .get("thinkingConfig")
                .is_none()
        );

        // A lenient model replays the exchange unsigned.
        let body = encode(
            "gemini-2.5-pro",
            &groups,
            &[],
            Effort::Low,
            &Options::default(),
            "other",
        )
        .unwrap();
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(
            contents[1]["parts"][1]["functionCall"],
            json!({"name": "read", "args": {}})
        );
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "read");
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 1024})
        );

        // A stale replay (arguments changed) is foreign.
        let mut stale = groups.clone();
        if let Group::Assistant { calls, .. } = &mut stale[1] {
            calls[0].arguments = "{\"p\":1}".into();
        }
        let body = encode(
            "gemini-3-pro",
            &stale,
            &[],
            Effort::None,
            &Options::default(),
            "s",
        )
        .unwrap();
        assert!(
            body["contents"][2]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("[Prior tool exchange]")
        );
    }

    #[test]
    fn stream_reads_candidate_zero_until_a_clean_stop() {
        let chunks = vec![
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "thinking", "thought": true}]}, "index": 0}], "usageMetadata": {"promptTokenCount": 10, "totalTokenCount": 10}}),
            json!({"candidates": [{"content": {"parts": [{"text": "Hello"}]}, "index": 0}]}),
            json!({"candidates": [{"content": {"parts": []}, "index": 0}]}),
            json!({"candidates": [{"content": {"parts": []}, "finishReason": "STOP", "index": 0}]}),
            json!({"candidates": [{"content": {"parts": []}, "index": 1}]}),
            json!({"usageMetadata": {"candidatesTokenCount": 2, "thoughtsTokenCount": 3, "cachedContentTokenCount": 4, "totalTokenCount": 19}}),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(Some("AIzafixture"));
        let mut state = State::new(
            &secrets,
            Ids::new(Api::Gemini, &[]),
            Some(true),
            Instant::now(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let reply = runtime
            .block_on(async {
                for chunk in &chunks {
                    assert!(state.event(chunk, &tx).await.unwrap().is_none());
                }
                state.finish(&tx).await
            })
            .unwrap();
        assert_eq!(reply.message["content"], "Hello");
        assert_eq!(
            reply.usage,
            super::super::Usage {
                prompt: 10,
                completion: 5,
                total: 19,
                cached: 4,
                reasoning: 3
            }
        );
        assert_eq!(reply.parts[0]["kind"], "thought");
        assert_eq!(reply.parts[1]["kind"], "text");
        // The receiver stays open for the later cases; what was shown is drained.
        while rx.try_recv().is_ok() {}

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let blocked = runtime.block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
            state
                .event(&json!({"promptFeedback": {"blockReason": "SAFETY"}}), &tx)
                .await
        });
        assert_eq!(
            blocked.unwrap_err().to_string(),
            "model response blocked (SAFETY)"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let late = runtime.block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
            state.event(&json!({"candidates": [{"content": {"parts": [{"text": "a"}]}, "finishReason": "STOP", "index": 0}]}), &tx).await?;
            state.event(&json!({"candidates": [{"content": {"parts": [{"text": "b"}]}, "index": 0}]}), &tx).await
        });
        assert_eq!(late.unwrap_err().to_string(), "data after model stream end");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cut = runtime.block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
            state
                .event(
                    &json!({"candidates": [{"content": {"parts": [{"text": "a"}]}, "index": 0}]}),
                    &tx,
                )
                .await?;
            state.finish(&tx).await
        });
        assert_eq!(cut.unwrap_err().to_string(), "truncated model stream");
        drop(rx);
    }

    #[test]
    fn partial_args_accumulate_until_the_call_completes() {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(None);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
        // Gemini 3 streams a long argument object as fragments under `willContinue`.
        runtime.block_on(state.part(&json!({"functionCall":{"name":"read","partialArgs":[{"path":"a"}],"willContinue":true}}), &tx)).unwrap();
        runtime.block_on(state.part(&json!({"functionCall":{"name":"read","partialArgs":[{"full":true}],"willContinue":true}}), &tx)).unwrap();
        assert!(state.calls.is_empty(), "nothing dispatches while the call streams");
        // The chunk that says the call is complete emits exactly one call, fragments merged.
        runtime.block_on(state.part(&json!({"functionCall":{"name":"read","partialArgs":[],"willContinue":false}}), &tx)).unwrap();
        assert_eq!(state.calls.len(), 1);
        let args: Value = serde_json::from_str(state.calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args, json!({"path":"a","full":true}));
        // Non-object fragments are the JSON text they spell, or nothing dispatches.
        let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
        runtime.block_on(state.part(&json!({"functionCall":{"name":"read","partialArgs":["{\"path\":","\"b\""],"willContinue":true}}), &tx)).unwrap();
        runtime.block_on(state.part(&json!({"functionCall":{"name":"read","partialArgs":["}"],"willContinue":false}}), &tx)).unwrap();
        let args: Value = serde_json::from_str(state.calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args, json!({"path":"b"}));
    }

    #[test]
    fn incomplete_calls_cannot_dispatch_or_degrade_to_text() {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(None);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for part in [
            json!({"functionCall":null,"text":"fallback"}),
            json!({"functionCall":{"name":"read","args":{}},"text":"mixed"}),
            json!({"functionCall":{"name":"read","args":null}}),
            json!({"functionCall":{"name":"read","id":42}}),
            json!({"functionCall":{"name":"  "}}),
        ] {
            let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
            assert!(runtime.block_on(state.part(&part, &tx)).is_err(), "{part}");
            assert!(state.calls.is_empty());
        }
        // A streamed call that never completes is held, dispatches nothing, degrades to
        // no text, and fails the stream at its end.
        for part in [
            json!({"functionCall":{"name":"read","willContinue":true}}),
            json!({"functionCall":{"name":"read","partialArgs":[{}]}}),
        ] {
            let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
            assert!(runtime.block_on(state.part(&part, &tx)).is_ok(), "{part}");
            assert!(state.calls.is_empty() && state.text.is_empty(), "{part}");
            state.stopped = true;
            let error = runtime.block_on(state.finish(&tx)).unwrap_err().to_string();
            assert!(error.contains("never completed"), "{error}");
        }
        let body = json!({"tools":[{"functionDeclarations":[{"name":"read_tasks"},
            {"name":"read", "parameters":{"required":["path"]}}]}]});
        let zero = json!({"kind":"call","name":"read_tasks","args":{}});
        let read = json!({"kind":"call","name":"read","args":{"path":"x"}});
        assert!(validate_calls(&body, &[zero.clone(), read]).is_ok());
        assert!(validate_calls(&body, &[zero, json!({"kind":"call","name":"read","args":{}})]).is_err());
    }

    #[test]
    fn function_calls_get_synthetic_ids_and_signatures() {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let secrets = Secrets::new(None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let reply = runtime.block_on(async {
            let mut state = State::new(&secrets, Ids::new(Api::Gemini, &[]), None, Instant::now());
            let chunk = json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"name": "read", "args": {"path": "x"}, "id": "up1"}, "thoughtSignature": "s1"},
                {"functionCall": {"name": "ls", "args": {}}}
            ]}, "finishReason": "STOP", "index": 0}]});
            state.whole(&chunk, &tx).await
        })
        .unwrap();
        let calls = reply.message["tool_calls"].as_array().unwrap();
        assert_eq!(calls[0]["id"], "up1");
        assert_eq!(calls[0]["function"]["arguments"], "{\"path\":\"x\"}");
        assert_eq!(calls[1]["id"], "call_gemini_0_1");
        assert_eq!(reply.parts[0]["upstream_id"], "up1");
        assert_eq!(reply.parts[1]["upstream_id"], Value::Null);
        assert_eq!(reply.parts[0]["thoughtSignature"], "s1");
    }

    #[test]
    fn model_pages_strip_the_prefix_and_skip_unsupported() {
        let (ids, next) = list_ids(br#"{"models":[{"name":"models/gemini-2.5-pro"},{"name":"models/embedding-1","supportedGenerationMethods":["embedContent"]},{"name":"models/bare"},{"name":"models/odd","supportedGenerationMethods":["bidiGenerateContent"]}],"nextPageToken":"t2"}"#).unwrap();
        assert_eq!(ids, vec!["gemini-2.5-pro", "bare"]);
        assert_eq!(next.as_deref(), Some("t2"));
        let (ids, next) = list_ids(br#"{"models":[{"name":"models/gemini-3-pro"}]}"#).unwrap();
        assert_eq!(ids, vec!["gemini-3-pro"]);
        assert!(next.is_none());
        assert!(list_ids(b"[]").is_err());
    }
}
