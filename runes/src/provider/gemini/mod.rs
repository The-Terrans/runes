//! The Gemini API's `streamGenerateContent`. Gemini thinks by default and defaults to
//! each model's full output limit, so runes sends neither setting.

mod stream;
mod wire;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::{clip, each_data, Msg, Reply, StreamDelta, ThinkingLevel, ToolDef};
use crate::config::Config;
use crate::models::Thinking;

pub fn auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    req.header("x-goog-api-key", api_key)
}

pub async fn stream_chat(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    thinking: ThinkingLevel,
    on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send),
) -> Result<Reply> {
    let level = if thinking == ThinkingLevel::Default
        || cfg.models.get().await.thinking == Some(Thinking::None)
    {
        ThinkingLevel::Default
    } else {
        thinking
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;
    let url = format!(
        "{}/models/{}:streamGenerateContent?alt=sse",
        cfg.base_url.trim_end_matches('/'),
        cfg.model
    );
    let resp = auth(client.post(&url), &cfg.api_key)
        .json(&request(msgs, tools, level))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("provider returned {status}: {}", clip(&text));
    }

    let mut acc = stream::Accum::default();
    each_data(resp, |data| acc.apply(data, on_delta)).await?;
    let mut reply = acc.finish()?;
    if reply.cut_off.is_some() {
        reply.calls.clear(); // the last one may be incomplete
    }
    Ok(reply)
}

fn request(msgs: &[Msg], tools: &[ToolDef], thinking: ThinkingLevel) -> Value {
    let mut body = json!({"contents": wire::contents(msgs)});
    if let Some(system) = wire::system(msgs) {
        body["systemInstruction"] = system;
    }
    if !tools.is_empty() {
        body["tools"] = wire::tools(tools);
    }
    let budget = match thinking {
        ThinkingLevel::Default => None,
        ThinkingLevel::Off => Some(0u64),
        ThinkingLevel::Minimal => Some(1_024),
        ThinkingLevel::Low => Some(2_048),
        ThinkingLevel::Medium => Some(8_192),
        ThinkingLevel::High => Some(24_576),
        ThinkingLevel::Xhigh | ThinkingLevel::Max => Some(32_768),
    };
    if let Some(budget) = budget {
        let mut tc = json!({"thinkingBudget": budget});
        if budget > 0 {
            tc["includeThoughts"] = json!(true);
        }
        body["generationConfig"] = json!({"thinkingConfig": tc});
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_has_no_thinking_or_output_settings() {
        let body = request(&[Msg::system("sys"), Msg::user("hi")], &[], ThinkingLevel::Default);
        assert_eq!(
            body,
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "systemInstruction": {"parts": [{"text": "sys"}]}
            })
        );
    }
}
