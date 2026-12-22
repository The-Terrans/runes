//! OpenAI-compatible chat completions: OpenAI itself, and any server that speaks the same
//! format (Ollama, OpenRouter, llama.cpp).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    clip, each_data, Function, Msg, Reply, Role, StreamDelta, ThinkingLevel, ToolCall, ToolDef,
    Usage,
};
use crate::config::{Config, OPENAI_URL};
use crate::models::Thinking;

/// One message in the request. Only the fields this API knows: runes' own (`provider`,
/// `model`, `extra`) are never sent.
#[derive(Serialize)]
struct WireMsg<'a> {
    role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<WireCall<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

#[derive(Serialize)]
struct WireCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    function: &'a Function,
}

fn wire(msgs: &[Msg]) -> Vec<WireMsg<'_>> {
    msgs.iter()
        .map(|m| WireMsg {
            role: m.role,
            content: m.content.as_deref(),
            tool_calls: m.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .map(|c| WireCall {
                        id: &c.id,
                        kind: &c.kind,
                        function: &c.function,
                    })
                    .collect()
            }),
            tool_call_id: m.tool_call_id.as_deref(),
        })
        .collect()
}

/// Open one streamed completion, passing each text delta to `on_text` as it arrives.
pub async fn stream_chat(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    thinking: ThinkingLevel,
    on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send),
) -> Result<Reply> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;

    let mut body = json!({
        "model": cfg.model,
        "messages": wire(msgs),
        "stream": true,
    });
    if !tools.is_empty() {
        body["tools"] = serde_json::to_value(tools)?;
    }
    if !matches!(thinking, ThinkingLevel::Default | ThinkingLevel::Off)
        && cfg.models.get().await.thinking != Some(Thinking::None)
    {
        body["reasoning_effort"] = json!(thinking.as_str());
    }
    // OpenAI caches on its own; `"cache": "long"` only asks it to keep the cache longer.
    // Other OpenAI-compatible servers may reject the field.
    if cfg.cache_long && cfg.base_url.trim_end_matches('/') == OPENAI_URL {
        body["prompt_cache_retention"] = json!("24h");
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
    each_data(resp, |data| {
        apply_data(data, &mut acc, on_delta).with_context(|| format!("bad stream frame: {data}"))
    })
    .await?;

    let text = acc.text.trim_end().to_string();
    let usage = acc.usage;
    let cut_off = acc
        .cut_off
        .then(|| "the reply was cut off at the model's output limit".to_string());
    let calls = if cut_off.is_some() {
        Vec::new() // the last call's arguments may be cut short too
    } else {
        acc.into_calls()
    };
    if text.is_empty() && calls.is_empty() && cut_off.is_none() {
        bail!("provider returned an empty response");
    }
    Ok(Reply {
        text,
        calls,
        usage,
        extra: None,
        notices: Vec::new(),
        cut_off,
    })
}

#[derive(Default)]
pub struct Accum {
    pub text: String,
    /// `finish_reason` was `length`.
    pub cut_off: bool,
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
                extra: None,
            })
            .collect()
    }
}

/// Apply one SSE `data:` payload. Returns true on the `[DONE]` sentinel.
pub fn apply_data(
    data: &str,
    acc: &mut Accum,
    on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send),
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
        if choice.finish_reason.as_deref() == Some("length") {
            acc.cut_off = true;
        }
        let delta = choice.delta;
        if let Some(thinking) = delta
            .reasoning_content
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| delta.reasoning.as_deref().filter(|s| !s.is_empty()))
        {
            on_delta(StreamDelta::Thinking(thinking));
        }
        if let Some(text) = delta.content {
            if !text.is_empty() {
                on_delta(StreamDelta::Text(&text));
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
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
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

    fn noop() -> impl FnMut(StreamDelta<'_>) {
        |_| {}
    }

    #[test]
    fn only_fields_the_api_knows_are_sent() {
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: Function {
                name: "read".into(),
                arguments: "{}".into(),
            },
            extra: Some(json!({"sig": "x"})),
        };
        let reply = Msg {
            provider: Some("openai".into()),
            model: Some("gpt-4o-mini".into()),
            extra: Some(json!({"sig": "y"})),
            ..Msg::assistant(String::new(), vec![call])
        };
        let msgs = [Msg::user("go"), reply, Msg::tool("c1", "done")];
        assert_eq!(
            serde_json::to_value(wire(&msgs)).unwrap(),
            json!([
                {"role": "user", "content": "go"},
                {"role": "assistant", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}
                ]},
                {"role": "tool", "content": "done", "tool_call_id": "c1"}
            ])
        );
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
    fn a_length_finish_marks_the_reply_cut_off() {
        let mut acc = Accum::default();
        let mut f = noop();
        apply_data(
            r#"{"choices":[{"delta":{"content":"par"},"finish_reason":"length"}]}"#,
            &mut acc,
            &mut f,
        )
        .unwrap();
        assert!(acc.cut_off);
    }

    #[test]
    fn non_json_keepalive_is_ignored() {
        let mut acc = Accum::default();
        let mut f = noop();
        assert!(!apply_data(": ping", &mut acc, &mut f).unwrap());
    }
}
