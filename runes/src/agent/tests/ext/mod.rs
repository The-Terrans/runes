//! Engine + extension host, with fake extensions written as tiny Python scripts in
//! temp dirs. Nothing touches `~/.runes`.

mod delivery;
mod fresh;
mod hooks;
mod providers;
mod requests;
mod turn_start;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::*;
use crate::ext::Ctx;

/// Shared by every fake extension. `messages()` yields what runes sends and records
/// each message to `$EXT_LOG`, so tests can check what an extension received.
pub(crate) const PRELUDE: &str = r#"
import json, os, sys, time

LOG = os.environ["EXT_LOG"]

def record(m):
    with open(LOG, "a") as f:
        f.write(json.dumps(m) + "\n")

def send(msg):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **msg}) + "\n")
    sys.stdout.flush()

def reply(m, result):
    send({"id": m["id"], "result": result})

def init(m, **result):
    reply(m, {"protocol": 1, **result})

def messages():
    for line in sys.stdin:
        m = json.loads(line)
        record(m)
        yield m

_ids = [1000]
def call(method, params):
    """Send a request to runes and wait for its reply."""
    _ids[0] += 1
    i = _ids[0]
    send({"id": i, "method": method, "params": params})
    for m in messages():
        if m.get("id") == i and "method" not in m:
            return m.get("result", m.get("error"))

def hook(m):
    """(event, data) for a hook message, else (None, None)."""
    if m.get("method") == "hook":
        return m["params"]["event"], m["params"]["data"]
    return None, None
"#;

/// One fake extension: config name, Python body after the prelude, and extra
/// config fields (e.g. `timeouts`).
pub struct Fake {
    pub name: &'static str,
    pub body: &'static str,
    pub extra: Value,
}

pub fn fake(name: &'static str, body: &'static str) -> Fake {
    Fake {
        name,
        body,
        extra: json!({}),
    }
}

pub fn with(name: &'static str, extra: Value, body: &'static str) -> Fake {
    Fake { name, body, extra }
}

pub struct Rig {
    pub agent: Agent,
    pub rx: mpsc::UnboundedReceiver<Event>,
    pub dir: PathBuf,
    pub host: Arc<Host>,
}

/// An agent in a temp dir whose `config.json` lists `fakes`, after every handshake.
pub async fn rig(url: &str, test: &str, fakes: Vec<Fake>) -> Rig {
    let r = rig_unready(url, test, fakes).await;
    r.host.ready().await;
    r
}

/// Like `rig`, but returns while handshakes may still be running.
pub async fn rig_unready(url: &str, test: &str, fakes: Vec<Fake>) -> Rig {
    let dir = tmp(&format!("ext-{test}"));
    let runes = dir.join(".runes");
    std::fs::create_dir_all(&runes).unwrap();

    let mut exts = Vec::new();
    for f in &fakes {
        let script = dir.join(format!("{}.py", f.name));
        std::fs::write(&script, format!("{PRELUDE}\n{}", f.body)).unwrap();
        let mut entry = json!({
            "name": f.name,
            "command": ["python3", script],
            "env": {"EXT_LOG": log_path(&dir, f.name)},
        });
        for (k, v) in f.extra.as_object().unwrap() {
            entry[k] = v.clone();
        }
        exts.push(entry);
    }
    std::fs::write(
        runes.join("config.json"),
        json!({ "extensions": exts }).to_string(),
    )
    .unwrap();

    let session = Session::create_in(&runes.join("sessions"), "mock", &dir)
        .await
        .unwrap();
    open(url, dir, session, Vec::new())
}

fn open(url: &str, dir: PathBuf, session: Session, msgs: Vec<Msg>) -> Rig {
    let cfg = Config::openai(url, "", "mock");
    let ctx = Ctx {
        session_id: session.id.clone(),
        session_path: session.path().to_path_buf(),
        cwd: dir.clone(),
        model: "mock".into(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let host = Host::load(&dir.join(".runes"), ctx, tx);
    let agent = Agent::new(Some(cfg), msgs, dir.clone(), session, host.clone());
    Rig {
        agent,
        rx,
        dir,
        host,
    }
}

impl Rig {
    pub async fn resume(&mut self, url: &str) {
        self.host.shutdown().await;
        let (session, msgs) = Session::resume(self.agent.session.path()).await.unwrap();
        *self = open(url, self.dir.clone(), session, msgs);
        self.host.ready().await;
    }

    /// Shut every extension down (no stray processes) and delete the temp dir.
    pub async fn finish(self) {
        self.host.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn log_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.received.jsonl"))
}

/// Every message extension `name` has read so far.
pub fn received(dir: &Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(log_path(dir, name))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The `data` of every `hook` message for `event` that `name` received.
pub fn hooks(dir: &Path, name: &str, event: &str) -> Vec<Value> {
    received(dir, name)
        .into_iter()
        .filter(|m| m["method"] == "hook" && m["params"]["event"] == event)
        .map(|m| m["params"]["data"].clone())
        .collect()
}

/// Poll until `check` holds, for up to 3 s.
pub async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// Content of the tool message for `call_id` in a provider request body.
pub fn tool_result(body: &Value, call_id: &str) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("no tool result for {call_id}: {body}"))["content"]
        .as_str()
        .unwrap()
        .to_string()
}

pub fn errors(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Error(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

pub fn notices(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Notice(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}
