//! What an OpenAI-compatible models API says about one model.

use std::time::Duration;

use serde_json::Value;

use super::{Info, Thinking, ThinkingLevel};

const TIMEOUT: Duration = Duration::from_secs(5);

/// `GET {base_url}/models`, then the entry whose `id` is `model`. OpenRouter's shape gives
/// `context_length` and `top_provider.max_completion_tokens`; OpenAI's gives neither.
/// `Err` when there was no usable answer (network, HTTP error, not JSON), so nothing gets
/// cached; an empty `Info` when the API answered but doesn't say.
pub async fn lookup(base_url: &str, api_key: &str, model: &str) -> Result<Info, ()> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| ())?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().await.map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let body: Value = resp.json().await.map_err(|_| ())?;
    find(&body, model)
}

fn find(body: &Value, model: &str) -> Result<Info, ()> {
    let list = body["data"].as_array().ok_or(())?;
    let Some(entry) = list.iter().find(|m| m["id"] == model) else {
        return Ok(Info::default());
    };
    let positive = |v: &Value| v.as_u64().filter(|&n| n > 0);
    let (thinking, thinking_levels) = parse_reasoning(entry);
    Ok(Info {
        context_tokens: positive(&entry["context_length"]),
        output_tokens: positive(&entry["top_provider"]["max_completion_tokens"]),
        thinking,
        thinking_levels,
    })
}

fn parse_reasoning(entry: &Value) -> (Option<Thinking>, Option<Vec<ThinkingLevel>>) {
    if let Some(r) = entry["reasoning"].as_object() {
        let mandatory = r.get("mandatory").and_then(Value::as_bool).unwrap_or(false);
        let levels = if let Some(efforts) = r.get("supported_efforts").and_then(Value::as_array) {
            let mut out = Vec::new();
            for item in efforts {
                if let Some(level) = item.as_str().and_then(ThinkingLevel::parse) {
                    if level == ThinkingLevel::Default
                        || (mandatory && level == ThinkingLevel::Off)
                    {
                        continue;
                    }
                    if !out.contains(&level) {
                        out.push(level);
                    }
                }
            }
            out
        } else if mandatory {
            Vec::new()
        } else {
            vec![ThinkingLevel::Off]
        };
        return (Some(Thinking::Default), Some(levels));
    }
    let thinking = entry["supported_parameters"].as_array().map(|params| {
        if params
            .iter()
            .any(|v| v == "reasoning" || v == "include_reasoning" || v == "reasoning_effort")
        {
            Thinking::Default
        } else {
            Thinking::None
        }
    });
    (thinking, None)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_openrouter_limits_and_ignores_openai_shape() {
        let openrouter = json!({"data": [
            {"id": "openai/gpt-4o-mini", "context_length": 128000},
            {"id": "anthropic/claude-sonnet-4.5", "context_length": 1000000,
             "top_provider": {"max_completion_tokens": 64000}}
        ]});
        let info = find(&openrouter, "anthropic/claude-sonnet-4.5").unwrap();
        assert_eq!(info.context_tokens, Some(1_000_000));
        assert_eq!(info.output_tokens, Some(64_000));
        assert_eq!(find(&openrouter, "missing"), Ok(Info::default()));

        let openai = json!({"data": [{"id": "gpt-4o-mini", "created": 1, "owned_by": "openai"}]});
        assert_eq!(find(&openai, "gpt-4o-mini"), Ok(Info::default()));

        // OpenRouter's `reasoning` object reports exact supported efforts and mandatory flag.
        let deepseek = json!({"data": [
            {"id": "deepseek/deepseek-v4.1-flash",
             "reasoning": {"mandatory": false, "supported_efforts": ["max", "high", "low", "none"]}},
            {"id": "deepseek/deepseek-r1-0528",
             "reasoning": {"mandatory": true}},
            {"id": "deepseek/deepseek-chat",
             "supported_parameters": ["tools"]}
        ]});
        let flash = find(&deepseek, "deepseek/deepseek-v4.1-flash").unwrap();
        assert_eq!(
            crate::models::supported_levels(&flash),
            vec![
                ThinkingLevel::Default,
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::High,
                ThinkingLevel::Max,
            ]
        );
        let r1 = find(&deepseek, "deepseek/deepseek-r1-0528").unwrap();
        assert_eq!(crate::models::supported_levels(&r1), vec![ThinkingLevel::Default]);
        let chat = find(&deepseek, "deepseek/deepseek-chat").unwrap();
        assert_eq!(chat.thinking, Some(Thinking::None));
    }

    #[test]
    fn an_answer_without_a_list_is_no_answer() {
        assert_eq!(find(&json!({"error": "nope"}), "m"), Err(()));
    }
}
