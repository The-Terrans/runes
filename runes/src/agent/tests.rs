use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

mod anthropic;
mod compaction;
pub(crate) mod ext;
mod gemini;

// ------------------------------------------------------------ fake provider

/// One SSE frame, sent after `delay_ms`. A `raw` frame is a whole HTTP response instead,
/// sent alone.
pub(crate) struct Frame {
    delay_ms: u64,
    data: String,
    raw: bool,
}

pub(crate) fn text(s: &str) -> Frame {
    frame(json!({"choices":[{"delta":{"content": s}}]}))
}

pub(crate) fn thinking(s: &str) -> Frame {
    frame(json!({"choices":[{"delta":{"reasoning_content": s}}]}))
}

pub(crate) fn tool(index: usize, id: &str, name: &str, args: Value) -> Frame {
    frame(json!({"choices":[{"delta":{"tool_calls":[
        {"index": index, "id": id, "function": {"name": name, "arguments": args.to_string()}}
    ]}}]}))
}

pub(crate) fn frame(v: Value) -> Frame {
    Frame {
        delay_ms: 0,
        data: v.to_string(),
        raw: false,
    }
}

/// The provider's token count, as OpenAI sends it in the last chunk.
pub(crate) fn usage(prompt: u64, completion: u64) -> Frame {
    frame(json!({"choices": [], "usage": {
        "prompt_tokens": prompt, "completion_tokens": completion,
        "total_tokens": prompt + completion
    }}))
}

/// A reply that is an HTTP error instead of a stream.
pub(crate) fn http_error(status: u16, body: &str) -> Frame {
    Frame {
        delay_ms: 0,
        data: format!(
            "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        raw: true,
    }
}

pub(crate) fn after(delay_ms: u64, f: Frame) -> Frame {
    Frame { delay_ms, ..f }
}

/// Serves one scripted streaming reply per request, in order.
/// Requests beyond the script get HTTP 500. Returns the base URL and every request body.
pub(crate) async fn fake_provider(replies: Vec<Vec<Frame>>) -> (String, Arc<Mutex<Vec<Value>>>) {
    fake_provider_with_models(replies, None).await
}

/// Like `fake_provider`, and answers `GET /models` with `models`, or 404 if `None`.
/// Those requests don't use up the script and aren't in the returned bodies.
pub(crate) async fn fake_provider_with_models(
    replies: Vec<Vec<Frame>>,
    models: Option<Value>,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(replies.into_iter()));

    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            let replies = replies.clone();
            let models = models.clone();
            tokio::spawn(async move {
                let Some(body) = read_body(&mut sock).await else {
                    let resp = match models {
                        Some(m) => {
                            let m = m.to_string();
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{m}", m.len())
                        }
                        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                };
                log.lock().unwrap().push(body);
                let reply = replies.lock().unwrap().next();
                if let Some(raw) = reply.as_ref().and_then(|f| f.first()).filter(|f| f.raw) {
                    let _ = sock.write_all(raw.data.as_bytes()).await;
                    return;
                }
                let Some(frames) = reply else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom")
                        .await;
                    return;
                };
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                if sock.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for f in frames {
                    tokio::time::sleep(Duration::from_millis(f.delay_ms)).await;
                    let line = format!("data: {}\n\n", f.data);
                    if sock.write_all(line.as_bytes()).await.is_err() {
                        return; // client hung up (cancelled)
                    }
                }
                let _ = sock.write_all(b"data: [DONE]\n\n").await;
            });
        }
    });
    (url, seen)
}

/// The JSON body of a POST, or `None` for a GET.
async fn read_body(sock: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(end) = text.find("\r\n\r\n") {
            if text.starts_with("GET ") {
                return None;
            }
            let len: usize = text[..end]
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                return Some(serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap());
            }
        }
        if n == 0 {
            panic!("connection closed before the request body arrived");
        }
    }
}

// ------------------------------------------------------------------ harness

pub(crate) fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("runes-agent-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn agent(url: &str, name: &str) -> (Agent, mpsc::UnboundedReceiver<Event>, PathBuf) {
    let dir = tmp(name);
    let cfg = Config::openai(url, "", "mock");
    let session = Session::create_in(&dir.join("sessions"), &cfg.spec(), &dir)
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let host = Host::empty(tx);
    (
        Agent::new(Some(cfg), Vec::new(), dir.clone(), session, host),
        rx,
        dir,
    )
}

pub(crate) fn never_cancel() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    std::mem::forget(tx); // keep the channel open for the whole test
    rx
}

