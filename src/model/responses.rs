use super::*;

/// Only the wire format changes. History, persisted messages and the tool loop stay in chat form.
#[cfg(test)]
pub(super) fn convert(
    body: &mut Value,
    tools: &[Value],
    effort: crate::Effort,
    cache_key: Option<&str>,
) -> Result<()> {
    let wire = (effort != crate::Effort::None).then(|| crate::label(effort));
    convert_with_wire(body, tools, wire.as_deref(), cache_key)
}

pub(super) fn convert_with_wire(
    body: &mut Value,
    tools: &[Value],
    effort_wire: Option<&str>,
    cache_key: Option<&str>,
) -> Result<()> {
    let mut input = Vec::new();
    let mut instructions = Vec::new();
    let messages = body.as_object_mut().unwrap().remove("messages").unwrap();
    // The prefix is the contiguous leading system strings. The first message of any
    // other role closes it even when it adds nothing to the input, so a later system
    // (a mid-turn compaction summary) never joins the instructions.
    let mut prefix_open = true;
    for message in messages.as_array().unwrap() {
        let content = &message["content"];
        let role = message["role"].as_str();
        let leading_system = prefix_open && role == Some("system");
        prefix_open &= role == Some("system");
        match role {
            Some("tool") => {
                let id = message["tool_call_id"].as_str().ok_or("missing tool call id")?;
                let output = content.as_str().ok_or("invalid tool output")?;
                input.push(json!({"type":"function_call_output","call_id":id,"output":output}));
            }
            Some("assistant") => {
                validate_message(message, None)?;
                if let Some(text) = content.as_str().filter(|s| !s.is_empty()) {
                    input.push(json!({"role":"assistant","content":text}));
                }
                if let Some(calls) = message["tool_calls"].as_array() {
                    for call in calls {
                        let function = &call["function"];
                        input.push(json!({"type":"function_call","call_id":call["id"],
                            "name":function["name"],"arguments":function["arguments"]}));
                    }
                }
            }
            Some("user") if content.is_array() => {
                let mut parts = Vec::new();
                for part in content.as_array().unwrap() {
                    parts.push(match part["type"].as_str() {
                        Some("text") => {
                            let text = part["text"].as_str().ok_or("invalid text input")?;
                            json!({"type":"input_text","text":text})
                        }
                        Some("image_url") => {
                            let image = &part["image_url"];
                            let url = image["url"].as_str().ok_or("invalid image input")?;
                            let mut item = json!({"type":"input_image","image_url":url});
                            if let Some(detail) = image.get("detail") {
                                item["detail"] = detail.clone();
                            }
                            item
                        }
                        _ => return Err("unsupported user input".into()),
                    });
                }
                input.push(json!({"role":"user","content":parts}));
            }
            Some("system") if leading_system => {
                instructions.push(content.as_str().ok_or("invalid system instructions")?);
            }
            // A system message after the prefix (a mid-turn compaction summary) rides
            // as a developer item: the official plan rejects every system input item
            // with HTTP 400.
            Some(role @ ("system" | "developer" | "user")) if content.is_string() => {
                let role = if role == "system" { "developer" } else { role };
                input.push(json!({"role":role,"content":content}));
            }
            _ => return Err("invalid model input".into()),
        }
    }
    body["input"] = Value::Array(input);
    if !instructions.is_empty() { body["instructions"] = json!(instructions.join("\n\n")); }
    body["store"] = json!(false);
    if let Some(key) = cache_key.filter(|k| !k.is_empty()) { body["prompt_cache_key"] = json!(key); }
    if let Some(level) = effort_wire {
        body["reasoning"] = json!({"effort": level, "summary": "auto"});
    }
    if !tools.is_empty() {
        let mut flat = Vec::new();
        for tool in tools {
            let mut function = tool["function"].clone();
            if tool["type"] != "function" || !function["name"].is_string() {
                return Err("invalid function tool".into());
            }
            function["type"] = json!("function");
            // Responses otherwise makes optional parameters required.
            if function.get("strict").is_none() { function["strict"] = json!(false); }
            flat.push(function);
        }
        body["tools"] = Value::Array(flat);
    }
    Ok(())
}

