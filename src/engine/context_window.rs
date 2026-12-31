use super::*;

pub(crate) fn canonical_json_str(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(val) => canonicalize_value(val).to_string(),
        Err(_) => raw.trim().to_owned(),
    }
}

pub(crate) fn canonicalize_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut sorted = serde_json::Map::new();
            for (k, v) in entries {
                sorted.insert(k, canonicalize_value(v));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_value).collect()),
        other => other,
    }
}

// Clip streams independently so long stdout cannot hide the status or stderr.
pub(crate) fn compact_shell_output(text: &str, budget: usize) -> Option<String> {
    if !text.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let status = value.get("status")?;
    let stdout = value.get("stdout")?.as_str()?;
    let stderr = value.get("stderr")?.as_str()?;
    if value.as_object()?.len() != 3 || !(status.is_null() || status.is_number()) {
        return None;
    }
    let compact = json!({
        "status": status,
        "stdout": clip(stdout, budget / 2),
        "stderr": clip(stderr, budget / 2),
    });
    let short = compact.to_string();
    if short.len() < text.len() {
        Some(short)
    } else {
        None
    }
}

pub(crate) fn synthetic_prompt(content: &str) -> Value {
    json!({"role":"user", "content":content, "lyon_user_turn":false})
}

pub(crate) fn is_synthetic_prompt(message: &Value) -> bool {
    message["role"] == "user" && message["lyon_user_turn"] == false
}

pub(crate) fn prepare_for_summary(messages: &mut Vec<Value>) {
    // Oversized histories become JSON inside text, beyond transport filtering.
    messages.retain_mut(|msg| {
        if is_synthetic_prompt(msg) {
            return false;
        }
        if let Some(obj) = msg.as_object_mut() {
            obj.remove("lyon_user_turn");
        }
        true
    });
    // Leave room for the summarizer instruction appended by summary_with_session.
    const LIMIT: usize = 128 * 1024 - 1024;
    let mut tools = 0;
    for msg in messages.iter_mut().rev() {
        if msg["role"] == "tool" {
            tools += 1;
            let limit = if tools <= 6 { 4096 } else { 1024 };
            if let Some(text) = msg["content"].as_str().filter(|s| s.len() > limit) {
                let short = compact_shell_output(text, limit);
                msg["content"] = json!(clip(short.as_deref().unwrap_or(text), limit));
            }
        }
        if let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in calls {
                if let Some(args) = call["function"]["arguments"].as_str()
                    && args.len() > 1024
                {
                    // Clip the preview, not the JSON that the provider will parse.
                    let preview = json!({"_truncated":true,"preview":clip(args, 480)}).to_string();
                    call["function"]["arguments"] = if preview.len() <= 1024 {
                        Value::String(preview)
                    } else {
                        json!(r#"{"_truncated":true}"#)
                    };
                }
            }
        }
    }
    let goal = messages.iter().position(|m| m["role"] == "user");
    let tail = messages.len().saturating_sub(10);
    let mut size = messages.iter().map(|m| m.to_string().len() + 1).sum::<usize>() + 2;
    for (i, msg) in messages.iter_mut().take(tail).enumerate().skip(1) {
        if size <= LIMIT {
            return;
        }
        if Some(i) == goal || msg["role"] == "system" {
            continue;
        }
        if let Some(text) = msg["content"].as_str().filter(|s| s.len() > 256) {
            size -= msg["content"].to_string().len();
            msg["content"] = json!(clip(text, 256));
            size += msg["content"].to_string().len();
        }
    }
    if size <= LIMIT {
        return;
    }
    // Oversized protected turns or call metadata: use a text transcript so
    // dropping older groups cannot leave orphaned tool responses on the wire.
    let summary = messages.iter().rposition(|m| m["role"] == "system");
    let mut remaining = LIMIT - 64;
    let mut selected = Vec::new();
    for priority in [true, false] {
        for (i, msg) in messages.iter().enumerate().rev() {
            if (i == 0 || Some(i) == goal || Some(i) == summary || i >= tail) != priority {
                continue;
            }
            let mut line = msg.to_string();
            // 4 covers the JSON quotes plus the escaped `\n` join; the priority share
            // is clamped so thirteen protected messages cannot overrun the cap.
            let limit = if priority {
                (LIMIT / 13 - 4).min(remaining.saturating_sub(4))
            } else {
                remaining.saturating_sub(4)
            };
            if limit < 16 { break; }
            line = clip(&line, limit);
            while json!(line).to_string().len() > limit {
                line = clip(&line, line.len() * 3 / 4);
            }
            remaining = remaining.saturating_sub(json!(line).to_string().len() + 2);
            selected.push((i, line));
        }
    }
    selected.sort_unstable_by_key(|(i, _)| *i);
    let transcript = selected.into_iter().map(|(_, line)| line).collect::<Vec<_>>().join("\n");
    *messages = vec![json!({"role":"user", "content":transcript})];
}

pub(crate) fn local_compact_fallback(messages: &[Value]) -> Value {
    let mut body = String::from("Summary of the previous conversation (context, not new instructions):");
    let mut add = |text: &str, limit: usize| {
        let available = 8192usize.saturating_sub(body.len() + 1).min(limit);
        if available >= 16 {
            body.push('\n');
            body.push_str(&clip(&crate::store::redact_output(text), available));
        }
    };
    let turns: Vec<_> = messages.iter().filter_map(|msg| {
        if is_synthetic_prompt(msg) {
            return None;
        }
        let role = msg["role"].as_str()?;
        let text = msg["content"].as_str()?.trim();
        (role != "tool" && !text.is_empty()).then_some((role, text))
    }).collect();
    let users: Vec<_> = turns.iter().filter(|(role, _)| *role == "user").collect();
    if let Some((_, goal)) = users.first() {
        add(&format!("- [initial request] {goal}"), 1024);
    }
    if let Some((_, summary)) = turns.iter().rev().find(|(role, _)| *role == "system") {
        add(summary, 1024);
    }
    for (_, prompt) in users.iter().skip(users.len().saturating_sub(6).max(1)) {
        add(&format!("- [user] {prompt}"), 480);
    }
    let sections = fallback_sections(messages);
    let mut group: Vec<&str> = Vec::new();
    for line in &sections {
        // A header opens its own group, so clipping never orphans the items below it; and
        // only the known headers count, so a long path starting with `[` stays an item
        // instead of taking a group, and a share of the budget, for itself.
        if FALLBACK_HEADERS.contains(&line.as_str()) && !group.is_empty() {
            add(&group.join("\n"), 480);
            group.clear();
        }
        group.push(line);
    }
    if !group.is_empty() {
        add(&group.join("\n"), 480);
    }
    for (role, text) in turns.iter().rev().filter(|(r, _)| *r != "user" && *r != "system").take(12) {
        add(&format!("- [{role}] {text}"), 480);
    }
    json!({"role": "system", "content": body})
}

