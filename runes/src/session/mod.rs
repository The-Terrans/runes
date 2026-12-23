//! JSONL session logs in `~/.runes/sessions/<project-slug>/<id>.jsonl`.

mod find;
mod id;
mod replay;
mod stats;
mod store;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::ext::now_ms;
use crate::provider::{Msg, Usage};

pub use find::session_cwd;
pub use replay::History;
pub use stats::stats;
pub use store::{delete, exact, list, remove_if_empty, rename, Summary};

/// A section's last line determines both its contents and its position.
/// An empty line for that extension removes its section.
pub fn set_section(sections: &mut Vec<(String, String)>, name: &str, text: &str) {
    sections.retain(|(from, _)| from != name);
    if !text.is_empty() {
        sections.push((name.into(), text.into()));
    }
}

/// How many random suffixes `create` tries before giving up.
const ATTEMPTS: usize = 5;

pub struct Session {
    pub id: String,
    path: PathBuf,
    file: tokio::fs::File,
    /// What the log held when it was opened; empty for a new session.
    history: History,
}

fn dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".runes").join("sessions")
}

impl Session {
    /// Create a new session log under `d`.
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
        random: &mut (dyn FnMut() -> std::io::Result<[u8; 3]> + Send),
    ) -> Result<Self> {
        let project = d.join(id::slug(cwd));
        tokio::fs::create_dir_all(&project)
            .await
            .with_context(|| format!("creating {}", project.display()))?;
        for _ in 0..ATTEMPTS {
            let id = id::make(now, random().context("reading random bytes")?)?;
            let path = project.join(format!("{id}.jsonl"));
            let opened = std::fs::OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(&path);
            let file = match opened {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            };
            file.try_lock_shared()
                .with_context(|| format!("locking session {}", path.display()))?;
            let mut file = tokio::fs::File::from_std(file);
            let meta = json!({
                "type": "meta",
                "model": model,
                "cwd": cwd.to_string_lossy(),
                "created": id,
            });
            file.write_all(format!("{meta}\n").as_bytes()).await?;
            file.flush().await?;
            return Ok(Self {
                id,
                path,
                file,
                history: History::default(),
            });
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

    /// Open an existing log to append to, with the messages it holds, compactions
    /// applied. Counts and saved windows stay available through `history`.
    pub async fn resume(path: &Path) -> Result<(Self, Vec<Msg>)> {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .with_context(|| format!("reading session {}", path.display()))?;
        file.try_lock_shared()
            .with_context(|| format!("locking session {}", path.display()))?;
        let raw = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading session {}", path.display()))?;
        let mut history = replay::parse(&raw);
        let msgs = std::mem::take(&mut history.msgs);
        let file = tokio::fs::File::from_std(file);
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok((
            Self {
                id,
                path: path.to_path_buf(),
                file,
                history,
            },
            msgs,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Counts and saved windows as of opening. `msgs` is empty: `resume` returned them.
    pub fn history(&self) -> &History {
        &self.history
    }

    pub async fn append(&mut self, m: &Msg) -> Result<()> {
        self.append_reply(m, None).await
    }

    /// A message, with the provider's count when there is one.
    pub async fn append_reply(&mut self, m: &Msg, usage: Option<Usage>) -> Result<()> {
        let mut line = json!({ "type": "message", "message": m });
        if let Some(u) = usage {
            line["usage"] = serde_json::to_value(u)?;
        }
        self.write(&line).await
    }

    /// Keep earlier turns in the log, but not in the next conversation on resume.
    pub async fn append_clear(&mut self) -> Result<()> {
        self.write(&json!({"type": "clear"})).await
    }

    /// Record a mid-session model switch so `--resume` restores the latest model.
    pub async fn append_model(&mut self, model: &str) -> Result<()> {
        self.write(&json!({"type": "model", "model": model, "ts": now_ms()}))
            .await
    }

    /// Record a mid-session thinking level change so `--resume` restores it.
    pub async fn append_thinking(
        &mut self,
        thinking: crate::provider::ThinkingLevel,
    ) -> Result<()> {
        self.write(&json!({"type": "thinking", "thinking": thinking, "ts": now_ms()}))
            .await
    }

    /// Record UI-only streamed thinking from a provider step.
    pub async fn append_thinking_text(&mut self, text: &str) -> Result<()> {
        self.write(&json!({"type": "thinking_text", "text": text}))
            .await
    }

    /// Remove deleted sections, then replay the changed suffix in its new order.
    pub async fn append_sections(
        &mut self,
        old: &[(String, String)],
        new: &[(String, String)],
    ) -> Result<()> {
        let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        for (name, _) in &old[prefix..] {
            if !new.iter().any(|(from, _)| from == name) {
                self.append_section(name, "").await?;
            }
        }
        for (name, text) in &new[prefix..] {
            self.append_section(name, text).await?;
        }
        Ok(())
    }

    async fn append_section(&mut self, name: &str, text: &str) -> Result<()> {
        self.write(&json!({"type": "system_section", "from": name, "text": text, "ts": now_ms()}))
            .await
    }

    /// The messages so far became `summary` plus the last `kept` of them.
    pub async fn append_compaction(
        &mut self,
        summary: &str,
        kept: usize,
        before_tokens: Option<u64>,
    ) -> Result<()> {
        let mut line = json!({ "type": "compaction", "summary": summary, "kept": kept });
        if let Some(n) = before_tokens {
            line["before_tokens"] = n.into();
        }
        self.write(&line).await
    }

    /// The provider reported this context window for `provider`/`model`.
    pub async fn append_window(&mut self, provider: &str, model: &str, tokens: u64) -> Result<()> {
        let line = json!({
            "type": "context_window",
            "provider": provider,
            "model": model,
            "context_tokens": tokens,
        });
        self.write(&line).await
    }

    async fn write(&mut self, line: &serde_json::Value) -> Result<()> {
        self.file.write_all(format!("{line}\n").as_bytes()).await?;
        self.file.flush().await?;
        Ok(())
    }
}
