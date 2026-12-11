//! JSONL session logs in `~/.runes/sessions/<project-slug>/<id>.jsonl`.

mod find;
mod id;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::provider::Msg;

/// How many random suffixes `create` tries before giving up.
const ATTEMPTS: usize = 5;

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
        Self::create_with(d, model, cwd, SystemTime::now(), &mut id::random_suffix).await
    }

    /// Like `create_in`, with the clock and random source given, so tests can force
    /// same-second starts and suffix collisions. Never opens an existing file: a taken
    /// id gets a new suffix, up to `ATTEMPTS` tries.
    async fn create_with(
        d: &Path,
        model: &str,
        cwd: &Path,
        now: SystemTime,
        random: &mut dyn FnMut() -> std::io::Result<[u8; 3]>,
    ) -> Result<Self> {
        let project = d.join(id::slug(cwd));
        tokio::fs::create_dir_all(&project)
            .await
            .with_context(|| format!("creating {}", project.display()))?;
        for _ in 0..ATTEMPTS {
            let id = id::make(now, random().context("reading random bytes")?)?;
            let path = project.join(format!("{id}.jsonl"));
            let opened = tokio::fs::OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(&path)
                .await;
            let mut file = match opened {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            };
            let meta = json!({
                "type": "meta",
                "model": model,
                "cwd": cwd.to_string_lossy(),
                "created": id,
            });
            file.write_all(format!("{meta}\n").as_bytes()).await?;
            file.flush().await?;
            return Ok(Self { id, path, file });
        }
        bail!(
            "could not create a new session log in {}: {ATTEMPTS} random ids were all taken",
            project.display()
        )
    }

    /// The log for `--resume <part>`: the full id or any unique part of it.
    pub async fn find(part: &str) -> Result<PathBuf> {
        find::by_id_in(&dir(), part).await
    }

    /// The newest session started in `cwd`, for `--continue`.
    pub async fn latest(cwd: &Path) -> Result<Option<PathBuf>> {
        find::latest_in(&dir(), cwd).await
    }

    /// Open an existing log to append to, with the messages it holds.
    pub async fn resume(path: &Path) -> Result<(Self, Vec<Msg>)> {
        let raw = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading session {}", path.display()))?;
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
        let file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .await?;
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok((
            Self {
                id,
                path: path.to_path_buf(),
                file,
            },
            msgs,
        ))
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
