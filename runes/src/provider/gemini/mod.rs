//! The Gemini API's `streamGenerateContent`. Gemini thinks by default and defaults to
//! each model's full output limit, so runes sends neither setting.

mod stream;
mod wire;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::{clip, each_data, Msg, Reply, ToolDef};
use crate::config::Config;

pub fn auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    req.header("x-goog-api-key", api_key)
}

pub async fn stream_chat(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    on_text: &mut (dyn FnMut(&str) + Send),
) -> Result<Reply> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;
    let url = format!(
        "{}/models/{}:streamGenerateContent?alt=sse",
        cfg.base_url.trim_end_matches('/'),
        cfg.model
    );
    let resp = auth(client.post(&url), &cfg.api_key)
        .json(&request(msgs, tools))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("provider returned {status}: {}", clip(&text));
    }

    let mut acc = stream::Accum::default();
    each_data(resp, |data| acc.apply(data, on_text)).await?;
    let mut reply = acc.finish()?;
    if reply.cut_off.is_some() {
        reply.calls.clear(); // the last one may be incomplete
    }
    Ok(reply)
}

fn request(msgs: &[Msg], tools: &[ToolDef]) -> Value {
    let mut body = json!({"contents": wire::contents(msgs)});
    if let Some(system) = wire::system(msgs) {
        body["systemInstruction"] = system;
    }
    if !tools.is_empty() {
        body["tools"] = wire::tools(tools);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_has_no_thinking_or_output_settings() {
        let body = request(&[Msg::system("sys"), Msg::user("hi")], &[]);
        assert_eq!(
            body,
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "systemInstruction": {"parts": [{"text": "sys"}]}
            })
        );
    }
}
