//! The UI protocol server. Speaks JSON-RPC lines to one UI, over a socket or over
//! stdin/stdout (`--rpc`), and translates between it and the engine's channels.
//! See docs/0.3-UI_DESIGN.md.

mod launch;
mod login;
mod mirror;
mod model;
mod outbox;
mod sessions;
#[cfg(test)]
mod tests;
mod thinking;

use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runes_protocol::provider::ThinkingLevel;
use runes_protocol::rpc::{self, code, Message};
use runes_protocol::ui::{
    self as wire, method, CommandParams, CommandResult, CompactParams, ConfirmParams, ConfirmReply,
    ContextInfo, Hello, NotifyParams, PromptParams, SelectParams, SelectReply, Snapshot, PROTOCOL,
};
use runes_protocol::Msg;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{Command, Event, Outcome, RunReply, UiReply, UiRequest};
use crate::commands;
use crate::ext::{now_ms, Host};
pub use launch::{launch, Launched};
use mirror::Mirror;
use outbox::Outbox;

/// How long leaving waits for the last replies to be written.
const FLUSH_GRACE: Duration = Duration::from_secs(1);

/// The engine side of one UI connection.
pub struct Engine {
    pub task: tokio::task::JoinHandle<()>,
    pub host: Arc<Host>,
    pub commands: mpsc::Sender<Command>,
    pub events: mpsc::UnboundedReceiver<Event>,
    /// The conversation between turns, for `snapshot`.
    pub transcript: Arc<Mutex<Vec<Msg>>>,
    pub session_id: String,
    pub session_path: PathBuf,
    pub model: String,
    pub thinking: ThinkingLevel,
    pub thinking_levels: Vec<ThinkingLevel>,
    pub context: ContextInfo,
    pub cwd: PathBuf,
    /// Where bad input from the UI is logged.
    pub log: PathBuf,
}

/// The last log to report on exit, or `None` if it was empty and removed.
pub type SavedSession = Option<(String, PathBuf)>;

impl Engine {
    async fn shutdown(self) -> SavedSession {
        drop(self.commands);
        // Allow the cancelled turn to finish writing its log, but don't wait on a stuck tool.
        let stopped = tokio::time::timeout(Duration::from_secs(2), self.task).await;
        self.host.shutdown().await;
        if matches!(stopped, Ok(Ok(()))) {
            let path = self.session_path.clone();
            let cleanup =
                tokio::task::spawn_blocking(move || crate::session::remove_if_empty(&path));
            if matches!(cleanup.await, Ok(Ok(true))) {
                return None;
            }
        }
        Some((self.session_id, self.session_path))
    }
}

/// A connection can span several sessions. Keep its reader (including buffered lines),
/// writer, and request IDs alive across switches, but never reuse an old host or mirror.
pub async fn serve<R, W>(
    mut engine: Engine,
    reader: R,
    writer: W,
    stop: impl Future<Output = ()>,
) -> SavedSession
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (outbox, writer) = Outbox::spawn(writer);
    let mut lines = BufReader::new(reader).lines();
    tokio::pin!(stop);
    let mut next_id = 1;
    let mut switched = None;
    loop {
        // `hello` lists the extensions' commands, so it waits for their handshakes.
        tokio::select! {
            _ = engine.host.ready() => {}
            _ = &mut stop => break,
        }
        let mut s = Server::attach(&engine, outbox.clone(), next_id);

        if let Some(id) = switched.take() {
            outbox.line(rpc::ok(id, json!({})));
        }
        let events = &mut engine.events;
        let switch = loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(ev) => {
                        // A command's turn starts only after the engine sent the command's
                        // reply, so the reply is ready: answer first, as the protocol says.
                        if matches!(ev, Event::TurnStart { .. }) {
                            s.reply_if_ready();
                        }
                        s.on_event(ev);
                    }
                    None => break None, // the engine stopped
                },
                line = lines.next_line() => match line {
                    Ok(Some(line)) => match s.on_line(&line).await {
                        Flow::Go => {}
                        Flow::Quit => break None,
                        Flow::Switch(ready, id) => break Some((ready, id)),
                    },
                    _ => break None, // the UI disconnected
                },
                reply = async { (&mut s.command.as_mut().unwrap().1).await }, if s.command.is_some() => {
                    // Deliver events emitted before the command replied (e.g. `model_changed`),
                    // while keeping any subsequent `turn_start` after the reply as required.
                    let mut deferred = None;
                    while let Ok(ev) = events.try_recv() {
                        if matches!(ev, Event::TurnStart { .. }) {
                            deferred = Some(ev);
                            break;
                        }
                        s.on_event(ev);
                    }
                    s.on_command_reply(reply);
                    if let Some(ev) = deferred {
                        s.on_event(ev);
                    }
                }
                _ = outbox.dead() => {
                    s.log("UI stopped reading (more than 10 MB waiting) or its pipe broke; disconnecting");
                    break None;
                }
                _ = &mut stop => break None,
            }
        };

        if let Some(cancel) = s.busy.take() {
            let _ = cancel.send(true);
        }
        if let Some(task) = s.login.take() {
            let _ = task.await;
        }
        let Some((ready, id)) = switch else { break };
        switched = id;
        next_id = s.next_id;
        drop(s);
        engine.shutdown().await;
        engine = ready.start();
    }
    outbox.close();
    let _ = tokio::time::timeout(FLUSH_GRACE, writer).await;
    engine.shutdown().await
}

