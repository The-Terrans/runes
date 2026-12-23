//! The agent loop. Runs in its own task, takes commands, and reports `Event`s.
//! It never prints: the TUI and the plain REPL decide how events look.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use runes_protocol::provider::ThinkingLevel;
use runes_protocol::ui::{ContextInfo, Snapshot, ThinkingText};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::compact;
use crate::config::{Config, Kind};
use crate::ext::{Decision, Host};
use crate::models;
use crate::provider::{self, Msg, Role, ToolCall};
use crate::session::Session;
use crate::tools;

mod compaction;
mod pending;
mod protocol;
#[cfg(test)]
pub(crate) mod tests;
mod turn_start;

pub use pending::{PendingQueue, QueueError};
pub use protocol::*;
pub use turn_start::Fresh;

const MAX_STEPS: usize = 40;
const SUMMARY_CHARS: usize = 110;

pub struct Agent {
    cfg: Option<Config>,
    msgs: Vec<Msg>,
    /// UI-only streamed thinking blocks positioned against `msgs[1..]`.
    thinking_text: Vec<ThinkingText>,
    sections: Vec<(String, String)>,
    fresh: Option<Fresh>,
    cwd: PathBuf,
    session: Session,
    host: Arc<Host>,
    /// The conversation between turns, without the system prompt. A UI's `snapshot`
    /// reads it; the turn in progress is tracked from events instead.
    settled: Arc<Mutex<Snapshot>>,
    /// Pending steering and follow-up messages for this session.
    pending: Arc<Mutex<PendingQueue>>,
    /// Cancel switch of the currently running turn, shared with the UI server.
    active_cancel: Arc<Mutex<Option<watch::Sender<bool>>>>,
    /// Token counts and the context window, for compaction.
    compaction: compact::State,
    compaction_enabled: bool,
    /// User-selected reasoning effort for subsequent turns.
    thinking: ThinkingLevel,
    /// Active model's known context window in tokens, for UI metadata.
    window_tokens: Option<u64>,
}

/// Process commands until every sender is dropped. While a prompt or `/command`
/// runs, UI answers are still delivered; other commands wait their turn.
pub async fn run(mut agent: Agent, mut commands: mpsc::Receiver<Command>) {
    let host = agent.host.clone();
    let pending = agent.pending();
    let active_cancel = agent.active_cancel();
    let mut backlog = VecDeque::new();
    let mut open = true;
    loop {
        let cmd = match backlog.pop_front() {
            Some(c) => c,
            None => match commands.recv().await {
                Some(c) => c,
                None => break,
            },
        };
        let agent = &mut agent;
        let mut work: Pin<Box<dyn Future<Output = bool> + Send + '_>> = match cmd {
            Command::Answer { id, reply } => {
                host.answer(id, reply);
                continue;
            }
            Command::Clear => {
                agent.clear().await;
                continue;
            }
            Command::SwitchModel {
                cfg,
                compaction,
                reply,
            } => {
                agent.switch_model(cfg, compaction, reply).await;
                continue;
            }
            Command::ThinkingOptions { reply } => {
                agent.thinking_options(reply).await;
                continue;
            }
            Command::SetThinking { level, reply } => {
                agent.set_thinking(level, reply).await;
                continue;
            }
            Command::Prompt { text, cancel } => {
                Box::pin(async move { agent.prompt(&text, cancel).await == Outcome::Done })
            }
            Command::Run {
                name,
                args,
                cancel,
                reply,
            } => Box::pin(agent.command(name, args, cancel, reply)),
            Command::Compact {
                focus,
                cancel,
                reply,
            } => Box::pin(agent.compact_command(focus, cancel, reply)),
            Command::DrainQueue => {
                let Some(next) = agent.pop_queued_turn() else {
                    continue;
                };
                let (cancel_tx, cancel_rx) = watch::channel(false);
                *active_cancel.lock().unwrap() = Some(cancel_tx);
                Box::pin(async move { agent.prompt(&next.text, cancel_rx).await == Outcome::Done })
            }
        };
        let should_drain = loop {
            tokio::select! {
                done = &mut work => break done,
                cmd = commands.recv(), if open => match cmd {
                    Some(Command::Answer { id, reply }) => host.answer(id, reply),
                    Some(other) => backlog.push_back(other),
                    None => open = false,
                },
            }
        };
        if should_drain && open {
            if !pending.lock().unwrap().is_empty() {
                backlog.push_front(Command::DrainQueue);
            }
        } else {
            backlog.retain(|c| !matches!(c, Command::DrainQueue));
        }
        if !open && backlog.is_empty() {
            break;
        }
    }
}

