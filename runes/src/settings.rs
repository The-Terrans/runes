//! `~/.runes/config.json`: which extensions to start, which UI, which model and providers,
//! and compaction settings.
//!
//! Only `extensions`, `ui`, `model`, `providers`, `cache`, and `compaction` are read.
//! Other keys, such as `mcp_servers`, are ignored for now.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::compact;

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    extensions: Vec<ExtConfig>,
    ui: Option<Vec<String>>,
    model: Option<String>,
    cache: Option<Value>,
    compaction: Option<Value>,
    providers: Option<BTreeMap<String, Value>>,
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

/// Seed a missing or blank config without requiring write access to an existing setup.
pub fn ensure_config(path: &Path) -> io::Result<()> {
    const DEFAULT: &[u8] = br#"{
  "ui": [],
  "model": "",
  "extensions": [],
  "providers": {},
  "cache": null,
  "compaction": {}
}
"#;
    match fs::read(path) {
        Ok(bytes) if !bytes.trim_ascii().is_empty() => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
            }
        }
        Err(e) => return Err(e),
    }

    // Another runes process may have initialized the file since the first read.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    file.lock()?;
    let mut current = Vec::new();
    file.read_to_end(&mut current)?;
    if current.trim_ascii().is_empty() {
        file.rewind()?;
        file.write_all(DEFAULT)?;
        file.set_len(DEFAULT.len() as u64)?;
    }
    Ok(())
}

/// The parsed file, or `None` if there is none.
fn read(path: &Path) -> Result<Option<File>, String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice(&raw)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

/// The enabled extensions in config order, plus a warning per rejected entry.
/// A missing file means no extensions. An unreadable or invalid file is an error.
pub fn load(path: &Path) -> Result<(Vec<ExtConfig>, Vec<String>), String> {
    match read(path)? {
        Some(file) => Ok(validate(file.extensions, &home())),
        None => Ok((Vec::new(), Vec::new())),
    }
}

/// The `ui` command, `~` expanded. A missing or empty list means no UI configured.
pub fn load_ui(path: &Path) -> Result<Option<Vec<String>>, String> {
    Ok(read(path)?
        .and_then(|f| f.ui)
        .filter(|cmd| !cmd.is_empty())
        .map(|cmd| expand_all(&cmd)))
}

/// The default `model` and the `providers` entries. Both empty if the file is missing.
pub fn load_models(path: &Path) -> Result<(Option<String>, BTreeMap<String, Value>), String> {
    Ok(match read(path)? {
        Some(f) => (
            f.model.filter(|m| !m.is_empty()),
            f.providers.unwrap_or_default(),
        ),
        None => (None, BTreeMap::new()),
    })
}

/// The `cache` setting for `provider`: its own entry's, else the top-level one. True for
/// `"long"`, false for `"default"` or unset.
pub fn load_cache(path: &Path, provider: &str) -> Result<bool, String> {
    let Some(file) = read(path)? else {
        return Ok(false);
    };
    let own = file
        .providers
        .as_ref()
        .and_then(|p| p.get(provider))
        .and_then(|e| e.get("cache"))
        .map(|v| (format!("providers.{provider}.cache"), v));
    let top = file.cache.as_ref().map(|v| ("cache".to_string(), v));
    match own.or(top) {
        None => Ok(false),
        Some((_, v)) if v == "default" => Ok(false),
        Some((_, v)) if v == "long" => Ok(true),
        Some((at, _)) => Err(format!(
            "{}: {at} must be \"default\" or \"long\"",
            path.display()
        )),
    }
}

/// Compaction settings for `provider`/`model`. Defaults if the file is missing.
pub fn load_compaction(
    path: &Path,
    provider: &str,
    model: &str,
) -> Result<compact::Settings, String> {
    let Some(file) = read(path)? else {
        return Ok(compact::Settings::default());
    };
    compact::settings::resolve(
        file.compaction.as_ref(),
        file.providers.as_ref(),
        provider,
        model,
    )
    .map_err(|e| format!("{}: {e}", path.display()))
}

/// Expand a leading `~` in each argument.
pub fn expand_all(args: &[String]) -> Vec<String> {
    let home = home();
    args.iter().map(|a| expand_tilde(a, &home)).collect()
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
        if e.name == "runes" {
            warnings.push("extension name \"runes\" is reserved for runes itself".into());
            continue;
        }
        if !seen.insert(e.name.clone()) {
            warnings.push(format!(
                "extension name {:?} is used twice; only the first runs",
                e.name
            ));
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
        assert_eq!(
            exts[0].command[1],
            "/home/me/.runes/extensions/notify_done.py"
        );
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
                {"name": "b", "command": []},
                {"name": "runes", "command": ["r"]}
            ]}"#,
        );
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].command, ["x"]);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
    }

    #[test]
    fn ui_is_read_with_tilde_expanded() {
        let d = std::env::temp_dir().join(format!("runes-settings-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("config.json");
        std::fs::write(&f, r#"{"ui": ["~/bin/my-ui", "--flag"], "extensions": []}"#).unwrap();
        let ui = load_ui(&f).unwrap().unwrap();
        assert!(
            ui[0].ends_with("/bin/my-ui") && !ui[0].starts_with('~'),
            "{ui:?}"
        );
        assert_eq!(ui[1], "--flag");
        std::fs::write(&f, r#"{"extensions": []}"#).unwrap();
        assert_eq!(load_ui(&f).unwrap(), None);
        std::fs::write(&f, r#"{"ui": []}"#).unwrap();
        assert_eq!(load_ui(&f).unwrap(), None);
        std::fs::write(&f, r#"{"ui": "runes-tui"}"#).unwrap();
        assert!(load_ui(&f).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn generated_config_uses_the_same_settings_as_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("runes-empty-config-{}", std::process::id()));
        let path = dir.join("config.json");
        ensure_config(&path).unwrap();
        assert_eq!(load_ui(&path).unwrap(), None);
        assert_eq!(load_models(&path).unwrap(), (None, BTreeMap::new()));
        let (extensions, warnings) = load(&path).unwrap();
        assert!(extensions.is_empty() && warnings.is_empty());
        assert!(!load_cache(&path, "openai").unwrap());
        assert_eq!(
            load_compaction(&path, "openai", "test").unwrap(),
            compact::Settings::default()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_means_no_extensions() {
        let (exts, warnings) = load(Path::new("/nonexistent/runes/config.json")).unwrap();
        assert!(exts.is_empty() && warnings.is_empty());
    }

    #[test]
    fn the_cache_setting_comes_from_the_provider_then_the_top_level() {
        let dir = std::env::temp_dir().join(format!("runes-settings-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let with = |body: &str| {
            std::fs::write(&path, body).unwrap();
            path.clone()
        };
        assert!(!load_cache(Path::new("/nonexistent/runes/config.json"), "openai").unwrap());
        let p = with(r#"{"cache": "long", "providers": {"openai": {"cache": "default"}}}"#);
        assert!(load_cache(&p, "anthropic").unwrap());
        assert!(!load_cache(&p, "openai").unwrap());
        let p = with(r#"{"providers": {"anthropic": {"cache": "forever"}}}"#);
        assert!(load_cache(&p, "anthropic")
            .unwrap_err()
            .ends_with(r#"providers.anthropic.cache must be "default" or "long""#));
    }
}