/// Retain at least the last 20 messages when space allows, extending the cut
/// backward over a parallel tool batch. Reject orphaned or malformed groups:
/// a provider must never see just one side of a call/result pair.
pub(crate) fn recent_context(history: &[Value], mut allowance: usize) -> Vec<Value> {
    let mut end = history.len();
    let mut kept = Vec::new();
    while kept.len() < 20 && allowance > 0 {
        let Some(head) = history[..end].iter().rposition(|m| m["role"] != "tool") else { break };
        let msg = &history[head];
        if msg["role"] == "system" { break; }
        let results = &history[head + 1..end];
        let calls = msg["tool_calls"].as_array().map_or(&[][..], Vec::as_slice);
        if calls.len() != results.len() { break; }
        if !calls.is_empty() {
            let mut ids = HashSet::new();
            if msg["role"] != "assistant"
                || !calls.iter().all(|c| c["id"].as_str().is_some_and(|id| !id.is_empty() && ids.insert(id)))
                || !results.iter().all(|r| r["tool_call_id"].as_str().is_some_and(|id| ids.remove(id)))
            {
                break;
            }
        }
        let group = &history[head..end];
        let Some(left) = allowance.checked_sub(units(group)) else { break };
        allowance = left;
        kept.extend(group.iter().rev().cloned());
        end = head;
    }
    kept.reverse();
    crate::context::scrub_images(&mut kept, &[]);
    kept
}

/// The model window once the summarizer has failed. Of what precedes `request_at` only
/// the leading prompts stay, and the request itself stays. Of the groups after it the
/// newest one always stays and the next ones while they fit in half of `free`, the units
/// left of the budget once the summary and the newest batch are paid for. The transcript
/// summary stands for the rest: clipping tool output kept every message, so a long turn
/// stayed over its budget and compacted again at every step.
pub(crate) fn fallback_window(older: &[Value], request_at: usize, free: usize) -> Vec<Value> {
    let mut window: Vec<Value> = older[..request_at]
        .iter()
        .filter(|message| message["role"] == "system")
        .cloned()
        .collect();
    window.push(older[request_at].clone());
    // Half, so the window has room to grow before the next compaction.
    let mut allowance = free.saturating_sub(units(&window)) / 2;
    let groups = &older[request_at + 1..];
    // A group is a non-tool message and the tool results that follow it. The newest one
    // always stays, whole; the next ones only while the allowance lasts. Tool results
    // that lost their call are no group and never stay.
    let mut cut = groups.len();
    if let Some(head) = groups.iter().rposition(|message| message["role"] != "tool") {
        cut = head;
        allowance = allowance.saturating_sub(units(&groups[cut..]));
        while let Some(start) = groups[..cut]
            .iter()
            .rposition(|message| message["role"] != "tool")
        {
            let size = units(&groups[start..cut]);
            if size > allowance {
                break;
            }
            allowance -= size;
            cut = start;
        }
    }
    window.extend_from_slice(&groups[cut..]);
    window
}

// Keep only the digest of canonical arguments. A successful unrelated child
// does not resolve a failure, and retries need not reuse their tool call ID.
#[derive(Default)]
pub(crate) struct FailedDelegates(pub(crate) HashSet<[u8; 32]>);