enum Flow {
    Go,
    Quit,
    Switch(Box<crate::runtime::Ready>, Option<Value>),
}

struct Server {
    session_id: String,
    session_path: PathBuf,
    host: Arc<Host>,
    cwd: PathBuf,
    login: Option<tokio::task::JoinHandle<()>>,
    /// Active engine-owned `ui/select` picker (for `/login` or `/model`).
    picker: Option<(u64, oneshot::Sender<Option<String>>)>,
    outbox: Arc<Outbox>,
    commands: mpsc::Sender<Command>,
    mirror: Mirror,
    /// Cancel switch of the running turn or command.
    busy: Option<watch::Sender<bool>>,
    /// The `command` request waiting for the engine: (request id, reply).
    command: Option<(Value, oneshot::Receiver<Result<RunReply, String>>)>,
    /// Our request id → (the host's id, what was asked).
    ui_requests: HashMap<u64, (u64, UiRequest)>,
    next_id: u64,
    log: PathBuf,
}

impl Server {
    /// Events from the handshake wait in the channel and follow the snapshot.
    fn attach(engine: &Engine, outbox: Arc<Outbox>, next_id: u64) -> Self {
        let mut s = Self {
            session_id: engine.session_id.clone(),
            session_path: engine.session_path.clone(),
            host: engine.host.clone(),
            cwd: engine.cwd.clone(),
            login: None,
            picker: None,
            outbox,
            commands: engine.commands.clone(),
            mirror: Mirror::default(),
            busy: None,
            command: None,
            ui_requests: HashMap::new(),
            next_id,
            log: engine.log.clone(),
        };
        s.send(wire::Event::Hello(Hello {
            session_id: engine.session_id.clone(),
            session_path: engine.session_path.to_string_lossy().into(),
            model: engine.model.clone(),
            thinking: engine.thinking,
            thinking_levels: engine.thinking_levels.clone(),
            context: engine.context,
            cwd: engine.cwd.to_string_lossy().into(),
            protocol: PROTOCOL,
            commands: command_list(&engine.host),
            tools: engine.host.tool_list(),
        }));
        let messages = engine.transcript.lock().unwrap().clone();
        s.send(wire::Event::Snapshot(Snapshot {
            messages,
            running: s.mirror.running(),
        }));
        if engine.model.is_empty() {
            s.send(wire::Event::Notice {
                text: crate::config::NO_MODEL.into(),
            });
        }
        s
    }

    fn send(&mut self, ev: wire::Event) {
        let ts = now_ms();
        self.mirror.apply(ts, &ev);
        self.outbox.event(ts, ev);
    }

