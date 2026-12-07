mod agent;
mod config;
mod provider;
mod session;
mod tools;
mod ui;

use anyhow::{anyhow, Context, Result};
use tokio::io::AsyncBufReadExt;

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
            "-C" | "--cwd" => cwd = std::path::PathBuf::from(value()?),
            "-h" | "--help" => {
                ui::help();
                return Ok(());
            }
            other => anyhow::bail!("unknown argument `{other}` (try --help)"),
        }
    }

    cfg.check();
    let cwd = std::fs::canonicalize(&cwd).with_context(|| format!("cwd {}", cwd.display()))?;

    let (session, msgs) = if let Some(id) = resume {
        session::Session::resume(&id).await?
    } else if cont {
        match session::Session::latest_id().await? {
            Some(id) => session::Session::resume(&id).await?,
            None => (
                session::Session::create(&cfg.model, &cwd).await?,
                Vec::new(),
            ),
        }
    } else {
        (
            session::Session::create(&cfg.model, &cwd).await?,
            Vec::new(),
        )
    };

    let resumed = !msgs.is_empty();
    let mut agent = agent::Agent::new(cfg, msgs, cwd, session);
    ui::banner(&agent.cfg, &agent.cwd, &agent.session);
    if resumed {
        let turns = agent.msgs.iter().filter(|m| m.role == provider::Role::User).count();
        println!(
            "{}",
            ui::dim(&format!("  resumed: {turns} earlier messages"))
        );
    }

    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        ui::prompt();
        let Some(line) = lines.next_line().await? else {
            println!();
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        if let Some(cmd) = line.strip_prefix('/') {
            match cmd.split_whitespace().next().unwrap_or("") {
                "quit" | "q" | "exit" => break,
                "help" => ui::help(),
                "tools" => {
                    for spec in tools::specs() {
                        println!(
                            "  {} {}",
                            ui::bold(&spec.function.name),
                            ui::dim(&ui::clip(&spec.function.description, 90))
                        );
                    }
                }
                "session" => println!("  {}", agent.session.path().display()),
                "clear" => {
                    agent.msgs.clear();
                    agent.msgs.push(provider::Msg::system(format!(
                        "You are runes. Working directory: {}",
                        agent.cwd.display()
                    )));
                    println!("{}", ui::dim("  cleared transcript (session log kept)"));
                }
                other => println!("{}", ui::dim(&format!("  unknown command /{other}"))),
            }
            continue;
        }

        if let Err(e) = agent.turn(&line).await {
            ui::error(&e);
        }
    }

    println!(
        "{}",
        ui::dim(&format!("  session {} · {}", agent.session.id, agent.session.path().display()))
    );
    Ok(())
}
