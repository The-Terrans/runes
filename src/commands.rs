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

/// Parse `/name args`. Returns `None` for anything that isn't a command,
/// including paths like `/tmp/x is broken`, which go to the model as a prompt.
pub fn parse(line: &str) -> Option<Slash> {
    let rest = line.trim().strip_prefix('/')?;
    let name = rest.split_whitespace().next().unwrap_or("");
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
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
}