impl FailedDelegates {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Per-task outcomes: a batch with one failed child records only that child, so a
    /// focused retry that succeeds clears it while an unrelated success does not.
    pub(crate) fn observe_tasks(&mut self, tasks: &[delegation::TaskOutcome]) {
        use sha2::{Digest, Sha256};
        for task in tasks {
            let key: [u8; 32] = Sha256::digest(task.key.as_bytes()).into();
            if task.ok {
                self.0.remove(&key);
            } else {
                self.0.insert(key);
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn observe(&mut self, args: &str, ok: bool) {
        use sha2::{Digest, Sha256};
        let key: [u8; 32] = Sha256::digest(args).into();
        if ok {
            self.0.remove(&key);
        } else {
            self.0.insert(key);
        }
    }
}

#[test]
pub(crate) fn failed_delegates_require_matching_successful_retries() {
    let mut pending = FailedDelegates::default();
    for key in ["a", "a", "b"] {
        pending.observe(key, false);
    }
    pending.observe("c", true);
    assert_eq!(pending.0.len(), 2);
    pending.observe("a", true);
    assert_eq!(pending.0.len(), 1);
    pending.observe("b", true);
    assert!(pending.0.is_empty());
}

/// What the store still owes the transcript of the turn in flight. `head` holds the
/// messages up to the user prompt in their stored form, `messages[persisted..]` the
/// rest; a checkpoint writes both and moves `persisted`.
pub(crate) struct TurnWrite {
    pub(crate) failed_delegates: FailedDelegates,
    pub(crate) stop_reason: Option<&'static str>,
    pub(crate) verdict: &'static str,
    pub(crate) request: String,
    pub(crate) defer_body: bool,
    pub(crate) head: Vec<Value>,
    pub(crate) persisted: usize,
    pub(crate) revision: crate::store::Revision,
    /// The length of `messages` while a checkpoint is running.
    pub(crate) inflight: Option<usize>,
    pub(crate) images: Vec<String>,
    pub(crate) checkpoint_report: std::sync::Mutex<CheckpointReport>,
}

#[derive(Clone, Default)]
pub(crate) struct CheckpointReport {
    pub(crate) revision: Option<crate::store::Revision>,
    pub(crate) durable: bool,
    pub(crate) error: Option<String>,
}

impl TurnWrite {
    pub(crate) fn batch(&self, messages: &[Value]) -> Vec<Value> {
        let mut batch = self.head.clone();
        // The original prompt is in head. All later user-role messages are engine nudges.
        batch.extend(messages[self.persisted..].iter().cloned().map(|mut message| {
            if message["role"] == "user" {
                message["lyon_user_turn"] = json!(false);
            }
            message
        }));
        batch
    }
}

/// A process killed mid-turn can leave tool calls without results, which providers
/// reject. Every missing result gets a placeholder, so the next prompt goes through.
///
/// Recovery from a kill mid-tool appends its WAL note after the results that did land,
/// so every assistant message with calls is examined, not only the last one, and the
/// placeholders of each go right after its own results, ahead of whatever follows
/// them, the WAL note included. Returns how many placeholders were woven into the
/// history that way: the store only appends, so it cannot take them in place and the
/// next turn rebuilds them, while a placeholder closing a dangling tail is a new
/// message of the turn like any other.
pub(crate) fn repair_dangling_calls(messages: &mut Vec<Value>) -> usize {
    let mut woven = 0;
    let mut index = 0;
    while index < messages.len() {
        let Some(calls) = messages[index]["tool_calls"].as_array() else {
            index += 1;
            continue;
        };
        if messages[index]["role"] != "assistant" || calls.is_empty() {
            index += 1;
            continue;
        }
        let end = index
            + 1
            + messages[index + 1..]
                .iter()
                .take_while(|m| m["role"] == "tool")
                .count();
        let missing: Vec<Value> = calls
            .iter()
            .filter(|call| {
                !messages[index + 1..end]
                    .iter()
                    .any(|m| m["tool_call_id"] == call["id"])
            })
            .map(|call| call["id"].clone())
            .collect();
        let count = missing.len();
        if end < messages.len() {
            woven += count;
        }
        for (offset, id) in missing.into_iter().enumerate() {
            messages.insert(
                end + offset,
                json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": crate::i18n::text(INTERRUPTED_TOOL),
                }),
            );
        }
        index = end + count;
    }
    woven
}

pub(crate) fn finish_interrupted(messages: &mut Vec<Value>, user: usize, persisted: usize, err_text: Option<&str>) {
    // A checkpoint may end with a synthetic prompt. Never trim or rewrite that prefix.
    if let Some(last) = messages[persisted..].iter().rposition(|m| m["role"] == "assistant") {
        let index = persisted + last;
        let mut results = messages.split_off(index + 1);
        results.retain(|m| m["role"] == "tool");
        if results.is_empty() {
            messages.pop();
        } else {
            let calls = messages[index]["tool_calls"].as_array_mut().unwrap();
            calls.retain(|call| results.iter().any(|m| m["tool_call_id"] == call["id"]));
            messages.extend(results);
        }
    } else {
        messages.truncate(persisted);
    }
    if messages.len() > user + 1 {
        let note = match err_text {
            Some(err) if !err.is_empty() => format!("{}（[请求失败：{err}]）", crate::i18n::text(ABORT_NOTE)),
            _ => crate::i18n::text(ABORT_NOTE).to_owned(),
        };
        messages.push(json!({"role":"assistant","content":note}));
    }
}

pub(crate) fn latest_tasks(history: &[Value]) -> Option<Value> {
    for (index, msg) in history.iter().enumerate().rev() {
        let Some(calls) = msg["tool_calls"].as_array() else {
            continue;
        };
        for (offset, call) in calls.iter().enumerate().rev() {
            if call["function"]["name"] == "update_tasks"
                && history.get(index + offset + 1).is_some_and(|out| {
                    out["role"] == "tool"
                        && out["tool_call_id"] == call["id"]
                        && out["content"] == "Task checklist updated."
                })
            {
                let mut args: Value =
                    serde_json::from_str(call["function"]["arguments"].as_str()?).ok()?;
                return Some(args["tasks"].take());
            }
        }
    }
    None
}

pub(crate) fn load_mcp_tools_definition(description: &str) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "load_mcp_tools",
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name"}
                },
                "required": ["server"],
                "additionalProperties": false
            }
        }
    })
}

pub(crate) fn definition(name: &str, description: &str, properties: Value) -> Value {
    json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":["tasks"],"additionalProperties":false}}})
}

/// Whether one `delegate` result entry records a child that finished cleanly: a plain
/// string is a completed report, an object is a verified entry that must have passed.
pub(crate) fn delegation_entry_ok(entry: &Value) -> bool {
    match entry {
        Value::String(text) => !(text.starts_with("Subagent #") && text.contains(" failed: ")),
        Value::Object(_) => entry["error"].is_null() && entry["verify_passed"] != false && entry["cancelled"] != true,
        _ => false,
    }
}

pub(crate) fn failed_line(index: usize, reason: &str, tasks: usize) -> String {
    format!(
        "Subagent #{} failed: {}",
        index + 1,
        clip(reason, (64 * 1024 / tasks).max(32))
    )
}

pub(crate) fn task_array(args: &Value, max: usize) -> Result<&Vec<Value>> {
    if args.as_object().is_none_or(|o| o.len() != 1) {
        return Err("invalid task arguments".into());
    }
    args["tasks"]
        .as_array()
        .filter(|tasks| tasks.len() <= max)
        .ok_or_else(|| "invalid task list".into())
}

/// How long one quota-wait pause lasts before every model is tried again.
pub(crate) const QUOTA_PROBE: Duration = Duration::from_secs(300);

