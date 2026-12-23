use std::path::PathBuf;

use runes_protocol::ui::{method, QueueKind};
use serde_json::{json, Value};

use super::*;
use crate::agent::tests::{after, fake_provider, text, tool};
use crate::session::Session;

fn is_queue_changed(v: &Value) -> bool {
    v["method"] == method::QUEUE_CHANGED
}

#[tokio::test]
async fn steering_during_tool_calls_preserves_tool_pairing_and_logs_user_message() {
    let (url, seen) = fake_provider(vec![
        vec![
            tool(
                0,
                "c1",
                "bash",
                json!({"command": "sleep 0.25 && echo first"}),
            ),
            tool(1, "c2", "bash", json!({"command": "echo second"})),
        ],
        vec![text("steered answer")],
    ])
    .await;
    let mut ui = connect(&url, "queue-steer-tools", vec![], &[], 64 * 1024).await;
    let hello = ui.recv().await;
    let session_path = PathBuf::from(hello["params"]["session_path"].as_str().unwrap());
    ui.until(|v| kind(v) == "snapshot").await;

    ui.ask("prompt", json!({"text": "run both tools"})).await;
    ui.until(|v| kind(v) == "tool_start" && v["params"]["id"] == "c1")
        .await;

    let (reply, before_reply) = ui
        .ask(
            method::QUEUE_ADD,
            json!({"kind": "steer", "text": "focus on summary"}),
        )
        .await;
    assert_eq!(reply["result"], json!({}));
    assert!(before_reply.iter().any(|m| {
        is_queue_changed(m)
            && m["params"]["messages"]
                == json!([{"id": 1, "kind": "steer", "text": "focus on summary"}])
    }));

    let events = ui.until(is_turn_end).await;
    assert_eq!(events.last().unwrap()["params"]["outcome"], "done");
    // Only one turn_end; steering happened inside the same turn.
    assert_eq!(events.iter().filter(|e| kind(e) == "turn_start").count(), 0);
    assert!(events
        .iter()
        .any(|e| is_queue_changed(e) && e["params"]["messages"] == json!([])));
    assert!(events
        .iter()
        .any(|e| kind(e) == "notice" && e["params"]["text"] == "Steering: focus on summary"));

    // Second provider request has both tool results BEFORE the steering user message.
    let reqs = seen.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    let msgs = reqs[1]["messages"].as_array().unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(
        roles,
        vec!["system", "user", "assistant", "tool", "tool", "user"]
    );
    assert_eq!(msgs[3]["tool_call_id"], "c1");
    assert_eq!(msgs[4]["tool_call_id"], "c2");
    assert_eq!(msgs[5]["content"], "focus on summary");

    // Persisted session transcript contains the steering message as a user message.
    let (_, persisted) = Session::resume(&session_path).await.unwrap();
    assert!(persisted
        .iter()
        .any(|m| m.role == Role::User && m.content.as_deref() == Some("focus on summary")));

    ui.finish().await;
}

