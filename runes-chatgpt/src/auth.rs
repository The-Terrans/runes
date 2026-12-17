//! The browser is never opened during a turn. Refresh and logout share a cross-process lock.

use reqwest::{Response, StatusCode};
use serde_json::{json, Value};

use crate::browser::{Attempt, Grant};
use crate::service::now;
use crate::{identity, Provider, Result, API, LOGIN};

impl Provider {
    pub async fn login(&self, show: impl FnOnce(String)) -> Result<Value> {
        let (host, client, generation) = {
            let mut state = self.store.lock().await?;
            if state.account.host.is_empty() {
                state.account.host = identity::host_id()?;
                state.save()?;
            }
            (
                state.account.host.clone(),
                state.account.client_id.clone(),
                state.account.generation,
            )
        };
        let attempt = Attempt::start().await?;
        show(attempt.url(&host, client.as_deref()));
        let grant = attempt.receive(client.as_deref()).await?;
        self.exchange(grant, &attempt, generation).await
    }

    pub(super) async fn exchange(
        &self,
        grant: Grant,
        attempt: &Attempt,
        generation: u64,
    ) -> Result<Value> {
        let token = self
            .service
            .token(&[
                ("grant_type", "authorization_code"),
                ("client_id", &grant.client),
                ("code", &grant.code),
                ("code_verifier", &attempt.verifier),
                ("redirect_uri", &attempt.redirect),
                ("resource", API),
            ])
            .await?;
        let id = token
            .id_token
            .as_deref()
            .ok_or("Missing ChatGPT ID token")?;
        let keys = self.service.keys().await?;
        let sub = identity::verify(id, &keys, &grant.client, &attempt.nonce, now())?;
        let session = token.session()?;
        let models = self.service.models(&session.access).await?;
        let mut state = self.store.lock().await?;
        let account = &mut state.account;
        if account.generation != generation || account.subject.as_ref().is_some_and(|s| s != &sub) {
            return Err("Login changed during authorization. Try again.");
        }
        account.client_id = Some(grant.client);
        account.subject = Some(sub);
        account.session = Some(session);
        account.models = models;
        account.generation += 1;
        state.save()?;
        Ok(json!({"model_ids":state.account.models.iter().map(|m| &m.id).collect::<Vec<_>>() }))
    }

    pub async fn logout(&self, revoke: bool) -> Result<Value> {
        // Clear locally first, including if revocation fails or the command is interrupted.
        let (client, session) = {
            let mut state = self.store.lock().await?;
            let session = state.account.session.take();
            state.account.models.clear();
            state.account.generation += 1;
            state.save()?;
            (state.account.client_id.clone(), session)
        };
        if !revoke {
            return Ok(json!({}));
        }
        let Some(session) = session else {
            return Ok(json!({"revoked":false, "already_signed_out":true}));
        };
        let revoked = self
            .service
            .revoke(&client.ok_or(LOGIN)?, &session.refresh)
            .await;
        Ok(json!({"revoked":revoked}))
    }

    /// Re-read under lock: another process may have already rotated the rejected token.
    async fn access(&self, rejected: Option<&str>) -> Result<String> {
        let mut state = self.store.lock().await?;
        let account = &mut state.account;
        let session = account.session.as_ref().ok_or(LOGIN)?;
        let need_refresh = match rejected {
            Some(token) => token == session.access,
            None => now() + 180 >= session.expires,
        };
        if !need_refresh {
            return Ok(session.access.clone());
        }
        let token = self
            .service
            .token(&[
                ("grant_type", "refresh_token"),
                ("client_id", account.client_id.as_deref().ok_or(LOGIN)?),
                ("refresh_token", &session.refresh),
                ("resource", API),
            ])
            .await;
        if matches!(token, Err(LOGIN)) {
            account.session = None;
            account.models.clear();
            state.save()?;
            return Err(LOGIN);
        }
        let new = token?.session()?;
        let access = new.access.clone();
        account.session = Some(new);
        state.save()?;
        Ok(access)
    }

    /// Only retry on a rejected bearer token, before accepting any stream data.
    pub async fn open(&self, body: &Value) -> Result<Response> {
        let token = self.access(None).await?;
        let mut response = self.service.respond(&token, body).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let next = self.access(Some(&token)).await?;
            response = self.service.respond(&next, body).await?;
        }
        match response.status() {
            StatusCode::OK => Ok(response),
            StatusCode::UNAUTHORIZED => Err(LOGIN),
            StatusCode::FORBIDDEN => Err("ChatGPT plan or workspace denied this model"),
            StatusCode::TOO_MANY_REQUESTS => Err("ChatGPT usage limit reached. Try again later."),
            _ => Err("ChatGPT request failed. Check model availability and try again."),
        }
    }
}
