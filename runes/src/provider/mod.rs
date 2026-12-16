//! The model APIs runes talks to. Each provider translates the conversation into its own
//! request format and its streamed reply back into text and tool calls; everything else
//! (the agent loop, tools, events, the session log) is shared.

pub mod anthropic;
pub mod gemini;
mod openai;

use std::borrow::Cow;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, Kind};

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
/// Every provider reports `prompt_tokens` as everything it read, cached or not, so
/// compaction sees the same size whichever provider ran.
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
    /// Provider-only data for the message as a whole (see `Msg::extra`).
    pub extra: Option<Value>,
    /// Lines to show the user, such as an unknown output limit.
    pub notices: Vec<String>,
    /// Why the reply stopped short (output limit, full context window). Tool calls of a
    /// cut-off reply are dropped, since the last one may be incomplete.
    pub cut_off: Option<String>,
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
    let msgs = for_model(msgs, &cfg.provider, &cfg.model);
    match cfg.kind {
        Kind::OpenAi => openai::stream_chat(cfg, &msgs, tools, on_text).await,
        Kind::Anthropic => anthropic::stream_chat(cfg, &msgs, tools, on_text).await,
        Kind::Gemini => gemini::stream_chat(cfg, &msgs, tools, on_text).await,
    }
}

/// The conversation as `provider`/`model` may see it. Provider-only data (`extra`)
/// written by any other provider or model is dropped: only the writer can read it.
pub fn for_model<'a>(msgs: &'a [Msg], provider: &str, model: &str) -> Cow<'a, [Msg]> {
    let foreign =
        |m: &Msg| m.provider.as_deref() != Some(provider) || m.model.as_deref() != Some(model);
    let has_extra = |m: &Msg| {
        m.extra.is_some()
            || m.tool_calls
                .iter()
                .flatten()
                .any(|call| call.extra.is_some())
    };
    if !msgs.iter().any(|m| foreign(m) && has_extra(m)) {
        return Cow::Borrowed(msgs);
    }
    Cow::Owned(
        msgs.iter()
            .map(|m| {
                let mut m = m.clone();
                if foreign(&m) {
                    m.extra = None;
                    for call in m.tool_calls.iter_mut().flatten() {
                        call.extra = None;
                    }
                }
                m
            })
            .collect(),
    )
}

/// Pull complete `\n\n`-terminated server-sent-event frames out of the buffer,
/// keeping the rest.
pub fn split_frames(buf: &mut String) -> Vec<String> {
    let mut frames = Vec::new();
    while let Some(pos) = buf.find("\n\n") {
        let frame: String = buf.drain(..pos + 2).collect();
        frames.push(frame);
    }
    frames
}

/// Read a server-sent-event stream, passing each `data:` payload to `on_data` until it
/// returns true or the stream ends. Comments, `event:` and `id:` lines are skipped.
async fn each_data(
    resp: reqwest::Response,
    mut on_data: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    let mut buf = String::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading provider stream")?;
        buf.push_str(&String::from_utf8_lossy(&chunk));
        for frame in split_frames(&mut buf) {
            for line in frame.lines() {
                let Some(data) = line.trim_end_matches('\r').strip_prefix("data:") else {
                    continue;
                };
                if on_data(data.trim())? {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn clip(text: &str) -> String {
    text.chars().take(600).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn frames_survive_chunk_boundaries() {
        let mut buf = String::from("data: {\"a\":1}\n\ndata: {\"b");
        assert_eq!(split_frames(&mut buf), vec!["data: {\"a\":1}\n\n"]);
        assert_eq!(buf, "data: {\"b");
        buf.push_str(":2}\n\n");
        assert_eq!(split_frames(&mut buf), vec!["data: {\"b:2}\n\n"]);
        assert!(buf.is_empty());
    }

    fn signed(provider: &str, model: &str) -> Msg {
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: Function {
                name: "read".into(),
                arguments: "{}".into(),
            },
            extra: Some(json!({"thoughtSignature": "call-sig"})),
        };
        Msg {
            provider: Some(provider.into()),
            model: Some(model.into()),
            extra: Some(json!({"thoughtSignature": "text-sig"})),
            ..Msg::assistant("hi".into(), vec![call])
        }
    }

    fn extras(msgs: &[Msg]) -> Vec<bool> {
        msgs.iter()
            .flat_map(|m| {
                let calls = m.tool_calls.iter().flatten().map(|c| c.extra.is_some());
                std::iter::once(m.extra.is_some()).chain(calls)
            })
            .collect()
    }

    #[test]
    fn extra_goes_back_only_to_the_same_provider_and_model() {
        let msgs = vec![Msg::user("go"), signed("gemini", "gemini-3-pro")];

        let same = for_model(&msgs, "gemini", "gemini-3-pro");
        assert!(matches!(same, Cow::Borrowed(_)));
        assert_eq!(extras(&same), [false, true, true]);

        // Another model on the same provider, and another provider: both dropped.
        for (p, m) in [("gemini", "gemini-2.5-pro"), ("anthropic", "gemini-3-pro")] {
            let other = for_model(&msgs, p, m);
            assert_eq!(extras(&other), [false, false, false], "{p}/{m}");
            assert_eq!(other[1].content.as_deref(), Some("hi"));
            assert_eq!(other[1].tool_calls.as_ref().unwrap()[0].id, "c1");
        }
    }

    #[test]
    fn messages_without_extra_are_borrowed_as_they_are() {
        let msgs = vec![Msg::user("go"), Msg::assistant("hi".into(), Vec::new())];
        assert!(matches!(
            for_model(&msgs, "openai", "gpt-4o-mini"),
            Cow::Borrowed(_)
        ));
    }
}
