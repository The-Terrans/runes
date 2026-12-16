//! runes' conversation and tools in the Messages API's request format.

use serde_json::{json, Value};

use crate::provider::{Msg, Role, ToolDef};

/// The system prompt as text blocks. The last one carries `cache`, so the system prompt
/// and tools stay cached when compaction rewrites the messages.
pub fn system(msgs: &[Msg], cache: &Value) -> Vec<Value> {
    let mut blocks: Vec<Value> = msgs
        .iter()
        .filter(|m| m.role == Role::System)
        .filter_map(|m| m.content.as_deref().filter(|t| !t.is_empty()))
        .map(|t| json!({"type": "text", "text": t}))
        .collect();
    if let Some(last) = blocks.last_mut() {
        last["cache_control"] = cache.clone();
    }
    blocks
}

/// Every message but the system prompt. Tool results become `tool_result` blocks in a
/// user message, and messages in a row from the same side are merged into one.
pub fn messages(msgs: &[Msg]) -> Vec<Value> {
    let mut out: Vec<(&str, Vec<Value>)> = Vec::new();
    for m in msgs {
        let (role, blocks) = match m.role {
            Role::System => continue,
            Role::User => ("user", text(m)),
            Role::Assistant => ("assistant", assistant(m)),
            Role::Tool => ("user", vec![tool_result(m)]),
        };
        if blocks.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((last, prev)) if *last == role => prev.extend(blocks),
            _ => out.push((role, blocks)),
        }
    }
    out.into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect()
}

fn text(m: &Msg) -> Vec<Value> {
    // The API rejects empty text blocks.
    m.content
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|t| vec![json!({"type": "text", "text": t})])
        .unwrap_or_default()
}

/// Thinking blocks saved in `extra` go first, exactly as received: Anthropic checks their
/// signatures. `extra` only reaches here from this same provider and model.
fn assistant(m: &Msg) -> Vec<Value> {
    let mut blocks: Vec<Value> = m
        .extra
        .as_ref()
        .and_then(|e| e["thinking"].as_array())
        .cloned()
        .unwrap_or_default();
    blocks.extend(text(m));
    for call in m.tool_calls.iter().flatten() {
        let input = serde_json::from_str::<Value>(&call.function.arguments)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": safe_id(&call.id),
            "name": call.function.name,
            "input": input,
        }));
    }
    blocks
}

fn tool_result(m: &Msg) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": safe_id(m.tool_call_id.as_deref().unwrap_or_default()),
        "content": m.content.as_deref().unwrap_or_default(),
    })
}

/// Tool call ids from other providers, made safe for Anthropic's `^[a-zA-Z0-9_-]{1,64}$`.
/// The same id always maps to the same result, so calls and results still match.
pub fn safe_id(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .take(64)
        .collect();
    if safe.is_empty() {
        "call".into()
    } else {
        safe
    }
}

pub fn tools(tools: &[ToolDef]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "name": t.function.name,
                "description": t.function.description,
                "input_schema": t.function.parameters,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FnDef, Function, ToolCall};

    fn call(id: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: "read".into(),
                arguments: args.into(),
            },
            extra: None,
        }
    }

    #[test]
    fn a_tool_turn_becomes_tool_use_then_merged_tool_results() {
        let msgs = [
            Msg::system("sys"),
            Msg::user("read both"),
            Msg::assistant(
                "Reading.".into(),
                vec![
                    call("call_1", r#"{"path":"a"}"#),
                    call("call|2", "not json"),
                ],
            ),
            Msg::tool("call_1", "A"),
            Msg::tool("call|2", "B"),
            Msg::user("thanks"),
        ];
        assert_eq!(
            Value::Array(messages(&msgs)),
            json!([
                {"role": "user", "content": [{"type": "text", "text": "read both"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Reading."},
                    {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a"}},
                    {"type": "tool_use", "id": "call_2", "name": "read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "A"},
                    {"type": "tool_result", "tool_use_id": "call_2", "content": "B"},
                    {"type": "text", "text": "thanks"}
                ]}
            ])
        );
    }

    #[test]
    fn saved_thinking_blocks_go_first_and_empty_text_is_left_out() {
        let thinking = json!([{"type": "thinking", "thinking": "", "signature": "sig"}]);
        let reply = Msg {
            extra: Some(json!({"thinking": thinking})),
            ..Msg::assistant(String::new(), vec![call("c", "{}")])
        };
        let out = messages(&[Msg::user("go"), reply]);
        assert_eq!(out[1]["content"][0], thinking[0]);
        assert_eq!(out[1]["content"][1]["type"], "tool_use");
        assert_eq!(out[1]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_system_prompt_ends_with_the_cache_marker() {
        let cache = json!({"type": "ephemeral"});
        let out = system(&[Msg::system("sys"), Msg::user("hi")], &cache);
        assert_eq!(
            Value::Array(out),
            json!([{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}])
        );
    }

    #[test]
    fn tools_use_input_schema() {
        let def = ToolDef {
            kind: "function",
            function: FnDef {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: json!({"type": "object"}),
            },
        };
        assert_eq!(
            tools(&[def]),
            [
                json!({"name": "read", "description": "Read a file", "input_schema": {"type": "object"}})
            ]
        );
    }

    #[test]
    fn ids_are_made_safe_and_short() {
        assert_eq!(safe_id("call_abc-1"), "call_abc-1");
        assert_eq!(safe_id("fc|x.y"), "fc_x_y");
        assert_eq!(safe_id(&"a".repeat(100)).len(), 64);
        assert_eq!(safe_id(""), "call");
    }
}