pub(crate) fn drain(rx: &mut mpsc::UnboundedReceiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

pub(crate) fn outcome(events: &[Event]) -> Outcome {
    let ends: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(ends.len(), 1, "expected exactly one TurnEnd: {events:?}");
    assert!(
        matches!(events.last(), Some(Event::TurnEnd { .. })),
        "TurnEnd must be last: {events:?}"
    );
    ends[0]
}

/// Run a prompt and press "Esc" as soon as `trigger` matches an event.
async fn prompt_then_cancel(
    agent: &mut Agent,
    rx: &mut mpsc::UnboundedReceiver<Event>,
    input: &str,
    trigger: impl Fn(&Event) -> bool,
) -> (Vec<Event>, Duration) {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let started = Instant::now();
    let mut seen = Vec::new();
    let watcher = async {
        while let Some(ev) = rx.recv().await {
            let hit = trigger(&ev);
            seen.push(ev);
            if hit {
                cancel_tx.send(true).unwrap();
                return;
            }
        }
    };
    tokio::join!(agent.prompt(input, cancel_rx), watcher);
    let elapsed = started.elapsed();
    seen.extend(drain(rx));
    (seen, elapsed)
}

// -------------------------------------------------------------------- tests

#[tokio::test]
async fn streams_text_and_ends_once() {
    let (url, _) = fake_provider(vec![vec![text("Hel"), text("lo")]]).await;
    let (mut agent, mut rx, _) = agent(&url, "text").await;

    agent.prompt("hi", never_cancel()).await;
    let events = drain(&mut rx);

    assert_eq!(
        events[0],
        Event::TurnStart {
            prompt: "hi".into()
        }
    );
    assert_eq!(events[1], Event::Text("Hel".into()));
    assert_eq!(events[2], Event::Text("lo".into()));
    assert_eq!(outcome(&events), Outcome::Done);
    assert_eq!(agent.msgs.last().unwrap().content.as_deref(), Some("Hello"));
}

#[tokio::test]
async fn runs_tools_and_sends_results_back() {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "call_1", "read", json!({"path": "note.txt"}))],
        vec![text("done")],
    ])
    .await;
    let (mut agent, mut rx, dir) = agent(&url, "tools").await;
    std::fs::write(dir.join("note.txt"), "hello from disk\n").unwrap();

    agent.prompt("read it", never_cancel()).await;
    let events = drain(&mut rx);

    assert!(events.contains(&Event::ToolStart {
        id: "call_1".into(),
        name: "read".into(),
        args: r#"{"path":"note.txt"}"#.into(),
    }));
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::ToolEnd { id, ok: true, .. } if id == "call_1")));
    assert_eq!(outcome(&events), Outcome::Done);

    let second = &seen.lock().unwrap()[1];
    let tool_msg = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert_eq!(tool_msg["tool_call_id"], "call_1");
    assert!(tool_msg["content"]
        .as_str()
        .unwrap()
        .contains("hello from disk"));
}

#[tokio::test]
async fn replies_are_logged_with_their_writer_but_sent_without_it() {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "call_1", "read", json!({"path": "note.txt"}))],
        vec![text("done")],
    ])
    .await;
    let (mut agent, mut rx, dir) = agent(&url, "writer").await;
    std::fs::write(dir.join("note.txt"), "hi\n").unwrap();

    agent.prompt("read it", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);

    let log = std::fs::read_to_string(agent.session.path()).unwrap();
    let lines: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines[0]["model"], "openai/mock",
        "the meta line names provider/model"
    );
    let replies: Vec<&Value> = lines
        .iter()
        .filter(|l| l["message"]["role"] == "assistant")
        .collect();
    assert_eq!(replies.len(), 2);
    for r in replies {
        assert_eq!(r["message"]["provider"], "openai");
        assert_eq!(r["message"]["model"], "mock");
    }

    // The provider never sees runes' own fields.
    let second = &seen.lock().unwrap()[1];
    let sent = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert!(sent.get("provider").is_none() && sent.get("model").is_none());
}

