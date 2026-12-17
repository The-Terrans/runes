//! OpenRouter endpoints. Never accept a destination from a model, config or browser callback.

use std::collections::HashSet;
use std::time::Duration;

use reqwest::{Client, Response};
use runes_protocol::provider::{Info, Model};
use serde_json::{json, Value};

use crate::{browser::Grant, Result, LOGIN};

const NETWORK: &str = "Could not reach OpenRouter";
const CATALOG: &str = "OpenRouter returned no usable tool-capable models";
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Service {
    client: Client,
    base: String,
}

impl Service {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .user_agent("runes-openrouter")
            .build()
            .map_err(|_| NETWORK)?;
        Ok(Self {
            client,
            base: "https://openrouter.ai/api/v1".into(),
        })
    }

    #[cfg(test)]
    pub fn local(base: String) -> Self {
        Self {
            base,
            ..Self::new().unwrap()
        }
    }

    pub async fn exchange(&self, grant: Grant) -> Result<String> {
        let failed = "OpenRouter authorization failed";
        let response = self.client.post(format!("{}/auth/keys", self.base))
            .timeout(AUTH_TIMEOUT)
            .json(&json!({"code":grant.code, "code_verifier":grant.verifier, "code_challenge_method":"S256"}))
            .send().await.map_err(|_| NETWORK)?;
        if !response.status().is_success() {
            return Err(failed);
        }
        let body: Value = response.json().await.map_err(|_| failed)?;
        let key = body["key"].as_str().ok_or(failed)?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(failed);
        }
        Ok(key.into())
    }

    pub async fn models(&self, key: &str) -> Result<Vec<Model>> {
        // With no limit or offset the API returns the full list for this user's preferences.
        let response = self
            .client
            .get(format!("{}/models/user", self.base))
            .bearer_auth(key)
            .timeout(AUTH_TIMEOUT)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if !response.status().is_success() {
            return Err("Cannot list OpenRouter models");
        }
        catalog(response.json().await.map_err(|_| CATALOG)?)
    }

    pub async fn chat(&self, key: &str, body: &Value) -> Result<Response> {
        let response = self
            .client
            .post(format!("{}/chat/completions", self.base))
            .bearer_auth(key)
            .header("X-OpenRouter-Title", "runes")
            .header("accept", "text/event-stream")
            .json(body)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        match response.status().as_u16() {
            200 => Ok(response),
            401 => Err(LOGIN),
            402 => Err("Insufficient OpenRouter credits. Choose a free model or add credits."),
            403 => Err("OpenRouter denied this request. Check your key and provider settings."),
            404 => Err("OpenRouter has no matching endpoint. Check model and tool support."),
            429 => Err("OpenRouter rate limit reached. Try again later."),
            502..=504 => Err("OpenRouter model temporarily unavailable"),
            _ => Err("OpenRouter request failed"),
        }
    }
}

fn catalog(data: Value) -> Result<Vec<Model>> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for entry in data["data"].as_array().ok_or(CATALOG)? {
        let Some(id) = entry["id"].as_str() else {
            continue;
        };
        if id.is_empty()
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.~/:".contains(&c))
        {
            continue;
        }
        // runes sends tools on ordinary turns. Do not offer endpoints known to reject them.
        if entry["supported_parameters"]
            .as_array()
            .is_some_and(|p| !p.iter().any(|v| v == "tools"))
            || !seen.insert(id)
        {
            continue;
        }
        models.push(Model {
            id: id.into(),
            info: Info {
                context_tokens: entry["context_length"].as_u64().filter(|n| *n > 0),
                output_tokens: entry["top_provider"]["max_completion_tokens"]
                    .as_u64()
                    .filter(|n| *n > 0),
                thinking: None,
            },
        });
    }
    if models.is_empty() {
        return Err(CATALOG);
    }
    // Leave the free options visible at the bottom of a long terminal listing.
    models.sort_by_key(|m| (m.id == "openrouter/free", m.id.ends_with(":free")));
    Ok(models)
}
