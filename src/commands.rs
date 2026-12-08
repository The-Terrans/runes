//! Slash commands and help text, shared by the TUI and the plain REPL.

#[derive(Debug, Clone, PartialEq)]
pub enum Slash {
    Quit,
    Help,
    Tools,
    Session,
    Clear,
    Unknown(String),
}

/// Names the front-ends handle themselves. Extensions can't register these.
pub const BUILTIN: &[&str] = &["quit", "q", "exit", "help", "tools", "session", "clear"];

/// A valid command name: what `parse` accepts after the slash.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Parse `/name args`. Returns `None` for anything that isn't a command,
/// including paths like `/tmp/x is broken`, which go to the model as a prompt.
pub fn parse(line: &str) -> Option<Slash> {
    let rest = line.trim().strip_prefix('/')?;
    let name = rest.split_whitespace().next().unwrap_or("");
    if !valid_name(name) {
        return None;
    }
    Some(match name {
        "quit" | "q" | "exit" => Slash::Quit,
        "help" => Slash::Help,
        "tools" => Slash::Tools,
        "session" => Slash::Session,
        "clear" => Slash::Clear,
        other => Slash::Unknown(other.to_string()),
    })
}

/// The text after `/name`, trimmed. Empty when there is none.
pub fn args(line: &str) -> &str {
    let rest = line.trim().trim_start_matches('/');
    rest.split_once(char::is_whitespace)
        .map(|(_, a)| a.trim())
        .unwrap_or("")
}

/// `HELP` plus the commands extensions added, as `(name, description)`.
pub fn help(extra: &[(String, String)]) -> String {
    let mut out = HELP.to_string();
    if !extra.is_empty() {
        out.push_str("\nextension commands:");
        for (name, desc) in extra {
            out.push_str(&format!("\n  /{name}  {desc}"));
        }
    }
    out
}

pub const HELP: &str = "runes — a small coding agent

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
  /help  /tools  /session  /clear  /quit

keys (full-screen mode):
  Enter          send
  Alt+Enter      new line (also Ctrl+J)
  Esc            stop the running turn
  Up / Down      move between lines, then earlier prompts
  PgUp / PgDn    scroll the conversation
  Ctrl+C         stop the turn, else clear the input, else quit
  Ctrl+D         quit when the input is empty

Piped input (not a terminal) uses a plain line-by-line mode instead.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_and_unknown_commands() {
        assert_eq!(parse("/clear"), Some(Slash::Clear));
        assert_eq!(parse("  /q  "), Some(Slash::Quit));
        assert_eq!(parse("/deploy now"), Some(Slash::Unknown("deploy".into())));
    }

    #[test]
    fn paths_and_plain_text_are_prompts() {
        assert_eq!(parse("/tmp/x is broken"), None);
        assert_eq!(parse("fix /help"), None);
        assert_eq!(parse("/"), None);
    }

    #[test]
    fn args_follow_the_name() {
        assert_eq!(args("/deploy  now please "), "now please");
        assert_eq!(args("/deploy"), "");
    }
}
