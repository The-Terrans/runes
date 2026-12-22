//! Start one session, both at process startup and when switching in a connected UI.
//! Validate the model before launching the UI or giving up the current session.

use std::path::{Path, PathBuf};

use anyhow::Result;
use runes_protocol::Msg;
use tokio::sync::mpsc;

use crate::session::Session;
use crate::{agent, compact, config, ext, models, settings, ui};

pub struct Setup {
    runes_dir: PathBuf,
    cfg: Option<config::Config>,
    compaction: compact::Settings,
    extensions: (Vec<settings::ExtConfig>, Vec<String>),
}

impl Setup {
    pub fn load(
        dir: &Path,
        model_flag: Option<String>,
        resumed: Option<&Session>,
    ) -> Result<Self, String> {
        let path = dir.join("config.json");
        let (config_model, providers) = settings::load_models(&path)?;
        let spec = config::pick(
            model_flag,
            resumed.and_then(|s| s.history().model.clone()),
            std::env::var("RUNES_MODEL").ok(),
            config_model,
        );
        let extensions = settings::load(&path)?;
        let env = config::Env::process(dir);
        let (cfg, compaction) = match spec {
            Some(spec) => {
                let mut cfg = config::resolve(&spec, &providers, &env, &extensions.0)?;
                cfg.cache_long = settings::load_cache(&path, &cfg.provider)?;
                let compaction = settings::load_compaction(&path, &cfg.provider, &cfg.model)?;
                if cfg.kind != config::Kind::Extension {
                    cfg.cache_models_in(dir.join("cache/models.json"));
                    let models = cfg.models.clone();
                    tokio::spawn(async move { models.get().await });
                }
                (Some(cfg), compaction)
            }
            None => {
                config::validate(&providers, &env, &extensions.0)?;
                (None, compact::Settings::off())
            }
        };
        Ok(Self {
            runes_dir: dir.to_path_buf(),
            cfg,
            compaction,
            extensions,
        })
    }

    pub async fn open(self, cwd: PathBuf, resumed: Option<(Session, Vec<Msg>)>) -> Result<Ready> {
        let model = self
            .cfg
            .as_ref()
            .map(config::Config::spec)
            .unwrap_or_default();
        let (session, msgs) = match resumed {
            Some(r) => r,
            None => {
                let dir = self.runes_dir.join("sessions");
                (Session::create_in(&dir, &model, &cwd).await?, Vec::new())
            }
        };
        Ok(Ready {
            setup: self,
            session,
            msgs,
            cwd,
            model,
        })
    }
}

/// All fallible steps are complete. Only start extensions after the old host stops.
pub struct Ready {
    setup: Setup,
    session: Session,
    msgs: Vec<Msg>,
    cwd: PathBuf,
    model: String,
}

impl Ready {
    pub fn session_id(&self) -> &str {
        &self.session.id
    }

    pub fn start(self) -> ui::Engine {
        let Self {
            setup,
            session,
            msgs,
            cwd,
            model,
        } = self;
        let Setup {
            runes_dir,
            mut cfg,
            extensions,
            compaction,
        } = setup;
        let session_id = session.id.clone();
        let session_path = session.path().to_path_buf();
        let (event_tx, events) = mpsc::unbounded_channel();
        let (commands, command_rx) = mpsc::channel(8);
        let ctx = ext::Ctx {
            session_id: session_id.clone(),
            session_path: session_path.clone(),
            cwd: cwd.clone(),
            model: model.clone(),
        };
        let host = ext::Host::from_config(&runes_dir, ctx, event_tx, extensions);
        if let Some(cfg) = &mut cfg {
            if cfg.kind == config::Kind::Extension {
                let slot = models::cache::Slot {
                    path: runes_dir.join("cache/models.json"),
                    key: cfg.spec(),
                };
                cfg.models = models::Known::registered(host.clone(), slot);
            }
        }
        let startup_models = cfg.as_ref().map(|c| c.models.clone());
        let mut agent = agent::Agent::new(cfg, msgs, cwd.clone(), session, host.clone());
        agent.enable_compaction(compaction);
        let thinking = agent.thinking();
        let thinking_levels = runes_protocol::provider::ThinkingLevel::STANDARD.to_vec();
        let context = agent.context_info();
        if let Some(models) = startup_models {
            let host = host.clone();
            tokio::spawn(async move {
                let info = models.get().await;
                if info.thinking.is_some() || info.thinking_levels.is_some() {
                    host.emit(agent::Event::ThinkingOptions {
                        levels: models::supported_levels(&info),
                    });
                }
                if context.window_tokens.is_none() {
                    if let Some(window_tokens) = info.context_tokens {
                        host.emit(agent::Event::ContextUpdated {
                            context: runes_protocol::ui::ContextInfo {
                                used_tokens: context.used_tokens,
                                window_tokens: Some(window_tokens),
                            },
                        });
                    }
                }
            });
        }
        let transcript = agent.transcript();
        let pending = agent.pending();
        let active_cancel = agent.active_cancel();
        let task = tokio::spawn(agent::run(agent, command_rx));
        ui::Engine {
            task,
            host,
            commands,
            events,
            transcript,
            pending,
            active_cancel,
            session_id,
            session_path,
            model,
            thinking,
            thinking_levels,
            context,
            cwd,
            log: runes_dir.join("logs/runes.log"),
        }
    }
}