/// How long a turn keeps waiting for any model to come back: `LYON_QUOTA_WAIT_MINS`
/// (default 180, 0 disables) — an unattended run resumes by itself instead of ending.
pub(crate) fn quota_wait_limit(value: Option<&str>) -> Duration {
    let minutes = value.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(180);
    Duration::from_secs(minutes.saturating_mul(60))
}

pub(crate) fn probe_wait(limit: Duration, elapsed: Duration) -> Duration {
    QUOTA_PROBE.min(limit.saturating_sub(elapsed))
}

#[test]
pub(crate) fn bounded_quota_probe_schedule() {
    let limit = quota_wait_limit(None);
    let mut waited = Duration::ZERO;
    for _ in 0..36 {
        let pause = probe_wait(limit, waited);
        assert_eq!(pause, Duration::from_secs(300));
        waited += pause;
    }
    assert_eq!(waited, limit);
    assert_eq!(probe_wait(limit, waited), Duration::ZERO);
    assert_eq!(probe_wait(quota_wait_limit(Some(" 0 ")), Duration::ZERO), Duration::ZERO);
    assert_eq!(probe_wait(quota_wait_limit(Some("6")), QUOTA_PROBE), Duration::from_secs(60));
    assert_eq!(probe_wait(limit, Duration::MAX), Duration::ZERO);
}

/// The models a failing step moves on to, in order: `LYON_FALLBACK_MODELS` (comma separated,
/// read as `--fallback-model`), else the `fallback` list of the primary model's profile.
pub(crate) fn fallback_chain(primary: &crate::model::Model, role: Option<&str>) -> Vec<crate::model::Model> {
    let role = role.map(|role| match role {
        "audit" | "reviewer" | "tester" => "audit",
        "core" | "coder" | "writer" => "core",
        _ => "explore",
    });
    let mut chain = Vec::new();
    // Role environment (explore/core/audit) precedes generic environment.
    if let Some(role) = role {
        let name = format!("LYON_{}_FALLBACK_MODELS", role.to_ascii_uppercase());
        if let Ok(list) = std::env::var(name) {
            for spec in list.split(',').map(str::trim).filter(|spec| !spec.is_empty()) {
                match crate::profiles::resolve_fallback(primary, spec, || Err(format!("unknown fallback model {spec}").into())) {
                    Ok(next) => chain.push(next),
                    Err(error) => crate::log::info("model_fallback_skipped", json!({"spec": spec, "error": error.to_string()})),
                }
            }
        }
        if chain.is_empty() && let Some(profile) = primary.profile.as_deref() {
            chain = crate::profiles::role_fallbacks(profile, role).unwrap_or_default();
        }
    }
    // Review/audit must never silently inherit execution-wide fallbacks.
    let allow_generic = role.is_none_or(|role| role == "core");
    if allow_generic && chain.is_empty() {
        if let Ok(list) = std::env::var("LYON_FALLBACK_MODELS") {
            for spec in list.split(',').map(str::trim).filter(|spec| !spec.is_empty()) {
                match crate::profiles::resolve_fallback(primary, spec, || Err(format!("unknown fallback model {spec}").into())) {
                    Ok(next) => chain.push(next),
                    Err(error) => crate::log::info("model_fallback_skipped", json!({"spec": spec, "error": error.to_string()})),
                }
            }
        }
        if chain.is_empty() && let Some(profile) = primary.profile.as_deref() {
            chain = crate::profiles::fallbacks(profile).unwrap_or_default();
        }
    }
    chain.retain(|m| m.name != primary.name || m.profile != primary.profile);
    chain
}

/// Calls that only read or update bookkeeping (the checklist, task status, waiting):
/// they never consume the tool budget.
pub(crate) fn bookkeeping_call(name: &str, args: &str) -> bool {
    match name {
        "update_tasks" | "read_tasks" => true,
        "manage_task" => matches!(Call::parse(args).text("action"), Some("list" | "status" | "wait" | "subagents")) || Call::parse(args).text("action").is_some_and(is_mailbox_action),
        _ => false,
    }
}

/// Fingerprint of one executed call and its result, for success-side stall detection.
/// `None` when the call is legitimately waiting on running work.
pub(crate) fn stall_print(name: &str, args: &str, result: &str) -> Option<u64> {
    if name == "manage_task" && result.contains("\"timed_out\":true") {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&(name, args, result), &mut hasher);
    Some(std::hash::Hasher::finish(&hasher))
}

