//! One extension process: spawning it, reading and writing JSON lines, matching
//! replies to requests, and the failure rules that disable it.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{oneshot, watch, Notify};

mod stream;
use stream::Pending;

use super::now_ms;
use super::spec::Spec;
use crate::queue::{self, Queue};
use crate::settings::ExtConfig;

const MAX_BAD_LINES: u32 = 10;
const MAX_TIMEOUTS: u32 = 3;
const DEFAULT_EVENTS_MS: u64 = 3_000;
const DEFAULT_TOOLS_MS: u64 = 120_000;
const DEFAULT_COMMANDS_MS: u64 = 120_000;

const RUNNING: u8 = 0;
/// Shutting down: the writer drains what's queued, then closes stdin.
const CLOSING: u8 = 1;
const DISABLED: u8 = 2;

/// What kind of wait a request is. It decides the failure rules.
#[derive(Clone, Copy, PartialEq)]
pub enum Wait {
    /// `initialize`: no strikes, no cancel.
    Handshake,
    /// A hook event: the clock pauses during the extension's own UI requests, and
    /// a timeout counts toward the three strikes.
    Event,
    /// A tool or `/command`: abandoning it sends `cancel`; timeouts don't count.
    Work,
}

/// Why a request got no usable answer.
#[derive(Debug)]
pub enum Fail {
    Timeout,
    /// The extension replied with a JSON-RPC error.
    Error(String),
    /// The extension is disabled or exited before answering.
    Gone,
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Timeout => write!(f, "no answer in time"),
            Fail::Error(e) => write!(f, "error: {e}"),
            Fail::Gone => write!(f, "not running"),
        }
    }
}

pub struct Ext {
    pub name: String,
    pub events_timeout: Duration,
    pub tools_timeout: Duration,
    pub commands_timeout: Duration,
    pub spec: OnceLock<Spec>,
    state: AtomicU8,
    queue: Mutex<Queue>,
    wake: Notify,
    pending: Mutex<HashMap<u64, Pending>>,
    next_id: AtomicU64,
    timeouts: AtomicU32,
    bad_lines: AtomicU32,
    /// (Open questions, UI connected). Detached human waits don't consume work timeouts.
    pub asks: watch::Sender<(usize, bool)>,
    child: Mutex<Option<Child>>,
    log: Mutex<Option<std::fs::File>>,
    /// Called once with a one-line reason when the extension gets disabled.
    on_disable: Box<dyn Fn(&str) + Send + Sync>,
}

