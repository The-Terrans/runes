//! Anthropic's Messages API, streaming, with prompt caching and thinking.

mod stream;
mod wire;

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::{clip, each_data, Msg, Reply, ToolDef};
use crate::config::Config;
use crate::models::Thinking;

pub const VERSION: &str = "2026-10-21";
/// Lets a request whose input plus `max_tokens` passes the context window through on
/// models older than Claude 4.5, which then stop when the window is full.
const BETA: &str = "model-context-window-exceeded-2025-08-26";
/// Sent when the models API didn't give the model's output limit.
const FALLBACK_OUTPUT: u64 = 16_384;
const BUDGET: u64 = 8_192;
/// Tokens left for the answer when thinking shares the output limit.
const ANSWER_ROOM: u64 = 1_024;

pub fn auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    req.bearer_auth(api_key)
}

pub async fn stream_chat(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    on_text: &mut (dyn FnMut(&str) + Send),
) -> Result<Reply> {
    let info = cfg.models.get().await;
    let mut notices = Vec::new();
    let max_tokens = info.output_tokens.unwrap_or_else(|| {
        if !cfg.warned_output_limit.swap(true, Ordering::Relaxed) {
            notices.push(format!(
                "output limit of {} is unknown; asking for at most {FALLBACK_OUTPUT} tokens",
                cfg.spec()
            ));
        }
        FALLBACK_OUTPUT
    });
    let body = request(cfg, msgs, tools, max_tokens, info.thinking);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;
    let url = format!("{}/v1/messages", cfg.base_url.trim_end_matches('/'));
    let resp = auth(client.post(&url), &cfg.api_key)
        .header("anthropic-version", VERSION)
        .header("anthropic-beta", BETA)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        // Maybe the cached limits or thinking support are out of date: read them again
        // next run.
        if status.as_u16() == 400 && (text.contains("thinking") || text.contains("max_tokens")) {
            cfg.models.forget();
        }
        bail!("provider returned {status}: {}", clip(&text));
    }

    let mut acc = stream::Accum::default();
    each_data(resp, |data| acc.apply(data, on_text)).await?;
    let mut reply = acc.finish()?;
    reply.notices.splice(0..0, notices);
    if reply.cut_off.is_some() {
        reply.calls.clear(); // the last one may be incomplete
    }
    Ok(reply)
}

fn request(
    cfg: &Config,
    msgs: &[Msg],
    tools: &[ToolDef],
    max_tokens: u64,
    thinking: Option<Thinking>,
) -> Value {
    // Automatic caching: Anthropic caches up to the newest message by itself.
    let cache = if cfg.cache_long {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    };
    let mut body = json!({
        "model": cfg.model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": wire::messages(msgs),
        "cache_control": cache,
    });
    let system = wire::system(msgs, &cache);
    if !system.is_empty() {
        body["system"] = system.into();
    }
    if !tools.is_empty() {
        body["tools"] = wire::tools(tools).into();
    }
    if let Some(t) = thinking_param(thinking, max_tokens) {
        body["thinking"] = t;
    }
    body
}

/// Always on when the model supports it, at the model's own level.
fn thinking_param(thinking: Option<Thinking>, max_tokens: u64) -> Option<Value> {
    match thinking? {
        Thinking::Adaptive => Some(json!({"type": "adaptive"})),
        Thinking::Budget => {
            let budget = BUDGET.min(max_tokens.saturating_sub(ANSWER_ROOM));
            (budget >= ANSWER_ROOM).then(|| json!({"type": "enabled", "budget_tokens": budget}))
        }
        Thinking::Default | Thinking::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::FnDef;

    fn cfg(long: bool) -> Config {
        let mut c = Config::openai("https://api.anthropic.com", "k", "claude-x");
        c.provider = "anthropic".into();
        c.kind = crate::config::Kind::Anthropic;
        c.cache_long = long;
        c
    }

    #[test]
    fn the_request_caches_automatically_and_marks_the_system_prompt() {
        let tool = ToolDef {
            kind: "function",
            function: FnDef {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
            },
        };
        let msgs = [Msg::system("sys"), Msg::user("hi")];
        let body = request(
            &cfg(false),
            &msgs,
            &[tool],
            64_000,
            Some(Thinking::Adaptive),
        );
        assert_eq!(body["model"], "claude-x");
        assert_eq!(body["max_tokens"], 64_000);
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["messages"][0]["role"], "user");

        let long = request(&cfg(true), &msgs, &[], 64_000, None);
        assert_eq!(
            long["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert!(long.get("tools").is_none() && long.get("thinking").is_none());
    }

    #[test]
    fn the_budget_leaves_room_for_the_answer() {
        let budget = |max| thinking_param(Some(Thinking::Budget), max);
        assert_eq!(budget(64_000).unwrap()["budget_tokens"], 8_192);
        assert_eq!(budget(5_000).unwrap()["budget_tokens"], 3_976);
        assert_eq!(budget(2_000), None, "under 1024 tokens left: no thinking");
        assert_eq!(thinking_param(Some(Thinking::None), 64_000), None);
        assert_eq!(thinking_param(None, 64_000), None);
    }
}
