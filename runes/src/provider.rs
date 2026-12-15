use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;

// ---------------------------------------------------------------- transcript

pub use runes_protocol::{Function, Msg, Role, ToolCall};

// --------------------------------------------------------------- tool schema

#[derive(Serialize, Clone)]
pub struct ToolDef {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FnDef,
}

#[derive(Serialize, Clone)]
pub struct FnDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

// -------------------------------------------------------------------- usage

/// The provider's token count for one request: what it read, and what it wrote.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

impl Usage {
    /// The size of the conversation up to and including the reply.
    pub fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// One finished model reply.
pub struct Reply {
    pub text: String,
    pub calls: Vec<ToolCall>,
    /// `None` when the provider sent no count.
    pub usage: Option<Usage>,
}

// ------------------------------------------------------------------- runner

/// Open one streamed completion, passing each text delta to `on_text` as it arrives.
/// Returns the assistant's text, any tool calls it requested, and the token count.
pub async fn stream_chat(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    on_text: &mut (dyn FnMut(&str) + Send),
) -> Result<Reply> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;

    let mut body = json!({
        "model": cfg.model,
        "messages": msgs,
        "stream": true,
    });
    if !tools.is_empty() {
        body["tools"] = serde_json::to_value(tools)?;
    }

    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let send = |body: &Value| {
        let mut req = client.post(&url).json(body);
        if !cfg.api_key.is_empty() {
            req = req.bearer_auth(&cfg.api_key);
        }
        req.send()
    };

    let ask_usage = !cfg.no_stream_options.load(Ordering::Relaxed);
    if ask_usage {
        body["stream_options"] = json!({"include_usage": true});
    }
    let mut resp = send(&body).await.with_context(|| format!("POST {url}"))?;

    // A server that doesn't know `stream_options` gets one retry without it, and
    // never sees it again this run.
    let status = resp.status();
    if ask_usage && matches!(status.as_u16(), 400 | 422) {
        let text = resp.text().await.unwrap_or_default();
        if !text.contains("stream_options") {
            bail!("provider returned {status}: {}", clip(&text));
        }
        cfg.no_stream_options.store(true, Ordering::Relaxed);
        if let Some(obj) = body.as_object_mut() {
            obj.remove("stream_options");
        }
        resp = send(&body).await.with_context(|| format!("POST {url}"))?;
    }

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("provider returned {status}: {}", clip(&text));
    }

    let mut acc = Accum::default();
    let mut buf = String::new();
    let mut stream = resp.bytes_stream();

    'outer: while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading provider stream")?;
        buf.push_str(&String::from_utf8_lossy(&chunk));

        for frame in split_frames(&mut buf) {
            for line in frame.lines() {
                let line = line.trim_end_matches('\r');
                let Some(data) = line.strip_prefix("data:") else {
                    continue; // comments, event:, id:
                };
                let done = apply_data(data.trim(), &mut acc, on_text)
                    .with_context(|| format!("bad stream frame: {data}"))?;
                if done {
                    break 'outer;
                }
            }
        }
    }

    let text = acc.text.trim_end().to_string();
    let usage = acc.usage;
    let calls = acc.into_calls();
    if text.is_empty() && calls.is_empty() {
        bail!("provider returned an empty response");
    }
    Ok(Reply { text, calls, usage })
}

fn clip(text: &str) -> String {
    text.chars().take(600).collect()
}

/// Pull complete `\n\n`-terminated frames out of the buffer, keeping the rest.
pub fn split_frames(buf: &mut String) -> Vec<String> {
    let mut frames = Vec::new();
    while let Some(pos) = buf.find("\n\n") {
        let frame: String = buf.drain(..pos + 2).collect();
        frames.push(frame);
    }
    frames
}

#[derive(Default)]
pub struct Accum {
    pub text: String,
    pub calls: BTreeMap<usize, Partial>,
    pub usage: Option<Usage>,
}

#[derive(Default)]
pub struct Partial {
    pub id: String,
    pub name: String,
    pub args: String,
}

