//! What runes and a UI say to each other: events, commands, and UI requests.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::ThinkingLevel;
use crate::Msg;

/// Protocol version, sent in `hello`.
pub const PROTOCOL: u32 = 1;

/// JSON-RPC method names.
pub mod method {
    /// runes → UI notification carrying a `Broadcast`.
    pub const EVENT: &str = "event";
    pub const PROMPT: &str = "prompt";
    pub const COMMAND: &str = "command";
    /// UI → runes, `{}` → `Vec<SessionSummary>`, most recently active first.
    pub const SESSIONS_LIST: &str = "sessions/list";
    pub const CANCEL: &str = "cancel";
    pub const CLEAR: &str = "clear";
    pub const COMPACT: &str = "compact";
    pub const QUIT: &str = "quit";
    pub const QUEUE_ADD: &str = "queue/add";
    pub const QUEUE_EDIT: &str = "queue/edit";
    pub const QUEUE_REMOVE: &str = "queue/remove";
    /// runes → UI notification carrying `QueueChangedParams`.
    pub const QUEUE_CHANGED: &str = "queue/changed";
    pub const CONFIRM: &str = "ui/confirm";
    pub const SELECT: &str = "ui/select";
    pub const NOTIFY: &str = "ui/notify";
    pub const LOGIN_URL: &str = "ui/login_url";
}

/// The `params` of an `event` notification: `{"type": ..., "ts": ..., ...fields}`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Broadcast {
    /// Milliseconds since the Unix epoch.
    pub ts: u64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// First message after connecting or switching sessions.
    Hello(Hello),
    /// The conversation so far; replaces the previous transcript after each `hello`.
    Snapshot(Snapshot),
    TurnStart {
        prompt: String,
    },
    /// The next piece of the reply.
    Text {
        text: String,
    },
    /// The next piece of the model's reasoning/thinking text.
    Thinking {
        text: String,
    },
    ToolStart {
        id: String,
        name: String,
        args: Value,
    },
    ToolEnd {
        id: String,
        ok: bool,
        summary: String,
    },
    Notice {
        text: String,
    },
    Error {
        text: String,
    },
    /// The active `provider/model` changed during the session.
    ModelChanged {
        model: String,
    },
    /// The active thinking level changed during the session.
    ThinkingChanged {
        thinking: ThinkingLevel,
    },
    /// Supported thinking levels for the active model updated (after model lookup or switch).
    ThinkingOptions {
        levels: Vec<ThinkingLevel>,
    },
    /// Current context token usage and/or active model window changed.
    ContextUpdated {
        #[serde(flatten)]
        context: ContextInfo,
    },
    TurnEnd {
        outcome: Outcome,
        elapsed_ms: u64,
    },
}

/// Snapshot of the active conversation's context usage and window.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Hello {
    pub session_id: String,
    pub session_path: String,
    pub model: String,
    #[serde(default)]
    pub thinking: ThinkingLevel,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_levels: Vec<ThinkingLevel>,
    #[serde(default)]
    pub context: ContextInfo,
    pub cwd: String,
    pub protocol: u32,
    /// Every `/command` a UI can send with `command`: runes' own first (`from: "runes"`),
    /// then the extensions'.
    pub commands: Vec<CommandInfo>,
    /// Every tool the model can call. `from` is "runes" for built-ins.
    pub tools: Vec<ToolInfo>,
}

/// How the displayed title was chosen. Older engines only sent the title text.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    Named,
    Prompt,
    Empty,
    #[default]
    Unknown,
}

/// One saved session, without the transcript. Use the full `id` to resume or delete.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub cwd: String,
    pub title: String,
    #[serde(default)]
    pub title_source: TitleSource,
    /// Last modification in milliseconds since the Unix epoch.
    pub updated: u64,
    /// A live daemon currently owns this session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// The live daemon has an active turn, command, or queued work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
    /// A UI client is currently attached to this session's daemon.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attached: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    /// `"runes"`, or the extension that added it.
    pub from: String,
    /// A usage hint for what follows the name, e.g. `[focus]`. Only runes' own set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    /// "runes" for built-in tools, else the extension's name.
    pub from: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// The session log's messages, without the system prompt.
    pub messages: Vec<Msg>,
    /// Display-only thinking from settled turns, never part of a provider request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_text: Vec<ThinkingText>,
    /// The turn in progress, or `null`.
    pub running: Option<Running>,
}

/// A block of streamed thinking in transcript order. An interrupted step can have
/// no assistant message, so its text can appear at the end of the transcript.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ThinkingText {
    /// Render after this many `Snapshot::messages`, before the next message if any.
    pub before: usize,
    pub text: String,
}

