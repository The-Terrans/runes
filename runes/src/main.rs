mod agent;
mod commands;
mod compact;
mod config;
mod ext;
mod models;
mod provider;
mod queue;
mod session;
mod settings;
mod tools;
mod ui;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::sync::mpsc;

const NO_UI: &str = "runes: no UI configured. Add this to ~/.runes/config.json:
  { \"ui\": [\"runes-tui\"] }
or run `runes --ui runes-tui`.";

/// How runes talks to its UI.
enum Mode {
    /// Over stdin/stdout: the UI started us.
    Rpc,
    /// Start this UI with the terminal; talk over a socket.
    Launch(Vec<String>),
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut model_flag: Option<String> = None;
    let mut cwd = std::env::current_dir()?;
    let mut resume: Option<String> = None;
    let mut cont = false;
    let mut rpc = false;
    let mut ui_flag: Option<String> = None;

    let runes_dir = settings::runes_dir();
    let config_path = runes_dir.join("config.json");
    let ensure_config = || {
        settings::ensure_config(&config_path)
            .unwrap_or_else(|e| fail(&format!("{}: {e}", config_path.display())));
    };
    let mut args = std::env::args().skip(1).peekable();
    if matches!(args.peek().map(String::as_str), Some("login" | "logout")) {
        let action = args.next().unwrap();
        let usage = if action == "logout" {
            "usage: runes logout <provider> [--revoke]"
        } else {
            "usage: runes login <provider>"
        };
        let Some(name) = args.next().filter(|n| !n.starts_with('-')) else {
            fail(usage);
        };
        let revoke = match args.next().as_deref() {
            None => false,
            Some("--revoke") if action == "logout" && args.next().is_none() => true,
            _ => fail(usage),
        };
        ensure_config();
        ext::auth::run(&runes_dir, &action, &name, revoke)
            .await
            .unwrap_or_else(|e| fail(&e.to_string()));
        return Ok(());
    }
    while let Some(arg) = args.next() {
        let mut value =
            || -> Result<String> { args.next().ok_or_else(|| anyhow!("{arg} needs a value")) };
        match arg.as_str() {
            "-m" | "--model" => model_flag = Some(value()?),
            "-r" | "--resume" => resume = Some(value()?),
            "-c" | "--continue" => cont = true,
            "-C" | "--cwd" => cwd = PathBuf::from(value()?),
            "--rpc" => rpc = true,
            "--ui" => ui_flag = Some(value()?),
            "-h" | "--help" => {
                println!("{}", commands::HELP);
                return Ok(());
            }
            other => anyhow::bail!("unknown argument `{other}` (try --help)"),
        }
    }

    ensure_config();
    let mode = if rpc {
        Mode::Rpc
    } else {
        let flag = ui_flag.map(|u| {
            let words: Vec<String> = u.split_whitespace().map(String::from).collect();
            settings::expand_all(&words)
        });
        let configured = match flag {
            Some(cmd) if !cmd.is_empty() => Some(cmd),
            Some(_) => anyhow::bail!("--ui needs a command"),
            None => settings::load_ui(&config_path).map_err(|e| anyhow!(e))?,
        };
        match configured {
            Some(cmd) => Mode::Launch(cmd),
            None => {
                eprintln!("{NO_UI}");
                std::process::exit(1);
            }
        }
    };

    let cwd = std::fs::canonicalize(&cwd).with_context(|| format!("cwd {}", cwd.display()))?;

    // The session first: a resumed one keeps the model it was started with.
    let resumed = match (resume, cont) {
        (Some(part), _) => Some(session::Session::find(&part).await?),
        (None, true) => session::Session::latest(&cwd).await?,
        (None, false) => None,
    };
    let resumed = match resumed {
        Some(path) => Some(session::Session::resume(&path).await?),
        None => None,
    };

    // Checked before any UI starts, so a problem is one clear line in the terminal.
    let (config_model, providers) =
        settings::load_models(&config_path).unwrap_or_else(|e| fail(&e));
    let spec = config::pick(
        model_flag,
        resumed
            .as_ref()
            .and_then(|(s, _)| s.history().model.clone()),
        std::env::var("RUNES_MODEL").ok(),
        config_model,
    );
    let extensions = settings::load(&config_path).unwrap_or_else(|e| fail(&e));
    let env = config::Env::process(&runes_dir);
    let cache_path = runes_dir.join("cache").join("models.json");
    let (mut cfg, compaction) = match spec {
        Some(spec) => {
            let mut cfg = config::resolve(&spec, &providers, &env, &extensions.0)
                .unwrap_or_else(|e| fail(&e));
            cfg.cache_long = settings::load_cache(&config_path, &cfg.provider)
                .unwrap_or_else(|e| fail(&e));
            // Look the model up now, in the background, so the first turn rarely waits on it.
            if cfg.kind != config::Kind::Extension {
                cfg.cache_models_in(cache_path.clone());
                let models = cfg.models.clone();
                tokio::spawn(async move { models.get().await });
            }
            let compaction = settings::load_compaction(&config_path, &cfg.provider, &cfg.model)
                .unwrap_or_else(|e| fail(&e));
            (Some(cfg), compaction)
        }
        None => {
            config::validate(&providers, &env, &extensions.0).unwrap_or_else(|e| fail(&e));
            (None, compact::Settings::off())
        }
    };

    // Start the UI before anything else, so a UI that fails leaves nothing behind.
    let launched = match &mode {
        Mode::Rpc => None,
        Mode::Launch(cmd) => match ui::launch(cmd, &runes_dir.join("run")).await {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!("runes: {e}");
                std::process::exit(1);
            }
        },
    };

    let model = cfg.as_ref().map(config::Config::spec).unwrap_or_default();
    let (session, msgs) = match resumed {
        Some(r) => r,
        None => (session::Session::create(&model, &cwd).await?, Vec::new()),
    };
    let session_id = session.id.clone();
    let session_path = session.path().to_path_buf();

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (command_tx, command_rx) = mpsc::channel(8);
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
                path: cache_path,
                key: cfg.spec(),
            };
            cfg.models = models::Known::registered(host.clone(), slot);
            let models = cfg.models.clone();
            tokio::spawn(async move { models.get().await });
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
        let used = context.used_tokens;
        let known_window = context.window_tokens.is_some();
        tokio::spawn(async move {
            let info = models.get().await;
            if info.thinking.is_some() || info.thinking_levels.is_some() {
                host.emit(agent::Event::ThinkingOptions {
                    levels: models::supported_levels(&info),
                });
            }
            if !known_window {
                if let Some(window_tokens) = info.context_tokens {
                    host.emit(agent::Event::ContextUpdated {
                        context: runes_protocol::ui::ContextInfo {
                            used_tokens: used,
                            window_tokens: Some(window_tokens),
                        },
                    });
                }
            }
        });
    }
    let transcript = agent.transcript();
    let agent_task = tokio::spawn(agent::run(agent, command_rx));

    let engine = ui::Engine {
        host: host.clone(),
        commands: command_tx,
        events: event_rx,
        transcript,
        session_id: session_id.clone(),
        session_path: session_path.clone(),
        model,
        thinking,
        thinking_levels,
        context,
        cwd,
        log: runes_dir.join("logs").join("runes.log"),
    };
    match launched {
        None => {
            ui::serve(
                engine,
                tokio::io::stdin(),
                tokio::io::stdout(),
                std::future::pending(),
            )
            .await
        }
        Some(ui::Launched { stream, mut child }) => {
            let (reader, writer) = stream.into_split();
            // The UI exiting ends the session even if its socket somehow stays open.
            let (exited_tx, exited_rx) = tokio::sync::oneshot::channel::<()>();
            let waiter = tokio::spawn(async move {
                let _ = child.wait().await;
                let _ = exited_tx.send(());
            });
            ui::serve(engine, reader, writer, async {
                let _ = exited_rx.await;
            })
            .await;
            // Let the UI restore the terminal before we print anything.
            if tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .is_err()
            {
                eprintln!("runes: the UI didn't exit; leaving it running");
            }
        }
    }

    // serve dropped its command sender, so the agent finishes its current command
    // (cancelled on the way out) and exits. Don't wait forever on a stuck tool.
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
    host.shutdown().await;

    if !rpc {
        println!("session {session_id} · {}", session_path.display());
    }
    // Exit now: a stdin read still blocked in the background would otherwise keep the
    // runtime from shutting down.
    std::process::exit(0)
}

/// Print one `runes: ...` line and exit, for a startup problem the user has to fix.
fn fail(msg: &str) -> ! {
    eprintln!("runes: {msg}");
    std::process::exit(1)
}
