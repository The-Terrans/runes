//! What Anthropic's models API says about one model: its limits and thinking support.

use std::time::Duration;

use serde_json::Value;

use super::{Info, Thinking, ThinkingLevel};
use crate::provider::anthropic::{auth, VERSION};

const TIMEOUT: Duration = Duration::from_secs(5);

/// `GET {base_url}/v1/models/{model}`. `Err` when there was no usable answer, so
/// nothing gets cached.
pub async fn lookup(base_url: &str, api_key: &str, model: &str) -> Result<Info, ()> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| ())?;
    let url = format!("{}/v1/models/{model}", base_url.trim_end_matches('/'));
    let req = auth(client.get(&url), api_key).header("anthropic-version", VERSION);
    let resp = req.send().await.map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let body: Value = resp.json().await.map_err(|_| ())?;
    parse(&body)
}

fn parse(body: &Value) -> Result<Info, ()> {
    if body["type"] != "model" {
        return Err(());
    }
    let positive = |v: &Value| v.as_u64().filter(|&n| n > 0);
    let thinking = thinking(&body["capabilities"]["thinking"]);
    Ok(Info {
        context_tokens: positive(&body["max_input_tokens"]),
        output_tokens: positive(&body["max_tokens"]),
        thinking,
        thinking_levels: effort_levels(&body["capabilities"]["effort"]),
    })
}

fn effort_levels(effort: &Value) -> Option<Vec<ThinkingLevel>> {
    if effort["supported"].as_bool() != Some(true) {
        return None;
    }
    let mut levels: Vec<ThinkingLevel> = [
        ("low", ThinkingLevel::Low),
        ("medium", ThinkingLevel::Medium),
        ("high", ThinkingLevel::High),
        ("max", ThinkingLevel::Max),
    ]
    .into_iter()
    .filter(|(k, _)| effort[*k]["supported"].as_bool() == Some(true))
    .map(|(_, level)| level)
    .collect();
    if levels.is_empty() {
        return None;
    }
    levels.insert(0, ThinkingLevel::Off);
    Some(levels)
}

/// Adaptive when the model takes it, else a budget; `None` when the API doesn't say.
fn thinking(t: &Value) -> Option<Thinking> {
    let supported = |v: &Value| v["supported"].as_bool();
    match supported(t)? {
        false => Some(Thinking::None),
        true if supported(&t["types"]["adaptive"]) == Some(true) => Some(Thinking::Adaptive),
        true if supported(&t["types"]["enabled"]) == Some(true) => Some(Thinking::Budget),
        true => Some(Thinking::None),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn model(thinking: Value) -> Value {
        json!({"type": "model", "id": "claude-x", "max_input_tokens": 1000000,
               "max_tokens": 128000, "capabilities": {"thinking": thinking}})
    }

    #[test]
    fn reads_limits_and_prefers_adaptive_thinking() {
        let both = model(json!({"supported": true, "types": {
            "adaptive": {"supported": true}, "enabled": {"supported": true}}}));
        assert_eq!(
            parse(&both),
            Ok(Info {
                context_tokens: Some(1_000_000),
                output_tokens: Some(128_000),
                thinking: Some(Thinking::Adaptive),
                thinking_levels: None,
            })
        );
        let budget = model(json!({"supported": true, "types": {
            "adaptive": {"supported": false}, "enabled": {"supported": true}}}));
        assert_eq!(parse(&budget).unwrap().thinking, Some(Thinking::Budget));
        let none = model(json!({"supported": false}));
        assert_eq!(parse(&none).unwrap().thinking, Some(Thinking::None));
        let silent = model(json!(null));
        assert_eq!(parse(&silent).unwrap().thinking, None);
    }

    #[test]
    fn an_error_body_is_no_answer() {
        let err = json!({"type": "error", "error": {"type": "not_found_error"}});
        assert_eq!(parse(&err), Err(()));
    }
}
