//! Canonical history for the native protocols: the augmented OpenAI-shaped messages
//! parsed once into ordered items, call/result association that fails closed, image
//! validation, the local replay envelope and the identity checks a projection needs.
//! Everything here works on a copy; the stored history is never mutated.
use super::{Api, Result, validate_message};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const IMAGE_LIMIT: usize = 4 * 1024 * 1024;
pub(super) const CONTEXT_UPDATE: &str = "[Context update]\n";
pub(super) const CONTINUED: &str = "[Conversation continued]";
pub(super) const PRIOR_EXCHANGE: &str = "[Prior tool exchange]\n";

pub(super) type Turn = (&'static str, Vec<Value>);

/// Coalesce adjacent roles, starting with a user turn even after compaction.
pub(super) fn merge_turns(turns: Vec<Turn>, keep: fn(&Value) -> bool, continued: fn() -> Value) -> Result<Vec<Turn>> {
    let mut merged: Vec<Turn> = Vec::new();
    for (role, mut blocks) in turns {
        blocks.retain(keep);
        if blocks.is_empty() { continue; }
        match merged.last_mut() {
            Some((last, items)) if *last == role => items.extend(blocks),
            _ => merged.push((role, blocks)),
        }
    }
    if merged.first().ok_or("empty inference history")?.0 != "user" {
        merged.insert(0, ("user", vec![continued()]));
    }
    Ok(merged)
}

/// A tool call as the engine recorded it: the canonical id and name, the arguments
/// as the JSON string the model produced, and the id the provider really returned
/// when it did not match what we persist.
#[derive(Clone, Debug)]
pub(super) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// A validated inline image, decoded and without its data-URI prefix.
#[derive(Clone, Debug)]
pub(super) struct Image {
    pub media: &'static str,
    pub data: String,
}

#[derive(Clone, Debug)]
pub(super) enum Part {
    Text(String),
    Image(Image),
}

/// A tool result: which call of its assistant group, the output, whether it failed.
#[derive(Clone, Debug)]
pub(super) struct ToolResult {
    pub call: usize,
    pub output: String,
    pub failed: bool,
}

/// One step of the augmented history, grouped the way every strict projection
/// walks it: an assistant and everything that belongs to its tool exchange.
#[derive(Clone, Debug)]
pub(super) enum Group {
    /// The contiguous leading system texts, in order.
    Prefix(Vec<String>),
    /// A system or developer message after the prefix: a context update.
    Update(String),
    /// An ordinary user turn.
    User(Vec<Part>),
    /// An assistant reply, its calls, the results in call order, and the context
    /// updates that arrived between those results (deferred until after them).
    Assistant { text: String, calls: Vec<Call>, native: Option<Value>, results: Vec<ToolResult>, updates: Vec<String> },
}

/// Parses the augmented history, refusing what a strict provider would misread:
/// unknown roles, orphan or duplicate results, duplicate call ids, arguments that
/// are not JSON objects, and a tool exchange cut short by an ordinary turn.
pub(super) fn canonical(messages: &[Value]) -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    let mut prefix = Vec::new();
    let mut prefix_open = true;
    let mut ids = HashSet::new();
    let mut pending: Option<usize> = None; // index of the assistant group awaiting results
    for message in messages {
        let role = message["role"].as_str().ok_or("invalid model input")?;
        match role {
            "system" | "developer" => {
                let text = message["content"].as_str().ok_or("invalid system instructions")?;
                if role == "system" && prefix_open {
                    prefix.push(text.to_owned());
                } else {
                    prefix_open = false;
                    push_update(&mut groups, &mut pending, text)?;
                }
            }
            "user" => {
                if pending.is_some() { return Err("tool results missing before the next turn".into()); }
                prefix_open = false;
                let content = &message["content"];
                let parts = match content {
                    Value::String(text) => vec![Part::Text(text.clone())],
                    Value::Array(parts) => parts
                        .iter()
                        .map(|part| match part["type"].as_str() {
                            Some("text") => Ok(Part::Text(
                                part["text"]
                                    .as_str()
                                    .ok_or("invalid text input")?
                                    .to_owned(),
                            )),
                            Some("image_url") => Ok(Part::Image(image(
                                part["image_url"]["url"]
                                    .as_str()
                                    .ok_or("invalid image input")?,
                            )?)),
                            _ => Err("unsupported user input".into()),
                        })
                        .collect::<Result<Vec<_>>>()?,
                    _ => return Err("invalid model input".into()),
                };
                groups.push(Group::User(parts));
            }
            "assistant" => {
                if pending.is_some() { return Err("tool results missing before the next turn".into()); }
                prefix_open = false;
                validate_message(message, None)?;
                let text = match &message["content"] {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    _ => return Err("invalid assistant content".into()),
                };
                let mut calls = Vec::new();
                if let Some(list) = message.get("tool_calls") {
                    for call in list.as_array().ok_or("invalid tool calls")? {
                        let id = call["id"].as_str().filter(|id| !id.is_empty()).ok_or("invalid tool call")?;
                        if !ids.insert(id.to_owned()) {
                            return Err("duplicate tool call id in history".into());
                        }
                        let name = call["function"]["name"].as_str().filter(|n| !n.is_empty()).ok_or("invalid tool call")?;
                        let arguments = call["function"]["arguments"].as_str().ok_or("invalid tool call")?;
                        if !serde_json::from_str::<Value>(arguments).is_ok_and(|v| v.is_object()) {
                            return Err("invalid tool call arguments".into());
                        }
                        calls.push(Call { id: id.to_owned(), name: name.to_owned(), arguments: arguments.to_owned() });
                    }
                }
                let native = message.get("lyon_native").filter(|v| v.is_object()).cloned();
                let exchange = !calls.is_empty();
                let at = groups.len();
                groups.push(Group::Assistant { text, calls, native, results: Vec::new(), updates: Vec::new() });
                pending = exchange.then_some(at);
            }
            "tool" => {
                let id = message["tool_call_id"].as_str().ok_or("missing tool call id")?;
                let output = message["content"].as_str().ok_or("invalid tool output")?;
                let failed = message["lyon_failed"].as_bool().unwrap_or(false);
                let Some(at) = pending else {
                    return Err("tool result without a tool call".into());
                };
                let Group::Assistant { calls, results, updates: _, .. } = &mut groups[at] else {
                    return Err("tool result without a tool call".into());
                };
                let Some(call) = calls.iter().position(|c| c.id == id) else {
                    return Err("tool result without a tool call".into());
                };
                if results.iter().any(|r| r.call == call) {
                    return Err("duplicate tool result".into());
                }
                results.push(ToolResult { call, output: output.to_owned(), failed });
                results.sort_by_key(|r| r.call);
                if results.len() == calls.len() { pending = None; }
            }
            _ => return Err("invalid model input".into()),
        }
    }
    if pending.is_some() { return Err("tool results missing before the next turn".into()); }
    // Instructions alone are not a request: every native protocol needs a turn.
    if groups.is_empty() { return Err("empty inference history".into()); }
    let mut out = Vec::with_capacity(groups.len() + 1);
    if !prefix.is_empty() { out.push(Group::Prefix(prefix)); }
    out.extend(groups);
    if out.is_empty() { return Err("empty inference history".into()); }
    Ok(out)
}

