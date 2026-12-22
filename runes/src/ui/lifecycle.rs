//! Persistent daemon lifecycle: attach, detach, reconnect with fresh hello/snapshot
//! and pending UI request replay, single-client enforcement, and session switching.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use runes_protocol::rpc::{self, code};
use runes_protocol::ui::{method, ConfirmParams, SelectParams};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::net::unix::OwnedReadHalf;
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use super::daemon::{self, CtlReq, DaemonSockets, RunningInfo, SessionLock, StopResult};
use super::outbox::Outbox;
use super::{Engine, Flow, Server, FLUSH_GRACE};
use crate::agent::{Event, UiRequest};

// Send the shutdown result, then wait for the control socket writer to flush it.
type StopReply = (
    oneshot::Sender<Result<StopResult, String>>,
    oneshot::Receiver<()>,
);

struct AttachedClient {
    lines: Lines<BufReader<OwnedReadHalf>>,
    outbox: Arc<Outbox>,
    writer: JoinHandle<()>,
}

/// Keep `engine` alive across UI disconnects and reattaches until `--stop` (idle only)
/// or `SIGTERM`. Only one UI may be attached at a time.
pub async fn serve_daemon(
    mut engine: Engine,
    run_dir: PathBuf,
    mut sockets: DaemonSockets,
    mut session_lock: SessionLock,
) {
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let (attach_tx, _) = watch::channel(0u64);
    let mut attach_seq = 0u64;
    let mut next_id = 1u64;
    let mut client: Option<AttachedClient> = None;
    let mut pending_from: HashMap<u64, String> = HashMap::new();
    let mut switched: Option<Value> = None;
    let mut stop_reply: Option<StopReply> = None;

    engine.host.set_ui_attached(false);

    'sessions: loop {
        // Wait for extensions' handshakes before accepting/attaching a UI, while still
        // answering control requests (`status`, `wait_attach`, `stop`) and `SIGTERM`.
        let ready = wait_host_ready(
            &engine,
            &sockets.sock_path,
            &sockets.ctl_path,
            &mut sockets.ctl_rx,
            &attach_tx,
            attach_seq,
            client.is_some(),
            &mut sigterm,
            &mut stop_reply,
        )
        .await;
        if !ready {
            break 'sessions;
        }

        let mut s = Server::new_daemon(&engine, Outbox::detached(), next_id, run_dir.clone());
        let switch_reply = switched.take();
        if let Some(c) = &client {
            s.reconnect(&engine, c.outbox.clone(), &mut pending_from);
            if let Some(id) = switch_reply {
                c.outbox.line(rpc::ok(id, json!({})));
            }
        }

        let switch = loop {
            let client_outbox = client.as_ref().map(|c| c.outbox.clone());
            tokio::select! {
                // Preserve startup warnings until the first UI has its hello and snapshot.
                // After that, consume events even when detached to maintain the live mirror.
                ev = engine.events.recv(), if attach_seq != 0 => match ev {
                    Some(ev) => {
                        track_engine_event(&mut engine, &mut pending_from, &ev);
                        if matches!(ev, Event::TurnStart { .. }) {
                            s.reply_if_ready();
                        }
                        s.on_event(ev);
                    }
                    None => break None,
                },
                line = async { client.as_mut().unwrap().lines.next_line().await }, if client.is_some() => {
                    match line {
                        Ok(Some(line)) => match s.on_line(&line).await {
                            Flow::Go => {}
                            Flow::Quit => {
                                detach_client(&mut client, &mut s, &engine, true).await;
                                session_lock.mark_detached();
                            }
                            Flow::Switch(ready, id) => {
                                match SessionLock::acquire(&run_dir, ready.session_id()) {
                                    Ok(new_lock) => break Some((ready, id, new_lock)),
                                    Err(err) => {
                                        if let Some(id) = id {
                                            s.outbox.line(rpc::error(id, code::FAILED, &err));
                                        }
                                    }
                                }
                            }
                        },
                        _ => {
                            detach_client(&mut client, &mut s, &engine, false).await;
                            session_lock.mark_detached();
                        }
                    }
                }
                reply = async { (&mut s.command.as_mut().unwrap().1).await }, if s.command.is_some() => {
                    let mut deferred = None;
                    while let Ok(ev) = engine.events.try_recv() {
                        if matches!(ev, Event::TurnStart { .. }) {
                            deferred = Some(ev);
                            break;
                        }
                        track_engine_event(&mut engine, &mut pending_from, &ev);
                        s.on_event(ev);
                    }
                    s.on_command_reply(reply);
                    if let Some(ev) = deferred {
                        track_engine_event(&mut engine, &mut pending_from, &ev);
                        s.on_event(ev);
                    }
                }
                reply = async { (&mut s.handoff.as_mut().unwrap().1).await }, if s.handoff.is_some() => {
                    s.on_handoff_reply(reply);
                }
                _ = async { client_outbox.as_ref().unwrap().dead().await }, if client_outbox.is_some() => {
                    s.log("UI stopped reading (more than 10 MB waiting) or its pipe broke; detaching");
                    detach_client(&mut client, &mut s, &engine, false).await;
                    session_lock.mark_detached();
                }
                accepted = sockets.ui_listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            if client.is_some() {
                                s.log("rejected second UI connection while another UI is attached");
                                drop(stream);
                            } else {
                                attach_seq += 1;
                                attach_client(stream, &mut client, &mut s, &engine, &mut pending_from);
                                attach_tx.send_replace(attach_seq);
                            }
                        }
                        Err(e) => {
                            s.log(&format!("accept failed: {e}"));
                        }
                    }
                }
                ctl = sockets.ctl_rx.recv() => {
                    match ctl {
                        Some(CtlReq::Status(reply)) => {
                            let _ = reply.send(running_info(
                                &engine,
                                &sockets.sock_path,
                                &sockets.ctl_path,
                                is_daemon_busy(&s),
                                client.is_some(),
                                attach_seq,
                            ));
                        }
                        Some(CtlReq::WaitAttach { after, reply }) => {
                            spawn_wait_attach(&attach_tx, after, reply);
                        }
                        Some(CtlReq::Stop { reply, flushed }) => {
                            if is_daemon_busy(&s) {
                                let _ = reply.send(Err(format!(
                                    "session {} is busy; wait for it to become idle or attach and cancel",
                                    engine.session_id
                                )));
                            } else {
                                stop_reply = Some((reply, flushed));
                                break None;
                            }
                        }
                        None => break None,
                    }
                }
                _ = recv_sigterm(&mut sigterm) => {
                    break None;
                }
            }
        };

        let Some((ready, switched_id, new_lock)) = switch else {
            detach_client(&mut client, &mut s, &engine, true).await;
            drop(s);
            break 'sessions;
        };

        if let Some(cancel) = s.busy.take() {
            let _ = cancel.send(true);
        }
        if let Some(task) = s.login.take() {
            let _ = task.await;
        }
        next_id = s.next_id;
        switched = switched_id;
        drop(s);
        engine.shutdown().await;
        session_lock = new_lock;
        pending_from.clear();
        engine = ready.start();
        if client.is_none() {
            engine.host.set_ui_attached(false);
        }
    }

    // Clean shutdown: detach any client, stop engine, remove sockets/lock, reply to `--stop`.
    if let Some(c) = client.take() {
        c.outbox.close();
        let _ = tokio::time::timeout(FLUSH_GRACE, c.writer).await;
    }
    let session_id = engine.session_id.clone();
    let saved = engine.shutdown().await;
    drop(session_lock);
    sockets.remove_ui_socket();
    sockets.remove_ctl_socket();
    if let Some((reply, flushed)) = stop_reply {
        let _ = reply.send(Ok(daemon::stop_result(session_id, saved)));
        let _ = tokio::time::timeout(FLUSH_GRACE, flushed).await;
    }
    drop(sockets);
}