impl Agent {
    pub fn new(
        cfg: Option<Config>,
        mut msgs: Vec<Msg>,
        cwd: PathBuf,
        session: Session,
        host: Arc<Host>,
    ) -> Self {
        // Rebuild the base for this cwd, but never reorder saved sections on resume.
        msgs.retain(|m| m.role != Role::System);
        let fresh = msgs.is_empty().then_some(Fresh::SessionStart);
        let sections = session.history().sections.clone();
        let mut thinking_text = session.history().thinking_text.clone();
        msgs.insert(0, turn_start::system_message(&cwd, &sections));
        let repaired = close_dangling_tool_calls(&mut msgs, &mut thinking_text);
        if repaired > 0 {
            host.emit(Event::Notice(format!(
                "{repaired} tool call(s) from the previous run never finished; marked as interrupted"
            )));
        }
        let settled = Arc::new(Mutex::new(Snapshot {
            messages: msgs[1..].to_vec(),
            thinking_text: thinking_text.clone(),
            running: None,
        }));
        let (provider, model) = cfg
            .as_ref()
            .map(|c| (c.provider.as_str(), c.model.as_str()))
            .unwrap_or(("", ""));
        let thinking = session.history().thinking.unwrap_or_default();
        let window_tokens = if provider.is_empty() {
            None
        } else {
            session.history().window(provider, model)
        };
        let compaction = compact::State::new(provider, model, session.history());
        Self {
            cfg,
            msgs,
            thinking_text,
            sections,
            fresh,
            cwd,
            session,
            host,
            settled,
            pending: Arc::new(Mutex::new(PendingQueue::new())),
            active_cancel: Arc::new(Mutex::new(None)),
            compaction,
            compaction_enabled: false,
            thinking,
            window_tokens,
        }
    }

    pub fn thinking(&self) -> ThinkingLevel {
        self.thinking
    }

    pub fn context_info(&self) -> ContextInfo {
        ContextInfo {
            used_tokens: self.compaction.last.map(|u| u.total()),
            window_tokens: self.compaction.current_window().or(self.window_tokens),
        }
    }

    pub(super) fn emit_context(&self) {
        self.emit(Event::ContextUpdated {
            context: self.context_info(),
        });
    }

    async fn switch_model(
        &mut self,
        cfg: Config,
        compaction: compact::Settings,
        reply: oneshot::Sender<Result<RunReply, String>>,
    ) {
        let spec = cfg.spec();
        if let Err(e) = self.session.append_model(&spec).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        let settings = if self.compaction_enabled {
            compaction
        } else {
            compact::Settings::off()
        };
        let mut window_tokens = settings
            .context_tokens
            .or_else(|| self.session.history().window(&cfg.provider, &cfg.model));
        let supported = if cfg.kind == Kind::Extension {
            let info = cfg.models.get().await;
            if window_tokens.is_none() {
                window_tokens = info.context_tokens;
            }
            Some(models::supported_levels(&info))
        } else {
            None
        };
        self.compaction
            .switch_model(settings, &cfg, self.session.history());
        self.window_tokens = window_tokens;
        self.cfg = Some(cfg);
        self.emit(Event::ModelChanged {
            model: spec.clone(),
        });
        if let Some(levels) = supported {
            if self.thinking != ThinkingLevel::Default && !levels.contains(&self.thinking) {
                let prev = self.thinking;
                self.thinking = ThinkingLevel::Default;
                if let Err(e) = self.session.append_thinking(ThinkingLevel::Default).await {
                    self.emit(Event::Notice(format!("session write failed: {e:#}")));
                }
                self.emit(Event::ThinkingChanged {
                    thinking: ThinkingLevel::Default,
                });
                self.emit(Event::Notice(format!(
                    "thinking level \"{prev}\" is not supported by {spec}; reset to default"
                )));
            }
            self.emit(Event::ThinkingOptions { levels });
        } else {
            self.emit(Event::ThinkingOptions {
                levels: ThinkingLevel::STANDARD.to_vec(),
            });
        }
        self.emit_context();
        let _ = reply.send(Ok(RunReply {
            text: Some(format!("Switched model to {spec}.")),
            turn: false,
        }));
    }

