//! The UI protocol server. Speaks JSON-RPC lines to one UI, over a socket or over
//! stdin/stdout (`--rpc`), and translates between it and the engine's channels.
//! See docs/0.3-UI_DESIGN.md.

pub mod daemon;
mod handoff;
mod launch;
mod lifecycle;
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
    ContextInfo, Hello, NotifyParams, PromptParams, QueueAddParams, QueueChangedParams,
    QueueEditParams, QueueRemoveParams, SelectParams, SelectReply, SessionHandoff, Snapshot,
    PROTOCOL,
};
use runes_protocol::Msg;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{
    Command, Event, Outcome, PendingQueue, QueueError, RunReply, UiReply, UiRequest,
};
use crate::commands;
use crate::ext::{now_ms, Host};
pub use launch::launch;
pub use lifecycle::serve_daemon;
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
    /// Pending steering and follow-up messages for this session.
    pub pending: Arc<Mutex<PendingQueue>>,
    /// Cancel switch of the active turn, shared with the engine.
    pub active_cancel: Arc<Mutex<Option<watch::Sender<bool>>>>,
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
        // A follow-up started by the engine has no client-owned cancel sender.
        if let Some(cancel) = self.active_cancel.lock().unwrap().take() {
            let _ = cancel.send(true);
        }
        drop(self.commands);
        // Allow the cancelled turn to finish writing its log, but don't wait on a stuck tool.
        let stopped = tokio::time::timeout(Duration::from_secs(2), self.task).await;
        self.host.shutdown().await;
        if matches!(stopped, Ok(Ok(()))) {
            let path = self.session_path.clone();
            let cleanup = tokio::task::spawn_blocking(move || {
                let removed = crate::session::remove_if_empty(&path)?;
                if removed {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::remove_dir(parent);
                    }
                }
                Ok::<bool, anyhow::Error>(removed)
            });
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

type PendingHandoff = (
    Option<Value>,
    oneshot::Receiver<Result<SessionHandoff, String>>,
);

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
    /// Cancel switch of the active turn (shared with the engine for follow-ups and reconnects).
    active_cancel: Arc<Mutex<Option<watch::Sender<bool>>>>,
    /// Whether a turn is currently running (including engine-started follow-up turns).
    turn_running: bool,
    /// Pending steering and follow-up messages for this session.
    pending: Arc<Mutex<PendingQueue>>,
    /// The `command` request waiting for the engine: (request id, reply).
    command: Option<(Value, oneshot::Receiver<Result<RunReply, String>>)>,
    /// Daemon `run` directory when serving a persistent daemon; `None` in `--rpc` mode.
    daemon_run_dir: Option<PathBuf>,
    /// In-flight cross-engine session handoff: `(request id, reply)`.
    /// `id` is cleared if the requesting UI detaches before completion.
    handoff: Option<PendingHandoff>,
    /// Our request id → (the host's id, what was asked).
    ui_requests: HashMap<u64, (u64, UiRequest)>,
    next_id: u64,
    log: PathBuf,
}

impl Server {
    fn new(engine: &Engine, outbox: Arc<Outbox>, next_id: u64) -> Self {
        Self {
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
            active_cancel: engine.active_cancel.clone(),
            turn_running: false,
            pending: engine.pending.clone(),
            command: None,
            daemon_run_dir: None,
            handoff: None,
            ui_requests: HashMap::new(),
            next_id,
            log: engine.log.clone(),
        }
    }

    fn new_daemon(engine: &Engine, outbox: Arc<Outbox>, next_id: u64, run_dir: PathBuf) -> Self {
        let mut s = Self::new(engine, outbox, next_id);
        s.daemon_run_dir = Some(run_dir);
        s
    }

    /// Events from the handshake wait in the channel and follow the snapshot.
    fn attach(engine: &Engine, outbox: Arc<Outbox>, next_id: u64) -> Self {
        let mut s = Self::new(engine, outbox, next_id);
        s.send_hello_snapshot(engine);
        s
    }

