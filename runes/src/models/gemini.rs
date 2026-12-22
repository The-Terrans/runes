//! What the Gemini models API says about one model.

use std::time::Duration;

use serde_json::Value;

use super::{Info, Thinking};
use crate::provider::gemini::auth;

const TIMEOUT: Duration = Duration::from_secs(5);

/// `GET {base_url}/models/{model}`. `Err` when there was no usable answer, so nothing
/// gets cached.
pub async fn lookup(base_url: &str, api_key: &str, model: &str) -> Result<Info, ()> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| ())?;
    let url = format!("{}/models/{model}", base_url.trim_end_matches('/'));
    let resp = auth(client.get(&url), api_key)
        .send()
        .await
        .map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let body: Value = resp.json().await.map_err(|_| ())?;
    parse(&body)
}

fn parse(body: &Value) -> Result<Info, ()> {
    if !body["name"]
        .as_str()
        .is_some_and(|n| n.starts_with("models/"))
    {
        return Err(());
    }
    let positive = |v: &Value| v.as_u64().filter(|&n| n > 0);
    Ok(Info {
        context_tokens: positive(&body["inputTokenLimit"]),
        output_tokens: positive(&body["outputTokenLimit"]),
        thinking: body["thinking"].as_bool().map(|t| {
            if t {
                Thinking::Default
            } else {
                Thinking::None
            }
        }),
        thinking_levels: None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_limits_and_whether_it_thinks() {
        let body = json!({"name": "models/gemini-3-pro", "inputTokenLimit": 1048576,
                          "outputTokenLimit": 65536, "thinking": true});
        assert_eq!(
            parse(&body),
            Ok(Info {
                context_tokens: Some(1_048_576),
                output_tokens: Some(65_536),
                thinking: Some(Thinking::Default),
                thinking_levels: None,
            })
        );
        let old = json!({"name": "models/gemini-1.5-flash", "inputTokenLimit": 1000});
        assert_eq!(parse(&old).unwrap().thinking, None);
        assert_eq!(parse(&json!({"error": {"code": 404}})), Err(()));
    }
}