    fn on_event(&mut self, ev: Event) {
        let wire = match ev {
            Event::TurnStart { prompt } => wire::Event::TurnStart { prompt },
            Event::Text(text) => wire::Event::Text { text },
            Event::Thinking(text) => wire::Event::Thinking { text },
            Event::ToolStart { id, name, args } => wire::Event::ToolStart {
                id,
                name,
                args: serde_json::from_str(&args).unwrap_or(Value::String(args)),
            },
            Event::ToolEnd { id, ok, summary } => wire::Event::ToolEnd { id, ok, summary },
            Event::Notice(text) => wire::Event::Notice { text },
            Event::Error(text) => wire::Event::Error { text },
            Event::ModelChanged { model } => wire::Event::ModelChanged { model },
            Event::ThinkingChanged { thinking } => wire::Event::ThinkingChanged { thinking },
            Event::ThinkingOptions { levels } => wire::Event::ThinkingOptions { levels },
            Event::ContextUpdated { context } => wire::Event::ContextUpdated { context },
            Event::TurnEnd { elapsed, outcome } => {
                self.busy = None;
                wire::Event::TurnEnd {
                    outcome: match outcome {
                        Outcome::Done => wire::Outcome::Done,
                        Outcome::Cancelled => wire::Outcome::Cancelled,
                        Outcome::StepLimit => wire::Outcome::StepLimit,
                        Outcome::Failed => wire::Outcome::Failed,
                    },
                    elapsed_ms: elapsed.as_millis() as u64,
                }
            }
            Event::UiRequest { id, from, request } => {
                let rpc_id = self.next_id;
                self.next_id += 1;
                let line = match &request {
                    UiRequest::Confirm { text } => rpc::request(
                        rpc_id,
                        method::CONFIRM,
                        ConfirmParams {
                            text: text.clone(),
                            from,
                        },
                    ),
                    UiRequest::Select { title, options } => rpc::request(
                        rpc_id,
                        method::SELECT,
                        SelectParams {
                            title: title.clone(),
                            options: options.clone(),
                            from,
                        },
                    ),
                };
                self.ui_requests.insert(rpc_id, (id, request));
                self.outbox.line(line);
                return;
            }
            Event::Notify { from, level, text } => {
                let params = NotifyParams { text, level, from };
                self.outbox.line(rpc::notification(method::NOTIFY, params));
                return;
            }
        };
        self.send(wire);
    }

    async fn on_line(&mut self, line: &str) -> Flow {
        if line.trim().is_empty() {
            return Flow::Go;
        }
        match Message::parse(line) {
            Err(e) => self.log(&format!("{e}; ignored: {line}")),
            Ok(Message::Request { id, method, params }) => {
                return self.on_request(Some(id), &method, params).await
            }
            Ok(Message::Notification { method, params }) => {
                return self.on_request(None, &method, params).await
            }
            Ok(Message::Response { id, result }) => self.on_answer(id, result).await,
        }
        Flow::Go
    }

