use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;

// ---------------------------------------------------------------- transcript

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Msg {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Msg {
    pub fn system(s: impl Into<String>) -> Self {
        Self::text(Role::System, s)
    }
    pub fn user(s: impl Into<String>) -> Self {
        Self::text(Role::User, s)
    }
    pub fn text(role: Role, s: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(s.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }
    pub fn tool(call_id: impl Into<String>, s: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(s.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
        }
    }

    /// Rough token estimate: 4 bytes per token. Good enough for a context guard.
    pub fn approx_tokens(&self) -> usize {
        let body = self.content.as_deref().unwrap_or("").len();
        let calls = self
            .tool_calls
            .as_ref()
            .map(|c| {
                c.iter()
                    .map(|c| c.function.name.len() + c.function.arguments.len())
                    .sum::<usize>()
            })
            .unwrap_or(0);
        (body + calls) / 4 + 4
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}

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

// -------------------------------------------------------------------- events

#[derive(Debug)]
pub enum Ev {
    Text(String),
    ToolStart { name: String, args: String },
    ToolEnd { name: String, ok: bool, summary: String },
}

impl Ev {
    pub fn tool_end(name: &str, result: &Result<String>) -> Self {
        match result {
            Ok(s) => Ev::ToolEnd {
                name: name.into(),
                ok: true,
                summary: s.lines().next().unwrap_or("ok").chars().take(110).collect(),
            },
            Err(e) => Ev::ToolEnd {
                name: name.into(),
                ok: false,
                summary: format!("{e:#}").chars().take(110).collect(),
            },
        }
    }
}

// ------------------------------------------------------------------- runner

/// Open one streamed completion, forwarding deltas as they arrive.
/// Returns the assistant's text and any tool calls it requested.
pub async fn stream_chat(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    on: &mut dyn FnMut(Ev),
) -> Result<(String, Vec<ToolCall>)> {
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
    let mut req = client.post(&url).json(&body);
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }

    let resp = req.send().await.with_context(|| format!("POST {url}"))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!(
            "provider returned {status}: {}",
            text.chars().take(600).collect::<String>()
        );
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
                let done = apply_data(data.trim(), &mut acc, on)
                    .with_context(|| format!("bad stream frame: {data}"))?;
                if done {
                    break 'outer;
                }
            }
        }
    }

    let text = acc.text.trim_end().to_string();
    let calls = acc.into_calls();
    if text.is_empty() && calls.is_empty() {
        bail!("provider returned an empty response");
    }
    Ok((text, calls))
}

/// Pull complete `\n\n`-terminated frames out of the buffer, keeping the rest.
pub fn split_frames(buf: &mut String) -> Vec<String> {
    let mut frames = Vec::new();
    loop {
        let Some(pos) = buf.find("\n\n") else { break };
        let frame: String = buf.drain(..pos + 2).collect();
        frames.push(frame);
    }
    frames
}

#[derive(Default)]
pub struct Accum {
    pub text: String,
    pub calls: BTreeMap<usize, Partial>,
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
pub fn apply_data(data: &str, acc: &mut Accum, on: &mut dyn FnMut(Ev)) -> Result<bool> {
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

    for choice in chunk.choices {
        let delta = choice.delta;
        if let Some(text) = delta.content {
            if !text.is_empty() {
                on(Ev::Text(text.clone()));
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

    fn noop() -> impl FnMut(Ev) {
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
        apply_data(r#"{"choices":[{"delta":{"content":"Hel"}}]}"#, &mut acc, &mut f).unwrap();
        apply_data(r#"{"choices":[{"delta":{"content":"lo"}}]}"#, &mut acc, &mut f).unwrap();
        assert_eq!(acc.text, "Hello");
        assert!(apply_data("[DONE]", &mut acc, &mut f).unwrap());
        assert!(!apply_data(r#"{"choices":[]}"#, &mut acc, &mut f).unwrap());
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