/// Makes every tool call well-formed: unique non-empty IDs (rewritten in place so results
/// still pair), `type: function`, a name and string arguments. A sloppy model then gets
/// error results to correct instead of a turn that dies on a protocol detail.
/// Normalizes the unified `tasks` and `shell(background: true)` surfaces onto the
/// legacy tools before authorization, budgeting and dispatch, so both spellings
/// share every permission gate and task limit.
pub(crate) fn normalize_unified_call(call: &mut Value) -> std::result::Result<(), &'static str> {
    let name = call["function"]["name"].as_str().unwrap_or_default().to_owned();
    if name != "tasks" && name != "shell" {
        return Ok(());
    }
    let raw = call["function"]["arguments"].as_str().unwrap_or("{}");
    let mut args: Value = serde_json::from_str(raw).map_err(|_| "invalid arguments")?;
    let object = args.as_object_mut().ok_or("arguments must be an object")?;
    if name == "tasks" {
        let action = object.get("action").and_then(Value::as_str).ok_or("missing action")?.to_owned();
        let (target, normalized): (&str, Value) = match action.as_str() {
            "read" | "read_tasks" => {
                if object.keys().any(|key| key != "action") { return Err("read takes only action"); }
                ("read_tasks", json!({}))
            }
            "update" | "update_tasks" => {
                if object.keys().any(|key| key != "action" && key != "tasks") { return Err("invalid update arguments"); }
                let tasks = object.get("tasks").cloned().ok_or("missing tasks")?;
                if !tasks.is_array() { return Err("tasks must be an array"); }
                ("update_tasks", json!({"tasks": tasks}))
            }
            "list" | "status" | "wait" | "kill" | "cancel" | "verify" | "subagents" | "send_message" | "read_messages" | "schedule_wakeup" | "cancel_wakeup" => {
                let action = match action.as_str() { "cancel" => "kill", other => other };
                let mut next = args.clone();
                next["action"] = json!(action);
                ("manage_task", next)
            }
            _ => return Err("unknown tasks action"),
        };
        call["function"]["name"] = json!(target);
        call["function"]["arguments"] = json!(normalized.to_string());
        return Ok(());
    }
    // shell background selection
    let mut background = None;
    for key in ["background", "run_in_background"] {
        if let Some(value) = object.get(key) {
            let flag = value.as_bool().ok_or("background must be a boolean")?;
            if background.is_some_and(|old| old != flag) { return Err("conflicting background selectors"); }
            background = Some(flag);
        }
    }
    match object.get("mode") {
        None => (),
        Some(Value::String(mode)) => {
            let flag = match mode.as_str() { "background" => true, "foreground" | "sync" => false, _ => return Err("invalid shell mode") };
            if background.is_some_and(|old| old != flag) { return Err("conflicting background selectors"); }
            background = Some(flag);
        }
        // A mode of any other type is a bad request, not an absent one: dropped here it
        // would reach the shell tool as an unknown argument, or run in the wrong mode.
        Some(_) => return Err("shell mode must be a string: \"background\" or \"foreground\""),
    }
    let Some(background) = background else { return Ok(()) };
    let mut next = args.clone();
    if let Some(map) = next.as_object_mut() {
        for key in ["background", "run_in_background", "mode"] { map.remove(key); }
    }
    if background {
        const BACKGROUND_KEYS: [&str; 5] = ["command", "timeout_secs", "sandbox_permissions", "justification", "cwd"];
        if next
            .as_object()
            .is_some_and(|map| map.keys().any(|key| !BACKGROUND_KEYS.contains(&key.as_str())))
        {
            return Err("background shell takes only command, timeout_secs, sandbox_permissions, justification, cwd");
        }
        if !next.get("command").and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty()) {
            return Err("missing command");
        }
        call["function"]["name"] = json!("background_run");
    }
    call["function"]["arguments"] = json!(next.to_string());
    Ok(())
}

