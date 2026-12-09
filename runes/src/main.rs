mod agent;
mod commands;
mod config;
mod ext;
mod plain;
mod provider;
mod session;
mod tools;
mod tui;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::sync::mpsc;

/// What the front-ends show about this run.
pub struct Info {
    pub model: String,
    pub base_url: String,
    pub cwd: PathBuf,
    pub session_id: String,
    pub session_path: PathBuf,
}

impl Info {
    /// The working directory with the home directory shortened to `~`.
    pub fn short_cwd(&self) -> String {
        let cwd = self.cwd.display().to_string();
        match std::env::var("HOME") {
            Ok(home) if !home.is_empty() && cwd.starts_with(&home) => {
                format!("~{}", &cwd[home.len()..])
            }
            _ => cwd,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut cfg = config::Config::from_env()?;
    let mut cwd = std::env::current_dir()?;
    let mut resume: Option<String> = None;
    let mut cont = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || -> Result<String> {
            args.next()
                .ok_or_else(|| anyhow!("{arg} needs a value"))
                .map(Into::into)
        };
        match arg.as_str() {
            "-m" | "--model" => cfg.model = value()?,
            "-r" | "--resume" => resume = Some(value()?),
            "-c" | "--continue" => cont = true,
            "-C" | "--cwd" => cwd = PathBuf::from(value()?),
            "-h" | "--help" => {
                println!("{}", commands::HELP);
                return Ok(());
            }
            other => anyhow::bail!("unknown argument `{other}` (try --help)"),
        }
    }

    let warning = cfg.warning();
    let cwd = std::fs::canonicalize(&cwd).with_context(|| format!("cwd {}", cwd.display()))?;

    let resume = match (resume, cont) {
        (Some(id), _) => Some(id),
        (None, true) => session::Session::latest_id(&cwd).await?,
        (None, false) => None,
    };
    let (session, msgs) = match resume {
        Some(id) => session::Session::resume(&id).await?,
        None => (
            session::Session::create(&cfg.model, &cwd).await?,
            Vec::new(),
        ),
    };

    let info = Info {
        model: cfg.model.clone(),
        base_url: cfg.base_url.clone(),
        cwd: cwd.clone(),
        session_id: session.id.clone(),
        session_path: session.path().to_path_buf(),
    };
    let history = msgs.clone();

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (command_tx, command_rx) = mpsc::channel(8);
    let ctx = ext::Ctx {
        session_id: info.session_id.clone(),
        session_path: info.session_path.clone(),
        cwd: cwd.clone(),
        model: info.model.clone(),
    };
    // No config file: an empty host, nothing started.
    let host = ext::Host::load(&ext::runes_dir(), ctx, event_tx);
    let agent = agent::Agent::new(cfg, msgs, cwd, session, host.clone());
    let agent_task = tokio::spawn(agent::run(agent, command_rx));

    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let result = if interactive {
        tui::run(&info, &history, warning, command_tx, event_rx).await
    } else {
        let prompts = history
            .iter()
            .filter(|m| m.role == provider::Role::User)
            .count();
        plain::run(&info, prompts, warning, command_tx, event_rx).await
    };

    // The front-end dropped its command sender, so the agent finishes its current
    // command and exits. Don't wait forever on a tool that ignores cancellation.
    let _ = tokio::time::timeout(Duration::from_secs(2), agent_task).await;
    host.shutdown().await;

    println!("session {} · {}", info.session_id, info.session_path.display());
    result
}
