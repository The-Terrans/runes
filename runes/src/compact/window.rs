//! The model's context window, from the provider's models API.

use std::time::Duration;

use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(5);

/// `GET {base_url}/models`, then the `context_length` of the entry whose `id` is `model`
/// (OpenRouter's shape). `None` on any failure, or when the provider doesn't say.
pub async fn lookup(base_url: &str, api_key: &str, model: &str) -> Option<u64> {
    let client = reqwest::Client::builder().timeout(TIMEOUT).build().ok()?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    find(&body, model)
}

fn find(body: &Value, model: &str) -> Option<u64> {
    body["data"]
        .as_array()?
        .iter()
        .find(|m| m["id"] == model)?
        .get("context_length")?
        .as_u64()
        .filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::find;

    #[test]
    fn reads_openrouter_context_length_and_ignores_openai_shape() {
        let openrouter = json!({"data": [
            {"id": "openai/gpt-4o-mini", "context_length": 128000},
            {"id": "anthropic/claude-sonnet-4.5", "context_length": 1000000}
        ]});
        assert_eq!(
            find(&openrouter, "anthropic/claude-sonnet-4.5"),
            Some(1_000_000)
        );
        assert_eq!(find(&openrouter, "missing"), None);
        let openai = json!({"data": [{"id": "gpt-4o-mini", "created": 1, "owned_by": "openai"}]});
        assert_eq!(find(&openai, "gpt-4o-mini"), None);
    }
}
