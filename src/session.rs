use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::provider::Msg;

pub struct Session {
    pub id: String,
    path: PathBuf,
    file: tokio::fs::File,
}

fn dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".runes").join("sessions")
}

/// The `cwd` in a session log's first line (the `meta` entry), if it has one.
async fn session_cwd(path: &Path) -> Option<String> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut first = String::new();
    tokio::io::BufReader::new(file)
        .read_line(&mut first)
        .await
        .ok()?;
    let meta: serde_json::Value = serde_json::from_str(&first).ok()?;
    (meta["type"] == "meta").then(|| meta["cwd"].as_str().map(String::from))?
}

impl Session {
    pub async fn create(model: &str, cwd: &Path) -> Result<Self> {
        Self::create_in(&dir(), model, cwd).await
    }

    /// Like `create`, but in an explicit directory. Lets tests stay out of `~/.runes`.
    pub async fn create_in(d: &Path, model: &str, cwd: &Path) -> Result<Self> {
        tokio::fs::create_dir_all(d).await?;
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            .to_string();
        let path = d.join(format!("{id}.jsonl"));
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await?;
        let meta = json!({
            "type": "meta",
            "model": model,
            "cwd": cwd.to_string_lossy(),
            "created": id,
        });
        file.write_all(format!("{meta}\n").as_bytes()).await?;
        file.flush().await?;
        Ok(Self { id, path, file })
    }

    pub async fn resume(id: &str) -> Result<(Self, Vec<Msg>)> {
        let path = dir().join(format!("{id}.jsonl"));
        let raw = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("no session {id} at {}", path.display()))?;
        let mut msgs = Vec::new();
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if v["type"] == "message" {
                if let Ok(m) = serde_json::from_value::<Msg>(v["message"].clone()) {
                    msgs.push(m);
                }
            }
        }
        let file = tokio::fs::OpenOptions::new().append(true).open(&path).await?;
        Ok((
            Self {
                id: id.to_string(),
                path,
                file,
            },
            msgs,
        ))
    }

    /// The newest session started in `cwd`, for `--continue`.
    pub async fn latest_id(cwd: &Path) -> Result<Option<String>> {
        Self::latest_id_in(&dir(), cwd).await
    }

    async fn latest_id_in(d: &Path, cwd: &Path) -> Result<Option<String>> {
        let mut entries = match tokio::fs::read_dir(d).await {
            Ok(e) => e,
            Err(_) => return Ok(None),
        };
        let mut ids = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".jsonl") {
                if stem.chars().all(|c| c.is_ascii_digit()) {
                    ids.push(stem.to_string());
                }
            }
        }
        ids.sort_by_key(|s| s.parse::<u64>().unwrap_or(0));
        let want = cwd.to_string_lossy();
        for id in ids.into_iter().rev() {
            if session_cwd(&d.join(format!("{id}.jsonl"))).await.as_deref() == Some(&*want) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn append(&mut self, m: &Msg) -> Result<()> {
        let line = serde_json::to_string(&json!({ "type": "message", "message": m }))?;
        self.file.write_all(format!("{line}\n").as_bytes()).await?;
        self.file.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn continue_picks_the_newest_session_from_the_same_directory() {
        let d = std::env::temp_dir().join(format!("runes-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let meta = |cwd: &str| format!("{}\n", json!({"type": "meta", "model": "m", "cwd": cwd, "created": "1"}));
        std::fs::write(d.join("100.jsonl"), meta("/work/a")).unwrap();
        std::fs::write(d.join("200.jsonl"), meta("/work/b")).unwrap();
        std::fs::write(d.join("300.jsonl"), meta("/work/a")).unwrap();
        std::fs::write(d.join("400.jsonl"), "not json\n").unwrap();
        std::fs::write(d.join("500.jsonl"), "").unwrap();

        let latest = |cwd: &'static str| Session::latest_id_in(&d, Path::new(cwd));
        assert_eq!(latest("/work/a").await.unwrap().as_deref(), Some("300"));
        assert_eq!(latest("/work/b").await.unwrap().as_deref(), Some("200"));
        assert_eq!(latest("/work/c").await.unwrap(), None, "no match: start a new session");
        assert_eq!(latest("/work").await.unwrap(), None, "a parent directory is not a match");
        let _ = std::fs::remove_dir_all(&d);
    }
}
