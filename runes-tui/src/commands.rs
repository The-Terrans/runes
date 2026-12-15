//! Slash commands and help text. runes-tui routes `/name` itself: its own
//! commands first, then runes' (`/clear`, `/compact`, `/quit`), then extensions' from `hello`.

#[derive(Debug, Clone, PartialEq)]
pub enum Slash {
    Quit,
    Help,
    Tools,
    Session,
    Clear,
    /// `/compact [focus]`, with the focus text (empty if none).
    Compact(String),
    Unknown(String),
}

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
        "compact" => Slash::Compact(args(line).to_string()),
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

pub const HELP: &str = "runes-tui — the terminal UI for runes

runes starts it: run `runes --ui runes-tui`, or set { \"ui\": [\"runes-tui\"] } in
~/.runes/config.json and run `runes`. runes options (-m, -r, -c, -C) go to runes.

commands:
  /help  /tools  /session    shown here, by runes-tui
  /clear  /quit              sent to runes
  /compact [focus]           summarise the older conversation now (sent to runes)
  /<name> [args]             an extension's command

keys:
  Enter          send
  Alt+Enter      new line (also Ctrl+J)
  Esc            stop the running turn
  Up / Down      move between lines, then earlier prompts
  PgUp / PgDn    scroll the conversation
  Ctrl+C         stop the turn, else clear the input, else quit
  Ctrl+D         quit when the input is empty
  y / n, Up / Down + Enter, Esc   answer an extension's question";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_and_unknown_commands() {
        assert_eq!(parse("/clear"), Some(Slash::Clear));
        assert_eq!(parse("/compact"), Some(Slash::Compact(String::new())));
        assert_eq!(
            parse("/compact keep the plan "),
            Some(Slash::Compact("keep the plan".into()))
        );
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