#[tokio::test]
async fn steering_during_text_reply_continues_same_turn() {
    let (url, seen) = fake_provider(vec![
        vec![text("first part"), after(250, text(" done"))],
        vec![text("second part")],
    ])
    .await;
    let mut ui = connect(&url, "queue-steer-text", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    ui.ask("prompt", json!({"text": "start"})).await;
    ui.until(|v| kind(v) == "text").await;

    let (reply, _) = ui
        .ask(
            method::QUEUE_ADD,
            json!({"kind": "steer", "text": "also check edge cases"}),
        )
        .await;
    assert_eq!(reply["result"], json!({}));

    let events = ui.until(is_turn_end).await;
    assert_eq!(events.last().unwrap()["params"]["outcome"], "done");
    assert!(events
        .iter()
        .any(|e| kind(e) == "notice" && e["params"]["text"] == "Steering: also check edge cases"));
    let reply_text: String = events
        .iter()
        .filter(|e| kind(e) == "text")
        .map(|e| e["params"]["text"].as_str().unwrap())
        .collect();
    assert!(reply_text.contains("second part"), "{reply_text}");

    let reqs = seen.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    let msgs = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(msgs.last().unwrap()["role"], "user");
    assert_eq!(msgs.last().unwrap()["content"], "also check edge cases");

    ui.finish().await;
}

#[tokio::test]
async fn follow_ups_edit_remove_auto_run_cancel_and_block_session_switch() {
    let (url, _) = fake_provider(vec![
        vec![text("turn1"), after(300, text(" end"))],
        vec![text("turn2"), after(5_000, text(" slow"))],
    ])
    .await;
    let mut ui = connect(&url, "queue-followups", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    ui.ask("prompt", json!({"text": "first"})).await;
    ui.until(|v| kind(v) == "text").await;

    // Queue three follow-ups while turn 1 is running.
    let (r, _) = ui
        .ask(
            method::QUEUE_ADD,
            json!({"kind": "follow_up", "text": "second"}),
        )
        .await;
    assert_eq!(r["result"], json!({}));
    let (r, _) = ui
        .ask(
            method::QUEUE_ADD,
            json!({"kind": "follow_up", "text": "drop me"}),
        )
        .await;
    assert_eq!(r["result"], json!({}));
    let (r, _) = ui
        .ask(
            method::QUEUE_ADD,
            json!({"kind": "follow_up", "text": "third"}),
        )
        .await;
    assert_eq!(r["result"], json!({}));

    // Edit id=1, remove id=2, verify invalid edit/remove return errors.
    let (r, seen) = ui
        .ask(
            method::QUEUE_EDIT,
            json!({"id": 1, "text": "second edited"}),
        )
        .await;
    assert_eq!(r["result"], json!({}));
    assert!(seen
        .iter()
        .any(|m| { is_queue_changed(m) && m["params"]["messages"][0]["text"] == "second edited" }));

    let (r, seen) = ui.ask(method::QUEUE_REMOVE, json!({"id": 2})).await;
    assert_eq!(r["result"], json!({}));
    assert!(seen.iter().any(|m| {
        is_queue_changed(m)
            && m["params"]["messages"]
                == json!([
                    {"id": 1, "kind": "follow_up", "text": "second edited"},
                    {"id": 3, "kind": "follow_up", "text": "third"}
                ])
    }));

    let (err, _) = ui
        .ask(method::QUEUE_EDIT, json!({"id": 999, "text": "nope"}))
        .await;
    assert_eq!(err["error"]["code"], code::FAILED);
    let (err, _) = ui.ask(method::QUEUE_REMOVE, json!({"id": 999})).await;
    assert_eq!(err["error"]["code"], code::FAILED);
    let (err, _) = ui
        .ask(method::QUEUE_EDIT, json!({"id": 1, "text": "   "}))
        .await;
    assert_eq!(err["error"]["code"], code::INVALID_PARAMS);

    // Turn 1 finishes -> follow-up 1 ("second edited") starts automatically!
    let turn1 = ui.until(is_turn_end).await;
    assert_eq!(turn1.last().unwrap()["params"]["outcome"], "done");

    let turn2_start = ui.until(|v| kind(v) == "turn_start").await;
    assert!(turn2_start.iter().any(|m| {
        is_queue_changed(m)
            && m["params"]["messages"] == json!([{"id": 3, "kind": "follow_up", "text": "third"}])
    }));
    assert_eq!(
        turn2_start.last().unwrap()["params"]["prompt"],
        "second edited"
    );
    ui.until(|v| kind(v) == "text").await;

    // While the follow-up turn is running, prompt is rejected as busy.
    let (busy_reply, _) = ui.ask("prompt", json!({"text": "too soon"})).await;
    assert_eq!(
        busy_reply["error"]["message"],
        "a turn or command is already running"
    );

    // Cancel stops the follow-up turn and keeps "third" queued (does not auto-run it).
    let (cancel_reply, _) = ui.ask(method::CANCEL, json!({})).await;
    assert_eq!(cancel_reply["result"], json!({}));
    let turn2_end = ui.until(is_turn_end).await;
    assert_eq!(turn2_end.last().unwrap()["params"]["outcome"], "cancelled");

    // Switching sessions is refused while "third" is still queued.
    let (switch_err, _) = ui.ask("command", json!({"name": "new"})).await;
    assert_eq!(switch_err["error"]["code"], code::FAILED);
    assert!(switch_err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("queued"));

    // Removing "third" empties the queue and allows switching sessions.
    let (rem, seen) = ui.ask(method::QUEUE_REMOVE, json!({"id": 3})).await;
    assert_eq!(rem["result"], json!({}));
    assert!(seen
        .iter()
        .any(|m| is_queue_changed(m) && m["params"]["messages"] == json!([])));

    let (switched, _) = ui.ask("command", json!({"name": "new"})).await;
    assert_eq!(switched["result"], json!({}));

    ui.finish().await;
}

#[tokio::test]
async fn queue_add_when_idle_starts_a_turn_instead_of_stranding_the_message() {
    let (url, _) = fake_provider(vec![vec![text("ran from queue")]]).await;
    let mut ui = connect(&url, "queue-idle", vec![], &[], 64 * 1024).await;
    ui.until(|v| kind(v) == "snapshot").await;

    let (reply, _) = ui
        .ask(
            method::QUEUE_ADD,
            json!({"kind": "follow_up", "text": "hello from idle"}),
        )
        .await;
    assert_eq!(reply["result"], json!({}));

    let events = ui.until(is_turn_end).await;
    assert!(events
        .iter()
        .any(|e| kind(e) == "turn_start" && e["params"]["prompt"] == "hello from idle"));
    assert_eq!(events.last().unwrap()["params"]["outcome"], "done");

    ui.finish().await;
}

async fn queue_engine(test: &str) -> (PathBuf, Engine) {
    let dir = tmp(test);
    let runes = dir.join(".runes");
    std::fs::create_dir_all(&runes).unwrap();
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
    let host = Host::load(&runes, ctx, event_tx);
    let agent = Agent::new(None, vec![], dir.clone(), session, host.clone());
    let pending = agent.pending();
    let active_cancel = agent.active_cancel();
    let transcript = agent.transcript();
    let engine = Engine {
        task: tokio::spawn(agent::run(agent, command_rx)),
        host,
        commands: command_tx,
        events: event_rx,
        transcript,
        pending,
        active_cancel,
        session_id: "s1".into(),
        session_path: dir.join("s1.jsonl"),
        model: "mock".into(),
        thinking: ThinkingLevel::Default,
        thinking_levels: ThinkingLevel::STANDARD.to_vec(),
        context: ContextInfo::default(),
        cwd: dir.clone(),
        log: runes.join("logs/runes.log"),
    };
    (dir, engine)
}

#[tokio::test]
async fn send_queue_replays_surviving_pending_messages_on_reattach() {
    let (dir, engine) = queue_engine("ui-queue-reattach").await;
    engine
        .pending
        .lock()
        .unwrap()
        .add(QueueKind::FollowUp, "survives disconnect".into())
        .unwrap();
    let (ui_side, server_side) = tokio::io::duplex(64 * 1024);
    let (_, sw) = tokio::io::split(server_side);
    let (outbox, writer) = Outbox::spawn(sw);
    let server = Server::attach(&engine, outbox.clone(), 1);
    server.send_queue();
    outbox.close();
    writer.await.unwrap();

    let (ur, _) = tokio::io::split(ui_side);
    let mut lines = BufReader::new(ur).lines();
    let mut got = Vec::new();
    while let Ok(Some(line)) = lines.next_line().await {
        got.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    assert!(got.iter().any(|m| {
        is_queue_changed(m)
            && m["params"]["messages"]
                == json!([{"id": 1, "kind": "follow_up", "text": "survives disconnect"}])
    }));

    drop(server);
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delayed_command_reply_preserves_followup_cancel_and_clears_owned() {
    let (dir, engine) = queue_engine("ui-queue-delayed-reply").await;
    let mut server = Server::new(&engine, Outbox::detached(), 1);

    // The agent started a follow-up before the UI received the command reply.
    let (cmd_tx, cmd_rx) = watch::channel(false);
    let (follow_tx, follow_rx) = watch::channel(false);
    let (_reply_tx, reply_rx) = oneshot::channel();
    server.busy = Some(cmd_tx);
    server.command = Some((json!(1), reply_rx));
    *server.active_cancel.lock().unwrap() = Some(follow_tx);

    server.on_command_reply(Ok(Ok(RunReply {
        text: None,
        turn: false,
    })));
    assert!(server.busy.is_none());
    assert!(server.is_busy(), "the follow-up is still running");

    let flow = server
        .on_line(&json!({"id": 2, "method": method::CANCEL, "params": {}}).to_string())
        .await;
    assert!(matches!(flow, Flow::Go));
    assert!(
        *follow_rx.borrow(),
        "CANCEL must reach the follow-up receiver"
    );
    assert!(
        !*cmd_rx.borrow(),
        "old command receiver must not be cancelled"
    );

    // With no follow-up, a finished command must not leave the server busy.
    let (owned_tx, _owned_rx) = watch::channel(false);
    let (_reply_tx2, reply_rx2) = oneshot::channel();
    server.busy = Some(owned_tx.clone());
    server.command = Some((json!(3), reply_rx2));
    *server.active_cancel.lock().unwrap() = Some(owned_tx);

    server.on_command_reply(Ok(Ok(RunReply {
        text: None,
        turn: false,
    })));
    assert!(!server.is_busy());

    drop(server);
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
