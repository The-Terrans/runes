//! Fixed provider endpoints. No API key, provider override or redirect can change the destination.

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Client, Response, StatusCode};
use runes_protocol::provider::{Info, Model};
use serde::Deserialize;
use serde_json::Value;

use crate::{store::Session, Result, API, ISSUER, LOGIN};

const NETWORK: &str = "Cannot reach OpenAI. Check the network and retry.";
const TOKEN: &str = "Invalid ChatGPT grant or missing plan permission";
const CATALOG: &str = "Cannot list ChatGPT plan models";
const TIMEOUT: Duration = Duration::from_secs(20);

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub struct Service {
    client: Client,
    auth: String,
    api: String,
}

#[derive(Deserialize)]
pub struct Tokens {
    access_token: String,
    refresh_token: String,
    token_type: String,
    scope: String,
    expires_in: u64,
    pub id_token: Option<String>,
}

impl Tokens {
    pub fn session(self) -> Result<Session> {
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || self.access_token.trim().is_empty()
            || self.refresh_token.trim().is_empty()
            || self.expires_in == 0
            || !self
                .scope
                .split_ascii_whitespace()
                .any(|s| s == "chatgpt.tokens.use.direct")
        {
            return Err(TOKEN);
        }
        Ok(Session {
            access: self.access_token,
            refresh: self.refresh_token,
            scope: self.scope,
            expires: now().checked_add(self.expires_in).ok_or(TOKEN)?,
        })
    }
}

impl Service {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .user_agent("runes-chatgpt")
            .build()
            .map_err(|_| NETWORK)?;
        Ok(Self {
            client,
            auth: ISSUER.into(),
            api: API.into(),
        })
    }

    #[cfg(test)]
    pub fn local(url: String) -> Self {
        Self {
            auth: url.clone(),
            api: url,
            ..Self::new().unwrap()
        }
    }

    pub async fn keys(&self) -> Result<Value> {
        self.client
            .get(format!("{}/.well-known/jwks.json", self.auth))
            .timeout(TIMEOUT)
            .send()
            .await
            .and_then(Response::error_for_status)
            .map_err(|_| NETWORK)?
            .json()
            .await
            .map_err(|_| TOKEN)
    }

    pub async fn token(&self, form: &[(&str, &str)]) -> Result<Tokens> {
        let response = self
            .client
            .post(format!("{}/api/accounts/oauth/token", self.auth))
            .timeout(TIMEOUT)
            .form(form)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if !response.status().is_success() {
            let body = response.json::<Value>().await.unwrap_or_default();
            let code = body["error"]["code"]
                .as_str()
                .or_else(|| body["error"].as_str());
            return Err(match code {
                Some(
                    "invalid_grant"
                    | "invalid_refresh_token"
                    | "token_expired"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "refresh_token_reused",
                ) => LOGIN,
                _ => "OpenAI token request failed; retry sign-in",
            });
        }
        response.json().await.map_err(|_| TOKEN)
    }

    pub async fn revoke(&self, client: &str, refresh: &str) -> bool {
        self.client
            .post(format!("{}/api/accounts/oauth/revoke", self.auth))
            .timeout(Duration::from_secs(5))
            .form(&[
                ("client_id", client),
                ("token", refresh),
                ("token_type_hint", "refresh_token"),
            ])
            .send()
            .await
            .is_ok_and(|r| r.status() == StatusCode::OK)
    }

    pub async fn models(&self, access: &str) -> Result<Vec<Model>> {
        let response = self
            .client
            .get(format!("{}/models", self.api))
            .bearer_auth(access)
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        if !response.status().is_success() {
            return Err(CATALOG);
        }
        let data = response.json::<Value>().await.map_err(|_| CATALOG)?;
        let mut ids = HashSet::new();
        let mut models = Vec::new();
        for entry in data["models"].as_array().ok_or(CATALOG)? {
            let Some(id) = entry["slug"].as_str() else {
                continue;
            };
            if entry["visibility"] != "list"
                || id.is_empty()
                || !ids.insert(id)
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b))
            {
                continue;
            }
            models.push(Model {
                id: id.into(),
                info: Info {
                    context_tokens: entry["context_window"].as_u64().filter(|n| *n > 0),
                    output_tokens: entry["max_output_tokens"].as_u64().filter(|n| *n > 0),
                    thinking: None,
                },
            });
        }
        if models.is_empty() {
            return Err(CATALOG);
        }
        Ok(models)
    }

    pub async fn respond(&self, access: &str, body: &Value) -> Result<Response> {
        self.client
            .post(format!("{}/responses", self.api))
            .bearer_auth(access)
            .header("accept", "text/event-stream")
            .json(body)
            .send()
            .await
            .map_err(|_| NETWORK)
    }
}
