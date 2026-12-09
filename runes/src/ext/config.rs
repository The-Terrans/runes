//! `~/.runes/config.json`: which extensions to start.
//!
//! Only `extensions` is read. Other keys, such as `mcp_servers`, are ignored for now.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    extensions: Vec<ExtConfig>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ExtConfig {
    pub name: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub timeouts: Timeouts,
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// How long runes waits, in ms. Unset keys use the defaults in `conn`.
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Timeouts {
    pub events: Option<u64>,
    pub tools: Option<u64>,
    pub commands: Option<u64>,
}

fn yes() -> bool {
    true
}

/// `~/.runes`, where config, logs, and sessions live.
pub fn runes_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".runes")
}

/// The enabled extensions in config order, plus a warning per rejected entry.
/// A missing file means no extensions. An unreadable or invalid file is an error.
pub fn load(path: &Path) -> Result<(Vec<ExtConfig>, Vec<String>), String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let file: File =
        serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    let home = std::env::var("HOME").unwrap_or_default();
    Ok(validate(file.extensions, &home))
}

fn validate(entries: Vec<ExtConfig>, home: &str) -> (Vec<ExtConfig>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut ok = Vec::new();
    let mut warnings = Vec::new();
    for mut e in entries {
        // The name becomes a log file name, so keep it to safe characters.
        let safe = !e.name.is_empty()
            && e.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !e.name.starts_with('.');
        if !safe {
            warnings.push(format!(
                "extension name {:?} is invalid; use letters, digits, - _ .",
                e.name
            ));
            continue;
        }
        if !seen.insert(e.name.clone()) {
            warnings.push(format!("extension name {:?} is used twice; only the first runs", e.name));
            continue;
        }
        if e.command.is_empty() {
            warnings.push(format!("extension {}: `command` is empty", e.name));
            continue;
        }
        if !e.enabled {
            continue;
        }
        e.command = e.command.iter().map(|a| expand_tilde(a, home)).collect();
        ok.push(e);
    }
    (ok, warnings)
}

fn expand_tilde(s: &str, home: &str) -> String {
    if s == "~" {
        home.to_string()
    } else if let Some(rest) = s.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> (Vec<ExtConfig>, Vec<String>) {
        let file: File = serde_json::from_str(json).unwrap();
        validate(file.extensions, "/home/me")
    }

    #[test]
    fn reads_the_documented_example_and_ignores_mcp_servers() {
        let (exts, warnings) = parse(
            r#"{
              "extensions": [
                { "name": "notify-done", "command": ["python3", "~/.runes/extensions/notify_done.py"] },
                { "name": "guard", "command": ["bun", "~/x/guard.ts"], "timeouts": {"events": 1000}, "env": {"A": "1"} },
                { "name": "old-thing", "command": ["~/.runes/extensions/old"], "enabled": false }
              ],
              "mcp_servers": [ { "name": "github", "command": ["github-mcp-server", "stdio"] } ]
            }"#,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let names: Vec<_> = exts.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["notify-done", "guard"]);
        assert_eq!(exts[0].command[1], "/home/me/.runes/extensions/notify_done.py");
        assert_eq!(exts[1].timeouts.events, Some(1000));
        assert_eq!(exts[1].timeouts.tools, None);
        assert_eq!(exts[1].env["A"], "1");
    }

    #[test]
    fn rejects_duplicate_and_unsafe_names_and_empty_commands() {
        let (exts, warnings) = parse(
            r#"{"extensions": [
                {"name": "a", "command": ["x"]},
                {"name": "a", "command": ["y"]},
                {"name": "../evil", "command": ["z"]},
                {"name": "b", "command": []}
            ]}"#,
        );
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].command, ["x"]);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
    }

    #[test]
    fn missing_file_means_no_extensions() {
        let (exts, warnings) = load(Path::new("/nonexistent/runes/config.json")).unwrap();
        assert!(exts.is_empty() && warnings.is_empty());
    }
}