fn is_daemon_busy(s: &Server) -> bool {
    s.is_daemon_busy() || s.handoff.is_some()
}

fn attach_client(
    stream: UnixStream,
    client: &mut Option<AttachedClient>,
    s: &mut Server,
    engine: &Engine,
    pending_from: &mut HashMap<u64, String>,
) {
    let (reader, writer) = stream.into_split();
    let (outbox, writer_task) = Outbox::spawn(writer);
    let lines = BufReader::new(reader).lines();
    s.reconnect(engine, outbox.clone(), pending_from);
    *client = Some(AttachedClient {
        lines,
        outbox,
        writer: writer_task,
    });
}

async fn detach_client(
    client: &mut Option<AttachedClient>,
    s: &mut Server,
    engine: &Engine,
    flush: bool,
) {
    let Some(c) = client.take() else {
        return;
    };
    s.detach(engine).await;
    c.outbox.close();
    if flush {
        let _ = tokio::time::timeout(FLUSH_GRACE, c.writer).await;
    } else {
        c.writer.abort();
    }
}

fn track_engine_event(engine: &mut Engine, pending_from: &mut HashMap<u64, String>, ev: &Event) {
    match ev {
        Event::ModelChanged { model } => engine.model = model.clone(),
        Event::ThinkingChanged { thinking } => engine.thinking = *thinking,
        Event::ThinkingOptions { levels } => engine.thinking_levels = levels.clone(),
        Event::ContextUpdated { context } => engine.context = *context,
        Event::UiRequest { id, from, .. } => {
            pending_from.retain(|id, _| engine.host.ui_pending(*id));
            pending_from.insert(*id, from.clone());
        }
        _ => {}
    }
}