    async fn thinking_options(&self, reply: oneshot::Sender<Result<Vec<ThinkingLevel>, String>>) {
        let levels = match &self.cfg {
            Some(cfg) => models::supported_levels(&cfg.models.get().await),
            None => ThinkingLevel::STANDARD.to_vec(),
        };
        let _ = reply.send(Ok(levels));
    }

    async fn set_thinking(
        &mut self,
        level: ThinkingLevel,
        reply: oneshot::Sender<Result<RunReply, String>>,
    ) {
        if let Some(cfg) = &self.cfg {
            let spec = cfg.spec();
            let info = cfg.models.get().await;
            let supported = models::supported_levels(&info);
            if !supported.contains(&level) {
                let msg = if info.thinking == Some(models::Thinking::None) {
                    format!("{spec} does not support thinking.")
                } else {
                    let names: Vec<_> = supported.iter().map(|l| l.as_str()).collect();
                    format!(
                        "{spec} does not support thinking level \"{level}\". Supported: {}",
                        names.join(", ")
                    )
                };
                let _ = reply.send(Err(msg));
                return;
            }
        }
        if let Err(e) = self.session.append_thinking(level).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        self.thinking = level;
        self.emit(Event::ThinkingChanged { thinking: level });
        let _ = reply.send(Ok(RunReply {
            text: Some(format!("Thinking set to {level}.")),
            turn: false,
        }));
    }

    /// The conversation as of the last turn boundary, without the system prompt.
    pub fn transcript(&self) -> Arc<Mutex<Snapshot>> {
        self.settled.clone()
    }

    /// Pending steering and follow-up messages for this session.
    pub fn pending(&self) -> Arc<Mutex<PendingQueue>> {
        self.pending.clone()
    }

    /// Cancel switch of the currently running turn, if any.
    pub fn active_cancel(&self) -> Arc<Mutex<Option<watch::Sender<bool>>>> {
        self.active_cancel.clone()
    }

    fn pop_queued_turn(&self) -> Option<runes_protocol::ui::QueuedMessage> {
        let next = self.pending.lock().unwrap().pop_next_after_turn()?;
        self.emit(Event::QueueChanged);
        Some(next)
    }

    /// Drain pending steering messages, append them to the conversation and session log,
    /// and notify the UI. Returns true if at least one steering message was delivered.
    async fn deliver_steers(&mut self) -> bool {
        let steers = self.pending.lock().unwrap().drain_steers();
        if steers.is_empty() {
            return false;
        }
        self.emit(Event::QueueChanged);
        for msg in steers {
            self.push(Msg::user(msg.text.clone())).await;
            self.emit(Event::Notice(format!("Steering: {}", msg.text)));
        }
        true
    }

    fn settle(&self) {
        *self.settled.lock().unwrap() = Snapshot {
            messages: self.msgs[1..].to_vec(),
            thinking_text: self.thinking_text.clone(),
            running: None,
        };
    }

    /// A model reply, marked with the provider and model that wrote it, so its `extra`
    /// only ever goes back to them.
    fn reply(&self, text: String, calls: Vec<ToolCall>, extra: Option<Value>) -> Msg {
        Msg {
            provider: self.cfg.as_ref().map(|c| c.provider.clone()),
            model: self.cfg.as_ref().map(|c| c.model.clone()),
            extra,
            ..Msg::assistant(text, calls)
        }
    }

