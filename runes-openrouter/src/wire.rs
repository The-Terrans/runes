//! Translate one runes request and accumulate OpenRouter Chat Completions deltas.

use std::collections::BTreeMap;

use runes_protocol::{
    provider::{Completion, Request, Usage},
    Function, Role, ToolCall,
};
use serde_json::{json, Value};

use crate::Result;

const INVALID: &str = "Invalid OpenRouter stream";

pub fn body(request: Request) -> Value {
    let mut messages = Vec::new();
    for message in request.messages {
        let mut wire = json!({"role":message.role});
        if let Some(content) = message.content {
            wire["content"] = json!(content);
        }
        if let Some(id) = message.tool_call_id {
            wire["tool_call_id"] = json!(id);
        }
        if let Some(calls) = message.tool_calls {
            wire["tool_calls"] = Value::Array(
                calls
                    .into_iter()
                    .map(|c| json!({"type":"function","id":c.id,"function":c.function}))
                    .collect(),
            );
        }
        if message.role == Role::Assistant
            && message.provider.as_deref() == Some("openrouter")
            && message.model.as_deref() == Some(&request.model)
        {
            if let Some(mut extra) = message.extra {
                if extra["reasoning_details"].is_array() {
                    wire["reasoning_details"] = extra["reasoning_details"].take();
                }
            }
        }
        messages.push(wire);
    }
    let mut body = json!({"model":request.model, "messages":messages, "stream":true,
        "stream_options":{"include_usage":true}});
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(request.tools);
    }
    body
}

#[derive(Default)]
struct Partial {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
pub struct Reply {
    calls: BTreeMap<u64, Partial>,
    details: Vec<Value>,
    usage: Option<Usage>,
    has_text: bool,
    finish: Option<String>,
}

pub enum Update<'a> {
    Text(&'a str),
    Progress,
}

impl Reply {
    pub fn apply(&mut self, mut chunk: Value, send: &mut impl FnMut(Update)) -> Result<()> {
        if !chunk["error"].is_null() {
            return Err("OpenRouter reported a stream error");
        }
        let has_usage = !chunk["usage"].is_null();
        let usage = &chunk["usage"];
        if let (Some(prompt_tokens), Some(completion_tokens)) = (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) {
            self.usage = Some(Usage {
                prompt_tokens,
                completion_tokens,
            });
        }
        let Some(choices) = chunk.get_mut("choices").and_then(Value::as_array_mut) else {
            return if has_usage { Ok(()) } else { Err(INVALID) };
        };
        let Some(choice) = choices.first_mut() else {
            return Ok(());
        }; // Usage-only tail.
        if !choice.is_object() || !choice["error"].is_null() {
            return Err(INVALID);
        }
        if self.finish.is_some() {
            return if trailing_after_finish(choice, self.finish.as_deref()) {
                Ok(())
            } else {
                Err(INVALID)
            };
        }
        let delta = &mut choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            self.has_text = true;
            send(Update::Text(text));
        }
        if delta["reasoning"].as_str().is_some_and(|s| !s.is_empty()) {
            send(Update::Progress);
        }
        if let Some(details) = delta
            .get_mut("reasoning_details")
            .and_then(Value::as_array_mut)
        {
            if !details.is_empty() {
                self.details.append(details);
                send(Update::Progress);
            }
        }
        if !delta["tool_calls"].is_null() {
            for call in delta["tool_calls"].as_array().ok_or(INVALID)? {
                let index = call["index"].as_u64().ok_or(INVALID)?;
                let part = self.calls.entry(index).or_default();
                if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty()) {
                    if !part.id.is_empty() && part.id != id {
                        return Err(INVALID);
                    }
                    part.id = id.into();
                }
                let function = &call["function"];
                let name = function["name"].as_str().unwrap_or_default();
                let args = function["arguments"].as_str().unwrap_or_default();
                part.name.push_str(name);
                part.args.push_str(args);
                if !name.is_empty() || !args.is_empty() {
                    send(Update::Progress);
                }
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str().filter(|s| !s.is_empty()) {
            self.finish = Some(reason.to_owned());
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Completion> {
        let mut result = Completion {
            usage: self.usage,
            ..Completion::default()
        };
        match self.finish.as_deref() {
            Some("length") => {
                result.cut_off = Some("OpenRouter reached the model's output limit".into());
                return Ok(result);
            }
            Some("content_filter") => return Err("OpenRouter filtered this reply"),
            Some("stop" | "tool_calls") => {}
            _ => return Err("OpenRouter did not complete the reply"),
        }
        for part in self.calls.into_values() {
            if part.id.is_empty()
                || part.name.is_empty()
                || !serde_json::from_str::<Value>(&part.args).is_ok_and(|v| v.is_object())
            {
                return Err("Incomplete OpenRouter tool call");
            }
            result.calls.push(ToolCall {
                id: part.id,
                kind: "function".into(),
                function: Function {
                    name: part.name,
                    arguments: part.args,
                },
                extra: None,
            });
        }
        if result.calls.is_empty() && !self.has_text {
            return Err("OpenRouter returned an empty reply");
        }
        if !result.calls.is_empty() && !self.details.is_empty() {
            result.extra = Some(json!({"reasoning_details":self.details}));
        }
        Ok(result)
    }
}

/// Accept harmless empty fields on trailing chunks (such as OpenRouter usage tails)
/// while still rejecting late content, tool calls, or conflicting finish reasons.
fn trailing_after_finish(choice: &Value, finish: Option<&str>) -> bool {
    let same_or_empty_reason = match choice["finish_reason"].as_str().filter(|s| !s.is_empty()) {
        None => true,
        Some(reason) => Some(reason) == finish,
    };
    if !same_or_empty_reason {
        return false;
    }
    let delta = &choice["delta"];
    if delta.is_null() {
        return true;
    }
    let Some(obj) = delta.as_object() else {
        return false;
    };
    let empty_str = |v: &Value| v.is_null() || v.as_str().is_some_and(str::is_empty);
    let empty_arr = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
    empty_str(&delta["content"])
        && empty_str(&delta["reasoning"])
        && empty_str(&delta["refusal"])
        && empty_arr(&delta["reasoning_details"])
        && empty_arr(&delta["tool_calls"])
        && obj
            .get("role")
            .is_none_or(|v| v.is_null() || v.as_str().is_some())
}