pub(super) fn call_index(calls: &[Call], id: &str) -> Result<usize> {
    calls.iter().position(|c| c.id == id).ok_or_else(|| "invalid native history".into())
}

/// A late system text waits behind outstanding results.
fn push_update(groups: &mut Vec<Group>, pending: &mut Option<usize>, text: &str) -> Result<()> {
    if let Some(at) = *pending {
        let Group::Assistant { updates, .. } = &mut groups[at] else {
            return Err("invalid model input".into());
        };
        updates.push(text.to_owned());
    } else { groups.push(Group::Update(text.to_owned())); }
    Ok(())
}

/// Validates `data:image/<kind>;base64,<canonical>` and returns the decoded bytes:
/// padding and alphabet, nonempty, a supported magic number, within the attachment
/// limit. A remote URL is refused, never fetched.
pub(super) fn image(uri: &str) -> Result<Image> {
    let invalid = || -> super::wire::Failure { "invalid image data".into() };
    let (media, data) = uri.strip_prefix("data:image/").and_then(|rest| rest.split_once(";base64,")).ok_or_else(invalid)?;
    let media = match media {
        "png" => "image/png",
        "jpeg" | "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return Err(invalid()),
    };
    if data.is_empty() || data.len() > IMAGE_LIMIT * 4 / 3 + 8 || data.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(invalid());
    }
    let bytes = crate::browser::base64_decode(data).map_err(|_| invalid())?;
    if bytes.is_empty() || bytes.len() > IMAGE_LIMIT || crate::browser::base64_encode(&bytes) != data {
        return Err(invalid());
    }
    let magic = match media {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF8"),
        _ => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
    };
    if !magic { return Err(invalid()); }
    Ok(Image { media, data: data.to_owned() })
}

