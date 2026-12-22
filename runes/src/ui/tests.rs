//! The UI server end to end: a real engine with the fake provider, and the test
//! playing the UI over an in-memory pipe.

mod login;
mod model;
mod queue;
mod sessions;

use std::time::Instant;

use runes_protocol::{Msg, Role};
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio::task::JoinHandle;

use super::*;
use crate::agent::tests::ext::PRELUDE;
use crate::agent::tests::{after, fake_provider, text, tmp};
use crate::agent::{self, Agent};
use crate::config::Config;
use crate::ext::Ctx;
use crate::session::Session;

struct TestUi {
    to: WriteHalf<DuplexStream>,
    from: Lines<BufReader<ReadHalf<DuplexStream>>>,
    /// `None` once a test has waited for it.
    server: Option<JoinHandle<SavedSession>>,
    engine: tokio::task::AbortHandle,
    dir: PathBuf,
    next_id: u64,
}

/// Start an engine (with `history` as a resumed conversation, and optional fake
/// extensions as `(name, python body)`) and a UI connection to it.
async fn connect(
    url: &str,
    test: &str,
    history: Vec<Msg>,
    exts: &[(&str, &str)],
    pipe: usize,
) -> TestUi {
    let dir = tmp(&format!("ui-{test}"));
    let runes = dir.join(".runes");
    std::fs::create_dir_all(&runes).unwrap();
    let entries: Vec<Value> = exts
        .iter()
        .map(|(name, body)| {
            let script = dir.join(format!("{name}.py"));
            std::fs::write(&script, format!("{PRELUDE}\n{body}")).unwrap();
            json!({"name": name, "command": ["python3", script],
                   "env": {"EXT_LOG": dir.join(format!("{name}.received.jsonl"))}})
        })
        .collect();
    std::fs::write(
        runes.join("config.json"),
        json!({ "extensions": entries }).to_string(),
    )
    .unwrap();

    let session = Session::create_in(&runes.join("sessions"), "mock", &dir)
        .await
        .unwrap();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (command_tx, command_rx) = mpsc::channel(8);
    let ctx = Ctx {
        session_id: session.id.clone(),
        session_path: session.path().to_path_buf(),
        cwd: dir.clone(),
        model: "mock".into(),
    };
    let engine_info = (session.id.clone(), session.path().to_path_buf());
    let host = Host::load(&runes, ctx, event_tx);
    let cfg = Config::openai(url, "", "mock");
    let agent = Agent::new(Some(cfg), history, dir.clone(), session, host.clone());
    let thinking = agent.thinking();
    let context = agent.context_info();
    let transcript = agent.transcript();
    let pending = agent.pending();
    let active_cancel = agent.active_cancel();
    let engine_task = tokio::spawn(agent::run(agent, command_rx));

    let agent_handle = engine_task.abort_handle();
    let engine = Engine {
        task: engine_task,
        host,
        commands: command_tx,
        events: event_rx,
        transcript,
        pending,
        active_cancel,
        session_id: engine_info.0,
        session_path: engine_info.1,
        model: "mock".into(),
        thinking,
        thinking_levels: runes_protocol::provider::ThinkingLevel::STANDARD.to_vec(),
        context,
        cwd: dir.clone(),
        log: runes.join("logs/runes.log"),
    };
    let (ui_side, server_side) = tokio::io::duplex(pipe);
    let (sr, sw) = tokio::io::split(server_side);
    let server = tokio::spawn(serve(engine, sr, sw, std::future::pending()));
    let (ur, uw) = tokio::io::split(ui_side);
    TestUi {
        to: uw,
        from: BufReader::new(ur).lines(),
        server: Some(server),
        engine: agent_handle,
        dir,
        next_id: 1,
    }
}

