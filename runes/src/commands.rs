//! Slash command names the engine reserves, and `runes --help`.

/// Names extensions can't register: the engine's commands (`/clear`, `/compact`, `/login`,
/// `/model`, `/quit` and its aliases) and the commands runes-tui handles itself.
pub const BUILTIN: &[&str] = &[
    "quit", "q", "exit", "help", "tools", "info", "config", "clear", "compact", "login", "model",
    "thinking", "sessions", "new", "resume", "name", "delete", "queue",
];

/// runes' own `/commands`, listed first in `hello`: `(name, args hint, description)`.
/// A UI runs them with `command`, like an extension's.
pub const ENGINE: &[(&str, &str, &str)] = &[
    (
        "clear",
        "",
        "Drop the conversation and start over; the session log keeps it",
    ),
    ("compact", "[focus]", "Summarise the older conversation now"),
    (
        "login",
        "[provider]",
        "Sign in through a provider extension",
    ),
    ("model", "[provider/model]", "Switch the active model"),
    (
        "thinking",
        "[level]",
        "Set thinking level (default, off, low, medium, high)",
    ),
    (
        "info",
        "",
        "Show session details, messages, tools and token usage",
    ),
    ("sessions", "", "Browse and resume saved sessions"),
    ("new", "", "Start a new session in this project"),
    ("name", "<name>", "Name this session"),
    ("delete", "", "Choose a saved session to delete"),
    ("quit", "", "Detach the UI (in --rpc, stop the engine)"),
];

/// A valid command name: letters, digits, and `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub const HELP: &str = "runes — a small coding agent engine

usage: runes [options]
       runes login <provider>    sign in through a provider extension
       runes logout <provider> [--revoke]   remove the local login, optionally revoke it remotely

runes draws nothing. It starts the UI set in ~/.runes/config.json
(e.g. { \"ui\": [\"runes-tui\"] }), or talks JSON-RPC on stdin/stdout with --rpc.
A plain launch reconnects to the last detached session in this project, or starts a new one.

options:
  -m, --model <name>    provider/model, e.g. anthropic/claude-sonnet-5-5; a bare
                        name means openai/<name>. A resumed session keeps its own
                        model unless this is given
  -r, --resume <id>     resume a session by id, or any unique part of it
  -c, --continue        resume the newest session started in this directory
      --list            list saved sessions across projects, most recently active first
      --running         list running background sessions
      --attach <id>     attach a UI to a running background session
      --stop <id>       stop an idle running background session
  -C, --cwd <path>      working directory for tools (default: cwd)
      --ui <command>    start this UI instead of the configured one
      --rpc             no UI: speak the UI protocol on stdin/stdout (foreground)
  -h, --help            this text

env:
  RUNES_MODEL         provider/model for new sessions; wins over config.json's \"model\"
  OPENAI_API_KEY      key for openai
  ANTHROPIC_API_KEY   key for anthropic
  GEMINI_API_KEY      key for gemini

Base urls (a local server, a proxy) go in ~/.runes/config.json:
  { \"providers\": { \"openai\": { \"base_url\": \"http://localhost:11434/v1\" } } }

Keys can also go in ~/.runes/auth.json (chmod 600):
  { \"anthropic\": { \"api_key\": \"sk-ant-...\" } }";

/// Print one row per log without initializing a UI, model, or extensions.
pub fn list_sessions(dir: &std::path::Path) -> anyhow::Result<()> {
    use runes_protocol::ui::TitleSource;

    let sessions = crate::session::list(dir)?;
    if sessions.is_empty() {
        println!("No saved sessions.");
        return Ok(());
    }
    let now = crate::ext::now_ms();
    let clean = |s: &str| s.replace(char::is_control, " ");
    println!("{:<27}  {:>8}  TITLE  ·  PROJECT", "SESSION", "UPDATED");
    for s in sessions {
        let minutes = now.saturating_sub(s.updated) / 60_000;
        let age = match minutes {
            0 => "now".into(),
            1..60 => format!("{minutes}m ago"),
            60..1440 => format!("{}h ago", minutes / 60),
            _ => format!("{}d ago", minutes / 1440),
        };
        let source = match s.title_source {
            TitleSource::Named => "[named]",
            TitleSource::Prompt => "[prompt]",
            TitleSource::Empty | TitleSource::Unknown => "",
        };
        println!(
            "{:<27}  {age:>8}  {source:<8} {}  ·  {}",
            clean(&s.id),
            clean(&s.title),
            clean(&s.cwd)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_names_are_letters_digits_and_dashes() {
        assert!(valid_name("deploy-2"));
        assert!(!valid_name(""));
        assert!(!valid_name("tmp/x"));
    }
}