/// A turn in progress, for a UI that connects mid-turn.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Running {
    pub prompt: String,
    /// When the turn started, in ms since the Unix epoch.
    pub started_ts: u64,
    /// Reply text so far.
    pub text: String,
    /// Reasoning/thinking text so far.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thinking: String,
    pub tools: Vec<RunningTool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RunningTool {
    pub id: String,
    pub name: String,
    pub args: Value,
    pub state: ToolState,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Running,
    Ok,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Cancelled,
    StepLimit,
    Failed,
}

// ------------------------------------------------------- commands (UI → runes)

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PromptParams {
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    Steer,
    FollowUp,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    pub id: u64,
    pub kind: QueueKind,
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QueueAddParams {
    pub kind: QueueKind,
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QueueEditParams {
    pub id: u64,
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct QueueRemoveParams {
    pub id: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueChangedParams {
    pub messages: Vec<QueuedMessage>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandParams {
    pub name: String,
    #[serde(default)]
    pub args: String,
    /// `new` and `resume`: this UI can switch to another live engine's socket.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff: bool,
}

/// Connect and check the session ID in `hello` before leaving the current engine.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionHandoff {
    pub socket: String,
    pub session_id: String,
}

/// `compact`: summarise the older conversation now. `focus` is added to the summary
/// instructions. The result is `{}` once done.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct CompactParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

/// Result of `command`. A turn, if the extension asked for one, follows as `turn_start`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct CommandResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<SessionHandoff>,
}

// ---------------------------------------------------- UI requests (runes → UI)

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmParams {
    pub text: String,
    pub from: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmReply {
    pub ok: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SelectParams {
    pub title: String,
    pub options: Vec<String>,
    pub from: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SelectReply {
    pub choice: Option<String>,
}

/// Temporary link for the requesting UI only. Never persist it or replay it in a snapshot.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct LoginUrl {
    pub id: Value,
    pub provider: String,
    pub url: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct NotifyParams {
    pub text: String,
    pub level: String,
    pub from: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn broadcasts_match_the_documented_shape() {
        let b = Broadcast {
            ts: 1796629546900,
            event: Event::ToolStart {
                id: "c1".into(),
                name: "bash".into(),
                args: json!({"command": "cargo test"}),
            },
        };
        let v = serde_json::to_value(&b).unwrap();
        assert_eq!(
            v,
            json!({"type": "tool_start", "ts": 1796629546900u64, "id": "c1", "name": "bash",
                   "args": {"command": "cargo test"}})
        );
        assert_eq!(serde_json::from_value::<Broadcast>(v).unwrap(), b);

        let end = json!({"type": "turn_end", "ts": 1, "outcome": "step_limit", "elapsed_ms": 4200});
        let b: Broadcast = serde_json::from_value(end.clone()).unwrap();
        assert_eq!(
            b.event,
            Event::TurnEnd {
                outcome: Outcome::StepLimit,
                elapsed_ms: 4200
            }
        );
        assert_eq!(serde_json::to_value(&b).unwrap(), end);

        let changed =
            json!({"type": "model_changed", "ts": 2, "model": "openrouter/openrouter/free"});
        let b: Broadcast = serde_json::from_value(changed.clone()).unwrap();
        assert_eq!(
            b.event,
            Event::ModelChanged {
                model: "openrouter/openrouter/free".into(),
            }
        );
        assert_eq!(serde_json::to_value(&b).unwrap(), changed);
    }

    #[test]
    fn hello_and_snapshot_round_trip() {
        let hello = Broadcast {
            ts: 5,
            event: Event::Hello(Hello {
                session_id: "1".into(),
                session_path: "/s/1.jsonl".into(),
                model: "m".into(),
                thinking: ThinkingLevel::High,
                thinking_levels: vec![ThinkingLevel::Default, ThinkingLevel::Low, ThinkingLevel::High],
                context: ContextInfo {
                    used_tokens: Some(1_000),
                    window_tokens: Some(128_000),
                },
                cwd: "/w".into(),
                protocol: PROTOCOL,
                commands: vec![CommandInfo {
                    name: "deploy".into(),
                    description: "Deploy".into(),
                    from: "ops".into(),
                    args: None,
                }],
                tools: vec![ToolInfo {
                    name: "read".into(),
                    description: "Read".into(),
                    from: "runes".into(),
                }],
            }),
        };
        let v = serde_json::to_value(&hello).unwrap();
        assert_eq!(v["type"], "hello");
        assert_eq!(v["commands"][0]["from"], "ops");
        assert_eq!(serde_json::from_value::<Broadcast>(v).unwrap(), hello);

        let snap = Broadcast {
            ts: 6,
            event: Event::Snapshot(Snapshot {
                messages: vec![Msg::user("hi")],
                thinking_text: vec![ThinkingText {
                    before: 1,
                    text: "earlier".into(),
                }],
                running: Some(Running {
                    prompt: "hi".into(),
                    started_ts: 4,
                    text: "Hel".into(),
                    thinking: "hmm".into(),
                    tools: vec![RunningTool {
                        id: "c1".into(),
                        name: "read".into(),
                        args: json!({"path": "a"}),
                        state: ToolState::Ok,
                        summary: "1 line".into(),
                    }],
                }),
            }),
        };
        let v = serde_json::to_value(&snap).unwrap();
        assert_eq!(
            v["thinking_text"],
            json!([{"before": 1, "text": "earlier"}])
        );
        assert_eq!(v["running"]["tools"][0]["state"], "ok");
        assert_eq!(serde_json::from_value::<Broadcast>(v).unwrap(), snap);
    }

    #[test]
    fn snapshots_without_thinking_keep_the_legacy_shape() {
        let old = json!({"messages": [], "running": null});
        let snap: Snapshot = serde_json::from_value(old.clone()).unwrap();
        assert!(snap.thinking_text.is_empty());
        assert_eq!(serde_json::to_value(snap).unwrap(), old);
    }

    #[test]
    fn select_reply_keeps_null_and_command_result_omits_it() {
        let v = serde_json::to_value(SelectReply { choice: None }).unwrap();
        assert_eq!(v, json!({"choice": null}));
        assert_eq!(
            serde_json::to_value(CommandResult::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn session_handoff_is_opt_in() {
        let legacy = json!({"name":"new", "args":""});
        let mut params: CommandParams = serde_json::from_value(legacy.clone()).unwrap();
        assert!(!params.handoff);
        assert_eq!(serde_json::to_value(&params).unwrap(), legacy);
        params.handoff = true;
        assert_eq!(serde_json::to_value(params).unwrap()["handoff"], true);
    }

    #[test]
    fn queue_messages_match_the_documented_shape() {
        let add = QueueAddParams {
            kind: QueueKind::Steer,
            text: "focus on tests".into(),
        };
        let v = serde_json::to_value(&add).unwrap();
        assert_eq!(v, json!({"kind": "steer", "text": "focus on tests"}));
        assert_eq!(serde_json::from_value::<QueueAddParams>(v).unwrap(), add);

        let edit = QueueEditParams {
            id: 2,
            text: "updated".into(),
        };
        let v = serde_json::to_value(&edit).unwrap();
        assert_eq!(v, json!({"id": 2, "text": "updated"}));
        assert_eq!(serde_json::from_value::<QueueEditParams>(v).unwrap(), edit);

        let remove = QueueRemoveParams { id: 3 };
        let v = serde_json::to_value(&remove).unwrap();
        assert_eq!(v, json!({"id": 3}));
        assert_eq!(
            serde_json::from_value::<QueueRemoveParams>(v).unwrap(),
            remove
        );

        let changed = QueueChangedParams {
            messages: vec![
                QueuedMessage {
                    id: 1,
                    kind: QueueKind::Steer,
                    text: "now".into(),
                },
                QueuedMessage {
                    id: 2,
                    kind: QueueKind::FollowUp,
                    text: "later".into(),
                },
            ],
        };
        let v = serde_json::to_value(&changed).unwrap();
        assert_eq!(
            v,
            json!({"messages": [
                {"id": 1, "kind": "steer", "text": "now"},
                {"id": 2, "kind": "follow_up", "text": "later"}
            ]})
        );
        assert_eq!(
            serde_json::from_value::<QueueChangedParams>(v).unwrap(),
            changed
        );
    }

    #[test]
    fn session_summary_live_status_fields_round_trip_and_default() {
        let live = SessionSummary {
            id: "s1".into(),
            cwd: "/tmp/work".into(),
            title: "Active".into(),
            title_source: TitleSource::Named,
            updated: 42,
            running: true,
            busy: true,
            attached: true,
        };
        let v = serde_json::to_value(&live).unwrap();
        assert_eq!(v["running"], true);
        assert_eq!(v["busy"], true);
        assert_eq!(v["attached"], true);
        assert_eq!(serde_json::from_value::<SessionSummary>(v).unwrap(), live);

        let stopped = SessionSummary {
            running: false,
            busy: false,
            attached: false,
            ..live.clone()
        };
        let v = serde_json::to_value(&stopped).unwrap();
        assert!(v.get("running").is_none());
        assert!(v.get("busy").is_none());
        assert!(v.get("attached").is_none());

        let legacy = json!({
            "id": "s1",
            "cwd": "/tmp/work",
            "title": "Active",
            "title_source": "named",
            "updated": 42
        });
        assert_eq!(
            serde_json::from_value::<SessionSummary>(legacy).unwrap(),
            stopped
        );
    }
}