pub(crate) fn repair_tool_calls(assistant: &mut Value, seen: &HashSet<String>, step: usize) -> HashMap<usize, &'static str> {
    let mut invalid = HashMap::new();
    match assistant.get_mut("tool_calls") {
        Some(Value::Array(calls)) => {
            let mut local: HashSet<String> = HashSet::new();
            for (index, call) in calls.iter_mut().enumerate() {
                if !call.is_object() {
                    *call = json!({});
                }
                let id = call["id"].as_str().map(str::trim).unwrap_or_default().to_owned();
                let id = if id.is_empty() || seen.contains(&id) || local.contains(&id) {
                    // A generated ID pairs an error with the call, never an execution permit.
                    invalid.insert(index, if id.is_empty() { "missing tool call ID" } else { "duplicate tool call ID" });
                    let mut n = 0usize;
                    loop {
                        let candidate = format!("lyon_{step}_{index}_{n}");
                        if !seen.contains(&candidate) && !local.contains(&candidate) {
                            break candidate;
                        }
                        n += 1;
                    }
                } else {
                    id
                };
                call["id"] = json!(id.clone());
                local.insert(id);
                call["type"] = json!("function");
                if !call["function"].is_object() {
                    call["function"] = json!({});
                }
                if call["function"]["name"].as_str().is_none_or(|name| name.trim().is_empty()) {
                    call["function"]["name"] = json!("invalid_tool_call");
                }
                let arguments = &call["function"]["arguments"];
                if !arguments.is_string() {
                    let text = if arguments.is_null() { "{}".to_owned() } else { arguments.to_string() };
                    call["function"]["arguments"] = json!(text);
                }
                if let Err(reason) = normalize_unified_call(call) {
                    let raw = call["function"]["arguments"].as_str().unwrap_or("{}").to_owned();
                    call["function"]["arguments"] = json!(crate::model::rejection_arguments(
                        "invalid tool arguments",
                        Some(reason),
                        Some(&raw),
                    ));
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => {
            assistant["tool_calls"] = Value::Null;
        }
    }
    invalid
}

pub(crate) fn tool_calls(message: &Value) -> Result<&[Value]> {
    if message["role"] != "assistant" {
        return Err("model returned a non-assistant message".into());
    }
    match message.get("tool_calls") {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(calls)) => Ok(calls),
        _ => Err("invalid tool calls".into()),
    }
}

/// Tools the model may still call once the wrap-up reserve applies: write, test and
/// cleanup only. Every write tool is derived from `WRITE_TOOLS`, so a document or
/// spreadsheet written at the end is never refused.
pub(crate) const RESERVE_TOOLS: [&str; 4] = ["shell", "background_run", "manage_task", "update_tasks"];

pub(crate) fn reserve_allows(name: &str) -> bool {
    RESERVE_TOOLS.contains(&name) || WRITE_TOOLS.contains(&name)
}

/// Calls kept in reserve for saving and verifying before the tool limit.
pub(crate) const RESERVE_CALLS: usize = 2;

/// `read_tool_output` calls per turn that cost no tool budget; the rest are charged.
pub(crate) const FREE_PAGINATION_CALLS: usize = 64;

pub(crate) fn free_pagination(name: &str) -> bool {
    name == "read_tool_output"
}

/// Pending work the elastic renewal must make room for. Pre-refused calls (`preset`)
/// never run, and only pages that still have one of the turn's `FREE_PAGINATION_CALLS`
/// free slots are exempt: pages past that are charged and count like any other call.
pub(crate) fn charged_pending_count(pending: &[(String, String, String)], preset: &[Option<String>], pagination_calls: usize) -> usize {
    let free_pages_left = FREE_PAGINATION_CALLS.saturating_sub(pagination_calls);
    let exempt_pages = pending
        .iter()
        .zip(preset)
        .filter(|((_, name, _), error)| error.is_none() && free_pagination(name))
        .count()
        .min(free_pages_left);
    preset.iter().filter(|error| error.is_none()).count() - exempt_pages
}

pub(crate) const MAX_GUARD_REFUSALS: usize = 8;

/// Directory scans (scratch directories, test lookups) stop after this long.
pub(crate) const SCAN_BUDGET: Duration = Duration::from_secs(2);

/// Directories neither scan descends into.
pub(crate) const SCAN_SKIP: [&str; 9] = [
    "target",
    "node_modules",
    ".git",
    ".lyon-tmp",
    "dist",
    "build",
    "vendor",
    ".venv",
    "__pycache__",
];

pub(crate) const THINK_NUDGE: &str = "思考过长：请基于已知信息直接行动，先做最小改动";

pub(crate) const EMPTY_REPLY_NUDGE: &str = "工具调用已完成，但你的最终答复为空。请向用户简洁汇报结果与验证结论。";

pub(crate) const THINK_TIMEOUT: &str = "lyon: reasoning exceeded LYON_MAX_THINK_SECS";

pub(crate) const DEFAULT_MAX_THINK_SECS: u64 = 120;

/// Extensions of files whose change may affect tests.
pub(crate) const SOURCE_EXTENSIONS: [&str; 22] = [
    "rs", "py", "js", "jsx", "ts", "tsx", "mjs", "cjs", "vue", "go", "java", "kt", "rb", "c", "h",
    "cc", "cpp", "hpp", "cs", "swift", "php", "sh",
];

pub(crate) const IDENTIFIER_LIMIT: usize = 5;

pub(crate) const REGION_LIMIT: usize = 32 * 1024;

/// Whether the wrap-up reserve applies: at most [`RESERVE_CALLS`] calls are left, or
/// under 20% of the limit are left and nothing has been verified yet.
pub(crate) fn reserve_active(remaining: usize, limit: usize, verified: usize) -> bool {
    remaining <= RESERVE_CALLS || (limit > 0 && remaining * 5 < limit && verified == 0)
}

/// The reminder injected once the reserve applies.
pub(crate) fn reserve_prompt(remaining: usize) -> String {
    format!(
        "[lyon reserve] 工具调用额度仅剩 {remaining} 次，进入收尾预留。仅在原任务和权限允许时保存改动并验证。最后 {RESERVE_CALLS} 次仅允许写入、验证或清理；无法继续时请总结已有证据及限制。"
    )
}

/// Whether the engine refuses `name` while the reserve applies.
pub(crate) fn reserve_refuses(name: &str) -> bool {
    !reserve_allows(name)
}

// Unlike regular steps the tool-limit summary has no thinking/tally tee.
pub(crate) async fn verified_wrap_up(model: &Model, history: &[Value], tx: &Events, hint: String) -> Result<(Value, Usage)> {
    let (sink, mut rx) = mpsc::channel(32);
    let complete = async move { model.complete_with_hint(history, &[], &sink, Some(hint)).await };
    let forward = async move {
        while let Some(event) = rx.recv().await {
            if !matches!(event, Event::Delta(_)) && tx.send(event).await.is_err() {
                break;
            }
        }
    };
    tokio::join!(complete, forward).0
}

/// The images inspected with `view_image`/`read_file` during the current turn, most recent
/// last and deduplicated by path: re-reading a file replaces its picture in place. They ride on
/// every model request of the turn as one labelled ephemeral message, never into the store.
#[derive(Default)]
pub(crate) struct InspectedImages {
    pub(crate) recent: Vec<(String, Value)>,
}

impl InspectedImages {
    pub(crate) const LIMIT: usize = 4;

    pub(crate) fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }

    pub(crate) fn push(&mut self, path: &str, image: Value) {
        match self.recent.iter_mut().find(|(seen, _)| seen == path) {
            // A re-read after an edit: the fresher picture replaces the old one in place.
            Some((_, slot)) => *slot = image,
            None => {
                self.recent.push((path.to_owned(), image));
                if self.recent.len() > Self::LIMIT {
                    let excess = self.recent.len() - Self::LIMIT;
                    self.recent.drain(..excess);
                }
            }
        }
    }

    pub(crate) fn urls(&self) -> Vec<String> {
        self.recent
            .iter()
            .filter_map(|(_, image)| image["image_url"]["url"].as_str().map(str::to_owned))
            .collect()
    }

    /// One multimodal message: the file names first, then each picture in the same order.
    pub(crate) fn message(&self) -> Option<Value> {
        if self.recent.is_empty() {
            return None;
        }
        let names = self
            .recent
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut content = Vec::with_capacity(self.recent.len() + 1);
        content.push(json!({"type":"text","text":format!("Attached image(s) for visual inspection: {names}")}));
        content.extend(self.recent.iter().map(|(_, image)| image.clone()));
        Some(json!({"role":"user","content":content}))
    }
}

// MCP calls can attach several images; even a successful read can attach none.
pub(crate) struct CallImages(std::ops::Range<usize>);

impl CallImages {
    pub(crate) fn append(attachments: &mut Vec<Value>, imgs: Vec<Value>) -> Self {
        let start = attachments.len();
        attachments.extend(imgs);
        Self(start..attachments.len())
    }

    pub(crate) fn verification_url<'a>(
        &self,
        attachments: &'a [Value],
        name: &str,
        args: &str,
        ok: bool,
    ) -> Option<&'a str> {
        if !ok || !matches!(name, "view_image" | "read_file")
            || !Call::parse(args).text("path").is_some_and(crate::context::image_path)
        {
            return None;
        }
        attachments[self.0.clone()].first()?["image_url"]["url"].as_str()
    }
}