    /// Run one user prompt to completion, cancellation, or failure.
    /// Always ends with exactly one `Event::TurnEnd`.
    pub async fn prompt(&mut self, input: &str, cancel: watch::Receiver<bool>) -> Outcome {
        self.host.ready().await;
        let started = Instant::now();
        self.emit(Event::TurnStart {
            prompt: input.to_string(),
        });
        let outcome = match self.turn(input, cancel).await {
            Ok(outcome) => outcome,
            Err(e) => {
                self.emit(Event::Error(format!("{e:#}")));
                Outcome::Failed
            }
        };
        let elapsed = started.elapsed();
        // Before TurnEnd, so a snapshot taken after it includes the whole turn.
        self.settle();
        *self.active_cancel.lock().unwrap() = None;
        self.emit(Event::TurnEnd { elapsed, outcome });
        self.host.turn_end(outcome, elapsed);
        outcome
    }

    /// Run an extension's `/command`. If its reply has a `prompt`, run that as a turn.
    pub async fn command(
        &mut self,
        name: String,
        args: String,
        mut cancel: watch::Receiver<bool>,
        reply: oneshot::Sender<Result<RunReply, String>>,
    ) -> bool {
        self.host.ready().await;
        let result = tokio::select! {
            biased;
            _ = cancelled(&mut cancel) => Err(format!("/{name} cancelled")),
            r = self.host.run_command(&name, &args) => r.map_err(|e| format!("{e:#}")),
        };
        match result {
            Err(e) => {
                *self.active_cancel.lock().unwrap() = None;
                let _ = reply.send(Err(e));
                false
            }
            Ok(r) => {
                if r.prompt.is_none() {
                    *self.active_cancel.lock().unwrap() = None;
                }
                let _ = reply.send(Ok(RunReply {
                    text: r.text,
                    turn: r.prompt.is_some(),
                }));
                if let Some(prompt) = r.prompt {
                    self.prompt(&prompt, cancel).await == Outcome::Done
                } else {
                    true
                }
            }
        }
    }

    async fn turn(&mut self, input: &str, mut cancel: watch::Receiver<bool>) -> Result<Outcome> {
        if self.cfg.is_none() {
            anyhow::bail!("{}", crate::config::NO_MODEL);
        }
        let mut specs = tools::specs();
        specs.extend(self.host.tool_specs());
        let mut compacted = false;

        for step in 0..MAX_STEPS {
            if is_cancelled(&cancel) {
                return Ok(Outcome::Cancelled);
            }
            if !self.auto_compact(&mut cancel, &mut compacted).await {
                return Ok(Outcome::Cancelled);
            }

            if step == 0 {
                if let Err(outcome) = self.start_turn(input, &mut cancel).await {
                    return Ok(outcome);
                }
            } else {
                self.deliver_steers().await;
            }

            let Some(cfg) = self.cfg.as_ref() else {
                anyhow::bail!("{}", crate::config::NO_MODEL);
            };
            let mut partial = String::new();
            let mut thinking = String::new();
            let streamed = {
                let host = self.host.clone();
                let mut on_delta = |d: provider::StreamDelta<'_>| match d {
                    provider::StreamDelta::Text(t) => {
                        partial.push_str(t);
                        host.emit(Event::Text(t.to_string()));
                    }
                    provider::StreamDelta::Thinking(t) => {
                        thinking.push_str(t);
                        host.emit(Event::Thinking(t.to_string()));
                    }
                };
                tokio::select! {
                    biased;
                    _ = cancelled(&mut cancel) => None,
                    r = provider::stream_chat(&self.host, cfg, &self.msgs, &specs, self.thinking, &mut on_delta) => Some(r),
                }
            };
            if !thinking.is_empty() {
                self.push_thinking_text(thinking).await;
            }

            let Some(result) = streamed else {
                // Keep what the user already saw, and tell the model it was cut off.
                if !partial.trim().is_empty() {
                    let text = format!("{}\n\n[interrupted by the user]", partial.trim_end());
                    self.push(self.reply(text, Vec::new(), None)).await;
                }
                return Ok(Outcome::Cancelled);
            };
            let provider::Reply {
                text,
                calls,
                usage,
                extra,
                notices,
                cut_off,
            } = result?;
            for n in notices {
                self.emit(Event::Notice(n));
            }

            if !text.is_empty() || !calls.is_empty() || extra.is_some() {
                self.push_reply(self.reply(text, calls.clone(), extra), usage)
                    .await;
            }

            // A cut-off reply has no calls left to run: the turn ends here.
            if let Some(why) = cut_off {
                self.emit(Event::Notice(why));
                return Ok(Outcome::Done);
            }
            if calls.is_empty() {
                if step + 1 < MAX_STEPS && !is_cancelled(&cancel) && self.deliver_steers().await {
                    continue;
                }
                return Ok(Outcome::Done);
            }

            // Every tool call needs a result, even ones that never run,
            // or the provider rejects the next request.
            for (i, call) in calls.iter().enumerate() {
                if is_cancelled(&cancel) {
                    self.skip(&calls[i..]).await;
                    return Ok(Outcome::Cancelled);
                }
                if !self.run_tool(call, &mut cancel).await {
                    self.skip(&calls[i + 1..]).await;
                    return Ok(Outcome::Cancelled);
                }
            }
        }

