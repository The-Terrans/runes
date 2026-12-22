//! What the engine reports (`Event`) and what it accepts (`Command`), in-process.
//! `crate::ui` turns these into the wire protocol in `runes-protocol`.

use std::time::Duration;

use runes_protocol::provider::ThinkingLevel;
use runes_protocol::ui::ContextInfo;
use tokio::sync::{oneshot, watch};

/// What the agent reports while it works.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A turn started: from a prompt, or from a `/command` whose reply had a `prompt`.
    TurnStart {
        prompt: String,
    },
    Text(String),
    Thinking(String),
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
    /// The active `provider/model` changed during the session. UI-only, not sent to extensions.
    ModelChanged {
        model: String,
    },
    /// The active thinking level changed during the session. UI-only.
    ThinkingChanged {
        thinking: ThinkingLevel,
    },
    /// Supported thinking levels for the active model updated. UI-only.
    ThinkingOptions {
        levels: Vec<ThinkingLevel>,
    },
    /// Current context token usage and/or active model window changed. UI-only.
    ContextUpdated {
        context: ContextInfo,
    },
    /// The session's pending message queue changed. UI-only (sent as `queue/changed`).
    QueueChanged,
    /// Sent exactly once per turn, after every other event for that turn.
    TurnEnd {
        elapsed: Duration,
        outcome: Outcome,
    },
    /// `ui/confirm` or `ui/select` from an extension. Answer with `Command::Answer`
    /// and the same `id`; runes answers for the UI after 60 s.
    UiRequest {
        id: u64,
        from: String,
        request: UiRequest,
    },
    /// `ui/notify` from an extension. Needs no answer.
    Notify {
        from: String,
        level: String,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Done,
    Cancelled,
    StepLimit,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::Cancelled => "cancelled",
            Outcome::StepLimit => "step_limit",
            Outcome::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiRequest {
    Confirm { text: String },
    Select { title: String, options: Vec<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiReply {
    Confirm(bool),
    Select(Option<String>),
}

impl UiRequest {
    /// The answer when nobody answers, or the UI can't show dialogs.
    pub fn no_answer(&self) -> UiReply {
        match self {
            UiRequest::Confirm { .. } => UiReply::Confirm(false),
            UiRequest::Select { .. } => UiReply::Select(None),
        }
    }
}

/// The engine's answer to `Command::Run`, sent once the extension has replied.
#[derive(Debug, PartialEq)]
pub struct RunReply {
    /// Text for the UI to show.
    pub text: Option<String>,
    /// A turn follows, ending with `TurnEnd`.
    pub turn: bool,
}

pub enum Command {
    /// Run one turn. Sending `true` on the paired `watch::Sender` cancels it.
    Prompt {
        text: String,
        cancel: watch::Receiver<bool>,
    },
    /// Run an extension's `/command`. `reply` gets an error, or what the extension
    /// said. The cancel switch stops the command and any turn it starts.
    Run {
        name: String,
        args: String,
        cancel: watch::Receiver<bool>,
        reply: oneshot::Sender<Result<RunReply, String>>,
    },
    /// The UI's answer to `Event::UiRequest`.
    Answer { id: u64, reply: UiReply },
    /// Drop the conversation and start over. The session log is kept.
    Clear,
    /// Switch the active model for subsequent turns without modifying conversation history.
    SwitchModel {
        cfg: crate::config::Config,
        compaction: crate::compact::Settings,
        reply: oneshot::Sender<Result<RunReply, String>>,
    },
    /// Query thinking levels supported by the active model (from its cached/live API info).
    ThinkingOptions {
        reply: oneshot::Sender<Result<Vec<ThinkingLevel>, String>>,
    },
    /// Set the active thinking level for subsequent turns.
    SetThinking {
        level: ThinkingLevel,
        reply: oneshot::Sender<Result<RunReply, String>>,
    },
    /// Summarise the older conversation now (`/compact`). `reply` gets `Ok` with no text
    /// once done, or why not. Cancelling leaves the conversation as it was.
    Compact {
        focus: Option<String>,
        cancel: watch::Receiver<bool>,
        reply: oneshot::Sender<Result<RunReply, String>>,
    },
    /// Start the next queued message as a turn if the engine is idle.
    DrainQueue,
}
