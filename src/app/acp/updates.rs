use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::domain::Event;

pub(super) fn event(
    session_id: &str,
    event: Event,
    show_reasoning: bool,
    tools: &mut std::collections::HashMap<String, (String, Value)>,
    cwd: &Path,
) -> Vec<Value> {
    let update = match event {
        Event::Text(text) => Some(json!({
            "sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":crate::text::visible(&text)}
        })),
        Event::Reasoning(text) if show_reasoning => Some(json!({
            "sessionUpdate":"agent_thought_chunk",
            "content":{"type":"text","text":crate::text::visible(&text)}
        })),
        Event::ToolStarted { id, name, input } => {
            tools.insert(id.clone(), (name.clone(), input.clone()));
            let mut call = json!({
                "sessionUpdate":"tool_call",
                "toolCallId":id,
                "title":crate::text::visible(&crate::app::render::tool_title(&name, &input)),
                "name":name,
                "kind":kind(&name),
                "status":"in_progress",
                "rawInput":visible_json(&input)
            });
            let locations = locations(&input, cwd);
            if !locations.is_empty() {
                call["locations"] = Value::Array(locations);
            }
            Some(call)
        }
        Event::ToolFinished {
            id,
            name,
            failed,
            output,
        } => {
            let previous = tools.remove(&id);
            let mut updates = vec![json!({
                "sessionUpdate":"tool_call_update",
                "toolCallId":id,
                "status":if failed {"failed"} else {"completed"},
                "content":[{"type":"content","content":{"type":"text","text":crate::text::visible(&output)} }]
            })];
            if !failed
                && name == "todo"
                && let Some((_, input)) = previous
                && let Some(plan) = plan(&input)
            {
                updates.push(plan);
            }
            return updates
                .into_iter()
                .map(|update| envelope(session_id, update))
                .collect();
        }
        Event::Notice(text) => Some(json!({
            "sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":crate::text::visible(&text)}
        })),
        Event::Output { .. } | Event::Activity(_) | Event::Usage { .. } | Event::Reasoning(_) => {
            None
        }
    };
    update
        .map(|update| envelope(session_id, update))
        .into_iter()
        .collect()
}

fn envelope(session_id: &str, update: Value) -> Value {
    json!({
        "sessionId":session_id,
        "update":update
    })
}

pub(super) fn kind(name: &str) -> &'static str {
    match name {
        "read" => "read",
        "write" | "edit" => "edit",
        "glob" | "grep" | "repo_map" => "search",
        "shell" => "execute",
        "web_fetch" | "web_search" | "browser" => "fetch",
        "todo" => "think",
        _ => "other",
    }
}

fn locations(input: &Value, cwd: &Path) -> Vec<Value> {
    let Some(object) = input.as_object() else {
        return Vec::new();
    };
    object
        .iter()
        .filter(|(key, value)| key.contains("path") && value.is_string())
        .filter_map(|(_, value)| {
            let raw = value.as_str()?;
            let path = PathBuf::from(raw);
            let path = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            let uri = url::Url::from_file_path(path).ok()?.to_string();
            Some(json!({"uri":uri}))
        })
        .collect()
}

fn plan(input: &Value) -> Option<Value> {
    let todos = input.get("todos")?.as_array()?;
    let entries: Vec<Value> = todos
        .iter()
        .filter(|todo| todo.get("status").and_then(Value::as_str) != Some("cancelled"))
        .map(|todo| {
            json!({
                "content":todo.get("content").and_then(Value::as_str).unwrap_or_default(),
                "priority":todo.get("priority").and_then(Value::as_str).unwrap_or("medium"),
                "status":todo.get("status").and_then(Value::as_str).unwrap_or("pending")
            })
        })
        .collect();
    Some(json!({"sessionUpdate":"plan","entries":entries}))
}

pub(super) fn visible_json(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(crate::text::visible(text)),
        Value::Array(values) => Value::Array(values.iter().map(visible_json).collect()),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| (crate::text::visible(key), visible_json(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}
