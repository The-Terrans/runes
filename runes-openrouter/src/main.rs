//! Standalone OpenRouter provider. Never forwards raw HTTP errors, OAuth grants or keys to runes.

mod browser;
mod service;
mod store;
mod stream;
#[cfg(test)]
mod tests;
mod wire;

use std::io::{BufRead, Write};
use std::path::PathBuf;

use runes_protocol::provider::{Auth, LoginStage, Registration, Request, Text};
use runes_protocol::rpc::{self, Message};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use service::Service;
use store::{Record, Store};
use wire::Update;

const NAME: &str = "openrouter";
const LOGIN: &str = "OpenRouter login required. Run: runes login openrouter";
type Result<T> = std::result::Result<T, &'static str>;

struct Provider {
    service: Service,
    store: Store,
    login_progress: bool,
}

impl Provider {
    fn registration(&self) -> Value {
        // No network, credential writes or blocking locks during the handshake.
        let models = self
            .store
            .read()
            .ok()
            .filter(|r| r.key.is_some() && !r.models.is_empty())
            .map(|r| r.models);
        let provider = Registration {
            name: NAME.into(),
            auth: Some(Auth::Browser),
            models,
        };
        json!({"protocol":1, "providers":[provider]})
    }

    async fn login(&self, id: u64, mut notify: impl FnMut(String)) -> Result<Value> {
        let revision = self.store.read()?.revision;
        let grant = browser::authorize(|url| {
            notify(rpc::notification(
                "provider/login_url",
                json!({"id":id,"url":url}),
            ));
        })
        .await?;
        let mut progress = |stage: LoginStage| {
            if self.login_progress {
                notify(rpc::notification(
                    "provider/login_progress",
                    json!({"id":id,"stage":stage}),
                ));
            }
        };
        progress(LoginStage::CallbackValidated);
        progress(LoginStage::ExchangingCodeForKey);
        let key = self.service.exchange(grant).await?;
        progress(LoginStage::FetchingModels);
        let data = self.service.fetch_models(&key).await?;
        progress(LoginStage::FilteringModels);
        let models = service::catalog(data)?;
        let ids: Vec<_> = models.iter().map(|m| m.id.clone()).collect();
        progress(LoginStage::SavingCredentials);
        self.store
            .update(Some(Record {
                revision,
                key: Some(key),
                models,
            }))
            .await?;
        Ok(json!({"model_ids":ids}))
    }

    async fn request(&self, auth: bool, id: u64, method: &str, params: Value) -> Result<Value> {
        if params["provider"] != NAME {
            return Err("Unknown provider");
        }
        match (auth, method) {
            (true, "provider/login") => self.login(id, send).await,
            (true, "provider/logout") => {
                let had_key = self.store.update(None).await?;
                // OpenRouter key deletion requires a management key, not this user key.
                if params["revoke"] == true {
                    Ok(json!({"revoked":false,"already_signed_out":!had_key}))
                } else {
                    Ok(json!({}))
                }
            }
            (false, "provider/stream") => {
                let request: Request =
                    serde_json::from_value(params).map_err(|_| "Invalid provider request")?;
                let record = self.store.read()?;
                let key = record.key.ok_or(LOGIN)?;
                if !record.models.iter().any(|m| m.id == request.model) {
                    return Err("Model not in the signed-in OpenRouter catalog");
                }
                let response = self.service.chat(&key, &wire::body(request)).await?;
                let completion = stream::read(response, |update| match update {
                    Update::Text(text) => send(rpc::notification(
                        "provider/text",
                        Text {
                            id,
                            text: text.into(),
                        },
                    )),
                    Update::Progress => {
                        send(rpc::notification("provider/progress", json!({"id":id})))
                    }
                })
                .await?;
                Ok(json!(completion))
            }
            _ => Err("Unsupported method for this mode"),
        }
    }

    async fn serve(mut self, mut input: mpsc::Receiver<Message>) {
        let mut mode = None;
        while let Some(message) = input.recv().await {
            let (id, method, params) = match message {
                Message::Notification { method, .. } if method == "shutdown" => return,
                Message::Request { id, method, params } => (id, method, params),
                _ => continue,
            };
            if method == "initialize" && mode.is_none() && params["protocol"] == 1 {
                mode = Some(params["mode"] == "auth");
                self.login_progress = params["login_progress"] == true;
                send(rpc::ok(id, self.registration()));
                continue;
            }
            let (Some(auth), Some(number)) = (mode, id.as_u64()) else {
                send(rpc::error(
                    id,
                    rpc::code::INVALID_REQUEST,
                    "Expected protocol 1 and numeric IDs",
                ));
                continue;
            };
            let work = self.request(auth, number, &method, params);
            tokio::pin!(work);
            // Dropping work cancels the callback listener or streamed HTTP response.
            loop {
                tokio::select! {
                    result = &mut work => {
                        send(match result {
                            Ok(value) => rpc::ok(id, value),
                            Err(reason) => rpc::error(id, rpc::code::FAILED, reason),
                        });
                        break;
                    }
                    next = input.recv() => match next {
                        None => return,
                        Some(Message::Notification { method, .. }) if method == "shutdown" => return,
                        Some(Message::Notification { method, params }) if method == "cancel" && params["id"] == id => break,
                        Some(Message::Request { id, .. }) => send(rpc::error(id, rpc::code::FAILED, "Provider busy")),
                        _ => {}
                    }
                }
            }
        }
    }
}

fn send(line: String) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
        std::process::exit(1);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
    else {
        return;
    };
    let Ok(service) = Service::new() else { return };
    let store = Store(home.join(".runes/credentials"));
    // The async runtime must not have to wait for a blocked stdin read on shutdown.
    let (tx, rx) = mpsc::channel(8);
    std::thread::spawn(move || {
        for line in std::io::stdin()
            .lock()
            .lines()
            .map_while(std::result::Result::ok)
        {
            let Ok(msg) = Message::parse(&line) else {
                break;
            };
            if tx.blocking_send(msg).is_err() {
                break;
            }
        }
    });
    Provider {
        service,
        store,
        login_progress: false,
    }
    .serve(rx)
    .await;
}
