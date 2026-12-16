//! What an OpenAI-compatible models API says about one model.

use std::time::Duration;

use serde_json::Value;

use super::Info;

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
    Ok(Info {
        context_tokens: positive(&entry["context_length"]),
        output_tokens: positive(&entry["top_provider"]["max_completion_tokens"]),
        thinking: None,
    })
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
    }

    #[test]
    fn an_answer_without_a_list_is_no_answer() {
        assert_eq!(find(&json!({"error": "nope"}), "m"), Err(()));
    }
}
