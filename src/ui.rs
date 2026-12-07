use std::io::Write;

use crate::config::Config;
use crate::provider::Ev;
use crate::session::Session;

const RESET: &str = "\x1b[0m";

pub fn dim(s: &str) -> String {
    format!("\x1b[2m{s}{RESET}")
}
pub fn bold(s: &str) -> String {
    format!("\x1b[1m{s}{RESET}")
}
pub fn cyan(s: &str) -> String {
    format!("\x1b[36m{s}{RESET}")
}
pub fn green(s: &str) -> String {
    format!("\x1b[32m{s}{RESET}")
}
pub fn red(s: &str) -> String {
    format!("\x1b[31m{s}{RESET}")
}
pub fn yellow(s: &str) -> String {
    format!("\x1b[33m{s}{RESET}")
}

pub fn banner(cfg: &Config, cwd: &std::path::Path, session: &Session) {
    println!("{} {}", bold("runes"), dim("— rust harness"));
    println!("  {} {}", dim("model  "), cfg.model);
    println!("  {} {}", dim("endpoint"), cfg.base_url);
    println!("  {} {}", dim("cwd    "), cwd.display());
    println!("  {} {}", dim("session"), session.id);
    println!("{}", dim("  /help for commands, ctrl-d to quit"));
    println!();
}

pub fn help() {
    println!(
        "{}",
        bold("runes")
            + " — a small coding agent

usage: runes [options]

options:
  -m, --model <name>    model id (env RUNES_MODEL)
  -r, --resume <id>     resume a session by id
  -c, --continue        resume the most recent session
  -C, --cwd <path>      working directory for tools (default: cwd)
  -h, --help            this text

env:
  RUNES_BASE_URL   OpenAI-compatible base url (default https://api.openai.com/v1)
  RUNES_API_KEY    bearer token (falls back to OPENAI_API_KEY)
  RUNES_MODEL      model id

commands:
  /help  /tools  /session  /clear  /quit"
    );
}

pub fn prompt() {
    print!("\n{} ", cyan("❯"));
    let _ = std::io::stdout().flush();
}

pub fn on_event(ev: Ev) {
    match ev {
        Ev::Text(t) => {
            print!("{t}");
            let _ = std::io::stdout().flush();
        }
        Ev::ToolStart { name, args } => {
            println!("\n  {} {}", yellow("⚙"), bold(&name),);
            println!("    {}", dim(&clip(&args, 160)));
        }
        Ev::ToolEnd { name, ok, summary } => {
            let mark = if ok { green("✓") } else { red("✗") };
            println!("  {} {} {}", mark, dim(&name), dim(&summary));
        }
    }
}

pub fn turn_done(elapsed: std::time::Duration) {
    println!(
        "\n{}",
        dim(&format!("  · {:.1}s", elapsed.as_secs_f64()))
    );
}

pub fn error(err: &anyhow::Error) {
    println!("{} {}", red("error:"), format!("{err:#}"));
}

pub fn clip(s: &str, n: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        flat
    } else {
        let mut out: String = flat.chars().take(n).collect();
        out.push('…');
        out
    }
}
