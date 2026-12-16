//! `~/.runes/auth.json`: one API key per provider, readable only by its owner.
//!
//! ```json
//! { "anthropic": { "api_key": "sk-ant-..." } }
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    api_key: Option<String>,
}

/// The key saved for `provider`. `Ok(None)` if the file or the entry is missing.
/// A file other users can read is refused, like `ssh` refuses such a private key.
pub fn key(path: &Path, shown: &str, provider: &str) -> Result<Option<String>, String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{shown}: {e}")),
    };
    if shared(path)? {
        return Err(format!(
            "{shown} is readable by other users. Run: chmod 600 {shown}"
        ));
    }
    let entries: BTreeMap<String, Entry> =
        serde_json::from_slice(&raw).map_err(|e| format!("{shown}: {e}"))?;
    Ok(entries
        .get(provider)
        .and_then(|e| e.api_key.clone())
        .filter(|k| !k.is_empty()))
}

#[cfg(unix)]
fn shared(path: &Path) -> Result<bool, String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .permissions()
        .mode();
    Ok(mode & 0o077 != 0)
}

#[cfg(not(unix))]
fn shared(_: &Path) -> Result<bool, String> {
    Ok(false)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn write(name: &str, body: &str, mode: u32) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("runes-auth-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn reads_the_key_for_one_provider() {
        let path = write(
            "ok",
            r#"{"anthropic": {"api_key": "sk-ant-1"}, "gemini": {"api_key": ""}}"#,
            0o600,
        );
        assert_eq!(
            key(&path, "a", "anthropic").unwrap().as_deref(),
            Some("sk-ant-1")
        );
        assert_eq!(key(&path, "a", "gemini").unwrap(), None);
        assert_eq!(key(&path, "a", "openai").unwrap(), None);
    }

    #[test]
    fn a_missing_file_has_no_keys() {
        let path = std::env::temp_dir().join("runes-auth-none/auth.json");
        assert_eq!(key(&path, "a", "openai").unwrap(), None);
    }

    #[test]
    fn a_file_others_can_read_is_refused() {
        let path = write("shared", r#"{"openai": {"api_key": "sk-1"}}"#, 0o644);
        assert_eq!(
            key(&path, "~/.runes/auth.json", "openai").unwrap_err(),
            "~/.runes/auth.json is readable by other users. Run: chmod 600 ~/.runes/auth.json"
        );
    }

    #[test]
    fn bad_json_names_the_file() {
        let path = write("bad", "{", 0o600);
        assert!(key(&path, "~/.runes/auth.json", "openai")
            .unwrap_err()
            .starts_with("~/.runes/auth.json: "));
    }
}
