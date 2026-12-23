//! The agent's side of compaction: when to run it, the summary request, and the rewrite.

use tokio::sync::{oneshot, watch};

use super::{cancelled, Agent, Event, Fresh, RunReply};
use crate::compact::{self, fmt_tokens, Settings};
use crate::provider::{self, Msg, Role};

/// Why a compaction produced no summary.
pub enum Stop {
    Cancelled,
    Failed(anyhow::Error),
}

/// A finished compaction: how many messages were summarised, and how many kept.
pub struct Compacted {
    pub summarised: usize,
    pub kept: usize,
}

impl Agent {
    /// Turn on automatic compaction with these settings. Without this call, only
    /// counts are tracked. When no model is active yet, compaction starts once
    /// `/model` selects one.
    pub fn enable_compaction(&mut self, settings: Settings) {
        self.compaction_enabled = true;
        if let Some(cfg) = &self.cfg {
            self.window_tokens = settings.context_tokens.or(self.window_tokens);
            self.compaction
                .start(settings, cfg, self.session.history());
        }
    }

    /// Before a model call: compact if the provider's last count is over the limit.
    /// At most once per turn (`done`). Returns false if the user cancelled.
    pub(super) async fn auto_compact(
        &mut self,
        cancel: &mut watch::Receiver<bool>,
        done: &mut bool,
    ) -> bool {
        if *done || !self.compaction.settings.enabled {
            return true;
        }
        let host = self.host.clone();
        let mut notice = |t: String| {
            host.emit(Event::Notice(t));
        };
        let Some(window) = self.compaction.window(&mut self.session, &mut notice).await else {
            return true;
        };
        let Some(used) = self.compaction.last.map(|u| u.total()) else {
            return true;
        };
        if used <= self.compaction.settings.limit(window) {
            return true;
        }

        *done = true;
        self.emit(Event::Notice(format!(
            "compacting the conversation ({} of {} tokens)…",
            fmt_tokens(used),
            fmt_tokens(window)
        )));
        match self.compact(None, cancel).await {
            Ok(Some(c)) => self.emit(Event::Notice(format!(
                "compacted: {} older messages summarised, {} kept",
                c.summarised, c.kept
            ))),
            Ok(None) => self.emit(Event::Notice(
                "compaction skipped: only the newest messages are left".into(),
            )),
            Err(Stop::Cancelled) => return false,
            Err(Stop::Failed(e)) => self.emit(Event::Notice(format!(
                "compaction failed: {e:#}; continuing with the full conversation"
            ))),
        }
        true
    }

    /// `/compact [focus]`: compact now, whatever the size. The reply carries no text;
    /// the result is a `notice`, as for automatic compaction.
    pub(super) async fn compact_command(
        &mut self,
        focus: Option<String>,
        mut cancel: watch::Receiver<bool>,
        reply: oneshot::Sender<Result<RunReply, String>>,
    ) -> bool {
        let result = match self.compact(focus.as_deref(), &mut cancel).await {
            Ok(Some(c)) => {
                self.settle();
                self.emit(Event::Notice(format!(
                    "compacted: {} older messages summarised, {} kept",
                    c.summarised, c.kept
                )));
                Ok(RunReply {
                    text: None,
                    turn: false,
                })
            }
            Ok(None) => Err("nothing to compact: only the newest messages are left".into()),
            Err(Stop::Cancelled) => Err("/compact cancelled".into()),
            Err(Stop::Failed(e)) => Err(format!("compaction failed: {e:#}")),
        };
        let ok = result.is_ok();
        *self.active_cancel.lock().unwrap() = None;
        let _ = reply.send(result);
        ok
    }

    /// Summarise the older part of the conversation and keep the newest messages.
    /// `Ok(None)` when there is nothing older to summarise. On cancel or failure,
    /// nothing changes.
    pub(super) async fn compact(
        &mut self,
        focus: Option<&str>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Option<Compacted>, Stop> {
        let Some(cfg) = &self.cfg else {
            return Err(Stop::Failed(anyhow::anyhow!("{}", crate::config::NO_MODEL)));
        };
        let Some(cut) = compact::split(
            &self.msgs,
            &self.compaction.usages,
            self.compaction.last,
            self.compaction.settings.keep_tokens,
        ) else {
            return Ok(None);
        };
        let request = compact::summary_request(&self.msgs[1..cut], focus);
        let mut quiet = |_: provider::StreamDelta<'_>| {};
        let reply = tokio::select! {
            biased;
            _ = cancelled(cancel) => return Err(Stop::Cancelled),
            r = provider::stream_chat(&self.host, cfg, &request, &[], provider::ThinkingLevel::Default, &mut quiet) => r,
        };
        let summary = reply.map_err(Stop::Failed)?.text;
        if summary.trim().is_empty() {
            return Err(Stop::Failed(anyhow::anyhow!("the summary was empty")));
        }

        let before = self.compaction.last.map(|u| u.total());
        let kept = self.msgs.split_off(cut);
        let summarised = self.msgs.len() - 1;
        self.msgs.truncate(1);
        self.msgs.push(compact::summary_msg(&summary));
        self.msgs.extend(kept);
        let kept = self.msgs.len() - 2;
        let kept_replies = self.msgs[2..]
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        super::rebase_thinking_after_compaction(&mut self.thinking_text, summarised);
        self.compaction.compacted(kept_replies);
        self.fresh = Some(Fresh::Compacted);
        if let Err(e) = self.session.append_compaction(&summary, kept, before).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        self.emit_context();
        Ok(Some(Compacted { summarised, kept }))
    }

    /// Record a full model reply and its count.
    pub(super) async fn push_reply(&mut self, m: Msg, usage: Option<provider::Usage>) {
        if let Err(e) = self.session.append_reply(&m, usage).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        self.msgs.push(m);
        let host = self.host.clone();
        self.compaction.on_reply(usage, &mut |t| {
            host.emit(Event::Notice(t));
        });
        if self.window_tokens.is_none() {
            if let Some(w) = self.compaction.current_window() {
                self.window_tokens = Some(w);
            } else if let Some(cfg) = &self.cfg {
                self.window_tokens = cfg.models.get().await.context_tokens;
            }
        }
        self.emit_context();
    }
}
