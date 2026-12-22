//! The extension host: starts extension processes, sends them events, combines
//! their hook answers, and serves their requests.
//!
//! The engine talks to extensions only through `Host`. With no config file the host
//! is empty and every call returns at once.

pub mod auth;
mod conn;
mod hooks;
mod provider;
mod requests;
mod spec;
mod tools;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{Event, Outcome, UiReply, UiRequest};
use conn::{Ext, Fail, Wait};
pub use hooks::Decision;
use spec::Spec;
use tools::{register, Registry};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
/// How long `ui/confirm` and `ui/select` wait before runes answers "no" for the UI.
const UI_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const PROTOCOL: u64 = 1;

/// What extensions are told about this session.
#[derive(Clone, Default)]
pub struct Ctx {
    pub session_id: String,
    pub session_path: PathBuf,
    pub cwd: PathBuf,
    pub model: String,
}
pub struct Host {
    exts: Vec<Arc<Ext>>,
    /// Same order as `exts`, for starting an isolated login process.
    configs: Vec<crate::settings::ExtConfig>,
    runes_dir: PathBuf,
    /// Post-login catalog updates for providers that signed in during this session.
    provider_models: Mutex<HashMap<String, Vec<String>>>,
    ctx: Ctx,
    /// Cleared when the engine stops, so the UI sees its event channel close.
    events: Mutex<Option<mpsc::UnboundedSender<Event>>>,
    registry: OnceLock<Registry>,
    ready: watch::Sender<bool>,
    ui_requests: Mutex<HashMap<u64, oneshot::Sender<UiReply>>>,
    ui_attached: watch::Sender<bool>,
    next_ui_request: AtomicU64,
    next_call: AtomicU64,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Host {
    /// A host with no extensions.
    #[cfg(test)]
    pub fn empty(events: mpsc::UnboundedSender<Event>) -> Arc<Host> {
        Arc::new(Self::new(
            Vec::new(),
            Vec::new(),
            PathBuf::new(),
            Ctx::default(),
            events,
        ))
    }

    fn new(
        exts: Vec<Arc<Ext>>,
        configs: Vec<crate::settings::ExtConfig>,
        runes_dir: PathBuf,
        ctx: Ctx,
        events: mpsc::UnboundedSender<Event>,
    ) -> Host {
        let ready = watch::channel(exts.is_empty()).0;
        Host {
            exts,
            configs,
            runes_dir,
            provider_models: Mutex::new(HashMap::new()),
            ctx,
            events: Mutex::new(Some(events)),
            registry: OnceLock::new(),
            ready,
            ui_requests: Mutex::new(HashMap::new()),
            ui_attached: watch::channel(true).0,
            next_ui_request: AtomicU64::new(1),
            next_call: AtomicU64::new(1),
        }
    }

    /// Read `<runes_dir>/config.json` and start every enabled extension. Handshakes run
    /// in the background; `ready()` resolves once they have all finished or timed out.
    #[cfg(test)]
    pub fn load(runes_dir: &Path, ctx: Ctx, events: mpsc::UnboundedSender<Event>) -> Arc<Host> {
        let loaded = crate::settings::load(&runes_dir.join("config.json"))
            .unwrap_or_else(|e| (Vec::new(), vec![format!("extensions not loaded: {e}")]));
        Self::from_config(runes_dir, ctx, events, loaded)
    }

    /// Spawn exactly the entries used for provider routing before the UI started.
    pub fn from_config(
        runes_dir: &Path,
        ctx: Ctx,
        events: mpsc::UnboundedSender<Event>,
        (cfgs, warnings): (Vec<crate::settings::ExtConfig>, Vec<String>),
    ) -> Arc<Host> {
        for w in warnings {
            let _ = events.send(Event::Error(format!("config: {w}")));
        }
        if cfgs.is_empty() {
            return Arc::new(Self::new(
                Vec::new(),
                Vec::new(),
                runes_dir.to_path_buf(),
                ctx,
                events,
            ));
        }

        let logs = runes_dir.join("logs");
        let _ = std::fs::create_dir_all(&logs);
        let mut exts = Vec::new();
        let mut pipes = Vec::new();
        for cfg in &cfgs {
            let tx = events.clone();
            let name = cfg.name.clone();
            let warn = Box::new(move |why: &str| {
                let _ = tx.send(Event::Error(format!(
                    "extension {name}: {why}; disabled for this session"
                )));
            });
            let (ext, io) = Ext::spawn(cfg, &ctx.cwd, Some(&logs), warn);
            exts.push(ext);
            pipes.push(io);
        }

        let host = Arc::new(Self::new(exts, cfgs, runes_dir.to_path_buf(), ctx, events));
        for (i, io) in pipes.into_iter().enumerate() {
            let Some((stdin, stdout)) = io else { continue };
            let ext = &host.exts[i];
            ext.spawn_writer(stdin);
            let h = host.clone();
            ext.spawn_reader(stdout, move |id, method, params| {
                tokio::spawn(requests::handle(h.clone(), i, id, method, params));
            });
        }
        tokio::spawn(host.clone().start());
        host
    }

    /// Handshake with every extension, register tools and commands in config
    /// order, then send `session_start`.
    async fn start(self: Arc<Self>) {
        let params = json!({
            "protocol": PROTOCOL,
            "runes_version": env!("CARGO_PKG_VERSION"),
            "session_id": self.ctx.session_id,
            "cwd": self.ctx.cwd.to_string_lossy(),
            "model": self.ctx.model,
        });
        join_all(self.exts.iter().map(|ext| handshake(ext, params.clone()))).await;

        let (registry, warnings) = register(&self.exts);
        let _ = self.registry.set(registry);
        for w in warnings {
            self.emit(Event::Notice(w));
        }
        // `send` would do nothing if no one is waiting yet; this always stores it.
        self.ready.send_replace(true);

        let session = json!({
            "session_id": self.ctx.session_id,
            "cwd": self.ctx.cwd.to_string_lossy(),
            "model": self.ctx.model,
        });
        self.hook_notify("session_start", session);
        let live: Vec<&str> = self
            .exts
            .iter()
            .filter(|e| e.running())
            .map(|e| e.name.as_str())
            .collect();
        if !live.is_empty() {
            self.emit(Event::Notice(format!("extensions: {}", live.join(", "))));
        }
    }

    /// Resolves once every handshake has finished or timed out.
    pub async fn ready(&self) {
        let mut rx = self.ready.subscribe();
        let _ = rx.wait_for(|r| *r).await;
    }

    pub fn runes_dir(&self) -> &Path {
        &self.runes_dir
    }

    pub fn extension_configs(&self) -> &[crate::settings::ExtConfig] {
        &self.configs
    }

    /// The engine is gone: let the UI see its event channel close.
    pub fn detach(&self) {
        self.events.lock().unwrap().take();
    }

    // ------------------------------------------------------------ broadcast

    /// Report an event to the UI and to every extension subscribed to it.
    /// Never waits: each extension's copy goes into its own queue.
    /// Returns false when no UI is listening.
    pub fn emit(&self, ev: Event) -> bool {
        if !self.exts.is_empty() {
            self.broadcast(&ev);
        }
        match self.events.lock().unwrap().as_ref() {
            Some(tx) => tx.send(ev).is_ok(),
            None => false,
        }
    }

    fn broadcast(&self, ev: &Event) {
        let ts = now_ms();
        if let Event::Text(t) = ev {
            for ext in self.exts.iter().filter(|e| e.wants("text")) {
                ext.send_text(ts, t);
            }
            return;
        }
        let (event, data) = match ev {
            Event::ToolStart { id, name, args } => {
                let args = serde_json::from_str(args).unwrap_or_else(|_| json!(args));
                ("tool_start", json!({"id": id, "name": name, "args": args}))
            }
            Event::ToolEnd { id, ok, summary } => {
                ("tool_end", json!({"id": id, "ok": ok, "summary": summary}))
            }
            Event::Notice(text) => ("notice", json!({"text": text})),
            Event::Error(text) => ("error", json!({"text": text})),
            // Turn ends go out as the `turn_end` hook; asks and notifications are for the UI.
            _ => return,
        };
        self.hook_notify(event, data);
    }

    /// Send a hook event as a notification to every subscriber. Adds `ts`.
    fn hook_notify(&self, event: &str, data: Value) {
        self.hook_notify_except(event, data, None);
    }

    fn hook_notify_except(&self, event: &str, mut data: Value, skip: Option<&str>) {
        data["ts"] = json!(now_ms());
        let subs = self
            .exts
            .iter()
            .filter(|e| Some(e.name.as_str()) != skip && e.wants(event));
        for ext in subs {
            ext.notify("hook", json!({"event": event, "data": data}));
        }
    }

    pub fn turn_end(&self, outcome: Outcome, elapsed: Duration) {
        self.hook_notify(
            "turn_end",
            json!({"outcome": outcome.as_str(), "elapsed_ms": elapsed.as_millis() as u64}),
        );
    }

    // ------------------------------------------------------------ UI requests

    pub fn set_ui_attached(&self, attached: bool) {
        self.ui_attached.send_replace(attached);
        for ext in &self.exts {
            ext.asks.send_modify(|state| state.1 = attached);
        }
    }

    pub fn ui_pending(&self, id: u64) -> bool {
        self.ui_requests.lock().unwrap().contains_key(&id)
    }

    // Count only time with a UI connected. Reconnecting does not reset the budget.
    async fn wait_for_answer(
        &self,
        mut rx: oneshot::Receiver<UiReply>,
        mut left: Duration,
    ) -> Option<UiReply> {
        let mut attached = self.ui_attached.subscribe();
        loop {
            let active = *attached.borrow_and_update();
            let started = tokio::time::Instant::now();
            tokio::select! {
                biased;
                reply = &mut rx => return reply.ok(),
                _ = attached.changed() => {
                    if active {
                        left = left.saturating_sub(started.elapsed());
                    }
                }
                _ = tokio::time::sleep(left), if active => return None,
            }
        }
    }

    /// Forward `ui/confirm` or `ui/select` to the UI and wait for `answer`. The asking
    /// extension's event timeouts pause meanwhile, and the others get `ui_prompt`.
    async fn ui_request(&self, from: &Ext, request: UiRequest) -> UiReply {
        let id = self.next_ui_request.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.ui_requests.lock().unwrap().insert(id, tx);
        from.asks.send_modify(|state| state.0 += 1);
        let fallback = request.no_answer();
        let (kind, title) = match &request {
            UiRequest::Confirm { text } => ("confirm", text.clone()),
            UiRequest::Select { title, .. } => ("select", title.clone()),
        };
        let shown = self.emit(Event::UiRequest {
            id,
            from: from.name.clone(),
            request,
        });
        if !shown {
            self.ui_requests.lock().unwrap().remove(&id);
            from.asks.send_modify(|state| state.0 -= 1);
            return fallback;
        }
        self.hook_notify_except(
            "ui_prompt",
            json!({"kind": kind, "title": title, "from": from.name}),
            Some(&from.name),
        );
        let reply = match self.wait_for_answer(rx, UI_REQUEST_TIMEOUT).await {
            Some(r) => r,
            None => {
                self.ui_requests.lock().unwrap().remove(&id);
                self.emit(Event::Notice(format!(
                    "{}'s question got no answer in time; answered no",
                    from.name
                )));
                fallback
            }
        };
        from.asks.send_modify(|state| state.0 -= 1);
        reply
    }

    /// The UI's answer to `Event::UiRequest`. Unknown or stale ids are ignored.
    pub fn answer(&self, id: u64, reply: UiReply) {
        if let Some(tx) = self.ui_requests.lock().unwrap().remove(&id) {
            let _ = tx.send(reply);
        }
    }

    // -------------------------------------------------------------- shutdown

    /// `session_end`, then `shutdown`; wait up to 1 s for each process, then kill it.
    pub async fn shutdown(&self) {
        if self.exts.is_empty() {
            return;
        }
        self.hook_notify("session_end", json!({"session_id": self.ctx.session_id}));
        join_all(self.exts.iter().map(|e| e.stop(SHUTDOWN_GRACE))).await;
    }
}

async fn handshake(ext: &Ext, params: Value) {
    match ext
        .request("initialize", params, HANDSHAKE_TIMEOUT, Wait::Handshake)
        .await
    {
        Ok(reply) => match Spec::parse(&ext.name, &reply) {
            Ok((spec, warnings)) => {
                for w in warnings {
                    ext.log(&w);
                }
                let _ = ext.spec.set(spec);
            }
            Err(why) => ext.disable(&why),
        },
        Err(Fail::Timeout) => ext.disable("no reply to initialize within 5 s"),
        Err(Fail::Error(e)) => ext.disable(&format!("initialize failed: {e}")),
        Err(Fail::Gone) => {} // already disabled, with its own warning
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_waiting_for_a_detached_ui_does_not_expire() {
        use crate::agent::tests::ext::{rig, with};

        let body = r#"
for m in messages():
    if m.get('method') == 'initialize':
        init(m, commands=[{'name': 'ask', 'description': 'Ask'}])
    elif m.get('method') == 'command':
        answer = call('ui/select', {'title': 'Choose', 'options': ['one', 'two']})
        reply(m, {'text': answer['choice']})
"#;
        let ext = with("picker", json!({"timeouts": {"commands": 200}}), body);
        let mut r = rig("", "detached-command", vec![ext]).await;
        let host = r.host.clone();
        let command = tokio::spawn(async move { host.run_command("ask", "").await });
        let id = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Event::UiRequest { id, .. } = r.rx.recv().await.unwrap() {
                    break id;
                }
            }
        })
        .await
        .unwrap();
        r.host.set_ui_attached(false);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(r.host.ui_pending(id));
        r.host.set_ui_attached(true);
        r.host.answer(id, UiReply::Select(Some("two".into())));
        assert_eq!(command.await.unwrap().unwrap().text.as_deref(), Some("two"));
        assert!(!r.host.ui_pending(id));
        r.finish().await;
    }

    #[tokio::test]
    async fn detached_questions_wait_until_a_ui_can_answer() {
        let host = Host::empty(mpsc::unbounded_channel().0);
        let (tx, rx) = oneshot::channel();
        host.set_ui_attached(false);
        let answer = host.wait_for_answer(rx, Duration::from_millis(10));
        tokio::pin!(answer);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut answer)
            .await
            .is_err());
        host.set_ui_attached(true);
        tx.send(UiReply::Confirm(true)).unwrap();
        assert!(matches!(answer.await, Some(UiReply::Confirm(true))));
    }
}