/// The provider did not return a call id: `call_<api>_<assistant>_<call>`, suffixed
/// `_1`, `_2`… while the id is taken anywhere in the history or this reply.
pub(super) fn synthetic_id(api: Api, assistant: usize, call: usize, used: &mut HashSet<String>) -> String {
    let base = format!("call_{}_{}_{}", api.label().replace('-', "_"), assistant, call);
    let mut id = base.clone();
    let mut suffix = 1;
    while used.contains(&id) {
        id = format!("{base}_{suffix}");
        suffix += 1;
    }
    used.insert(id.clone());
    id
}

/// The replay envelope of `native` when it is version 1, written by this protocol
/// and bound to exactly this source; `None` for anything else, which a projection
/// treats as foreign and replays without signatures.
pub(super) fn same_source<'a>(native: Option<&'a Value>, api: Api, source: &str) -> Option<&'a Vec<Value>> {
    let native = native?;
    if native["v"] != 1 || native["api"] != api.label() || native["source"] != source { return None; }
    native["parts"].as_array()
}

/// Whether the replayed parts still describe this assistant message: the ordered
/// text concatenation equals the visible text and the call references name the
/// canonical calls in order.
pub(super) fn replay_matches(parts: &[Value], text: &str, calls: &[Call]) -> bool {
    let joined: String =
        parts.iter().filter(|part| part["kind"] == "text").filter_map(|part| part["text"].as_str()).collect();
    if joined != text { return false; }
    let ids: Vec<&str> = parts.iter().filter(|part| part["kind"] == "call").filter_map(|part| part["id"].as_str()).collect();
    ids.len() == calls.len() && ids.iter().zip(calls).all(|(id, call)| *id == call.id)
}

/// The inert text a completed foreign tool exchange collapses to: every call in
/// order with its name, arguments, output and outcome.
pub(super) fn prior_exchange(calls: &[Call], results: &[ToolResult]) -> String {
    let items: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, call)| {
            let result = results.iter().find(|r| r.call == i);
            json!({
                "name": call.name,
                "arguments": serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null),
                "output": result.map(|r| r.output.as_str()).unwrap_or(""),
                "failed": result.is_some_and(|r| r.failed),
            })
        })
        .collect();
    format!("{PRIOR_EXCHANGE}{}", Value::Array(items))
}

/// The tool definitions a native protocol receives: `type:function/function`
/// unwrapped to `{name, description?, parameters?}`, the schema an object.
pub(super) fn tools(tools: &[Value]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool["type"] != "function" { return Err("invalid function tool".into()); }
        let function = &tool["function"];
        let name = function["name"].as_str().filter(|n| !n.is_empty()).ok_or("invalid function tool")?;
        let mut flat = json!({"name": name});
        if let Some(description) = function["description"].as_str().filter(|d| !d.is_empty()) {
            flat["description"] = json!(description);
        }
        match function.get("parameters") {
            None | Some(Value::Null) => (),
            Some(parameters) if parameters.is_object() => flat["parameters"] = parameters.clone(),
            Some(_) => return Err("invalid tool schema".into()),
        }
        out.push(flat);
    }
    Ok(out)
}

/// What a decoder needs to allocate call ids: the protocol, how many assistant
/// replies the retained history holds, every id in use, and what each upstream id
/// of this reply has resolved to.
#[derive(Clone)]
pub(super) struct Ids {
    pub api: Api,
    pub assistant: usize,
    pub used: HashSet<String>,
    /// The canonical id each upstream id of this reply got, so the same upstream
    /// id again resolves to the same canonical id and stays the duplicate it is.
    resolved: HashMap<String, String>,
}

impl Ids {
    pub(super) fn new(api: Api, messages: &[Value]) -> Self {
        let assistant = messages.iter().filter(|m| m["role"] == "assistant").count();
        let used = messages
            .iter()
            .filter_map(|m| m["tool_calls"].as_array())
            .flatten()
            .filter_map(|c| c["id"].as_str())
            .map(str::to_owned)
            .collect();
        Self { api, assistant, used, resolved: HashMap::new() }
    }

