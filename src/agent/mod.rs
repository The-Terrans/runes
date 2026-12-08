//! The agent loop. Runs in its own task, takes commands, and reports `Event`s.
//! It never prints: the TUI and the plain REPL decide how events look.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use tokio::sync::{mpsc, watch};

use crate::config::Config;
use crate::provider::{self, Msg, Role, ToolCall};
use crate::session::Session;
use crate::tools;

#[cfg(test)]
mod tests;

const MAX_STEPS: usize = 40;
const CONTEXT_WARN_TOKENS: usize = 120_000;
const SUMMARY_CHARS: usize = 110;

/// What the agent reports while it works.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Text(String),
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    ToolEnd {
        id: String,
        ok: bool,
        summary: String,
    },
    Notice(String),
    Error(String),
    /// Sent exactly once per prompt, after every other event for that prompt.
    TurnEnd { elapsed: Duration, outcome: Outcome },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Done,
    Cancelled,
    StepLimit,
    Failed,
}

pub enum Command {
    /// Run one turn. Sending `true` on the paired `watch::Sender` cancels it.
    Prompt {
        text: String,
        cancel: watch::Receiver<bool>,
    },
    /// Drop the conversation and start over. The session log is kept.
    Clear,
}

pub struct Agent {
    cfg: Config,
    msgs: Vec<Msg>,
    cwd: PathBuf,
    session: Session,
    events: mpsc::UnboundedSender<Event>,
}

/// Process commands until every sender is dropped.
pub async fn run(mut agent: Agent, mut commands: mpsc::Receiver<Command>) {
    while let Some(cmd) = commands.recv().await {
        match cmd {
            Command::Prompt { text, cancel } => agent.prompt(&text, cancel).await,
            Command::Clear => agent.clear(),
        }
    }
}

impl Agent {
    pub fn new(
        cfg: Config,
        mut msgs: Vec<Msg>,
        cwd: PathBuf,
        session: Session,
        events: mpsc::UnboundedSender<Event>,
    ) -> Self {
        if msgs.is_empty() {
            msgs.push(Msg::system(system_prompt(&cwd)));
        }
        let repaired = close_dangling_tool_calls(&mut msgs);
        if repaired > 0 {
            let _ = events.send(Event::Notice(format!(
                "{repaired} tool call(s) from the previous run never finished; marked as interrupted"
            )));
        }
        Self {
            cfg,
            msgs,
            cwd,
            session,
            events,
        }
    }

    /// Run one user prompt to completion, cancellation, or failure.
    /// Always ends with exactly one `Event::TurnEnd`.
    pub async fn prompt(&mut self, input: &str, cancel: watch::Receiver<bool>) {
        let started = Instant::now();
        let outcome = match self.turn(input, cancel).await {
            Ok(outcome) => outcome,
            Err(e) => {
                self.emit(Event::Error(format!("{e:#}")));
                Outcome::Failed
            }
        };
        self.emit(Event::TurnEnd {
            elapsed: started.elapsed(),
            outcome,
        });
    }

    pub fn clear(&mut self) {
        self.msgs = vec![Msg::system(system_prompt(&self.cwd))];
    }

    async fn turn(&mut self, input: &str, mut cancel: watch::Receiver<bool>) -> Result<Outcome> {
        self.push(Msg::user(input)).await;
        let specs = tools::specs();

        for step in 0..MAX_STEPS {
            if is_cancelled(&cancel) {
                return Ok(Outcome::Cancelled);
            }
            let tokens = self.approx_tokens();
            if step > 0 && tokens > CONTEXT_WARN_TOKENS {
                self.emit(Event::Notice(format!(
                    "context is ~{}k tokens; consider starting a new session",
                    tokens / 1000
                )));
            }

            let mut partial = String::new();
            let streamed = {
                let events = self.events.clone();
                let mut on_text = |t: &str| {
                    partial.push_str(t);
                    let _ = events.send(Event::Text(t.to_string()));
                };
                tokio::select! {
                    biased;
                    _ = cancelled(&mut cancel) => None,
                    r = provider::stream_chat(&self.cfg, &self.msgs, &specs, &mut on_text) => Some(r),
                }
            };

            let Some(result) = streamed else {
                // Keep what the user already saw, and tell the model it was cut off.
                if !partial.trim().is_empty() {
                    let text = format!("{}\n\n[interrupted by the user]", partial.trim_end());
                    self.push(Msg::text(Role::Assistant, text)).await;
                }
                return Ok(Outcome::Cancelled);
            };
            let (text, calls) = result?;

            self.push(Msg {
                role: Role::Assistant,
                content: (!text.is_empty()).then_some(text),
                tool_calls: (!calls.is_empty()).then(|| calls.clone()),
                tool_call_id: None,
            })
            .await;

            if calls.is_empty() {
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
        let name = call.function.name.clone();
        self.emit(Event::ToolStart {
            id: call.id.clone(),
            name: name.clone(),
            args: call.function.arguments.clone(),
        });

        let result = match serde_json::from_str::<serde_json::Value>(&call.function.arguments) {
            Err(e) => Err(anyhow!(
                "invalid JSON arguments for {name}: {e}\nraw: {}",
                call.function.arguments
            )),
            Ok(args) => {
                let ran = tokio::select! {
                    biased;
                    _ = cancelled(cancel) => None,
                    r = tools::run(&name, &args, &self.cwd) => Some(r),
                };
                match ran {
                    Some(r) => r,
                    None => {
                        self.emit(Event::ToolEnd {
                            id: call.id.clone(),
                            ok: false,
                            summary: "cancelled".into(),
                        });
                        self.push(Msg::tool(&call.id, "Cancelled by the user while running."))
                            .await;
                        return false;
                    }
                }
            }
        };

        let (ok, summary, body) = match result {
            Ok(out) => (true, first_line(&out), out),
            Err(e) => {
                let msg = format!("{e:#}");
                (false, first_line(&msg), format!("Error: {msg}"))
            }
        };
        self.emit(Event::ToolEnd {
            id: call.id.clone(),
            ok,
            summary,
        });
        self.push(Msg::tool(&call.id, body)).await;
        true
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

    fn approx_tokens(&self) -> usize {
        self.msgs.iter().map(Msg::approx_tokens).sum()
    }

    fn emit(&self, ev: Event) {
        // The front-end may already be gone during shutdown; nothing to do then.
        let _ = self.events.send(ev);
    }

    async fn push(&mut self, m: Msg) {
        if let Err(e) = self.session.append(&m).await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        self.msgs.push(m);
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
/// that transcript. Answer each missing one in place. Returns how many were added.
pub fn close_dangling_tool_calls(msgs: &mut Vec<Msg>) -> usize {
    let mut out = Vec::with_capacity(msgs.len());
    let mut added = 0;
    let mut iter = std::mem::take(msgs).into_iter().peekable();

    while let Some(m) = iter.next() {
        let wanted: Vec<String> = m
            .tool_calls
            .as_ref()
            .map(|c| c.iter().map(|c| c.id.clone()).collect())
            .unwrap_or_default();
        out.push(m);
        if wanted.is_empty() {
            continue;
        }

        let mut answered = Vec::new();
        while let Some(next) = iter.next_if(|n| n.role == Role::Tool) {
            if let Some(id) = &next.tool_call_id {
                answered.push(id.clone());
            }
            out.push(next);
        }
        for id in wanted.into_iter().filter(|id| !answered.contains(id)) {
            out.push(Msg::tool(
                id,
                "Not run: the session ended before this tool finished.",
            ));
            added += 1;
        }
    }

    *msgs = out;
    added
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