    /// A command from the UI. Notifications (no `id`) run the same but get no reply.
    async fn on_request(&mut self, id: Option<Value>, m: &str, params: Value) -> Flow {
        let (m, params) = engine_command(m, params);
        let result = match m {
            method::PROMPT => self.prompt(params).await,
            method::SESSIONS_LIST => self.session_list().await,
            method::COMMAND => match (self.is_busy(), parse::<CommandParams>(params)) {
                (_, Ok(p)) if p.name == "info" => self.session_info().await,
                (true, _) => Err(busy()),
                (_, Err(e)) => Err(e),
                (false, Ok(p)) if p.name == "sessions" => self.session_list().await,
                (false, Ok(p)) if matches!(p.name.as_str(), "rename" | "delete") => {
                    self.edit_session(p).await
                }
                (false, Ok(p)) if matches!(p.name.as_str(), "new" | "resume") => {
                    match self.prepare_session(p).await {
                        Ok(ready) => return Flow::Switch(Box::new(ready), id),
                        Err(e) => Err((code::FAILED, e.to_string())),
                    }
                }
                (false, Ok(p)) if p.name == "login" => {
                    match self.start_login(id.clone(), &p.args) {
                        Ok(()) => return Flow::Go,
                        Err(e) => Err(e),
                    }
                }
                (false, Ok(p)) if p.name == "model" => {
                    match self.start_model(id.clone(), &p.args).await {
                        Ok(()) => return Flow::Go,
                        Err(e) => Err(e),
                    }
                }
                (false, Ok(p)) if p.name == "thinking" => {
                    match self.start_thinking(id.clone(), &p.args).await {
                        Ok(()) => return Flow::Go,
                        Err(e) => Err(e),
                    }
                }
                (false, Ok(p)) => {
                    let started = self
                        .start_command(id.clone(), |cancel, reply| Command::Run {
                            name: p.name,
                            args: p.args,
                            cancel,
                            reply,
                        })
                        .await;
                    match started {
                        // Answered when the extension replies.
                        Ok(()) => return Flow::Go,
                        Err(e) => Err(e),
                    }
                }
            },
            method::COMPACT => match (self.is_busy(), parse::<CompactParams>(params)) {
                (true, _) => Err(busy()),
                (_, Err(e)) => Err(e),
                (false, Ok(p)) => {
                    let started = self
                        .start_command(id.clone(), |cancel, reply| Command::Compact {
                            focus: p.focus,
                            cancel,
                            reply,
                        })
                        .await;
                    match started {
                        // Answered when the summary is in.
                        Ok(()) => return Flow::Go,
                        Err(e) => Err(e),
                    }
                }
            },
            method::CANCEL => {
                if let Some(cancel) = &self.busy {
                    let _ = cancel.send(true);
                }
                Ok(json!({}))
            }
            method::CLEAR => {
                if self.is_busy() {
                    Err(busy())
                } else {
                    let _ = self.commands.send(Command::Clear).await;
                    Ok(json!({}))
                }
            }
            method::QUIT => {
                if let Some(id) = id {
                    self.outbox.line(rpc::ok(id, json!({})));
                }
                return Flow::Quit;
            }
            other => Err((code::METHOD_NOT_FOUND, format!("unknown method {other}"))),
        };
        match (id, result) {
            (Some(id), Ok(v)) => self.outbox.line(rpc::ok(id, v)),
            (Some(id), Err((c, msg))) => self.outbox.line(rpc::error(id, c, &msg)),
            (None, Err((_, msg))) => self.log(&format!("{m} failed: {msg}")),
            (None, Ok(_)) => {}
        }
        Flow::Go
    }

    /// Send a command the engine answers later; the reply goes to request `id`.
    async fn start_command(
        &mut self,
        id: Option<Value>,
        make: impl FnOnce(watch::Receiver<bool>, oneshot::Sender<Result<RunReply, String>>) -> Command,
    ) -> Result<(), (i64, String)> {
        let (cancel, cancel_rx) = watch::channel(false);
        let (reply, reply_rx) = oneshot::channel();
        if self.commands.send(make(cancel_rx, reply)).await.is_err() {
            return Err((code::FAILED, "the engine stopped".into()));
        }
        self.busy = Some(cancel);
        self.command = Some((id.unwrap_or(Value::Null), reply_rx));
        Ok(())
    }

    async fn prompt(&mut self, params: Value) -> Result<Value, (i64, String)> {
        if self.is_busy() {
            return Err(busy());
        }
        let p: PromptParams = parse(params)?;
        let (cancel, cancel_rx) = watch::channel(false);
        let cmd = Command::Prompt {
            text: p.text,
            cancel: cancel_rx,
        };
        if self.commands.send(cmd).await.is_err() {
            return Err((code::FAILED, "the engine stopped".into()));
        }
        self.busy = Some(cancel);
        Ok(json!({}))
    }

    fn is_busy(&self) -> bool {
        self.busy.is_some() || self.command.is_some()
    }

    fn reply_if_ready(&mut self) {
        let ready = match self.command.as_mut() {
            Some((_, rx)) => rx.try_recv().ok(),
            None => None,
        };
        if let Some(r) = ready {
            self.on_command_reply(Ok(r));
        }
    }

