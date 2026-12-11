//! The `initialize` reply: which events an extension wants, and what it adds.

use std::collections::HashSet;

use serde_json::Value;

/// What the extension asked for in its `initialize` reply.
#[derive(Default)]
pub struct Spec {
    pub events: HashSet<String>,
    pub block_on_timeout: HashSet<String>,
    pub commands: Vec<Value>,
    pub tools: Vec<Value>,
}

const EVENTS: &[&str] = &[
    "session_start",
    "session_end",
    "turn_start",
    "turn_end",
    "tool_call",
    "tool_result",
    "ui_prompt",
    "text",
    "tool_start",
    "tool_end",
    "notice",
    "error",
];

impl Spec {
    /// Check an `initialize` reply. Unknown event names are returned as warnings.
    pub fn parse(reply: &Value) -> Result<(Spec, Vec<String>), String> {
        match reply.get("protocol").and_then(Value::as_u64) {
            Some(1) => {}
            other => {
                return Err(format!(
                    "initialize reply has protocol {}, runes speaks 1",
                    other.map_or("missing".to_string(), |p| p.to_string())
                ))
            }
        }
        let strings = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut warnings = Vec::new();
        let mut events = HashSet::new();
        for e in strings(reply.get("events")) {
            if EVENTS.contains(&e.as_str()) {
                events.insert(e);
            } else {
                warnings.push(format!("unknown event {e:?} ignored"));
            }
        }
        let block_on_timeout = reply
            .get("on_timeout")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| v.as_str() == Some("block"))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        let list = |k: &str| {
            reply
                .get(k)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        Ok((
            Spec {
                events,
                block_on_timeout,
                commands: list("commands"),
                tools: list("tools"),
            },
            warnings,
        ))
    }
}