    /// The same allocator, told every call id the active transcript holds. A
    /// mid-turn compaction replaces a completed exchange with a summary in the
    /// request while the exchange, and its id, stay in the transcript: an upstream
    /// id reused after that must still resolve to a synthetic id, or it would
    /// collide in the canonical history. Real and synthetic ids alike are the
    /// canonical `id` of a saved call, so one pass over the transcript reserves both.
    /// The assistant count stays that of the request: it only names synthetic ids,
    /// and `used` keeps those unique.
    pub(super) fn reserving(mut self, transcript: &[Value]) -> Self {
        self.used.extend(
            transcript
                .iter()
                .filter_map(|m| m["tool_calls"].as_array())
                .flatten()
                .filter_map(|c| c["id"].as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        );
        self
    }

    /// The canonical id of `call`, and the id the provider really returned. A real
    /// id is kept only while it is free: one that an earlier exchange of the
    /// retained history already used would collide in the canonical history and
    /// fail every later turn, so the call gets a synthetic id and the real one is
    /// kept for the replay. An upstream id repeated inside this one reply resolves
    /// to what it resolved to before: the decoder refuses that duplicate itself.
    pub(super) fn resolve(&mut self, call: usize, upstream: Option<&str>) -> (String, Option<String>) {
        let upstream = upstream.filter(|id| !id.is_empty()).map(str::to_owned);
        let Some(id) = upstream.as_deref() else {
            return (synthetic_id(self.api, self.assistant, call, &mut self.used), None);
        };
        let kept = self.resolved.get(id).cloned();
        let canonical = match kept {
            Some(kept) => kept,
            None => {
                let fresh = if self.used.contains(id) {
                    synthetic_id(self.api, self.assistant, call, &mut self.used)
                } else {
                    self.used.insert(id.to_owned());
                    id.to_owned()
                };
                self.resolved.insert(id.to_owned(), fresh.clone());
                fresh
            }
        };
        (canonical, upstream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<Value> {
        vec![
            json!({"role":"system","content":"S1"}),
            json!({"role":"system","content":"S2"}),
            json!({"role":"user","content":"hello"}),
            json!({"role":"assistant","content":"ok","tool_calls":[
                {"id":"a","type":"function","function":{"name":"read","arguments":"{\"path\":\"x\"}"}},
                {"id":"b","type":"function","function":{"name":"read","arguments":"{}"}}
            ]}),
            json!({"role":"tool","tool_call_id":"b","content":"B out"}),
            json!({"role":"system","content":"summary"}),
            json!({"role":"tool","tool_call_id":"a","content":"A out","lyon_failed":true}),
            json!({"role":"user","content":"again"}),
        ]
    }

    #[test]
    fn tri25_developer_closes_prefix_and_later_systems_are_updates() {
        let groups = canonical(&[
            json!({"role":"system","content":"S1"}),
            json!({"role":"developer","content":"D"}),
            json!({"role":"system","content":"S2"}),
            json!({"role":"user","content":"U"}),
        ])
        .unwrap();
        assert_eq!(groups.len(), 4);
        assert!(matches!(&groups[0], Group::Prefix(p) if p == &["S1".to_owned()]));
        assert!(matches!(&groups[1], Group::Update(t) if t == "D"));
        assert!(matches!(&groups[2], Group::Update(t) if t == "S2"));
        assert!(matches!(&groups[3], Group::User(_)));
    }

    #[test]
    fn canonical_groups_results_in_call_order_and_defers_intervening_updates() {
        let groups = canonical(&history()).unwrap();
        assert_eq!(groups.len(), 4);
        let Group::Assistant {
            calls,
            results,
            updates,
            ..
        } = &groups[2]
        else {
            panic!()
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(
            results
                .iter()
                .map(|r| (r.call, r.output.as_str(), r.failed))
                .collect::<Vec<_>>(),
            vec![(0, "A out", true), (1, "B out", false)]
        );
        assert_eq!(updates, &["summary".to_owned()]);
    }

    #[test]
    fn canonical_fails_closed_on_orphans_duplicates_and_cut_exchanges() {
        let bad = |messages: Vec<Value>| canonical(&messages).unwrap_err().to_string();
        assert_eq!(
            bad(vec![json!({"role":"tool","tool_call_id":"x","content":""})]),
            "tool result without a tool call"
        );
        let mut duplicate = history();
        duplicate.truncate(5);
        duplicate.push(json!({"role":"tool","tool_call_id":"b","content":"again"}));
        assert_eq!(bad(duplicate), "duplicate tool result");
        let mut cut = history();
        cut.truncate(4);
        cut.push(json!({"role":"user","content":"too early"}));
        assert_eq!(bad(cut), "tool results missing before the next turn");
        let mut ids = history();
        ids[3]["tool_calls"][1]["id"] = json!("a");
        assert_eq!(bad(ids), "duplicate tool call id in history");
        // Arguments must be a JSON object spelled as a string; anything else is refused.
        for arguments in [json!("[1]"), json!(1), json!("{\"a\":}"), json!(null)] {
            let mut args = history();
            args[3]["tool_calls"][0]["function"]["arguments"] = arguments;
            assert_eq!(bad(args), "invalid tool call");
        }
        assert_eq!(bad(vec![]), "empty inference history");
        assert_eq!(
            bad(vec![json!({"role":"system","content":"only"})]),
            "empty inference history"
        );
    }

    #[test]
    fn images_are_validated_and_remote_urls_refused() {
        let png = format!(
            "data:image/png;base64,{}",
            crate::browser::base64_encode(b"\x89PNG\r\n\x1a\nrest")
        );
        assert_eq!(image(&png).unwrap().media, "image/png");
        for bad in [
            "https://example.org/a.png".to_owned(),
            "data:image/svg+xml;base64,AAAA".to_owned(),
            format!(
                "data:image/png;base64,{}",
                crate::browser::base64_encode(b"not a png")
            ),
            "data:image/png;base64,".to_owned(),
            format!(
                "data:image/png;base64,{}=",
                crate::browser::base64_encode(b"\x89PNG\r\n\x1a\n")
            ),
        ] {
            assert!(image(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn synthetic_ids_avoid_every_id_in_use() {
        let mut used = HashSet::from(["call_gemini_0_0".to_owned()]);
        assert_eq!(
            synthetic_id(Api::Gemini, 0, 0, &mut used),
            "call_gemini_0_0_1"
        );
        assert_eq!(
            synthetic_id(Api::Gemini, 0, 1, &mut used),
            "call_gemini_0_1"
        );
        assert!(used.contains("call_gemini_0_0_1"));
        assert_eq!(
            synthetic_id(Api::AzureResponses, 3, 0, &mut HashSet::new()),
            "call_azure_responses_3_0"
        );
    }

    #[test]
    fn replay_must_match_text_and_call_order() {
        let calls = vec![Call {
            id: "a".into(),
            name: "f".into(),
            arguments: "{}".into(),
        }];
        let parts = vec![
            json!({"kind":"text","text":"he"}),
            json!({"kind":"call","id":"a"}),
        ];
        assert!(replay_matches(&parts, "he", &calls));
        assert!(!replay_matches(&parts, "hey", &calls));
        assert!(!replay_matches(&parts, "he", &[]));
        assert!(
            same_source(
                Some(&json!({"v":1,"api":"gemini","source":"s","parts":[]})),
                Api::Gemini,
                "s"
            )
            .is_some()
        );
        assert!(
            same_source(
                Some(&json!({"v":1,"api":"gemini","source":"s","parts":[]})),
                Api::Gemini,
                "t"
            )
            .is_none()
        );
        assert!(
            same_source(
                Some(&json!({"v":1,"api":"gemini","source":"s","parts":[]})),
                Api::Anthropic,
                "s"
            )
            .is_none()
        );
    }

    #[test]
    fn prior_exchange_lists_every_call_with_outcome() {
        let calls = vec![
            Call {
                id: "a".into(),
                name: "read".into(),
                arguments: "{\"p\":1}".into(),
            },
            Call {
                id: "b".into(),
                name: "ls".into(),
                arguments: "{}".into(),
            },
        ];
        let results = vec![
            ToolResult {
                call: 0,
                output: "x".into(),
                failed: true,
            },
            ToolResult {
                call: 1,
                output: "y".into(),
                failed: false,
            },
        ];
        let text = prior_exchange(&calls, &results);
        assert!(text.starts_with("[Prior tool exchange]\n[{"));
        assert!(text.contains(
            "{\"arguments\":{\"p\":1},\"failed\":true,\"name\":\"read\",\"output\":\"x\"}"
        ));
        assert!(
            text.contains("{\"arguments\":{},\"failed\":false,\"name\":\"ls\",\"output\":\"y\"}")
        );
    }

    #[test]
    fn tools_unwrap_functions_and_check_schemas() {
        let tools = vec![
            json!({"type":"function","function":{"name":"f","description":"d","parameters":{"type":"object"}}}),
        ];
        assert_eq!(
            super::tools(&tools).unwrap(),
            vec![json!({"name":"f","description":"d","parameters":{"type":"object"}})]
        );
        assert!(
            super::tools(&[json!({"type":"function","function":{"name":"f","parameters":[]}})])
                .is_err()
        );
        assert!(super::tools(&[json!({"type":"builtin","function":{"name":"f"}})]).is_err());
    }
}