fn index(value: &Value, field: &str) -> Result<usize> {
    match value.get(field) {
        None => Ok(0),
        Some(i) => i.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| "invalid response index".into()),
    }
}

/// The final snapshot's items, each paired with the `output_index` the stream used.
/// Items that carry one are found by it wherever they sit in the array (sparse or
/// reordered snapshots); otherwise the array position is the index, as before.
type Snapshot<'a> = Vec<(usize, &'a Value)>;

fn snapshot(response: &Value) -> Result<Snapshot<'_>> {
    let Some(output) = response.get("output") else { return Ok(Vec::new()) };
    let output = output.as_array().ok_or("invalid response output")?;
    let explicit = output.iter().any(|item| item.get("output_index").is_some_and(|v| !v.is_null()));
    output.iter().enumerate()
        .map(|(position, item)| {
            let i = if explicit {
                item.get("output_index").filter(|v| !v.is_null()).map_or(Ok(position), |_| index(item, "output_index"))?
            } else {
                position
            };
            Ok((i, item))
        })
        .collect()
}

fn snapshot_item<'a>(items: &Snapshot<'a>, output_index: usize) -> Option<&'a Value> {
    items.iter().find_map(|&(i, item)| (i == output_index).then_some(item))
}

impl Decoder<'_> {
    // An item ID identifies a stream slot, not the call_id sent back to the model.
    // Some providers omit it, but once supplied it cannot move to a different slot.
    fn bind_tool_item(&mut self, output: usize, id: &Value) -> Result<()> {
        if id.is_null() { return Ok(()); }
        let id = id.as_str().filter(|s| !s.is_empty()).ok_or("invalid response tool item id")?;
        if let Some(old) = self.response_tool_items.get(&output) {
            if old != id { return Err("conflicting response tool item id".into()); }
        } else {
            if self.response_tool_items.values().any(|old| old == id) {
                return Err("conflicting response tool index".into());
            }
            self.response_tool_items.insert(output, id.to_owned());
        }
        Ok(())
    }

    pub(super) async fn response_event(&mut self, name: &str, event: &Value, tx: &Sender<Event>) -> Result<()> {
        if let Some(usage) = Usage::from_value(&event["response"]["usage"])
            .or_else(|| Usage::from_value(&event["usage"]))
        {
            self.usage = Some(usage);
        }
        if !event.is_object() || !event["error"].is_null() {
            return Err("model returned an error".into());
        }
        let kind = event["type"].as_str().unwrap_or(name);
        // Sequence numbers are scoped to the whole response, not to event types.
        // Keep only fingerprints; an older event outside the window fails closed.
        if let Some(number) = event.get("sequence_number") {
            use sha2::{Digest, Sha256};
            let seq = number.as_u64().ok_or("invalid response sequence")?;
            let digest: [u8; 32] = Sha256::digest(serde_json::to_vec(&(kind, event))?).into();
            if let Some(old) = self.response_sequences.get(&seq) {
                if old == &digest { return Ok(()); }
                return Err("conflicting response sequence".into());
            }
            if self.response_sequences.last_key_value().is_some_and(|(&last, _)| seq < last) {
                return Err("out of order response sequence".into());
            }
            if self.response_sequences.len() == 4096 { self.response_sequences.pop_first(); }
            self.response_sequences.insert(seq, digest);
        }
        let output = index(event, "output_index")?;
        match kind {
            "response.output_text.delta" | "response.output_text.done" => {
                let delta = kind.ends_with(".delta");
                let text = &event[if delta { "delta" } else { "text" }];
                self.response_text(output, index(event, "content_index")?, text, delta, tx).await?;
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.progress(&json!({"reasoning":event["delta"]}), false, tx).await?;
            }
            "response.output_item.added" | "response.output_item.done" => {
                if kind.ends_with(".done") { check_status(&event["item"])?; }
                self.item(output, &event["item"], tx).await?;
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let output = if event.get("output_index").is_none() {
                    self.response_tool_items.iter().find_map(|(&i, id)| {
                        (event["item_id"].as_str() == Some(id.as_str())).then_some(i)
                    }).unwrap_or(output)
                } else { output };
                self.bind_tool_item(output, &event["item_id"])?;
                let call = self.calls.get_mut(&output).ok_or("missing response function call")?;
                let arguments = &mut call["function"]["arguments"];
                if kind.ends_with(".delta") {
                    let Value::String(text) = arguments else {
                        return Err("invalid function arguments".into());
                    };
                    text.push_str(event["delta"].as_str().ok_or("invalid function arguments")?);
                } else { complete_arguments(arguments, &event["arguments"])?; }
            }
            "response.completed" => self.completed(&event["response"], tx).await?,
            "response.incomplete"
                if event["response"]["incomplete_details"]["reason"] == "max_output_tokens"
                    && !self.content.trim().is_empty() =>
            {
                self.cut = true;
                self.completed(&event["response"], tx).await?;
            }
            "error"
            | "response.failed"
            | "response.incomplete"
            | "response.cancelled"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "" => { return Err("model response incomplete or rejected".into()); }
            _ => (), // lifecycle events, annotations, and other non-output metadata
        }
        Ok(())
    }

    // A part can arrive as deltas, then again in .done and response.completed.
    async fn response_text(
        &mut self,
        output: usize,
        part: usize,
        value: &Value,
        delta: bool,
        tx: &Sender<Event>,
    ) -> Result<()> {
        let mut text = value.as_str().ok_or("invalid response text")?;
        let end = self.content.len();
        let range = self.text_parts.entry((output, part)).or_insert(end..end);
        if !delta {
            text = text.strip_prefix(&self.content[range.clone()]).ok_or("inconsistent response text")?;
        }
        if !text.is_empty() {
            if range.end != end { return Err("out of order response text".into()); }
            range.end += text.len();
            self.progress(&Value::Null, true, tx).await?;
            self.text(text, tx).await?;
        }
        Ok(())
    }

    async fn item(&mut self, output: usize, item: &Value, tx: &Sender<Event>) -> Result<()> {
        match item["type"].as_str() {
            Some("message") => {
                if item.get("role").is_some_and(|role| role != "assistant") {
                    return Err("invalid assistant role".into());
                }
                for (i, part) in item["content"].as_array().ok_or("invalid response content")?.iter().enumerate() {
                    if part["type"] != "output_text" {
                        return Err("unsupported or rejected response".into());
                    }
                    self.response_text(output, i, &part["text"], false, tx).await?;
                }
            }
            Some("function_call") => {
                self.progress(&Value::Null, true, tx).await?;
                self.bind_tool_item(output, &item["id"])?;
                let id = item["call_id"].as_str().ok_or("missing function call id")?;
                let name = item["name"].as_str().ok_or("missing function name")?;
                if !self.calls.contains_key(&output)
                    && (self.calls.len() >= 128 || self.calls.values().any(|c| c["id"] == id))
                {
                    return Err("invalid response function calls".into());
                }
                let call = self.calls.entry(output).or_insert_with(
                    || json!({"type":"function","id":id,"function":{"name":name,"arguments":""}}),
                );
                if call["id"] != id || call["function"]["name"] != name {
                    return Err("inconsistent response function call".into());
                }
                if let Some(args) = item.get("arguments") {
                    complete_arguments(&mut call["function"]["arguments"], args)?;
                }
            }
            Some("reasoning") => (),
            _ => return Err("unsupported response item".into()),
        }
        Ok(())
    }

    pub(super) async fn completed(&mut self, response: &Value, tx: &Sender<Event>) -> Result<()> {
        self.usage = Usage::from_value(&response["usage"]);
        check_status(response).or_else(|error| if self.cut { Ok(()) } else { Err(error) })?;
        // Cut at the output limit: the final snapshot may hold an item still marked
        // `incomplete`, a part that never finished, or a text shorter than what already
        // streamed. None of it is required to confirm anything: text already streamed
        // stays whatever the snapshot says, text the snapshot adds past what streamed
        // (whole-JSON replies, for one) is adopted when it continues it, and a call
        // whose arguments were cut off is dropped rather than guessed at.
        if self.cut {
            self.calls.clear();
            if let Ok(items) = snapshot(response) {
                for &(output, item) in &items {
                    if item["type"] != "message" { continue; }
                    let Some(parts) = item["content"].as_array() else { continue };
                    for (part, value) in parts.iter().enumerate() {
                        if value["type"] != "output_text" { continue; }
                        let Some(text) = value["text"].as_str() else { continue };
                        self.adopt_cut_text(output, part, text, tx).await?;
                    }
                }
            }
            if self.content.trim().is_empty() && self.pending_text.trim().is_empty() {
                return Err("empty model response".into());
            }
            self.progress(&Value::Null, true, tx).await?;
            send_text(tx, &self.pending_text).await?;
            self.finished = true;
            self.done = true;
            return Ok(());
        }
        // item() checks the prefix, but only for parts present in the final snapshot.
        let items = snapshot(response)?;
        for (&(output, part), range) in &self.text_parts {
            let item = snapshot_item(&items, output).unwrap_or(&Value::Null);
            if !range.is_empty()
                && (item["type"] != "message" || item["content"][part]["type"] != "output_text")
            {
                return Err("unconfirmed response text".into());
            }
        }
        for &i in self.calls.keys() {
            let item = snapshot_item(&items, i).ok_or("unconfirmed response function call")?;
            if item["type"] != "function_call" || !item["arguments"].is_string() {
                return Err("unconfirmed response function call".into());
            }
        }
        for &(i, item) in &items {
            check_status(item)?;
            self.item(i, item, tx).await?;
        }
        if self.calls.is_empty() && self.content.trim().is_empty() {
            return Err("empty model response".into());
        }
        self.progress(&Value::Null, true, tx).await?;
        send_text(tx, &self.pending_text).await?;
        self.finished = true;
        self.done = true;
        Ok(())
    }

    /// Keeps the text of a cut reply: what streamed for this part is complete up to
    /// the cut, and the snapshot's text is only taken when it starts with it (it may
    /// be shorter, or stop mid-part); a text that contradicts what was streamed is
    /// ignored in favour of what the user already saw.
    async fn adopt_cut_text(&mut self, output: usize, part: usize, text: &str, tx: &Sender<Event>) -> Result<()> {
        let streamed = self
            .text_parts
            .get(&(output, part))
            .cloned()
            .unwrap_or(self.content.len()..self.content.len());
        let seen = self.content.get(streamed.clone()).unwrap_or("");
        let Some(rest) = text.strip_prefix(seen) else { return Ok(()) };
        if rest.is_empty() { return Ok(()); }
        self.text_parts.insert((output, part), streamed.start..streamed.start + text.len());
        self.text(rest, tx).await
    }
}

fn check_status(value: &Value) -> Result<()> {
    if !value.is_object()
        || !value["error"].is_null()
        || !value["incomplete_details"].is_null()
        || (!value["status"].is_null() && value["status"] != "completed")
    {
        return Err("model response incomplete or rejected".into());
    }
    Ok(())
}

fn complete_arguments(current: &mut Value, full: &Value) -> Result<()> {
    let args = full.as_str().ok_or("invalid function arguments")?;
    if !args.starts_with(current.as_str().ok_or("invalid function arguments")?) {
        return Err("inconsistent function arguments".into());
    }
    *current = full.clone();
    Ok(())
}