pub(crate) fn filter_verification_body(message: &mut Value, passed: bool) {
    let Some(Value::String(text)) = message.get_mut("content") else {
        return;
    };
    // Match ASCII tokens next to Chinese text, but not identifiers like PASSWORD or bypass.
    static SUCCESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i-u:\bpass(?:ed)?\b|\ball (?:tests? |checks? )?(?:passed|complete|done)\b)",
            r"|(?:全部|全都|所有)(?:测试|检查|任务|功能)?[均都]?已?(?:通过|完成)",
            r"|(?:验收|验证|测试)已?通过",
        ))
        .unwrap()
    });
    // Match the model stream's control-character filtering before checking verdicts.
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    *text = text
        .lines()
        .filter(|line| !line.contains("[lyon verification]") && (passed || !SUCCESS.is_match(line)))
        .collect::<Vec<_>>()
        .join("\n");
}

pub(crate) fn append_verification(message: &mut Value, gate: &verification::Check, mut cleanup: Vec<String>) {
    let report = gate.report();
    filter_verification_body(message, report.starts_with("[lyon verification] PASS "));
    cleanup.push(report);
    append_report(message, &cleanup);
}

/// Adds the engine's cleanup lines to the end of the wrap-up summary.
pub(crate) fn append_report(message: &mut Value, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let text = message["content"].as_str().unwrap_or_default();
    message["content"] = json!(if text.is_empty() {
        lines.join("\n")
    } else {
        format!("{text}\n\n{}", lines.join("\n"))
    });
}

/// Scratch directories of a session, so the engine can clean up at the tool limit
/// without spending a model call: `.lyon-tmp/<session>` is removed and the `.tmp-*`
/// directories the session added are reported.
pub(crate) struct SessionScratch {
    pub(crate) workspace: Option<std::path::PathBuf>,
    /// `.tmp-*` directories present when the session (or, without one, the turn) began.
    pub(crate) before: HashSet<String>,
}

impl SessionScratch {
    pub(crate) fn start(workspace: Option<std::path::PathBuf>, session: Option<&str>) -> Self {
        let before = match (workspace.as_deref(), session) {
            (Some(root), Some(id)) => {
                let mut snapshots = scratch_snapshots()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if snapshots.len() >= 64 {
                    snapshots.clear();
                }
                snapshots
                    .entry(id.to_owned())
                    .or_insert_with(|| (root.to_path_buf(), scan_tmp_dirs(root)))
                    .1
                    .clone()
            }
            (Some(root), None) => scan_tmp_dirs(root),
            (None, _) => HashSet::new(),
        };
        Self {
            workspace,
            before,
        }
    }

    /// Removes `.lyon-tmp/<session>` and returns the report lines: what was deleted
    /// and which `.tmp-*` directories added since the snapshot still exist.
    pub(crate) fn finish(&self, managed: Option<std::path::PathBuf>) -> Vec<String> {
        let mut lines = Vec::new();
        let Some(root) = &self.workspace else {
            return lines;
        };
        if let Some(dir) = managed && dir.parent() == Some(root.join(".lyon-tmp").as_path())
            && crate::platform::open_absolute_dir(&dir).is_ok()
            && std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
                let shown = display_rel(root, &dir);
                if std::fs::remove_dir_all(&dir).is_ok() {
                    lines.push(format!("[lyon cleanup] 已删除本会话临时目录 {shown}。"));
                } else {
                    lines.push(format!(
                        "[lyon cleanup] 无法删除本会话临时目录 {shown}，请手动清理。"
                    ));
                }
            }
        let mut added: Vec<String> = scan_tmp_dirs(root)
            .difference(&self.before)
            .cloned()
            .collect();
        if !added.is_empty() {
            added.sort();
            lines.push(format!(
                "[lyon cleanup] 本会话新建但仍残留的临时目录（{} 个）：{}。不再需要的请删除。",
                added.len(),
                added.join("、")
            ));
        }
        lines
    }
}

/// The `.tmp-*` snapshot of every session that has run in this process.
#[allow(clippy::type_complexity)]
pub(crate) fn scratch_snapshots() -> &'static std::sync::Mutex<HashMap<String, (std::path::PathBuf, HashSet<String>)>> {
    static SNAPSHOTS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, (std::path::PathBuf, HashSet<String>)>>,
    > = std::sync::OnceLock::new();
    SNAPSHOTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// `path` relative to `root` with `/` separators, or the full path when outside it.