    fn ask_select(
        &mut self,
        title: &str,
        options: Vec<String>,
    ) -> oneshot::Receiver<Option<String>> {
        let picker_id = self.next_id;
        self.next_id += 1;
        self.outbox.line(rpc::request(
            picker_id,
            method::SELECT,
            SelectParams {
                title: title.into(),
                options,
                from: "runes".into(),
            },
        ));
        let (tx, rx) = oneshot::channel();
        self.picker = Some((picker_id, tx));
        rx
    }

    fn on_command_reply(
        &mut self,
        reply: Result<Result<RunReply, String>, oneshot::error::RecvError>,
    ) {
        let Some((id, _)) = self.command.take() else {
            return;
        };
        self.login = None;
        self.picker = None;
        let reply = reply.unwrap_or_else(|_| Err("the engine stopped".into()));
        // A turn that follows keeps us busy until its turn_end.
        if !matches!(reply, Ok(RunReply { turn: true, .. })) {
            self.busy = None;
        }
        if id.is_null() {
            return;
        }
        self.outbox.line(match reply {
            Ok(r) => rpc::ok(id, CommandResult { text: r.text }),
            Err(e) => rpc::error(id, code::FAILED, &e),
        });
    }

    /// The UI's answer to a `ui/confirm` or `ui/select` we sent.
    async fn on_answer(&mut self, id: Value, result: Result<Value, String>) {
        if let Some((picker_id, _)) = &self.picker {
            if id.as_u64() == Some(*picker_id) {
                let (_, tx) = self.picker.take().unwrap();
                let choice = result.as_ref().ok().and_then(|v| v["choice"].as_str());
                let _ = tx.send(choice.map(String::from));
                return;
            }
        }
        let Some((host_id, request)) = id.as_u64().and_then(|i| self.ui_requests.remove(&i)) else {
            self.log(&format!("reply with unknown id {id}, ignored"));
            return;
        };
        let reply = match (&request, result) {
            (UiRequest::Confirm { .. }, Ok(v)) => serde_json::from_value::<ConfirmReply>(v)
                .map(|r| UiReply::Confirm(r.ok))
                .unwrap_or(request.no_answer()),
            (UiRequest::Select { .. }, Ok(v)) => serde_json::from_value::<SelectReply>(v)
                .map(|r| UiReply::Select(r.choice))
                .unwrap_or(request.no_answer()),
            (_, Err(_)) => request.no_answer(),
        };
        let _ = self
            .commands
            .send(Command::Answer { id: host_id, reply })
            .await;
    }

    /// Append to `~/.runes/logs/runes.log`. The UI owns the terminal, so never print.
    fn log(&self, msg: &str) {
        if let Some(dir) = self.log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
        {
            let _ = writeln!(f, "[{}] ui: {msg}", now_ms());
        }
    }
}

/// Every `/command` for `hello`: runes' own, then the extensions'.
fn command_list(host: &Host) -> Vec<wire::CommandInfo> {
    let own = commands::ENGINE
        .iter()
        .map(|(name, args, description)| wire::CommandInfo {
            name: name.to_string(),
            description: description.to_string(),
            from: "runes".into(),
            args: (!args.is_empty()).then(|| args.to_string()),
        });
    own.chain(host.command_list()).collect()
}

/// `command` with one of runes' own names runs like that name's method, so a UI can send
/// every `/command` the same way. `/compact`'s args become its focus.
fn engine_command(m: &str, params: Value) -> (&str, Value) {
    if m != method::COMMAND {
        return (m, params);
    }
    let Ok(p) = serde_json::from_value::<CommandParams>(params.clone()) else {
        return (m, params);
    };
    match p.name.as_str() {
        "clear" => (method::CLEAR, json!({})),
        "quit" => (method::QUIT, json!({})),
        "compact" if p.args.trim().is_empty() => (method::COMPACT, json!({})),
        "compact" => (method::COMPACT, json!({ "focus": p.args.trim() })),
        _ => (m, params),
    }
}

fn busy() -> (i64, String) {
    (code::FAILED, "a turn or command is already running".into())
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, (i64, String)> {
    serde_json::from_value(params)
        .map_err(|e| (code::INVALID_PARAMS, format!("invalid params: {e}")))
}
