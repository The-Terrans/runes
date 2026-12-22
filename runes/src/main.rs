mod agent;
mod commands;
mod compact;
mod config;
mod ext;
mod models;
mod provider;
mod queue;
mod runtime;
mod session;
mod settings;
mod tools;
mod ui;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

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
    let mut list = false;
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
            "--list" => list = true,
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

    if list {
        if rpc || cont || resume.is_some() || model_flag.is_some() || ui_flag.is_some() {
            fail("--list cannot be combined with session startup options");
        }
        return commands::list_sessions(&runes_dir.join("sessions"));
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
    let resumed = match (resume, cont) {
        (Some(part), _) => Some(session::Session::find(&part).await?),
        (None, true) => session::Session::latest(&cwd).await?,
        (None, false) => None,
    };
    let resumed = match resumed {
        Some(path) => Some(session::Session::resume(&path).await?),
        None => None,
    };
    let setup = runtime::Setup::load(&runes_dir, model_flag, resumed.as_ref().map(|r| &r.0))
        .unwrap_or_else(|e| fail(&e));

    // Start the UI before creating a session, so a UI that fails leaves nothing behind.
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
    let engine = setup.open(cwd, resumed).await?.start();
    match launched {
        None => {
            ui::serve(
                engine,
                tokio::io::stdin(),
                tokio::io::stdout(),
                std::future::pending(),
            )
            .await;
        }
        Some(ui::Launched { stream, mut child }) => {
            let (reader, writer) = stream.into_split();
            // The UI exiting ends the session even if its socket somehow stays open.
            let (exited_tx, exited_rx) = tokio::sync::oneshot::channel::<()>();
            let waiter = tokio::spawn(async move {
                let _ = child.wait().await;
                let _ = exited_tx.send(());
            });
            let saved = ui::serve(engine, reader, writer, async {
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
            if let Some((session_id, session_path)) = saved {
                println!("session {session_id} · {}", session_path.display());
            } else {
                println!("session closed · empty log removed");
            }
        }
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
