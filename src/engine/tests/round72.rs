use serde_json::{json, Value};

use crate::engine::context_window::normalize_unified_call;
use crate::engine::engine_tools::{routing_intent, tool_advertised};

fn definitions(names: &[&str]) -> Vec<Value> {
    names
        .iter()
        .map(|name| json!({"type":"function","function":{"name":name}}))
        .collect()
}

#[test]
fn router_norm_parity_rb1() {
    let listed = definitions(&["shell", "tasks", "read_file"]);
    for internal in ["background_run", "manage_task", "update_tasks", "read_tasks"] {
        assert!(tool_advertised(internal, &listed), "{internal} is served by shell/tasks");
    }
    assert!(tool_advertised("read_file", &listed));
    assert!(!tool_advertised("web_fetch", &listed));
    for (name, args, expected) in [
        ("shell", json!({"command":"make","background":true}), "background_run"),
        ("shell", json!({"command":"make","mode":"foreground"}), "shell"),
        ("tasks", json!({"action":"list"}), "manage_task"),
        ("tasks", json!({"action":"read"}), "read_tasks"),
    ] {
        let mut call = json!({"type":"function","function":{"name":name,"arguments":args.to_string()}});
        normalize_unified_call(&mut call).unwrap();
        let normalized = call["function"]["name"].as_str().unwrap();
        assert_eq!(normalized, expected);
        assert!(tool_advertised(normalized, &listed), "{normalized} keeps its advertised spelling");
    }
    let shell_only = definitions(&["shell"]);
    assert!(tool_advertised("background_run", &shell_only));
    assert!(!tool_advertised("manage_task", &shell_only));
}

/// T-02: the locked `wecom-cli auth init --check` probe, sent with `background: true`
/// and a `timeout_secs` the schema allows, is a valid call, never `lyon_invalid_arguments`.
#[test]
fn shell_background_true_with_timeout_secs_300_accepted() {
    for timeout in [295, 300] {
        let args = json!({"command":"wecom-cli auth init --check","background":true,"timeout_secs":timeout});
        let mut call = json!({"type":"function","function":{"name":"shell","arguments":args.to_string()}});
        normalize_unified_call(&mut call).unwrap();
        assert_eq!(call["function"]["name"], "background_run");
        let normalized: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(normalized["command"], "wecom-cli auth init --check");
        assert_eq!(normalized["timeout_secs"], timeout, "{normalized}");
        assert!(tool_advertised("background_run", &definitions(&["shell"])));
        // The same payload through strict reply validation is accepted, with no rejection record.
        let mut reply = json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function",
            "function":{"name":"shell","arguments":args.to_string()}}]});
        crate::model::validate_chat_reply(&mut reply, None).unwrap();
        assert_eq!(reply["tool_calls"][0]["function"]["name"], "shell");
        // The arguments are the payload the model sent, not a `lyon_rejected` diagnostic.
        let kept: Value =
            serde_json::from_str(reply["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(kept, args);
        assert!(kept.get("lyon_rejected").is_none(), "{kept}");
    }
}

#[test]
fn multimodal_intent_rb2() {
    let messages = vec![
        json!({"role":"system","content":"sys"}),
        json!({"role":"user","content":[
            {"type":"text","text":"请并行委派两个子任务"},
            {"type":"image_url","image_url":{"url":"data:image/png;base64,AA"}}
        ]}),
        json!({"role":"assistant","content":"ok"}),
    ];
    let intent = routing_intent(&messages, true);
    assert!(intent.contains("并行委派"), "{intent}");
    assert!(intent.contains("delegate") && intent.contains("orchestrate"), "{intent}");
    assert!(!intent.contains("base64") && !intent.contains("image_url"), "{intent}");
    assert_eq!(routing_intent(&[json!({"role":"user","content":"plain"})], false), "plain");
    let only_image = [json!({"role":"user","content":[{"type":"image_url"}]})];
    assert_eq!(routing_intent(&only_image, false), "general task");
}