impl Ext {
    /// Start the process. Returns its pipes unless it failed to start, in which
    /// case the extension is already disabled.
    pub fn spawn(
        cfg: &ExtConfig,
        cwd: &Path,
        logs: Option<&Path>,
        on_disable: Box<dyn Fn(&str) + Send + Sync>,
    ) -> (Arc<Ext>, Option<(ChildStdin, ChildStdout)>) {
        // Auth-only children have no log: even malformed stdout or stderr can contain secrets.
        let log = logs.and_then(|dir| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("{}.log", cfg.name)))
                .ok()
        });
        let stderr = log
            .as_ref()
            .and_then(|f| f.try_clone().ok())
            .map_or_else(Stdio::null, Stdio::from);

        let t = &cfg.timeouts;
        let ext = Arc::new(Ext {
            name: cfg.name.clone(),
            events_timeout: Duration::from_millis(t.events.unwrap_or(DEFAULT_EVENTS_MS)),
            tools_timeout: Duration::from_millis(t.tools.unwrap_or(DEFAULT_TOOLS_MS)),
            commands_timeout: Duration::from_millis(t.commands.unwrap_or(DEFAULT_COMMANDS_MS)),
            spec: OnceLock::new(),
            state: AtomicU8::new(RUNNING),
            queue: Mutex::new(Queue::new(text_line)),
            wake: Notify::new(),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            timeouts: AtomicU32::new(0),
            bad_lines: AtomicU32::new(0),
            asks: watch::channel((0, true)).0,
            child: Mutex::new(None),
            log: Mutex::new(log),
            on_disable,
        });

        let spawned = tokio::process::Command::new(&cfg.command[0])
            .args(&cfg.command[1..])
            .envs(&cfg.env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(mut child) => {
                let pipes = child.stdin.take().zip(child.stdout.take());
                *ext.child.lock().unwrap() = Some(child);
                (ext, pipes)
            }
            Err(e) => {
                ext.disable(&format!("failed to start {:?}: {e}", cfg.command[0]));
                (ext, None)
            }
        }
    }

    pub fn running(&self) -> bool {
        self.state.load(Ordering::SeqCst) == RUNNING
    }

    /// Subscribed to this event and still running.
    pub fn wants(&self, event: &str) -> bool {
        self.running() && self.spec.get().is_some_and(|s| s.events.contains(event))
    }

    pub fn blocks_on_timeout(&self, event: &str) -> bool {
        self.spec
            .get()
            .is_some_and(|s| s.block_on_timeout.contains(event))
    }

    /// Append a line to `~/.runes/logs/<name>.log`, next to the extension's stderr.
    pub fn log(&self, msg: &str) {
        if let Some(f) = self.log.lock().unwrap().as_mut() {
            let _ = writeln!(f, "[runes {}] {msg}", now_ms());
        }
    }

    /// Stop talking to the extension for the rest of the session and kill it.
    /// Only the first call logs and warns.
    pub fn disable(&self, reason: &str) {
        let before = self.state.swap(DISABLED, Ordering::SeqCst);
        // Dropping the senders wakes every waiting request with `Fail::Gone`.
        self.pending.lock().unwrap().clear();
        self.queue.lock().unwrap().clear();
        self.wake.notify_one();
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.start_kill();
        }
        if before == RUNNING {
            self.log(&format!("disabled: {reason}"));
            (self.on_disable)(reason);
        }
    }

    // ------------------------------------------------------------- sending

    fn push(&self, f: impl FnOnce(&mut Queue)) {
        if !self.running() {
            return;
        }
        let over = {
            let mut q = self.queue.lock().unwrap();
            f(&mut q);
            q.bytes() > queue::LIMIT
        };
        if over {
            self.disable("stopped reading: more than 10 MB waiting to be sent");
        } else {
            self.wake.notify_one();
        }
    }

    pub fn send_text(&self, ts: u64, text: &str) {
        self.push(|q| q.push_text(ts, text));
    }

    pub fn send(&self, msg: Value) {
        self.push(|q| q.push_line(msg.to_string()));
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn respond(&self, id: Value, result: Result<Value, String>) {
        let msg = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
        };
        self.send(msg);
    }

    /// Send a request and wait up to `limit` for the reply. For `Wait::Event` the clock
    /// stops while the extension has a question open with the user.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
        wait: Wait,
    ) -> Result<Value, Fail> {
        if !self.running() {
            return Err(Fail::Gone);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, mut rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, Pending::Single(tx));
        // Runs on timeout and when the caller gives up (the future is dropped).
        // A reply arriving after that is an unknown id.
        let _forget = Forget {
            ext: self,
            id,
            cancel: wait == Wait::Work,
        };
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));

        let mut asks = self.asks.subscribe();
        let mut left = limit;
        loop {
            let (questions, attached) = *asks.borrow_and_update();
            let asking =
                questions > 0 && (wait == Wait::Event || (wait == Wait::Work && !attached));
            let started = Instant::now();
            tokio::select! {
                r = &mut rx => return match r {
                    Ok(Ok(v)) => Ok(v),
                    Ok(Err(e)) => Err(Fail::Error(e)),
                    Err(_) => Err(Fail::Gone),
                },
                _ = asks.changed() => {
                    if !asking {
                        left = left.saturating_sub(started.elapsed());
                    }
                }
                _ = tokio::time::sleep(left), if !asking => break,
            }
        }

        self.log(&format!(
            "no reply to {method} within {} ms",
            limit.as_millis()
        ));
        if wait == Wait::Event && self.timeouts.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_TIMEOUTS {
            self.disable(&format!("{MAX_TIMEOUTS} event timeouts"));
        }
        Err(Fail::Timeout)
    }

    // ------------------------------------------------------------- tasks

    /// Empty the queue into the extension's stdin. Only this task ever waits on the pipe.
    pub fn spawn_writer(self: &Arc<Self>, mut stdin: ChildStdin) {
        let ext = self.clone();
        tokio::spawn(async move {
            loop {
                if ext.state.load(Ordering::SeqCst) == DISABLED {
                    break;
                }
                let next = ext.queue.lock().unwrap().pop();
                match next {
                    Some(line) => {
                        if stdin.write_all(line.as_bytes()).await.is_err() {
                            ext.disable("closed its stdin");
                            break;
                        }
                        ext.queue.lock().unwrap().written();
                    }
                    None if ext.running() => ext.wake.notified().await,
                    None => {
                        // Closing: `shutdown` may have been queued just after our pop.
                        if ext.queue.lock().unwrap().is_empty() {
                            break;
                        }
                    }
                }
            }
            // Dropping stdin sends EOF.
        });
    }

    /// Read protocol lines from stdout. `on_request` gets the extension's requests and
    /// notifications as `(id, method, params)`.
    pub fn spawn_reader(
        self: &Arc<Self>,
        stdout: ChildStdout,
        on_request: impl Fn(Option<Value>, String, Value) + Send + 'static,
    ) {
        let ext = self.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if ext.state.load(Ordering::SeqCst) == DISABLED {
                    break;
                }
                ext.on_line(&line, &on_request);
            }
            ext.exited().await;
        });
    }

    fn on_line(&self, line: &str, on_request: &impl Fn(Option<Value>, String, Value)) {
        if line.trim().is_empty() {
            return;
        }
        let msg = match serde_json::from_str::<Value>(line) {
            Ok(v @ Value::Object(_)) => v,
            _ => {
                if self.fail_malformed_stream() {
                    return;
                }
                self.log(&format!("invalid JSON on stdout, ignored: {line}"));
                if self.bad_lines.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_BAD_LINES {
                    self.disable(&format!("{MAX_BAD_LINES} invalid lines on stdout"));
                }
                return;
            }
        };
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            if method.starts_with("provider/") {
                let valid = msg.get("id").is_none() && msg["jsonrpc"] == "2.0";
                self.stream_event(method, params, valid);
                return;
            }
            on_request(msg.get("id").cloned(), method.to_string(), params);
            return;
        }
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            if !self.fail_malformed_stream() {
                self.log(&format!(
                    "message with neither method nor id, ignored: {line}"
                ));
            }
            return;
        };
        let Some(tx) = self.pending.lock().unwrap().remove(&id) else {
            self.log(&format!("reply with unknown id {id}, ignored"));
            return;
        };
        if matches!(&tx, Pending::Stream(_))
            && (msg["jsonrpc"] != "2.0"
                || msg.get("result").is_some() == msg.get("error").is_some())
        {
            tx.finish(Err("malformed provider reply".into()));
            return;
        }
        let result = match msg.get("error") {
            Some(e) => Err(e
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| e.to_string(), String::from)),
            None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
        };
        tx.finish(result);
    }

    /// stdout closed. Unexpected unless we were shutting down or had disabled it.
    async fn exited(&self) {
        if !self.running() {
            return;
        }
        // stdout closes a moment before the exit status is ready; give it 100 ms.
        let mut status = None;
        for _ in 0..20 {
            status = self
                .child
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten());
            if status.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let why = match status {
            Some(s) => format!("exited ({s})"),
            None => "closed its stdout".to_string(),
        };
        self.disable(&why);
    }

    /// Send `shutdown`, let the writer drain, wait up to `grace` for the process to
    /// exit, then kill it.
    pub async fn stop(&self, grace: Duration) {
        if self.running() {
            self.notify("shutdown", json!({}));
            self.state.store(CLOSING, Ordering::SeqCst);
            self.wake.notify_one();
        }
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            if tokio::time::timeout(grace, child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
        self.state.store(DISABLED, Ordering::SeqCst);
        self.wake.notify_one();
    }
}

/// Removes a request from the pending map when its waiter goes away. If no reply
/// came and `cancel` is set, tells the extension to stop working on it.
struct Forget<'a> {
    ext: &'a Ext,
    id: u64,
    cancel: bool,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        let unanswered = self.ext.pending.lock().unwrap().remove(&self.id).is_some();
        if unanswered && self.cancel {
            self.ext.notify("cancel", json!({"id": self.id}));
        }
    }
}

/// Streamed text as a `text` hook notification.
fn text_line(ts: u64, text: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "hook",
        "params": {"event": "text", "data": {"text": text, "ts": ts}}
    })
    .to_string()
}