impl TestUi {
    /// The next message from runes.
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.from.next_line())
            .await
            .expect("no message from runes within 5 s")
            .unwrap()
            .expect("runes closed the connection");
        serde_json::from_str(&line).unwrap()
    }

    /// Messages until `stop` matches one (included).
    async fn until(&mut self, stop: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut out = Vec::new();
        loop {
            let m = self.recv().await;
            let done = stop(&m);
            out.push(m);
            if done {
                return out;
            }
        }
    }

    async fn write(&mut self, line: &str) {
        self.to
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    /// Send a request; returns its id.
    async fn call(&mut self, m: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&rpc::request(id, m, params)).await;
        id
    }

    /// Send a request and wait for its reply, collecting events on the way.
    async fn ask(&mut self, m: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.call(m, params).await;
        let mut seen = self
            .until(|v| v["id"] == id && v.get("method").is_none())
            .await;
        let reply = seen.pop().unwrap();
        (reply, seen)
    }

    /// Wait up to `limit` for the server to end on its own.
    async fn server_ends(&mut self, limit: Duration) {
        let server = self.server.take().expect("server already awaited");
        tokio::time::timeout(limit, server)
            .await
            .expect("the server should have ended")
            .unwrap();
    }

    async fn finish(self) {
        // Both halves: the server sees EOF only when the whole pipe end is gone.
        drop((self.to, self.from));
        if let Some(server) = self.server {
            let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
        }
        assert!(self.engine.is_finished(), "agent did not stop");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn kind(v: &Value) -> &str {
    v["params"]["type"].as_str().unwrap_or("")
}

fn is_turn_end(v: &Value) -> bool {
    kind(v) == "turn_end"
}

#[tokio::test]
async fn hello_and_snapshot_come_first_with_the_resumed_conversation() {
    let (url, _) = fake_provider(vec![]).await;
    let history = vec![Msg::user("hi"), Msg::text(Role::Assistant, "hello")];
    let mut ui = connect(&url, "hello", history, &[], 64 * 1024).await;

    let hello = ui.recv().await;
    assert_eq!(hello["method"], "event");
    let h = &hello["params"];
    assert_eq!(h["type"], "hello");
    assert!(h["ts"].is_u64());
    assert_eq!(h["protocol"], 1);
    assert_eq!(h["model"], "mock");
    assert!(h["session_path"].as_str().unwrap().ends_with(".jsonl"));
    assert_eq!(
        h["commands"],
        json!([
            {"name": "clear", "description": "Drop the conversation and start over; the session log keeps it", "from": "runes"},
            {"name": "compact", "description": "Summarise the older conversation now", "from": "runes", "args": "[focus]"},
            {"name": "login", "description": "Sign in through a provider extension", "from": "runes", "args": "[provider]"},
            {"name": "model", "description": "Switch the active model", "from": "runes", "args": "[provider/model]"},
            {"name": "thinking", "description": "Set thinking level (default, off, low, medium, high)", "from": "runes", "args": "[level]"},
            {"name": "info", "description": "Show session details, messages, tools and token usage", "from": "runes"},
            {"name": "sessions", "description": "Browse and resume saved sessions", "from": "runes"},
            {"name": "new", "description": "Start a new session in this project", "from": "runes"},
            {"name": "name", "description": "Name this session", "from": "runes", "args": "<name>"},
            {"name": "delete", "description": "Choose a saved session to delete", "from": "runes"},
            {"name": "quit", "description": "Detach the UI (in --rpc, stop the engine)", "from": "runes"}
        ])
    );
    let tools: Vec<_> = h["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].clone(), t["from"].clone()))
        .collect();
    assert_eq!(tools[0], (json!("read"), json!("runes")));
    assert_eq!(tools.len(), 4);

    let snap = ui.recv().await;
    assert_eq!(kind(&snap), "snapshot");
    // No system prompt: only what the user and model said.
    assert_eq!(
        snap["params"]["messages"],
        json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"}])
    );
    assert_eq!(snap["params"]["running"], Value::Null);
    ui.finish().await;
}

#[tokio::test]
async fn a_prompt_streams_events_with_ts_then_turn_end() {
    let (url, _) = fake_provider(vec![vec![text("Hel"), text("lo")]]).await;
    let mut ui = connect(&url, "prompt", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    let (reply, _) = ui.ask("prompt", json!({"text": "hi"})).await;
    assert_eq!(reply["result"], json!({}));
    let events = ui.until(is_turn_end).await;
    let kinds: Vec<_> = events.iter().map(|e| kind(e).to_string()).collect();
    assert_eq!(kinds.first().unwrap(), "turn_start");
    assert_eq!(kinds.last().unwrap(), "turn_end");
    let text: String = events
        .iter()
        .filter(|e| kind(e) == "text")
        .map(|e| e["params"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(text, "Hello");
    assert!(events.iter().all(|e| e["params"]["ts"].is_u64()));
    assert_eq!(events.last().unwrap()["params"]["outcome"], "done");
    ui.finish().await;
}

#[tokio::test]
async fn busy_engine_rejects_prompt_and_clear_and_cancel_stops_the_turn() {
    let (url, _) = fake_provider(vec![vec![text("Hel"), after(5_000, text("lo"))]]).await;
    let mut ui = connect(&url, "busy", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    ui.ask("prompt", json!({"text": "first"})).await;
    ui.until(|v| kind(v) == "text").await;
    let (reply, _) = ui.ask("prompt", json!({"text": "second"})).await;
    assert_eq!(
        reply["error"]["message"],
        "a turn or command is already running"
    );
    let (reply, _) = ui.ask("clear", json!({})).await;
    assert_eq!(reply["error"]["code"], code::FAILED);

    let started = Instant::now();
    let (reply, _) = ui.ask("cancel", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    let end = ui.until(is_turn_end).await.pop().unwrap();
    assert_eq!(end["params"]["outcome"], "cancelled");
    assert!(started.elapsed() < Duration::from_secs(2));

    // Idle again: clear works.
    let (reply, _) = ui.ask("clear", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    ui.finish().await;
}

#[tokio::test]
async fn bad_input_is_logged_and_unknown_methods_get_an_error() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "bad-input", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    ui.write("this is not json").await;
    let (reply, _) = ui.ask("dance", json!({})).await;
    assert_eq!(reply["error"]["code"], code::METHOD_NOT_FOUND);
    let (reply, _) = ui.ask("prompt", json!({"txt": "typo"})).await;
    assert_eq!(reply["error"]["code"], code::INVALID_PARAMS);

    let log = std::fs::read_to_string(ui.dir.join(".runes/logs/runes.log")).unwrap();
    assert!(log.contains("ignored: this is not json"), "{log}");
    ui.finish().await;
}

#[tokio::test]
async fn quit_replies_then_ends_and_disconnect_cancels_the_turn() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "quit", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;
    let (reply, _) = ui.ask("quit", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    ui.server_ends(Duration::from_secs(2)).await;
    ui.finish().await;

    let (url, seen) = fake_provider(vec![vec![text("Hel"), after(5_000, text("lo"))]]).await;
    let mut ui = connect(&url, "disconnect", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;
    ui.ask("prompt", json!({"text": "go"})).await;
    ui.until(|v| kind(v) == "text").await;
    let started = Instant::now();
    let TestUi {
        to,
        from,
        server,
        engine,
        dir,
        ..
    } = ui;
    drop((to, from)); // the UI is gone
    tokio::time::timeout(Duration::from_secs(2), server.unwrap())
        .await
        .expect("server ended")
        .unwrap();
    // The cancelled turn ends quickly, which lets the engine stop.
    assert!(engine.is_finished());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(seen.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_ui_that_stops_reading_is_cut_off_at_10_mb() {
    let chunk = "z".repeat(1024 * 1024);
    let (url, _) = fake_provider(vec![(0..11).map(|_| text(&chunk)).collect()]).await;
    // A tiny pipe that the test never drains after the prompt.
    let mut ui = connect(&url, "frozen", vec![], &[], 4096).await;
    ui.until(|v| kind(v) == "snapshot").await;
    ui.call("prompt", json!({"text": "go"})).await;

    ui.server_ends(Duration::from_secs(5)).await;
    // The server now waits for the cancelled agent before returning.
    assert!(ui.engine.is_finished());
    let log = std::fs::read_to_string(ui.dir.join(".runes/logs/runes.log")).unwrap();
    assert!(log.contains("more than 10 MB"), "{log}");
    ui.finish().await;
}

const OPS: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"], commands=[{"name": "deploy", "description": "Deploy"},
                                                {"name": "status", "description": "Status"}])
    elif m.get("method") == "command":
        p = m["params"]
        if p["name"] == "deploy":
            reply(m, {"text": "deploying " + p["args"], "prompt": "Deploy " + p["args"]})
        else:
            r = call("ui/confirm", {"text": "Really?"})
            reply(m, {"text": "ok=%s" % r["ok"]})
"#;

#[tokio::test]
async fn commands_are_listed_in_hello_and_reply_then_start_a_turn() {
    let (url, seen) = fake_provider(vec![vec![text("deployed")]]).await;
    let mut ui = connect(&url, "command", vec![], &[("ops", OPS)], 64 * 1024).await;
    let hello = ui.recv().await;
    let commands = hello["params"]["commands"].as_array().unwrap();
    assert_eq!(commands[0]["from"], "runes", "runes' own come first");
    assert_eq!(
        commands[commands::ENGINE.len()..],
        [
            json!({"name": "deploy", "description": "Deploy", "from": "ops"}),
            json!({"name": "status", "description": "Status", "from": "ops"})
        ]
    );
    ui.until(|v| kind(v) == "snapshot").await;

    let (reply, before) = ui
        .ask("command", json!({"name": "deploy", "args": "prod"}))
        .await;
    assert_eq!(reply["result"], json!({"text": "deploying prod"}));
    assert!(
        !before.iter().any(|e| kind(e) == "turn_start"),
        "turn_start must follow the reply"
    );
    let events = ui.until(is_turn_end).await;
    assert!(events
        .iter()
        .any(|e| kind(e) == "turn_start" && e["params"]["prompt"] == "Deploy prod"));
    assert_eq!(
        seen.lock().unwrap()[0]["messages"][1]["content"],
        "Deploy prod"
    );

    let (reply, _) = ui.ask("command", json!({"name": "nope"})).await;
    assert_eq!(reply["error"]["message"], "unknown command /nope");
    ui.finish().await;
}

#[tokio::test]
async fn ui_confirm_goes_to_the_ui_and_its_answer_comes_back() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "confirm", vec![], &[("ops", OPS)], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    let id = ui.call("command", json!({"name": "status"})).await;
    let ask = ui
        .until(|v| v["method"] == "ui/confirm")
        .await
        .pop()
        .unwrap();
    assert_eq!(ask["params"], json!({"text": "Really?", "from": "ops"}));
    ui.write(&rpc::ok(ask["id"].clone(), json!({"ok": true})))
        .await;
    let reply = ui
        .until(|v| v["id"] == id && v.get("method").is_none())
        .await
        .pop()
        .unwrap();
    assert_eq!(reply["result"], json!({"text": "ok=True"}));
    ui.finish().await;
}

#[tokio::test]
async fn compact_summarises_now_replies_empty_and_the_next_turn_sees_the_summary() {
    let (url, seen) = fake_provider(vec![
        vec![text("the summary")],
        vec![text("a3")],
        vec![after(5_000, text("slow"))],
    ])
    .await;
    let history = vec![
        Msg::user("u1"),
        Msg::text(Role::Assistant, "a1"),
        Msg::user("u2"),
        Msg::text(Role::Assistant, "a2"),
    ];
    let mut ui = connect(&url, "compact", history, &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    // Sent like any /command: args become the focus.
    let (reply, events) = ui
        .ask(
            "command",
            json!({"name": "compact", "args": " keep the plan "}),
        )
        .await;
    assert_eq!(reply["result"], json!({}), "{reply}");
    // The notice may come just before or just after the reply.
    let mut notices: Vec<String> = events
        .iter()
        .filter(|v| kind(v) == "notice")
        .map(|v| v["params"]["text"].as_str().unwrap().to_string())
        .collect();
    if notices.is_empty() {
        let v = ui.until(|v| kind(v) == "notice").await.pop().unwrap();
        notices.push(v["params"]["text"].as_str().unwrap().to_string());
    }
    assert_eq!(notices, ["compacted: 2 older messages summarised, 2 kept"]);
    {
        let seen = seen.lock().unwrap();
        let system = seen[0]["messages"][0]["content"].as_str().unwrap();
        assert!(system.ends_with("keep the plan"), "{system}");
    }

    ui.ask("prompt", json!({"text": "u3"})).await;
    ui.until(is_turn_end).await;
    let next: Vec<String> = seen.lock().unwrap()[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(next[1].ends_with("the summary"));
    assert_eq!(next[2..], ["u2", "a2", "u3"]);

    // Busy: a running turn refuses /compact, by either name.
    ui.ask("prompt", json!({"text": "u4"})).await;
    let (reply, _) = ui.ask("compact", json!({})).await;
    assert_eq!(reply["error"]["code"], code::FAILED);
    let (reply, _) = ui.ask("command", json!({"name": "clear"})).await;
    assert_eq!(reply["error"]["code"], code::FAILED);

    // quit through `command` replies, then ends the connection.
    let (reply, _) = ui.ask("command", json!({"name": "quit"})).await;
    assert_eq!(reply["result"], json!({}));
    ui.server_ends(Duration::from_secs(3)).await;
    ui.finish().await;
}
