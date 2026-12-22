//! Read the Messages API's streamed events into one reply.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::provider::{Function, Reply, StreamDelta, ToolCall, Usage};

enum Block {
    Text,
    Thinking {
        thinking: String,
        signature: String,
    },
    Redacted {
        data: String,
    },
    Tool {
        id: String,
        name: String,
        json: String,
    },
}

#[derive(Default)]
pub struct Accum {
    text: String,
    blocks: BTreeMap<u64, Block>,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
    saw_usage: bool,
    stop: Option<String>,
}

impl Accum {
    /// Apply one event's `data`. Returns true at `message_stop`. Event names aren't
    /// needed: every payload carries its `type`.
    pub fn apply(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send),
    ) -> Result<bool> {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(false); // keepalives and the like
        };
        match v["type"].as_str().unwrap_or_default() {
            "message_start" => self.usage(&v["message"]["usage"]),
            "content_block_start" => self.start(&v),
            "content_block_delta" => self.delta(&v, on_delta),
            "message_delta" => {
                if let Some(stop) = v["delta"]["stop_reason"].as_str() {
                    self.stop = Some(stop.into());
                }
                self.usage(&v["usage"]);
            }
            "message_stop" => return Ok(true),
            "error" => bail!(
                "provider error: {}",
                v["error"]["message"].as_str().unwrap_or("unknown")
            ),
            _ => {} // ping, content_block_stop
        }
        Ok(false)
    }

    /// Counts arrive in `message_start` and again, updated, in `message_delta`.
    fn usage(&mut self, u: &Value) {
        let mut set = |field: &mut u64, key: &str| {
            if let Some(n) = u[key].as_u64() {
                *field = n;
                self.saw_usage = true;
            }
        };
        set(&mut self.input, "input_tokens");
        set(&mut self.cache_read, "cache_read_input_tokens");
        set(&mut self.cache_write, "cache_creation_input_tokens");
        set(&mut self.output, "output_tokens");
    }

    fn start(&mut self, v: &Value) {
        let Some(index) = v["index"].as_u64() else {
            return;
        };
        let b = &v["content_block"];
        let s = |key: &str| b[key].as_str().unwrap_or_default().to_string();
        let block = match b["type"].as_str().unwrap_or_default() {
            "thinking" => Block::Thinking {
                thinking: s("thinking"),
                signature: s("signature"),
            },
            "redacted_thinking" => Block::Redacted { data: s("data") },
            "tool_use" => Block::Tool {
                id: s("id"),
                name: s("name"),
                json: String::new(),
            },
            _ => Block::Text,
        };
        self.blocks.insert(index, block);
    }

    fn delta(&mut self, v: &Value, on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send)) {
        let d = &v["delta"];
        let s = |key: &str| d[key].as_str().unwrap_or_default();
        let block = v["index"].as_u64().and_then(|i| self.blocks.get_mut(&i));
        match (d["type"].as_str().unwrap_or_default(), block) {
            ("text_delta", _) => {
                let t = s("text");
                if !t.is_empty() {
                    on_delta(StreamDelta::Text(t));
                    self.text.push_str(t);
                }
            }
            ("thinking_delta", Some(Block::Thinking { thinking, .. })) => {
                let t = s("thinking");
                if !t.is_empty() {
                    on_delta(StreamDelta::Thinking(t));
                    thinking.push_str(t);
                }
            }
            ("signature_delta", Some(Block::Thinking { signature, .. })) => {
                signature.push_str(s("signature"))
            }
            ("input_json_delta", Some(Block::Tool { json, .. })) => {
                json.push_str(s("partial_json"))
            }
            _ => {}
        }
    }

    pub fn finish(self) -> Result<Reply> {
        let cut_off = match self.stop.as_deref() {
            Some("max_tokens") => Some("the reply was cut off at the model's output limit"),
            Some("model_context_window_exceeded") => {
                Some("the reply was cut off: the context window is full")
            }
            _ => None,
        };
        let mut thinking = Vec::new();
        let mut calls = Vec::new();
        for block in self.blocks.into_values() {
            match block {
                Block::Text => {}
                Block::Thinking {
                    thinking: t,
                    signature,
                } => thinking
                    .push(json!({"type": "thinking", "thinking": t, "signature": signature})),
                Block::Redacted { data } => {
                    thinking.push(json!({"type": "redacted_thinking", "data": data}))
                }
                Block::Tool { id, name, json } => calls.push(ToolCall {
                    id,
                    kind: "function".into(),
                    function: Function {
                        name,
                        arguments: if json.is_empty() { "{}".into() } else { json },
                    },
                    extra: None,
                }),
            }
        }
        let text = self.text.trim_end().to_string();
        if text.is_empty() && calls.is_empty() && cut_off.is_none() {
            bail!("provider returned an empty response");
        }
        Ok(Reply {
            text,
            calls,
            usage: self.saw_usage.then_some(Usage {
                // Cached input is still input: compaction needs the whole size.
                prompt_tokens: self.input + self.cache_read + self.cache_write,
                completion_tokens: self.output,
            }),
            extra: (!thinking.is_empty()).then(|| json!({"thinking": thinking})),
            notices: Vec::new(),
            cut_off: cut_off.map(String::from),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(events: &[Value]) -> (Result<Reply>, String) {
        let mut acc = Accum::default();
        let mut shown = String::new();
        let mut on_delta = |d: StreamDelta<'_>| {
            if let StreamDelta::Text(t) = d {
                shown.push_str(t);
            }
        };
        for e in events {
            if acc.apply(&e.to_string(), &mut on_delta).unwrap() {
                break;
            }
        }
        (acc.finish(), shown)
    }

    fn start(index: u64, block: Value) -> Value {
        json!({"type": "content_block_start", "index": index, "content_block": block})
    }

    fn delta(index: u64, d: Value) -> Value {
        json!({"type": "content_block_delta", "index": index, "delta": d})
    }

    #[test]
    fn thinking_text_and_a_tool_call_become_one_reply() {
        let (reply, shown) = run(&[
            json!({"type": "message_start", "message": {"usage": {
                "input_tokens": 10, "cache_read_input_tokens": 900,
                "cache_creation_input_tokens": 90, "output_tokens": 1}}}),
            start(0, json!({"type": "thinking", "thinking": ""})),
            delta(0, json!({"type": "thinking_delta", "thinking": "hmm"})),
            delta(0, json!({"type": "signature_delta", "signature": "SIG"})),
            start(1, json!({"type": "text", "text": ""})),
            delta(1, json!({"type": "text_delta", "text": "Reading"})),
            delta(1, json!({"type": "text_delta", "text": " it."})),
            start(
                2,
                json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
            ),
            delta(
                2,
                json!({"type": "input_json_delta", "partial_json": "{\"path\":"}),
            ),
            delta(
                2,
                json!({"type": "input_json_delta", "partial_json": "\"a\"}"}),
            ),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                   "usage": {"output_tokens": 42}}),
            json!({"type": "message_stop"}),
        ]);
        let reply = reply.unwrap();
        assert_eq!(shown, "Reading it.");
        assert_eq!(reply.text, "Reading it.");
        assert_eq!(reply.calls[0].id, "toolu_1");
        assert_eq!(reply.calls[0].function.arguments, r#"{"path":"a"}"#);
        assert_eq!(
            reply.extra,
            Some(
                json!({"thinking": [{"type": "thinking", "thinking": "hmm", "signature": "SIG"}]})
            )
        );
        let usage = reply.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (1000, 42));
        assert_eq!(reply.cut_off, None);
    }

    #[test]
    fn redacted_thinking_is_kept_and_a_call_without_input_gets_an_empty_object() {
        let (reply, _) = run(&[
            start(0, json!({"type": "redacted_thinking", "data": "ENC"})),
            start(1, json!({"type": "tool_use", "id": "t", "name": "ls"})),
            json!({"type": "message_stop"}),
        ]);
        let reply = reply.unwrap();
        assert_eq!(reply.extra.unwrap()["thinking"][0]["data"], "ENC");
        assert_eq!(reply.calls[0].function.arguments, "{}");
        assert_eq!(reply.usage, None);
    }

    #[test]
    fn hitting_a_limit_is_reported_even_with_nothing_written() {
        for (stop, want) in [
            ("max_tokens", "output limit"),
            ("model_context_window_exceeded", "context window is full"),
        ] {
            let (reply, _) = run(&[
                start(0, json!({"type": "thinking", "thinking": ""})),
                json!({"type": "message_delta", "delta": {"stop_reason": stop}}),
            ]);
            assert!(reply.unwrap().cut_off.unwrap().contains(want), "{stop}");
        }
    }

    #[test]
    fn stream_errors_and_empty_replies_fail_the_request() {
        let mut acc = Accum::default();
        let err = acc
            .apply(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(err.to_string(), "provider error: Overloaded");
        let (reply, _) = run(&[json!({"type": "message_stop"})]);
        assert!(reply.is_err());
    }
}