impl Accum {
    pub fn into_calls(self) -> Vec<ToolCall> {
        self.calls
            .into_values()
            .filter(|p| !p.name.is_empty())
            .map(|p| ToolCall {
                id: if p.id.is_empty() {
                    format!("call_{}", p.name)
                } else {
                    p.id
                },
                kind: "function".into(),
                function: Function {
                    name: p.name,
                    arguments: if p.args.is_empty() {
                        "{}".into()
                    } else {
                        p.args
                    },
                },
            })
            .collect()
    }
}

/// Apply one SSE `data:` payload. Returns true on the `[DONE]` sentinel.
pub fn apply_data(
    data: &str,
    acc: &mut Accum,
    on_text: &mut (dyn FnMut(&str) + Send),
) -> Result<bool> {
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }
    let Ok(chunk) = serde_json::from_str::<Chunk>(data) else {
        // Providers sometimes send non-JSON keepalives; ignore rather than die.
        return Ok(false);
    };

    if chunk.usage.is_some() {
        acc.usage = chunk.usage;
    }
    for choice in chunk.choices {
        let delta = choice.delta;
        if let Some(text) = delta.content {
            if !text.is_empty() {
                on_text(&text);
                acc.text.push_str(&text);
            }
        }
        for tc in delta.tool_calls.unwrap_or_default() {
            let slot = acc.calls.entry(tc.index).or_default();
            if let Some(id) = tc.id.filter(|s| !s.is_empty()) {
                slot.id = id;
            }
            if let Some(f) = tc.function {
                if let Some(name) = f.name.filter(|s| !s.is_empty()) {
                    slot.name = name;
                }
                if let Some(args) = f.arguments {
                    slot.args.push_str(&args);
                }
            }
        }
    }
    Ok(false)
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    /// Sent once, in the last chunk, when asked for with `stream_options`.
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
}

#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<TCallDelta>>,
}

#[derive(Deserialize)]
struct TCallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FnDelta>,
}

#[derive(Deserialize)]
struct FnDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop() -> impl FnMut(&str) {
        |_| {}
    }

    #[test]
    fn frames_survive_chunk_boundaries() {
        let mut buf = String::from("data: {\"a\":1}\n\ndata: {\"b");
        assert_eq!(split_frames(&mut buf), vec!["data: {\"a\":1}\n\n"]);
        assert_eq!(buf, "data: {\"b");
        buf.push_str(":2}\n\n");
        assert_eq!(split_frames(&mut buf), vec!["data: {\"b:2}\n\n"]);
        assert!(buf.is_empty());
    }

    #[test]
    fn text_deltas_accumulate() {
        let mut acc = Accum::default();
        let mut f = noop();
        apply_data(
            r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        apply_data(
            r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        assert_eq!(acc.text, "Hello");
        assert!(apply_data("[DONE]", &mut acc, &mut f).unwrap());
        assert!(!apply_data(r#"{"choices":[]}"#, &mut acc, &mut f).unwrap());
    }

    #[test]
    fn usage_comes_from_the_last_chunk() {
        let mut acc = Accum::default();
        let mut f = noop();
        apply_data(
            r#"{"choices":[{"delta":{"content":"hi"}}],"usage":null}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        assert_eq!(acc.usage, None);
        apply_data(
            r#"{"choices":[],"usage":{"prompt_tokens":812100,"completion_tokens":300,"total_tokens":812400}}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        let usage = acc.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 812_100);
        assert_eq!(usage.total(), 812_400);
    }

    #[test]
    fn tool_calls_assemble_from_fragments() {
        let mut acc = Accum::default();
        let mut f = noop();
        apply_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","function":{"name":"read","arguments":"{\"pa"}}]}}]}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        apply_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]}}]}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        let calls = acc.into_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_9");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(calls[0].function.arguments, r#"{"path":"a"}"#);
    }

    #[test]
    fn non_json_keepalive_is_ignored() {
        let mut acc = Accum::default();
        let mut f = noop();
        assert!(!apply_data(": ping", &mut acc, &mut f).unwrap());
    }
}