    fn send_hello_snapshot(&mut self, engine: &Engine) {
        self.send(wire::Event::Hello(Hello {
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
        self.send(wire::Event::Snapshot(Snapshot {
            messages,
            running: self.mirror.running(),
        }));
        if engine.model.is_empty() {
            self.send(wire::Event::Notice {
                text: crate::config::NO_MODEL.into(),
            });
        }
    }

    /// Send the session's current pending message queue to the attached UI.
    pub(crate) fn send_queue(&self) {
        let messages = self.pending.lock().unwrap().snapshot();
        self.outbox.line(rpc::notification(
            method::QUEUE_CHANGED,
            QueueChangedParams { messages },
        ));
    }

    fn send(&mut self, ev: wire::Event) {
        let ts = now_ms();
        self.mirror.apply(ts, &ev);
        self.outbox.event(ts, ev);
    }

    fn on_event(&mut self, ev: Event) {
        let wire = match ev {
            Event::TurnStart { prompt } => {
                self.turn_running = true;
                wire::Event::TurnStart { prompt }
            }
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
            Event::QueueChanged => {
                self.send_queue();
                return;
            }
            Event::TurnEnd { elapsed, outcome } => {
                self.busy = None;
                self.turn_running = false;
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
            method::QUEUE_ADD => self.queue_add(params).await,
            method::QUEUE_EDIT => self.queue_edit(params),
            method::QUEUE_REMOVE => self.queue_remove(params),
            method::SESSIONS_LIST => self.session_list().await,
            method::COMMAND => match parse::<CommandParams>(params) {
                Err(e) => Err(e),
                Ok(p) if p.name == "info" => self.session_info().await,
                Ok(p) if matches!(p.name.as_str(), "new" | "resume") => {
                    return self.session_switch(id, p).await;
                }
                Ok(_) if self.is_busy() => Err(busy()),
                Ok(p) if p.name == "sessions" => self.session_list().await,
                Ok(p) if matches!(p.name.as_str(), "name" | "delete") => {
                    self.edit_session(p.name, p.args).await
                }
                Ok(p) if p.name == "login" => match self.start_login(id.clone(), &p.args) {
                    Ok(()) => return Flow::Go,
                    Err(e) => Err(e),
                },
                Ok(p) if p.name == "model" => match self.start_model(id.clone(), &p.args).await {
                    Ok(()) => return Flow::Go,
                    Err(e) => Err(e),
                },
                Ok(p) if p.name == "thinking" => {
                    match self.start_thinking(id.clone(), &p.args).await {
                        Ok(()) => return Flow::Go,
                        Err(e) => Err(e),
                    }
                }
                Ok(p) => {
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
                if let Some(cancel) = self.active_cancel.lock().unwrap().as_ref() {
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
        let slot = self
            .commands
            .reserve()
            .await
            .map_err(|_| (code::FAILED, "the engine stopped".to_string()))?;
        *self.active_cancel.lock().unwrap() = Some(cancel.clone());
        slot.send(make(cancel_rx, reply));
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
        let slot = self
            .commands
            .reserve()
            .await
            .map_err(|_| (code::FAILED, "the engine stopped".to_string()))?;
        *self.active_cancel.lock().unwrap() = Some(cancel.clone());
        slot.send(cmd);
        self.busy = Some(cancel);
        Ok(json!({}))
    }

    async fn queue_add(&mut self, params: Value) -> Result<Value, (i64, String)> {
        let p: QueueAddParams = parse(params)?;
        {
            let mut pending = self.pending.lock().unwrap();
            pending.add(p.kind, p.text).map_err(queue_err)?;
        }
        self.send_queue();
        // The agent may have finished while TurnEnd is still in the event channel.
        // Check the agent's sender rather than the UI's lagging busy indicator.
        if self.active_cancel.lock().unwrap().is_none() && self.command.is_none() {
            self.commands
                .send(Command::DrainQueue)
                .await
                .map_err(|_| (code::FAILED, "the engine stopped".to_string()))?;
        }
        Ok(json!({}))
    }

    fn queue_edit(&self, params: Value) -> Result<Value, (i64, String)> {
        let p: QueueEditParams = parse(params)?;
        {
            let mut pending = self.pending.lock().unwrap();
            pending.edit(p.id, p.text).map_err(queue_err)?;
        }
        self.send_queue();
        Ok(json!({}))
    }

    fn queue_remove(&self, params: Value) -> Result<Value, (i64, String)> {
        let p: QueueRemoveParams = parse(params)?;
        {
            let mut pending = self.pending.lock().unwrap();
            pending.remove(p.id).map_err(queue_err)?;
        }
        self.send_queue();
        Ok(json!({}))
    }

    fn is_busy(&self) -> bool {
        self.busy.is_some()
            || self.command.is_some()
            || self.turn_running
            || self.active_cancel.lock().unwrap().is_some()
    }

    pub(super) fn is_daemon_busy(&self) -> bool {
        self.is_busy()
            || !self.pending.lock().unwrap().is_empty()
            || self
                .ui_requests
                .values()
                .any(|(host_id, _)| self.host.ui_pending(*host_id))
    }

    fn reply_err(&self, id: Option<Value>, err_code: i64, msg: &str) {
        match id {
            Some(id) => self.outbox.line(rpc::error(id, err_code, msg)),
            None => self.log(&format!("command failed: {msg}")),
        }
    }

    async fn session_switch(&mut self, id: Option<Value>, p: CommandParams) -> Flow {
        let allow_handoff = p.handoff && self.daemon_run_dir.is_some();

        // Guard repeated/conflicting switches while a cross-engine handoff is in flight.
        if self.handoff.is_some() {
            self.reply_err(id, code::FAILED, "a session switch is already in progress");
            return Flow::Go;
        }

        if !allow_handoff {
            if self.is_busy() {
                let (c, msg) = busy();
                self.reply_err(id, c, &msg);
                return Flow::Go;
            }
            if !self.pending.lock().unwrap().is_empty() {
                self.reply_err(
                    id,
                    code::FAILED,
                    "cannot switch sessions while messages are queued; remove them first",
                );
                return Flow::Go;
            }
            return match self.prepare_session(&p.name, &p.args).await {
                Ok(ready) => Flow::Switch(Box::new(ready), id),
                Err(e) => {
                    self.reply_err(id, code::FAILED, &e.to_string());
                    Flow::Go
                }
            };
        }

        let run_dir = self.daemon_run_dir.clone().unwrap();
        if p.name == "new" {
            if !p.args.trim().is_empty() {
                self.reply_err(id, code::FAILED, "Usage: /new");
                return Flow::Go;
            }
            if self.is_daemon_busy() {
                let Some(id) = id else {
                    self.reply_err(
                        None,
                        code::INVALID_PARAMS,
                        "session handoff requires a request id",
                    );
                    return Flow::Go;
                };
                let cwd = self.cwd.clone();
                self.start_handoff(id, async move { handoff::spawn_new(&cwd).await });
                return Flow::Go;
            }
            return match self.prepare_session(&p.name, &p.args).await {
                Ok(ready) => Flow::Switch(Box::new(ready), id),
                Err(e) => {
                    self.reply_err(id, code::FAILED, &e.to_string());
                    Flow::Go
                }
            };
        }

        let target_id = p.args.trim().to_owned();
        if target_id == self.session_id {
            self.reply_err(id, code::FAILED, "This session is already active.");
            return Flow::Go;
        }
        if self.is_daemon_busy() {
            let Some(id) = id else {
                self.reply_err(
                    None,
                    code::INVALID_PARAMS,
                    "session handoff requires a request id",
                );
                return Flow::Go;
            };
            let runes_dir = self.host.runes_dir().to_path_buf();
            let cwd = self.cwd.clone();
            let current_id = self.session_id.clone();
            self.start_handoff(id, async move {
                handoff::resume_busy(&runes_dir, &run_dir, &cwd, &current_id, &target_id).await
            });
            return Flow::Go;
        }

        // Idle daemon + handoff-capable resume: hand off to an existing detached daemon
        // if live, otherwise keep in-process Flow::Switch for stopped logs.
        match handoff::find_live_target(&run_dir, &target_id).await {
            Ok(Some(target)) => {
                if let Some(id) = id {
                    self.outbox.line(rpc::ok(
                        id,
                        CommandResult {
                            handoff: Some(target),
                            ..Default::default()
                        },
                    ));
                }
                Flow::Go
            }
            Err(err) => {
                self.reply_err(id, code::FAILED, &err);
                Flow::Go
            }
            Ok(None) => match self.prepare_stopped_resume(&run_dir, &target_id).await {
                Ok(ready) => Flow::Switch(Box::new(ready), id),
                Err(e) => {
                    self.reply_err(id, code::FAILED, &e.to_string());
                    Flow::Go
                }
            },
        }
    }

    fn start_handoff<F>(&mut self, id: Value, task: F)
    where
        F: Future<Output = Result<SessionHandoff, String>> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = tx.send(task.await);
        });
        self.handoff = Some((Some(id), rx));
    }

    pub(super) fn on_handoff_reply(
        &mut self,
        reply: Result<Result<SessionHandoff, String>, oneshot::error::RecvError>,
    ) {
        let Some((id, _)) = self.handoff.take() else {
            return;
        };
        let reply = reply.unwrap_or_else(|_| Err("session handoff cancelled".into()));
        match (id, reply) {
            (Some(id), Ok(target)) => self.outbox.line(rpc::ok(
                id,
                CommandResult {
                    handoff: Some(target),
                    ..Default::default()
                },
            )),
            (Some(id), Err(err)) => self.outbox.line(rpc::error(id, code::FAILED, &err)),
            (None, Err(err)) => self.log(&format!("handoff failed: {err}")),
            (None, Ok(_)) => {}
        }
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
            // The agent may already have installed a queued follow-up's cancel sender.
            if let Some(command) = self.busy.take() {
                let mut active = self.active_cancel.lock().unwrap();
                if active.as_ref().is_some_and(|tx| tx.same_channel(&command)) {
                    *active = None;
                }
            }
        }
        if id.is_null() {
            return;
        }
        self.outbox.line(match reply {
            Ok(r) => rpc::ok(
                id,
                CommandResult {
                    text: r.text,
                    ..Default::default()
                },
            ),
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

fn queue_err(err: QueueError) -> (i64, String) {
    let c = match err {
        QueueError::EmptyText => code::INVALID_PARAMS,
        QueueError::NotFound(_) => code::FAILED,
    };
    (c, err.to_string())
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, (i64, String)> {
    serde_json::from_value(params)
        .map_err(|e| (code::INVALID_PARAMS, format!("invalid params: {e}")))
}