fn running_info(
    engine: &Engine,
    sock_path: &std::path::Path,
    ctl_path: &std::path::Path,
    busy: bool,
    attached: bool,
    attach_seq: u64,
) -> RunningInfo {
    RunningInfo {
        pid: std::process::id(),
        session_id: engine.session_id.clone(),
        session_path: engine.session_path.clone(),
        cwd: engine.cwd.clone(),
        model: engine.model.clone(),
        busy,
        attached,
        attach_seq,
        socket: sock_path.to_path_buf(),
        ctl: ctl_path.to_path_buf(),
    }
}

fn spawn_wait_attach(attach_tx: &watch::Sender<u64>, after: u64, reply: oneshot::Sender<bool>) {
    let mut rx = attach_tx.subscribe();
    if *rx.borrow_and_update() > after {
        let _ = reply.send(true);
        return;
    }
    tokio::spawn(async move {
        let ok = rx.wait_for(|v| *v > after).await.is_ok();
        let _ = reply.send(ok);
    });
}

#[allow(clippy::too_many_arguments)]
async fn wait_host_ready(
    engine: &Engine,
    sock_path: &std::path::Path,
    ctl_path: &std::path::Path,
    ctl_rx: &mut tokio::sync::mpsc::Receiver<CtlReq>,
    attach_tx: &watch::Sender<u64>,
    attach_seq: u64,
    attached: bool,
    sigterm: &mut Option<tokio::signal::unix::Signal>,
    stop_reply: &mut Option<StopReply>,
) -> bool {
    let ready = engine.host.ready();
    tokio::pin!(ready);
    loop {
        tokio::select! {
            _ = &mut ready => return true,
            ctl = ctl_rx.recv() => match ctl {
                Some(CtlReq::Status(reply)) => {
                    let _ = reply.send(running_info(
                        engine,
                        sock_path,
                        ctl_path,
                        false,
                        attached,
                        attach_seq,
                    ));
                }
                Some(CtlReq::WaitAttach { after, reply }) => {
                    spawn_wait_attach(attach_tx, after, reply);
                }
                Some(CtlReq::Stop { reply, flushed }) => {
                    *stop_reply = Some((reply, flushed));
                    return false;
                }
                None => return false,
            },
            _ = recv_sigterm(sigterm) => return false,
        }
    }
}

async fn recv_sigterm(sigterm: &mut Option<tokio::signal::unix::Signal>) {
    match sigterm {
        Some(s) => {
            let _ = s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

impl Server {
    /// Attach or reattach a UI connection: send fresh `hello` + `snapshot` (including any
    /// active turn), sync pending queue items, and replay still-pending extension UI requests.
    pub(super) fn reconnect(
        &mut self,
        engine: &Engine,
        outbox: Arc<Outbox>,
        pending_from: &mut HashMap<u64, String>,
    ) {
        self.outbox = outbox;
        engine.host.set_ui_attached(true);
        self.send_hello_snapshot(engine);
        self.send_queue();
        self.replay_ui_requests(pending_from);
    }

    /// Detach the current UI without cancelling an active agent turn or extension command.
    pub(super) async fn detach(&mut self, engine: &Engine) {
        self.outbox = Outbox::detached();
        engine.host.set_ui_attached(false);
        // Cancel UI-bound pickers or browser login tied to the old connection.
        let had_picker = self.picker.take().is_some();
        let had_login = self.login.is_some();
        if had_picker || had_login {
            if let Some(cancel) = self.busy.take() {
                let _ = cancel.send(true);
            }
            if let Some(task) = self.login.take() {
                let _ = task.await;
            }
        }
        // An in-flight command or handoff from the old UI must not send its reply to a future UI.
        if let Some((ref mut id, _)) = self.command {
            *id = Value::Null;
        }
        if let Some((ref mut id, _)) = self.handoff {
            *id = None;
        }
    }

    fn replay_ui_requests(&mut self, pending_from: &mut HashMap<u64, String>) {
        self.ui_requests
            .retain(|_, (host_id, _)| self.host.ui_pending(*host_id));
        pending_from.retain(|host_id, _| self.host.ui_pending(*host_id));

        let mut ids: Vec<u64> = self.ui_requests.keys().copied().collect();
        ids.sort_unstable();
        for rpc_id in ids {
            let Some((host_id, request)) = self.ui_requests.get(&rpc_id) else {
                continue;
            };
            let from = pending_from.get(host_id).cloned().unwrap_or_default();
            let line = match request {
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
            self.outbox.line(line);
        }
    }
}
