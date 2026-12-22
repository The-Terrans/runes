//! Slash command names the engine reserves, and `runes --help`.

/// Names extensions can't register: the engine's commands (`/clear`, `/compact`, `/login`,
/// `/model`, `/quit` and its aliases) and the commands runes-tui handles itself.
pub const BUILTIN: &[&str] = &[
    "quit", "q", "exit", "help", "tools", "session", "config", "clear", "compact", "login",
    "model", "thinking",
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
    ("quit", "", "Stop the turn, write the log, and exit"),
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

options:
  -m, --model <name>    provider/model, e.g. anthropic/claude-sonnet-5-5; a bare
                        name means openai/<name>. A resumed session keeps its own
                        model unless this is given
  -r, --resume <id>     resume a session by id, or any unique part of it
  -c, --continue        resume the newest session started in this directory
  -C, --cwd <path>      working directory for tools (default: cwd)
      --ui <command>    start this UI instead of the configured one
      --rpc             no UI: speak the UI protocol on stdin/stdout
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
