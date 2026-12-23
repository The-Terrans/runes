//! The UI owns filtering and confirmation. The engine owns log access and session lifetime.

use std::path::Path;

use anyhow::{anyhow, bail};
use tokio::task::spawn_blocking;

use super::handoff;
use super::*;
use crate::{runtime, session};

fn fmt_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(ch);
    }
    out
}

impl Server {
    /// Read-only even during a turn. Report only usage already saved by providers.
    pub(super) async fn session_info(&self) -> Result<Value, (i64, String)> {
        let path = self.session_path.clone();
        let stats = spawn_blocking(move || session::stats(&path))
            .await
            .map_err(failed)?
            .map_err(failed)?;
        let mut lines = vec!["Session Info".to_string()];
        if let Some(name) = stats.name {
            lines.push(format!("Name: {name}"));
        }
        lines.extend([
            format!("File: {}", self.session_path.display()),
            format!("ID: {}", self.session_id),
            format!("Project: {}", self.cwd.display()),
            "\nMessages".into(),
            format!("Total: {}", stats.messages),
            format!("User: {}", stats.user),
            format!("Assistant: {}", stats.assistant),
            format!("Tool calls: {}", stats.calls),
            format!("Tool results: {}", stats.results),
            "\nTokens".into(),
        ]);
        if stats.assistant > 0 && stats.reported == 0 {
            lines.push("Usage not reported".into());
        } else {
            if stats.reported < stats.assistant {
                lines.push(format!(
                    "Reported for {} of {} replies",
                    stats.reported, stats.assistant
                ));
            }
            lines.extend([
                format!("Input: {}", fmt_thousands(stats.input)),
                format!("Output: {}", fmt_thousands(stats.output)),
                format!(
                    "Total: {}",
                    fmt_thousands(stats.input.saturating_add(stats.output))
                ),
            ]);
            for (model, count) in stats.by_model {
                lines.push(format!("  {model}: {} tokens", fmt_thousands(count)));
            }
        }
        Ok(json!({"text": lines.join("\n")}))
    }

    pub(super) async fn session_list(&self) -> Result<Value, (i64, String)> {
        let dir = self.host.runes_dir().join("sessions");
        let mut rows: Vec<session::Summary> = spawn_blocking(move || session::list(&dir))
            .await
            .map_err(failed)?
            .map_err(failed)?;
        let run_dir = self
            .daemon_run_dir
            .clone()
            .unwrap_or_else(|| self.host.runes_dir().join("run"));
        let mut live: std::collections::HashMap<String, (bool, bool)> = daemon::others(&run_dir)
            .await
            .into_iter()
            .map(|info| (info.session_id, (info.busy, info.attached)))
            .collect();
        live.insert(
            self.session_id.clone(),
            (self.is_daemon_busy() || self.handoff.is_some(), true),
        );
        for row in &mut rows {
            if let Some(&(busy, attached)) = live.get(&row.id) {
                row.running = true;
                row.busy = busy;
                row.attached = attached;
            }
        }
        serde_json::to_value(rows).map_err(failed)
    }

    pub(super) async fn edit_session(
        &self,
        name: String,
        args: String,
    ) -> Result<Value, (i64, String)> {
        let dir = self.host.runes_dir().join("sessions");
        let current = self.session_id.clone();
        spawn_blocking(move || {
            let arg = args.trim();
            if name == "name" {
                session::rename(&dir, &current, arg)?;
                Ok(json!({"text": "Session named."}))
            } else {
                if arg == current {
                    bail!("Cannot delete the active session. Switch sessions first.");
                }
                session::delete(&dir, arg)?;
                Ok(json!({"text": format!("Deleted session {arg}.")}))
            }
        })
        .await
        .map_err(failed)?
        .map_err(failed)
    }

    /// Open and validate the destination before shutting down the current engine.
    pub(super) async fn prepare_session(
        &self,
        name: &str,
        args: &str,
    ) -> anyhow::Result<runtime::Ready> {
        let dir = self.host.runes_dir();
        let mut cwd = self.cwd.clone();
        let resumed = if name == "resume" {
            let id = args.trim().to_owned();
            if id == self.session_id {
                bail!("This session is already active.");
            }
            if daemon::is_session_running(&dir.join("run"), &id).await {
                bail!("Session {id} is already running in another engine.");
            }
            let (path, target_cwd) = handoff::resolve_stopped_session(dir, &self.cwd, &id).await?;
            cwd = target_cwd;
            Some(session::Session::resume(&path).await?)
        } else {
            if !args.trim().is_empty() {
                bail!("Usage: /new");
            }
            None
        };
        let setup = runtime::Setup::load(dir, None, resumed.as_ref().map(|r| &r.0))
            .map_err(|e| anyhow!(e))?;
        setup.open(cwd, resumed).await
    }

    /// Open a stopped session log for an idle in-process switch after `daemon::others`
    /// already confirmed no live daemon owns `id`.
    pub(super) async fn prepare_stopped_resume(
        &self,
        run_dir: &Path,
        id: &str,
    ) -> anyhow::Result<runtime::Ready> {
        if id == self.session_id {
            bail!("This session is already active.");
        }
        if handoff::is_other_lock_held(run_dir, &self.session_id, id) {
            bail!("Session {id} is already running in another engine.");
        }
        let dir = self.host.runes_dir();
        let (path, cwd) = handoff::resolve_stopped_session(dir, &self.cwd, id).await?;
        let resumed = session::Session::resume(&path).await?;
        let setup = runtime::Setup::load(dir, None, Some(&resumed.0)).map_err(|e| anyhow!(e))?;
        setup.open(cwd, Some(resumed)).await
    }
}

fn failed(e: impl std::fmt::Display) -> (i64, String) {
    (code::FAILED, e.to_string())
}
