//! Optional runes provider. The only stdout traffic is JSON-RPC; errors are fixed, safe strings.

mod auth;
mod browser;
mod identity;
mod service;
mod store;
mod stream;
#[cfg(test)]
mod tests;
mod wire;

use std::io::{BufRead, Write};
use std::path::PathBuf;

use runes_protocol::provider::{Auth, Registration, Request, Text};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use service::Service;
use store::Store;
use stream::Update;

const ISSUER: &str = "https://auth.openai.com";
const API: &str = "https://api.openai.com/v1";
const LOGIN: &str = "ChatGPT login required. Run: runes login chatgpt";
type Result<T> = std::result::Result<T, &'static str>;

struct Provider {
    service: Service,
    store: Store,
}

fn write(message: Value) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{message}")
        .and_then(|_| out.flush())
        .is_err()
    {
        std::process::exit(1);
    }
}

fn reply(id: u64, result: Result<Value>) {
    match result {
        Ok(value) => write(json!({"jsonrpc":"2.0", "id":id, "result":value})),
        Err(message) => {
            write(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32000, "message":message}}))
        }
    }
}

fn notify(method: &str, params: Value) {
    write(json!({"jsonrpc":"2.0", "method":method, "params":params}));
}

impl Provider {
    fn registration(&self) -> Value {
        // No network or locks during the handshake, including while logged out.
        let models = self
            .store
            .read()
            .ok()
            .filter(|a| a.session.is_some() && !a.models.is_empty())
            .map(|a| a.models);
        let provider = Registration {
            name: "chatgpt".into(),
            auth: Some(Auth::Browser),
            models,
        };
        json!({"protocol":1, "providers":[provider]})
    }

    async fn request(&self, auth: bool, id: u64, method: &str, params: Value) -> Result<Value> {
        if params["provider"] != "chatgpt" {
            return Err("Unknown provider");
        }
        match (auth, method) {
            (true, "provider/login") => {
                self.login(|url| {
                    notify("provider/login_url", json!({"id":id,"url":url}));
                })
                .await
            }
            (true, "provider/logout") => self.logout(params["revoke"] == true).await,
            (false, "provider/stream") => {
                let request: Request =
                    serde_json::from_value(params).map_err(|_| "Invalid provider request")?;
                let body = wire::body(request)?;
                let response = self.open(&body).await?;
                let completion = stream::read(response, |update| match update {
                    Update::Progress => notify("provider/progress", json!({"id":id})),
                    Update::Text(text) => notify(
                        "provider/text",
                        json!(Text {
                            id,
                            text: text.into()
                        }),
                    ),
                })
                .await?;
                Ok(json!(completion))
            }
            _ => Err("Unsupported method for this mode"),
        }
    }

    async fn serve(self, mut input: mpsc::Receiver<Value>) {
        let mut auth_mode = None;
        while let Some(mut msg) = input.recv().await {
            let method = msg["method"].as_str().unwrap_or_default().to_owned();
            if method == "shutdown" {
                break;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let params = msg["params"].take();
            if method == "initialize" && params["protocol"] == 1 && auth_mode.is_none() {
                auth_mode = Some(params["mode"] == "auth");
                reply(id, Ok(self.registration()));
                continue;
            }
            let Some(auth) = auth_mode else {
                reply(id, Err("Expected protocol 1 initialization"));
                continue;
            };
            let work = self.request(auth, id, &method, params);
            tokio::pin!(work);
            // One request per turn. Dropping the future closes a pending callback or HTTP stream.
            loop {
                tokio::select! {
                    result = &mut work => { reply(id, result); break; }
                    next = input.recv() => {
                        let Some(next) = next else { return };
                        if next["method"] == "shutdown" { return; }
                        if next["method"] == "cancel" && next["params"]["id"] == id { break; }
                        if let Some(other) = next["id"].as_u64() { reply(other, Err("Provider busy")); }
                    }
                }
            }
        }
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
    // A detached reader lets shutdown exit even when the parent still holds stdin open.
    let (tx, rx) = mpsc::channel(8);
    std::thread::spawn(move || {
        for line in std::io::stdin()
            .lock()
            .lines()
            .map_while(std::result::Result::ok)
        {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                break;
            };
            if !msg.is_object() || tx.blocking_send(msg).is_err() {
                break;
            }
        }
    });
    Provider { service, store }.serve(rx).await;
}
