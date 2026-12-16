//! runes' conversation and tools in the Gemini API's `generateContent` format.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::provider::{Msg, Role, ToolDef};

/// Google's documented placeholder for a function call Gemini didn't write (another
/// provider's, or one whose signature was dropped). Without one, Gemini 3 and later
/// reject a turn whose first call has no signature.
pub const NO_SIGNATURE: &str = "skip_thought_signature_validator";

pub fn system(msgs: &[Msg]) -> Option<Value> {
    let text: Vec<&str> = msgs
        .iter()
        .filter(|m| m.role == Role::System)
        .filter_map(|m| m.content.as_deref().filter(|t| !t.is_empty()))
        .collect();
    (!text.is_empty()).then(|| json!({"parts": [{"text": text.join("\n\n")}]}))
}

/// Every message but the system prompt, as `contents`. Tool results become
/// `functionResponse` parts in a user turn; turns in a row from the same side merge.
pub fn contents(msgs: &[Msg]) -> Vec<Value> {
    // Gemini wants the function's name with its result; runes keeps only the call id.
    let names: HashMap<&str, &str> = msgs
        .iter()
        .flat_map(|m| m.tool_calls.iter().flatten())
        .map(|c| (c.id.as_str(), c.function.name.as_str()))
        .collect();
    let mut out: Vec<(&str, Vec<Value>)> = Vec::new();
    for m in msgs {
        let (role, parts) = match m.role {
            Role::System => continue,
            Role::User => ("user", text(m, None)),
            Role::Assistant => ("model", model(m)),
            Role::Tool => ("user", vec![response(m, &names)]),
        };
        if parts.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((last, prev)) if *last == role => prev.extend(parts),
            _ => out.push((role, parts)),
        }
    }
    out.into_iter()
        .map(|(role, parts)| json!({"role": role, "parts": parts}))
        .collect()
}

fn signature(extra: &Option<Value>) -> Option<&str> {
    extra.as_ref()?["thoughtSignature"].as_str()
}

/// A text part. An empty one is sent only to carry a signature back.
fn text(m: &Msg, sig: Option<&str>) -> Vec<Value> {
    let t = m.content.as_deref().unwrap_or_default();
    if t.is_empty() && sig.is_none() {
        return Vec::new();
    }
    let mut part = Map::new();
    part.insert("text".into(), t.into());
    if let Some(s) = sig {
        part.insert("thoughtSignature".into(), s.into());
    }
    vec![part.into()]
}

/// Signatures go back on the exact part they came with.
fn model(m: &Msg) -> Vec<Value> {
    let mut parts = text(m, signature(&m.extra));
    for (i, call) in m.tool_calls.iter().flatten().enumerate() {
        let args = serde_json::from_str::<Value>(&call.function.arguments)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let mut part = json!({"functionCall": {
            "name": call.function.name,
            "args": args,
            "id": call.id,
        }});
        match signature(&call.extra) {
            Some(s) => part["thoughtSignature"] = s.into(),
            None if i == 0 => part["thoughtSignature"] = NO_SIGNATURE.into(),
            None => {}
        }
        parts.push(part);
    }
    parts
}

fn response(m: &Msg, names: &HashMap<&str, &str>) -> Value {
    let id = m.tool_call_id.as_deref().unwrap_or_default();
    json!({"functionResponse": {
        "name": names.get(id).copied().unwrap_or(id),
        "id": id,
        "response": {"result": m.content.as_deref().unwrap_or_default()},
    }})
}

pub fn tools(tools: &[ToolDef]) -> Value {
    let decls: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.function.name,
                "description": t.function.description,
                "parametersJsonSchema": t.function.parameters,
            })
        })
        .collect();
    json!([{"functionDeclarations": decls}])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FnDef, Function, ToolCall};

    fn call(id: &str, name: &str, sig: Option<&str>) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: r#"{"path":"a"}"#.into(),
            },
            extra: sig.map(|s| json!({"thoughtSignature": s})),
        }
    }

    #[test]
    fn parallel_calls_keep_their_signature_and_results_follow_together() {
        let msgs = [
            Msg::system("sys"),
            Msg::user("read both"),
            Msg::assistant(
                String::new(),
                vec![call("c1", "read", Some("SIG")), call("c2", "ls", None)],
            ),
            Msg::tool("c1", "A"),
            Msg::tool("c2", "B"),
        ];
        assert_eq!(system(&msgs), Some(json!({"parts": [{"text": "sys"}]})));
        assert_eq!(
            Value::Array(contents(&msgs)),
            json!([
                {"role": "user", "parts": [{"text": "read both"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "read", "args": {"path": "a"}, "id": "c1"},
                     "thoughtSignature": "SIG"},
                    {"functionCall": {"name": "ls", "args": {"path": "a"}, "id": "c2"}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "read", "id": "c1", "response": {"result": "A"}}},
                    {"functionResponse": {"name": "ls", "id": "c2", "response": {"result": "B"}}}
                ]}
            ])
        );
    }

    #[test]
    fn calls_without_a_signature_get_the_placeholder_on_the_first_only() {
        let foreign = Msg::assistant(
            String::new(),
            vec![call("toolu_1", "read", None), call("toolu_2", "read", None)],
        );
        let parts = &contents(&[Msg::user("go"), foreign])[1]["parts"];
        assert_eq!(parts[0]["thoughtSignature"], NO_SIGNATURE);
        assert!(parts[1].get("thoughtSignature").is_none());
    }

    #[test]
    fn a_text_signature_rides_on_the_text_part_even_when_empty() {
        let signed = Msg {
            extra: Some(json!({"thoughtSignature": "T"})),
            ..Msg::assistant(String::new(), Vec::new())
        };
        let out = contents(&[Msg::user("hi"), signed]);
        assert_eq!(
            out[1]["parts"],
            json!([{"text": "", "thoughtSignature": "T"}])
        );
        let bare = contents(&[Msg::user("hi"), Msg::assistant(String::new(), Vec::new())]);
        assert_eq!(bare.len(), 1, "nothing to send");
    }

    #[test]
    fn tools_are_function_declarations_with_json_schema() {
        let def = ToolDef {
            kind: "function",
            function: FnDef {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object", "additionalProperties": false}),
            },
        };
        assert_eq!(
            tools(&[def]),
            json!([{"functionDeclarations": [{"name": "read", "description": "Read",
                "parametersJsonSchema": {"type": "object", "additionalProperties": false}}]}])
        );
    }
}