        self.emit(Event::Notice(format!(
            "stopped after {MAX_STEPS} steps without a final answer"
        )));
        Ok(Outcome::StepLimit)
    }

    /// Run one tool call and record its result. Returns false if it was cancelled.
    async fn run_tool(&mut self, call: &ToolCall, cancel: &mut watch::Receiver<bool>) -> bool {
        self.emit(Event::ToolStart {
            id: call.id.clone(),
            name: call.function.name.clone(),
            args: call.function.arguments.clone(),
        });

        let ran = tokio::select! {
            biased;
            _ = cancelled(cancel) => None,
            r = self.call_tool(call) => Some(r),
        };
        let Some((ok, summary, body)) = ran else {
            self.emit(Event::ToolEnd {
                id: call.id.clone(),
                ok: false,
                summary: "cancelled".into(),
            });
            self.push(Msg::tool(&call.id, "Cancelled by the user while running."))
                .await;
            return false;
        };

        self.emit(Event::ToolEnd {
            id: call.id.clone(),
            ok,
            summary,
        });
        self.push(Msg::tool(&call.id, body)).await;
        true
    }

    /// Extension hooks around one tool run. Returns `(ok, summary, body for the model)`.
    async fn call_tool(&self, call: &ToolCall) -> (bool, String, String) {
        let name = &call.function.name;
        let args = match serde_json::from_str::<Value>(&call.function.arguments) {
            Ok(args) => args,
            Err(e) => {
                let msg = format!(
                    "invalid JSON arguments for {name}: {e}\nraw: {}",
                    call.function.arguments
                );
                return (false, first_line(&msg), format!("Error: {msg}"));
            }
        };

        let args = match self.host.tool_call(&call.id, name, args, None).await {
            Decision::Block { by, reason } => {
                let msg = format!("Blocked by extension {by}: {reason}");
                return (false, first_line(&msg), msg);
            }
            Decision::Allow { args, rewritten_by } => {
                for by in rewritten_by {
                    self.emit(Event::Notice(format!("{by} changed the {name} arguments")));
                }
                args
            }
        };

        let (ok, body) = match self.host.execute(name, &args, &call.id, &self.cwd).await {
            Ok(out) => (true, out),
            Err(e) => (false, format!("Error: {e:#}")),
        };
        let (ok, body) = self
            .host
            .tool_result(&call.id, name, &args, ok, body, None)
            .await;
        let summary = first_line(body.strip_prefix("Error: ").unwrap_or(&body));
        (ok, summary, body)
    }

    async fn skip(&mut self, calls: &[ToolCall]) {
        for call in calls {
            self.push(Msg::tool(&call.id, "Not run: the user cancelled the turn."))
                .await;
        }
        if !calls.is_empty() {
            self.emit(Event::Notice(format!(
                "skipped {} tool call(s)",
                calls.len()
            )));
        }
    }

    fn emit(&self, ev: Event) {
        // The front-end may already be gone during shutdown; nothing to do then.
        self.host.emit(ev);
    }

    /// Record UI-only streamed thinking at the current transcript boundary.
    async fn push_thinking_text(&mut self, text: String) {
        if let Err(e) = self.session.append_thinking_text(&text).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        let before = self.msgs.len().saturating_sub(1);
        self.thinking_text.push(ThinkingText { before, text });
    }

    /// Record a message that isn't a full model reply; see `push_reply` for those.
    async fn push(&mut self, m: Msg) {
        if let Err(e) = self.session.append(&m).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        if m.role == Role::Assistant {
            self.compaction.on_partial();
        }
        self.msgs.push(m);
    }
}

