use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;
use tokio::io::AsyncWriteExt;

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

    pub async fn latest_id() -> Result<Option<String>> {
        let mut entries = match tokio::fs::read_dir(dir()).await {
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
        Ok(ids.pop())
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