#[tokio::test]
async fn cancel_mid_stream_keeps_partial_text_and_next_turn_works() {
    let (url, seen) = fake_provider(vec![
        vec![text("Hel"), after(5_000, text("lo"))],
        vec![text("second answer")],
    ])
    .await;
    let (mut agent, mut rx, _) = agent(&url, "cancel-stream").await;

    let (events, elapsed) = prompt_then_cancel(&mut agent, &mut rx, "first", |e| {
        matches!(e, Event::Text(_))
    })
    .await;

    assert_eq!(outcome(&events), Outcome::Cancelled);
    assert!(elapsed < Duration::from_secs(2), "cancel took {elapsed:?}");
    let last = agent.msgs.last().unwrap();
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(
        last.content.as_deref(),
        Some("Hel\n\n[interrupted by the user]")
    );

    agent.prompt("second", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);

    let roles: Vec<String> = seen.lock().unwrap()[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
}

#[tokio::test]
async fn cancel_during_tool_answers_every_tool_call() {
    let (url, _) = fake_provider(vec![vec![
        tool(0, "call_1", "bash", json!({"command": "sleep 10"})),
        tool(1, "call_2", "read", json!({"path": "x"})),
    ]])
    .await;
    let (mut agent, mut rx, _) = agent(&url, "cancel-tool").await;

    let (events, elapsed) = prompt_then_cancel(&mut agent, &mut rx, "go", |e| {
        matches!(e, Event::ToolStart { .. })
    })
    .await;

    assert_eq!(outcome(&events), Outcome::Cancelled);
    assert!(elapsed < Duration::from_secs(2), "cancel took {elapsed:?}");
    assert!(events.contains(&Event::ToolEnd {
        id: "call_1".into(),
        ok: false,
        summary: "cancelled".into(),
    }));

    let tail: Vec<(Option<String>, String)> = agent.msgs[agent.msgs.len() - 2..]
        .iter()
        .map(|m| (m.tool_call_id.clone(), m.content.clone().unwrap()))
        .collect();
    assert_eq!(
        tail,
        [
            (
                Some("call_1".into()),
                "Cancelled by the user while running.".into()
            ),
            (
                Some("call_2".into()),
                "Not run: the user cancelled the turn.".into()
            ),
        ]
    );
}

#[tokio::test]
async fn provider_error_ends_turn_as_failed() {
    let (url, _) = fake_provider(vec![]).await;
    let (mut agent, mut rx, _) = agent(&url, "error").await;

    agent.prompt("hi", never_cancel()).await;
    let events = drain(&mut rx);

    assert!(
        matches!(&events[1], Event::Error(e) if e.contains("500")),
        "{events:?}"
    );
    assert_eq!(outcome(&events), Outcome::Failed);
}

#[tokio::test]
async fn resumed_sessions_get_a_fresh_system_prompt_first() {
    let (url, seen) = fake_provider(vec![vec![text("again")]]).await;
    let dir = tmp("resume-system");
    let cfg = Config::openai(&url, "", "mock");
    let session = Session::create_in(&dir.join("sessions"), "mock", &dir)
        .await
        .unwrap();
    // As loaded from a session log: no system prompt, or a stale one from elsewhere.
    let history = vec![
        Msg::system("stale prompt from another directory"),
        Msg::user("hi"),
        Msg::text(Role::Assistant, "hello"),
    ];
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(Some(cfg), history, dir.clone(), session, Host::empty(tx));

    agent.prompt("again", never_cancel()).await;
    let body = &seen.lock().unwrap()[0];
    let roles: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains(&format!("Working directory: {}", dir.display())),
        "{system}"
    );

    // The system prompt is rebuilt each run, never logged.
    let log = std::fs::read_to_string(agent.session.path()).unwrap();
    assert!(!log.contains("\"role\":\"system\""), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dangling_tool_calls_get_results_in_place() {
    let call = |id: &str| ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: provider::Function {
            name: "bash".into(),
            arguments: "{}".into(),
        },
        extra: None,
    };
    let mut msgs = vec![
        Msg::user("go"),
        Msg::assistant(String::new(), vec![call("a"), call("b")]),
        Msg::tool("a", "done"),
        Msg::user("next"),
    ];

    assert_eq!(close_dangling_tool_calls(&mut msgs, &mut []), 1);
    assert_eq!(msgs[3].tool_call_id.as_deref(), Some("b"));
    assert_eq!(msgs[4].content.as_deref(), Some("next"));

    // Already valid: nothing changes.
    assert_eq!(close_dangling_tool_calls(&mut msgs, &mut []), 0);
    assert_eq!(msgs.len(), 5);
}

#[tokio::test]
async fn thinking_is_logged_settled_and_replayed_without_entering_provider_requests() {
    let (url, seen) = fake_provider(vec![
        vec![
            thinking("check "),
            thinking("file"),
            tool(0, "call_1", "read", json!({"path": "note.txt"})),
        ],
        vec![thinking("answer now"), text("done")],
    ])
    .await;
    let (mut agent, mut rx, dir) = agent(&url, "thinking-persist").await;
    std::fs::write(dir.join("note.txt"), "hello\n").unwrap();
    let transcript = agent.transcript();

    // Verify mid-turn snapshot does not include the running turn's thinking.
    let mid_turn = {
        let transcript = transcript.clone();
        let watcher = async {
            let mut saw_thinking_mid_turn = None;
            while let Some(ev) = rx.recv().await {
                if matches!(ev, Event::ToolStart { .. }) {
                    saw_thinking_mid_turn = Some(transcript.lock().unwrap().clone());
                    break;
                }
            }
            saw_thinking_mid_turn
        };
        let (outcome, snap) = tokio::join!(agent.prompt("read it", never_cancel()), watcher);
        assert_eq!(outcome, Outcome::Done);
        snap.expect("saw ToolStart")
    };
    assert!(mid_turn.messages.is_empty());
    assert!(mid_turn.thinking_text.is_empty());
    assert_eq!(mid_turn.running, None);
    let _ = drain(&mut rx);

    let snap = transcript.lock().unwrap().clone();
    assert_eq!(snap.running, None);
    assert_eq!(snap.messages.len(), 4);
    assert_eq!(
        snap.thinking_text,
        [
            ThinkingText {
                before: 1,
                text: "check file".into(),
            },
            ThinkingText {
                before: 3,
                text: "answer now".into(),
            },
        ]
    );

    // Log has separate thinking_text entries directly before each assistant message.
    let log = std::fs::read_to_string(agent.session.path()).unwrap();
    let entries: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = entries
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "meta",
            "message",
            "thinking_text",
            "message",
            "message",
            "thinking_text",
            "message",
        ]
    );
    assert_eq!(entries[2]["text"], "check file");
    assert_eq!(entries[5]["text"], "answer now");

    // Provider requests never contain thinking_text or synthetic messages.
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for req in &requests {
        let raw = req.to_string();
        assert!(!raw.contains("check file") && !raw.contains("answer now"));
    }

    // Resume restores the exact same settled snapshot.
    let (session, msgs) = Session::resume(agent.session.path()).await.unwrap();
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let resumed = Agent::new(
        Some(Config::openai(&url, "", "mock")),
        msgs,
        dir.clone(),
        session,
        Host::empty(tx2),
    );
    assert_eq!(*resumed.transcript().lock().unwrap(), snap);

    // Clear resets both messages and thinking_text and replays empty.
    agent.clear().await;
    let cleared = transcript.lock().unwrap().clone();
    assert!(cleared.messages.is_empty());
    assert!(cleared.thinking_text.is_empty());
    let (session, msgs) = Session::resume(agent.session.path()).await.unwrap();
    assert!(msgs.is_empty());
    assert!(session.history().thinking_text.is_empty());
}