impl Drop for Agent {
    /// Lets the UI see its event channel close when the engine stops.
    fn drop(&mut self) {
        self.host.detach();
    }
}

fn is_cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow()
}

/// Resolves once cancel is set. Never resolves if the sender is gone.
async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|c| *c).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn first_line(s: &str) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("ok");
    line.trim().chars().take(SUMMARY_CHARS).collect()
}

/// A session killed mid-tool leaves tool calls without results, and providers reject
/// that transcript. Answer each missing one in place and shift later `thinking_text`
/// positions accordingly. Returns how many were added.
pub fn close_dangling_tool_calls(msgs: &mut Vec<Msg>, thinking_text: &mut [ThinkingText]) -> usize {
    let mut out = Vec::with_capacity(msgs.len());
    let mut non_system = 0usize;
    let mut added = 0;
    let mut iter = std::mem::take(msgs).into_iter().peekable();

    while let Some(m) = iter.next() {
        let wanted: Vec<String> = m
            .tool_calls
            .as_ref()
            .map(|c| c.iter().map(|c| c.id.clone()).collect())
            .unwrap_or_default();
        if m.role != Role::System {
            non_system += 1;
        }
        out.push(m);
        if wanted.is_empty() {
            continue;
        }

        let mut answered = Vec::new();
        while let Some(next) = iter.next_if(|n| n.role == Role::Tool) {
            if let Some(id) = &next.tool_call_id {
                answered.push(id.clone());
            }
            non_system += 1;
            out.push(next);
        }
        let missing: Vec<String> = wanted
            .into_iter()
            .filter(|id| !answered.contains(id))
            .collect();
        if !missing.is_empty() {
            let insert_at = non_system;
            let count = missing.len();
            for t in thinking_text.iter_mut() {
                if t.before >= insert_at {
                    t.before += count;
                }
            }
            for id in missing {
                out.push(Msg::tool(
                    id,
                    "Not run: the session ended before this tool finished.",
                ));
                non_system += 1;
                added += 1;
            }
        }
    }

    *msgs = out;
    added
}

/// Drop thinking blocks belonging to summarised messages and rebase kept ones past
/// the newly inserted summary message at index 0.
pub(crate) fn rebase_thinking_after_compaction(
    thinking_text: &mut Vec<ThinkingText>,
    dropped: usize,
) {
    thinking_text.retain_mut(|t| {
        if t.before < dropped {
            false
        } else {
            t.before = t.before - dropped + 1;
            true
        }
    });
}

fn system_prompt(cwd: &std::path::Path) -> String {
    format!(
        "You are runes, a coding agent working in a terminal.

Working directory: {}
Platform: {}

Use the tools to act. Read a file before editing it, and copy old_text verbatim from what you read.
Prefer small, verifiable steps. After changing code, run the project's tests or build command.
Keep replies short: say what you did and what to run next.",
        cwd.display(),
        std::env::consts::OS
    )
}