pub(crate) fn display_rel(root: &std::path::Path, path: &std::path::Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Relative paths of the `.tmp-*` directories up to two levels below `root`, within
/// [`SCAN_BUDGET`].
pub(crate) fn scan_tmp_dirs(root: &std::path::Path) -> HashSet<String> {
    let deadline = Instant::now() + SCAN_BUDGET;
    let mut found = HashSet::new();
    let mut queue = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = queue.pop() {
        if Instant::now() > deadline {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten().take(4096) {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if name.starts_with(".tmp-") {
                found.insert(display_rel(root, &path));
            } else if depth < 2 && !SCAN_SKIP.contains(&name.as_str()) {
                queue.push((path, depth + 1));
            }
        }
    }
    found
}

/// One `edit_file` replacement of a turn: the target it replaced, by path.
pub(crate) struct EditRecord {
    pub(crate) path: String,
    pub(crate) old: String,
}

/// Every `edit_file` replacement of a turn, in order, to notice a later edit whose
/// replacement restores what an earlier one replaced.
#[derive(Default)]
pub(crate) struct EditLedger {
    pub(crate) edits: Vec<EditRecord>,
}

impl EditLedger {
    /// Records one replacement and returns the 1-based ordinal of the earlier edit
    /// on the same path whose target it restores, if any.
    pub(crate) fn record(&mut self, path: &str, old: &str, new: &str) -> Option<usize> {
        let undone = self
            .edits
            .iter()
            .position(|edit| edit.path == path && edit.old == new)
            .map(|index| index + 1);
        self.edits.push(EditRecord {
            path: path.to_owned(),
            old: old.to_owned(),
        });
        undone
    }
}

/// `(path, target, replacement)` triples of `edit_file` arguments.
pub(crate) fn edit_pairs(args: &Value) -> Vec<(String, String, String)> {
    let Some(path) = args["path"].as_str() else {
        return Vec::new();
    };
    let pairs: Vec<(&str, &str)> = match args["edits"].as_array() {
        Some(edits) => edits
            .iter()
            .filter_map(|edit| Some((edit["target"].as_str()?, edit["replacement"].as_str()?)))
            .collect(),
        None => match (args["target"].as_str(), args["replacement"].as_str()) {
            (Some(target), Some(replacement)) => vec![(target, replacement)],
            _ => Vec::new(),
        },
    };
    pairs
        .into_iter()
        .map(|(target, replacement)| (path.to_owned(), target.to_owned(), replacement.to_owned()))
        .collect()
}

/// Appends the edit guards to the tool results of a batch that just ran:
/// `[lyon guard]` when an edit restores what an earlier edit of the turn replaced, and
/// the tests that may be affected by a source edit.
pub(crate) fn annotate_edits(
    results: &mut [Value],
    batch: &[(String, String)],
    ok: &[bool],
    ledger: &mut EditLedger,
    root: Option<&std::path::Path>,
) {
    for (slot, ((name, args), ok)) in results.iter_mut().zip(batch.iter().zip(ok.iter())) {
        if !ok || !WRITE_TOOLS.contains(&name.as_str()) {
            continue;
        }
        let Ok(args) = serde_json::from_str::<Value>(args) else {
            continue;
        };
        let mut notes = Vec::new();
        if name == "edit_file" {
            for (path, old, new) in edit_pairs(&args) {
                if let Some(ordinal) = ledger.record(&path, &old, &new) {
                    notes.push(format!(
                        "[lyon guard] 你正在撤销第 {ordinal} 次修改，请确认需求后再改，不要来回改。"
                    ));
                }
            }
        }
        if let Some(root) = root
            && let Some(path) = args["path"].as_str()
            && is_source_path(path)
        {
            let tests = affected_tests(root, &extract_identifiers(&modified_region(name, &args)));
            if !tests.is_empty() {
                notes.push(format!(
                    "可能受影响的测试：{}，完成后请运行并同步更新。",
                    tests.join("、")
                ));
            }
        }
        if !notes.is_empty()
            && let Some(content) = slot["content"].as_str()
        {
            slot["content"] = json!(format!("{content}\n{}", notes.join("\n")));
        }
    }
}

/// The text an edit changed, each part cut at [`REGION_LIMIT`].
pub(crate) fn modified_region(name: &str, args: &Value) -> String {
    match name {
        "write_file" => head(args["content"].as_str().unwrap_or_default()).to_owned(),
        "apply_patch" => head(args["patch"].as_str().unwrap_or_default())
            .lines()
            .filter(|line| line.starts_with(['+', '-']))
            .map(|line| line.trim_start_matches(['+', '-']))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => edit_pairs(args)
            .into_iter()
            .flat_map(|(_, old, new)| [head(&old).to_owned(), head(&new).to_owned()])
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The first `REGION_LIMIT` bytes of `text`, on a char boundary.
pub(crate) fn head(text: &str) -> &str {
    &text[..text.floor_char_boundary(text.len().min(REGION_LIMIT))]
}

/// Whether a path names a source file that is not itself a test.
pub(crate) fn is_source_path(path: &str) -> bool {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let Some((_, extension)) = file.rsplit_once('.') else {
        return false;
    };
    SOURCE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()) && !looks_like_test_path(path)
}

/// Whether a path names a test file: a `test`/`tests`/`spec`/`specs`/`__tests__`
/// directory, or a `test_*`, `*_test.*`, `*.test.*`, `*.spec.*` file.
pub(crate) fn looks_like_test_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let (dirs, file) = lower.rsplit_once('/').unwrap_or(("", lower.as_str()));
    if dirs
        .split('/')
        .any(|part| matches!(part, "test" | "tests" | "spec" | "specs" | "__tests__"))
    {
        return true;
    }
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with(".test")
        || stem.ends_with(".spec")
        || stem.ends_with("tests")
}

/// Up to [`IDENTIFIER_LIMIT`] function, method and export names declared in `region`.
pub(crate) fn extract_identifiers(region: &str) -> Vec<String> {
    static DECLARATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let declaration = DECLARATION.get_or_init(|| {
        regex::Regex::new(
            r"\b(?:fn|def|function|func|class|struct|enum|trait|interface|type|impl|mod|module|const|static|let|var)\s+(?:mut\s+|ref\s+)?(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap()
    });
    let mut names: Vec<String> = Vec::new();
    for caps in declaration.captures_iter(region) {
        let name = &caps[1];
        if name.len() < 3
            || matches!(name, "self" | "super" | "crate" | "Some" | "None" | "Ok" | "Err" | "new")
        {
            continue;
        }
        if !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
            if names.len() == IDENTIFIER_LIMIT {
                break;
            }
        }
    }
    names
}

#[cfg(test)]
mod mode_tests {
    use super::normalize_unified_call;
    use serde_json::json;

    #[test]
    fn non_string_mode_not_silently_dropped_rb3() {
        for mode in [json!(true), json!(1), json!(null), json!(["background"]), json!("async")] {
            let mut call = json!({"id":"c1","type":"function","function":{"name":"shell","arguments":format!(r#"{{"command":"echo hi","mode":{mode}}}"#)}});
            let error = normalize_unified_call(&mut call).unwrap_err();
            assert!(error.contains("mode"), "{error}");
            // The rejected call is left as it arrived: the key was not dropped, the
            // call was not re-routed, and the model gets to correct it.
            assert_eq!(call["function"]["name"], "shell");
            assert!(call["function"]["arguments"].as_str().unwrap().contains("\"mode\""));
        }
        let mut ok = json!({"id":"c2","type":"function","function":{"name":"shell","arguments":r#"{"command":"echo hi","mode":"background"}"#}});
        assert!(normalize_unified_call(&mut ok).is_ok());
        assert_eq!(ok["function"]["name"], "background_run");
        assert!(!ok["function"]["arguments"].as_str().unwrap().contains("\"mode\""));
    }
}