#[tokio::test]
async fn cancel_and_provider_error_persist_partial_thinking_at_boundary() {
    let (url, seen) = fake_provider(vec![
        vec![thinking("half "), after(5_000, text("never"))],
        vec![thinking("before error")],
        vec![thinking("final thought"), text("ok")],
    ])
    .await;
    let (mut agent, mut rx, dir) = agent(&url, "thinking-cancel-err").await;

    // 1. Cancelled after thinking with no assistant text.
    let (events, _) = prompt_then_cancel(&mut agent, &mut rx, "first", |e| {
        matches!(e, Event::Thinking(_))
    })
    .await;
    assert_eq!(outcome(&events), Outcome::Cancelled);
    let snap1 = agent.transcript().lock().unwrap().clone();
    assert_eq!(snap1.messages, [Msg::user("first")]);
    assert_eq!(
        snap1.thinking_text,
        [ThinkingText {
            before: 1,
            text: "half ".into(),
        }]
    );

    // 2. Provider fails after streaming thinking with no text/calls.
    agent.prompt("second", never_cancel()).await;
    let events = drain(&mut rx);
    assert_eq!(outcome(&events), Outcome::Failed);
    let snap2 = agent.transcript().lock().unwrap().clone();
    assert_eq!(snap2.messages, [Msg::user("first"), Msg::user("second")]);
    assert_eq!(
        snap2.thinking_text,
        [
            ThinkingText {
                before: 1,
                text: "half ".into(),
            },
            ThinkingText {
                before: 2,
                text: "before error".into(),
            },
        ]
    );

    // 3. Retry succeeds; previous partial thinking stays at its original boundaries.
    agent.prompt("third", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);
    let snap3 = agent.transcript().lock().unwrap().clone();
    assert_eq!(snap3.messages.len(), 4);
    assert_eq!(
        snap3.thinking_text,
        [
            ThinkingText {
                before: 1,
                text: "half ".into(),
            },
            ThinkingText {
                before: 2,
                text: "before error".into(),
            },
            ThinkingText {
                before: 3,
                text: "final thought".into(),
            },
        ]
    );

    // Provider never saw synthetic assistant messages or thinking text.
    let third_req = seen.lock().unwrap()[2].clone();
    let roles: Vec<&str> = third_req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "user", "user"]);

    let (session, msgs) = Session::resume(agent.session.path()).await.unwrap();
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let resumed = Agent::new(
        Some(Config::openai(&url, "", "mock")),
        msgs,
        dir,
        session,
        Host::empty(tx2),
    );
    assert_eq!(*resumed.transcript().lock().unwrap(), snap3);
}
