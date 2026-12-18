//! In-session model switching (`/model [provider/model]`).
//! Keeps the conversation history untouched so the switch is invisible to the provider.

use super::*;
use crate::{compact, config, models, settings};

fn resolve_model(
    host: &Arc<Host>,
    spec: &str,
) -> Result<(config::Config, compact::Settings), String> {
    let runes_dir = host.runes_dir();
    let config_path = runes_dir.join("config.json");
    let (_, providers) = settings::load_models(&config_path)?;
    let env = config::Env::process(runes_dir);
    let mut cfg = config::resolve(spec, &providers, &env, host.extension_configs())?;
    cfg.cache_long = settings::load_cache(&config_path, &cfg.provider)?;
    let cache_path = runes_dir.join("cache").join("models.json");
    if cfg.kind == config::Kind::Extension {
        host.provider_model_allowed(&cfg.provider, &cfg.model)
            .map_err(|e| e.to_string())?;
        let slot = models::cache::Slot {
            path: cache_path,
            key: cfg.spec(),
        };
        cfg.models = models::Known::registered(host.clone(), slot);
    } else {
        cfg.cache_models_in(cache_path);
    }
    let compaction = settings::load_compaction(&config_path, &cfg.provider, &cfg.model)?;
    let lookup = cfg.models.clone();
    tokio::spawn(async move { lookup.get().await });
    Ok((cfg, compaction))
}

fn filter_models(models: &[String], query: &str) -> Vec<String> {
    let needle = query.to_ascii_lowercase();
    models
        .iter()
        .filter(|m| m.to_ascii_lowercase().contains(&needle))
        .cloned()
        .collect()
}

impl Server {
    pub(super) async fn start_model(
        &mut self,
        id: Option<Value>,
        args: &str,
    ) -> Result<(), (i64, String)> {
        let arg = args.trim();
        let available = self.host.provider_models();

        if arg.is_empty() {
            if available.is_empty() {
                return Err((
                    code::FAILED,
                    "No registered provider models. Use /model <provider/model> directly, or /login to sign in to a provider.".into(),
                ));
            }
            return self.open_model_picker(id, available);
        }

        if available.iter().any(|m| m == arg) {
            let (cfg, compaction) =
                resolve_model(&self.host, arg).map_err(|e| (code::FAILED, e))?;
            return self
                .start_command(id, |_, reply| Command::SwitchModel {
                    cfg,
                    compaction,
                    reply,
                })
                .await;
        }

        if arg.contains('/') {
            return match resolve_model(&self.host, arg) {
                Ok((cfg, compaction)) => {
                    self.start_command(id, |_, reply| Command::SwitchModel {
                        cfg,
                        compaction,
                        reply,
                    })
                    .await
                }
                Err(err) => {
                    let matches = filter_models(&available, arg);
                    if !matches.is_empty() {
                        self.open_model_picker(id, matches)
                    } else {
                        Err((code::FAILED, err))
                    }
                }
            };
        }

        let matches = filter_models(&available, arg);
        if !matches.is_empty() {
            self.open_model_picker(id, matches)
        } else {
            Err((
                code::FAILED,
                format!("No matching model for {arg:?}. Use /model <provider/model> directly."),
            ))
        }
    }

    fn open_model_picker(
        &mut self,
        id: Option<Value>,
        options: Vec<String>,
    ) -> Result<(), (i64, String)> {
        let choice = self.ask_select("Select model", options);
        let (cancel, mut stop) = watch::channel(false);
        let (reply, rx) = oneshot::channel();
        self.busy = Some(cancel);
        self.command = Some((id.unwrap_or(Value::Null), rx));
        let host = self.host.clone();
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let picked = tokio::select! {
                _ = stop.changed() => Err("model selection cancelled".into()),
                result = tokio::time::timeout(Duration::from_secs(60), choice) => {
                    result
                        .map_err(|_| "model selection timed out".to_string())
                        .and_then(|r| r.ok().flatten().ok_or_else(|| "model selection cancelled".into()))
                }
            };
            let chosen = match picked {
                Ok(m) => m,
                Err(e) => {
                    let _ = reply.send(Err(e));
                    return;
                }
            };
            match resolve_model(&host, &chosen) {
                Ok((cfg, compaction)) => {
                    if commands
                        .send(Command::SwitchModel {
                            cfg,
                            compaction,
                            reply,
                        })
                        .await
                        .is_err()
                    {
                        // Receiver was moved into Command::SwitchModel, so reply is dropped on send failure.
                    }
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
        });
        Ok(())
    }
}
