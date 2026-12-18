//! Isolated authentication for CLI and UI commands. No session hooks or auth process logs.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};
use runes_protocol::provider::LoginStage;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{handshake, Ext, Fail, Host, PROTOCOL, SHUTDOWN_GRACE};
use crate::settings::ExtConfig;
use crate::{config, settings};

pub enum Update<'a> {
    Url(&'a str),
    Progress(&'static str),
}

impl Host {
    /// Reuse the exact executable registered at startup, not a re-read of config.json.
    pub fn login_providers(&self) -> Vec<ExtConfig> {
        self.exts
            .iter()
            .zip(&self.configs)
            .filter_map(|(ext, cfg)| {
                ext.spec.get()?.provider.as_ref()?.auth.as_ref()?;
                ext.running().then(|| cfg.clone())
            })
            .collect()
    }
}

pub async fn run(dir: &Path, action: &str, name: &str, revoke: bool) -> Result<()> {
    let path = dir.join("config.json");
    let (_, providers) = settings::load_models(&path).map_err(|e| anyhow!(e))?;
    let (extensions, _) = settings::load(&path).map_err(|e| anyhow!(e))?;
    let cfg = extensions
        .iter()
        .find(|e| e.name == name)
        .ok_or_else(|| anyhow!("no enabled extension for provider {name:?}"))?;
    ensure!(
        !config::built_in(name)
            && !providers.get(name).is_some_and(|p| {
                ["kind", "base_url", "api_key_env"]
                    .iter()
                    .any(|key| p.get(key).is_some())
            }),
        "provider {name:?} conflicts with an API provider"
    );
    let (message, models) = execute(
        cfg,
        &std::env::current_dir()?,
        action,
        revoke,
        tokio::signal::ctrl_c(),
        |update| match update {
            Update::Url(url) => println!("Continue with {name}:\n{url}"),
            Update::Progress(text) => println!("{text}"),
        },
    )
    .await?;
    println!("{message}");
    for model in models {
        println!("{name}/{model}");
    }
    Ok(())
}

pub async fn execute(
    cfg: &ExtConfig,
    cwd: &Path,
    action: &str,
    revoke: bool,
    cancel: impl Future,
    report: impl FnMut(Update) + Send,
) -> Result<(String, Vec<String>)> {
    let name = &cfg.name;
    let (ext, pipes) = Ext::spawn(cfg, cwd, None, Box::new(|_| {}));
    let (stdin, stdout) = pipes.ok_or_else(|| anyhow!("could not start extension {name}"))?;
    ext.spawn_writer(stdin);
    ext.spawn_reader(stdout, |_, _, _| {});
    let mut init = json!({"protocol": PROTOCOL, "runes_version": env!("CARGO_PKG_VERSION"),
                          "mode": "auth", "cwd": cwd});
    if action == "login" {
        init["login_progress"] = json!(true);
    }
    let result = tokio::select! {
        _ = cancel => Err(anyhow!("{action} cancelled")),
        r = authenticate(&ext, init, action, revoke, report) => r,
    };
    ext.stop(SHUTDOWN_GRACE).await;
    result
}

async fn authenticate(
    ext: &Ext,
    init: Value,
    action: &str,
    revoke: bool,
    mut report: impl FnMut(Update) + Send,
) -> Result<(String, Vec<String>)> {
    handshake(ext, init).await;
    let name = &ext.name;
    let registration = ext
        .spec
        .get()
        .and_then(|s| s.provider.as_ref())
        .filter(|p| p.auth.is_some())
        .ok_or_else(|| anyhow!("{name} did not register browser login"))?;
    let login = action == "login";
    let limit = Duration::from_secs(if login { 300 } else { 10 });
    let mut shown = false;
    let mut last_stage = None;
    let method = format!("provider/{action}");
    let mut params = json!({"provider": name});
    if revoke {
        params["revoke"] = json!(true);
    }
    let request = ext.stream(&method, params, limit, |method, params| {
        if login && shown && method == "provider/login_progress" {
            // Ignore unknown stages from newer providers. Never print raw auth payloads.
            if let Ok(stage) = LoginStage::deserialize(&params["stage"]) {
                if Some(stage) > last_stage {
                    report(Update::Progress(login_message(stage)));
                    last_stage = Some(stage);
                }
            }
            return Ok(());
        }
        let url = params["url"].as_str().unwrap_or_default();
        if !login || shown || method != "provider/login_url" || !valid_url(url) {
            return Err(Fail::Error("invalid login URL".into()));
        }
        shown = true;
        report(Update::Url(url));
        Ok(())
    });
    // Never echo error bodies from the auth process. Updates cannot extend this deadline.
    let result = match tokio::time::timeout(limit, request).await {
        Ok(Ok(v)) if v.is_object() => v,
        Err(_) | Ok(Err(Fail::Timeout)) => bail!("{name} {action} timed out"),
        _ => bail!("{name} {action} failed"),
    };
    if login {
        let models = if let Some(ids) = result["model_ids"].as_array() {
            ids.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(String::from)
                .collect()
        } else {
            registration
                .models
                .iter()
                .flatten()
                .map(|m| m.id.clone())
                .collect()
        };
        return Ok((format!("Signed in to {name}."), models));
    }
    let message = if revoke {
        match result["revoked"].as_bool() {
            Some(true) => format!("Signed out of {name} and revoked the session."),
            Some(false) if result["already_signed_out"] == true => format!("Already signed out of {name}. No local token to revoke."),
            _ => bail!("Signed out of {name} locally. Remote revocation was not confirmed; disconnect the app in account settings."),
        }
    } else {
        format!("Signed out of {name} locally.")
    };
    Ok((message, Vec::new()))
}

fn login_message(stage: LoginStage) -> &'static str {
    match stage {
        LoginStage::CallbackValidated => "Authorization callback validated.",
        LoginStage::ExchangingCodeForKey => "Exchanging authorization code for an API key…",
        LoginStage::FetchingModels => "Fetching available models…",
        LoginStage::FilteringModels => "Filtering unsupported models…",
        LoginStage::SavingCredentials => "Saving credentials and models…",
    }
}

fn valid_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.bytes().all(|c| c.is_ascii_graphic() && c != b'\\')
        && reqwest::Url::parse(url).is_ok_and(|u| {
            u.scheme() == "https"
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
        })
}
