//! Read `streamGenerateContent`'s chunks into one reply.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::provider::{Function, Reply, StreamDelta, ToolCall, Usage};

/// Makes up ids for calls Gemini sends without one, unique within this run.
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct Accum {
    text: String,
    /// The signature on a text part: Gemini sends it on the last one, maybe empty.
    text_signature: Option<String>,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    finish: Option<String>,
}

impl Accum {
    /// Apply one chunk. Gemini ends the stream itself, so this never says "done".
    pub fn apply(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send),
    ) -> Result<bool> {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return Ok(false);
        };
        if let Some(e) = v.get("error") {
            bail!(
                "provider error: {}",
                e["message"].as_str().unwrap_or("unknown")
            );
        }
        if let Some(reason) = v["promptFeedback"]["blockReason"].as_str() {
            bail!("the provider blocked the prompt: {reason}");
        }
        let candidate = &v["candidates"][0];
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            self.part(part, on_delta);
        }
        if let Some(reason) = candidate["finishReason"].as_str() {
            self.finish = Some(reason.into());
        }
        let u = &v["usageMetadata"];
        if u.is_object() {
            let n = |k: &str| u[k].as_u64().unwrap_or(0);
            self.usage = Some(Usage {
                // `promptTokenCount` already includes cached tokens.
                prompt_tokens: n("promptTokenCount") + n("toolUsePromptTokenCount"),
                completion_tokens: n("candidatesTokenCount") + n("thoughtsTokenCount"),
            });
        }
        Ok(false)
    }

    fn part(&mut self, part: &Value, on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send)) {
        let sig = part["thoughtSignature"].as_str().filter(|s| !s.is_empty());
        if let Some(call) = part.get("functionCall") {
            let name = call["name"].as_str().unwrap_or_default().to_string();
            let id = match call["id"].as_str().filter(|s| !s.is_empty()) {
                Some(id) => id.to_string(),
                None => made_up_id(&name),
            };
            self.calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: Function {
                    name,
                    arguments: call
                        .get("args")
                        .filter(|a| a.is_object())
                        .map_or_else(|| "{}".into(), Value::to_string),
                },
                extra: sig.map(|s| json!({"thoughtSignature": s})),
            });
            return;
        }
        if let Some(s) = sig {
            self.text_signature = Some(s.into());
        }
        if part["thought"] == true {
            if let Some(t) = part["text"].as_str().filter(|t| !t.is_empty()) {
                on_delta(StreamDelta::Thinking(t));
            }
            return;
        }
        if let Some(t) = part["text"].as_str().filter(|t| !t.is_empty()) {
            on_delta(StreamDelta::Text(t));
            self.text.push_str(t);
        }
    }

    pub fn finish(self) -> Result<Reply> {
        let cut_off = (self.finish.as_deref() == Some("MAX_TOKENS"))
            .then(|| "the reply was cut off at the model's output limit".to_string());
        let text = self.text.trim_end().to_string();
        if text.is_empty() && self.calls.is_empty() && cut_off.is_none() {
            match self.finish {
                Some(reason) if reason != "STOP" => {
                    bail!("provider returned no reply (finish reason {reason})")
                }
                _ => bail!("provider returned an empty response"),
            }
        }
        Ok(Reply {
            text,
            calls: self.calls,
            usage: self.usage,
            extra: self.text_signature.map(|s| json!({"thoughtSignature": s})),
            notices: Vec::new(),
            cut_off,
        })
    }
}

/// `<name>_<time>_<n>`: unique within a run, and across runs of one session.
fn made_up_id(name: &str) -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("{name}_{ms}_{n}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[Value]) -> (Result<Reply>, String) {
        let mut acc = Accum::default();
        let mut shown = String::new();
        for c in chunks {
            acc.apply(&c.to_string(), &mut |d: StreamDelta<'_>| {
                if let StreamDelta::Text(t) = d {
                    shown.push_str(t);
                }
            })
            .unwrap();
        }
        (acc.finish(), shown)
    }

    fn parts(parts: Value) -> Value {
        json!({"candidates": [{"content": {"role": "model", "parts": parts}}]})
    }

    #[test]
    fn text_streams_and_the_last_signature_is_kept() {
        let (reply, shown) = run(&[
            parts(json!([{"text": "Hel"}])),
            parts(json!([{"text": "lo"}])),
            json!({"candidates": [{"content": {"parts": [{"text": "", "thoughtSignature": "T"}]},
                                   "finishReason": "STOP"}],
                   "usageMetadata": {"promptTokenCount": 100, "cachedContentTokenCount": 80,
                                     "candidatesTokenCount": 5, "thoughtsTokenCount": 20}}),
        ]);
        let reply = reply.unwrap();
        assert_eq!(shown, "Hello");
        assert_eq!(reply.text, "Hello");
        assert_eq!(reply.extra, Some(json!({"thoughtSignature": "T"})));
        let u = reply.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (100, 25));
    }

    #[test]
    fn calls_keep_their_own_signature_and_get_an_id_if_missing() {
        let (reply, _) = run(&[parts(json!([
            {"functionCall": {"name": "read", "args": {"path": "a"}, "id": "fc1"},
             "thoughtSignature": "S1"},
            {"functionCall": {"name": "ls"}}
        ]))]);
        let calls = reply.unwrap().calls;
        assert_eq!(calls[0].id, "fc1");
        assert_eq!(calls[0].function.arguments, r#"{"path":"a"}"#);
        assert_eq!(calls[0].extra, Some(json!({"thoughtSignature": "S1"})));
        assert!(calls[1].id.starts_with("ls_"), "{}", calls[1].id);
        assert_eq!(calls[1].function.arguments, "{}");
        assert_eq!(calls[1].extra, None);
    }

    #[test]
    fn thought_parts_are_not_shown() {
        let (reply, shown) = run(&[parts(json!([
            {"text": "planning...", "thought": true},
            {"text": "Answer"}
        ]))]);
        assert_eq!(shown, "Answer");
        assert_eq!(reply.unwrap().text, "Answer");
    }

    #[test]
    fn limits_blocks_and_errors() {
        let (cut, _) = run(&[json!({"candidates": [{"finishReason": "MAX_TOKENS"}]})]);
        assert!(cut.unwrap().cut_off.is_some());

        let (safety, _) = run(&[json!({"candidates": [{"finishReason": "SAFETY"}]})]);
        assert_eq!(
            safety.err().unwrap().to_string(),
            "provider returned no reply (finish reason SAFETY)"
        );

        let mut acc = Accum::default();
        let blocked = json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}});
        assert!(acc.apply(&blocked.to_string(), &mut |_| {}).is_err());
        let err = json!({"error": {"code": 429, "message": "Resource exhausted"}});
        assert_eq!(
            acc.apply(&err.to_string(), &mut |_| {})
                .unwrap_err()
                .to_string(),
            "provider error: Resource exhausted"
        );
    }
}
