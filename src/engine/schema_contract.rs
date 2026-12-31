use serde_json::{json, Value};

/// The schema rules OpenAI strict, Gemini, Anthropic and Zhipu share: every property is
/// typed (an `enum` is a `string`), an `array` has typed `items`, an `object` lists its
/// `properties` and closes with `additionalProperties: false`, and `required` names only
/// declared properties. Any of these gaps comes back as HTTP 400 `Invalid schema`.
fn typed(node: &Value, path: &str, out: &mut Vec<String>) {
    if node.get("type").is_none()
        && let Some(variants) = node.get("anyOf").or_else(|| node.get("oneOf")).and_then(Value::as_array)
    {
        if variants.is_empty() {
            out.push(format!("{path}: anyOf is empty"));
        }
        for (i, variant) in variants.iter().enumerate() {
            typed(variant, &format!("{path}.anyOf[{i}]"), out);
        }
        return;
    }
    let Some(kind) = node.get("type").and_then(Value::as_str) else {
        out.push(format!("{path}: property without type: {node}"));
        return;
    };
    if node.get("enum").is_some() && kind != "string" {
        out.push(format!("{path}: enum must be a string, got {kind}"));
    }
    match kind {
        "array" => match node.get("items") {
            Some(items) if items.as_object().is_some_and(|m| !m.is_empty()) => {
                typed(items, &format!("{path}.items"), out);
            }
            _ => out.push(format!("{path}: array without typed items")),
        },
        "object" => object(node, path, out),
        "string" | "integer" | "number" | "boolean" | "null" => (),
        other => out.push(format!("{path}: unsupported type {other}")),
    }
}

fn object(schema: &Value, path: &str, out: &mut Vec<String>) {
    if schema["type"] != "object" {
        out.push(format!("{path}: expected an object schema, got {schema}"));
        return;
    }
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        out.push(format!("{path}: object without properties"));
        return;
    };
    if schema["additionalProperties"] != Value::Bool(false) {
        out.push(format!("{path}: object without additionalProperties: false"));
    }
    for (name, prop) in props {
        typed(prop, &format!("{path}.{name}"), out);
    }
    // A `required`-only variant refines the object it sits on (one of two fields set).
    for key in ["anyOf", "oneOf"] {
        for variant in schema[key].as_array().into_iter().flatten() {
            let keys: Vec<&str> = variant["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let refinement = variant.as_object().is_some_and(|m| m.len() == 1 && m.contains_key("required"));
            if refinement && !keys.is_empty() && keys.iter().all(|k| props.contains_key(*k)) {
                continue;
            }
            typed(variant, &format!("{path}.{key}"), out);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for key in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !props.contains_key(key) {
            out.push(format!("{path}: required `{key}` is not a property"));
        }
        if !seen.insert(key) {
            out.push(format!("{path}: required `{key}` listed twice"));
        }
    }
}

/// Every schema this binary registers, whichever provider encodes it: the built-in tools
/// plus each engine-side definition. MCP server tools arrive at runtime and are out of scope.
#[test]
fn every_registered_tool_schema_passes_provider_rules() {
    let root = std::env::temp_dir().join(format!("lyon-schema-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let tools = crate::tools::Tools::new(&root, true, true).unwrap();
    let mut all = tools.definitions();
    all.extend([
        super::delegation::mailbox_definition(),
        super::delegation::manage_task_definition(true),
        super::delegation::manage_task_definition(false),
        super::swarm::schema(4, true),
        super::context_window::load_mcp_tools_definition("Load MCP tools."),
        super::turn_feedback::read_output_definition(),
        super::context_window::definition(
            "update_tasks",
            "Replace the task checklist.",
            json!({"tasks": super::engine_tools::task_item_schema()}),
        ),
    ]);
    let mut delegate = json!({
        "tasks": {"type": "array", "minItems": 1, "maxItems": 4, "items": {"type": "string"}},
        "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 3600, "default": 900},
    });
    for (key, value) in super::delegation::delegate_properties().as_object().into_iter().flatten() {
        delegate[key] = value.clone();
    }
    all.push(super::context_window::definition("delegate", "Delegate tasks.", delegate));
    all.push(super::context_window::definition(
        "tasks",
        "Session checklist.",
        json!({"action": {"type": "string", "enum": ["read", "update"]}, "tasks": super::engine_tools::task_item_schema()}),
    ));
    let mut failures = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for tool in &all {
        let name = tool["function"]["name"].as_str().unwrap_or("<unnamed>");
        names.push(name);
        object(&tool["function"]["parameters"], &format!("{name}.parameters"), &mut failures);
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(names.contains(&"shell") && names.contains(&"manage_task") && names.contains(&"delegate") && names.contains(&"update_tasks"), "{names:?}");
    assert!(failures.is_empty(), "{} tool schemas checked:\n{}", names.len(), failures.join("\n"));
}
