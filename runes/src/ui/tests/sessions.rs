use super::*;

#[tokio::test]
async fn sessions_switch_without_reconnecting_and_restore_project_history() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "sessions", vec![], &[], 65536).await;
    let hello = ui.recv().await;
    let current = &hello["params"]["session_id"];
    ui.until(|v| kind(v) == "snapshot").await;
    let dir = ui.dir.join(".runes/sessions");
    let other = ui.dir.join("other");
    std::fs::create_dir(&other).unwrap();
    let mut saved = Session::create_in(&dir, "", &other).await.unwrap();
    saved.append(&Msg::user("earlier turn")).await.unwrap();
    saved.append_thinking(ThinkingLevel::High).await.unwrap();
    let id = saved.id.clone();
    let path = saved.path().to_owned();
    drop(saved);

    let (reply, _) = ui
        .ask("command", json!({"name":"rename", "args":"Fix tests"}))
        .await;
    assert!(reply.get("result").is_some(), "{reply}");
    let (list, _) = ui.ask("sessions/list", json!({})).await;
    let rows = list["result"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|r| r["id"] == *current && r["title"] == "Fix tests"));
    assert!(rows
        .iter()
        .any(|r| r["id"] == id && r["title"] == "earlier turn"));

    let (reply, events) = ui.ask("command", json!({"name":"resume", "args":id})).await;
    assert_eq!(reply["result"], json!({}), "{reply}");
    assert_eq!(kind(&events[0]), "hello");
    assert_eq!(events[0]["params"]["session_id"], id);
    assert_eq!(events[0]["params"]["cwd"], json!(other));
    assert_eq!(events[0]["params"]["thinking"], "high");
    assert_eq!(kind(&events[1]), "snapshot");
    assert_eq!(
        events[1]["params"]["messages"][0]["content"],
        "earlier turn"
    );
    assert!(ui.engine.is_finished());

    let (reply, _) = ui.ask("command", json!({"name":"delete", "args":id})).await;
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("active"));
    assert!(path.exists());
    // Send two requests together. Switching must not drop a buffered second line.
    ui.write(&format!(
        "{}\n{}",
        rpc::request(90, "command", json!({"name":"new"})),
        rpc::request(91, "sessions/list", json!({}))
    ))
    .await;
    let events = ui.until(|v| v["id"] == 91).await;
    let new = events.iter().find(|v| kind(v) == "hello").unwrap();
    assert_ne!(new["params"]["session_id"], id);
    assert_eq!(new["params"]["cwd"], json!(other));
    assert_eq!(new["params"]["thinking"], "default");
    assert!(events
        .iter()
        .any(|v| kind(v) == "snapshot" && v["params"]["messages"] == json!([])));
    assert_eq!(
        events.last().unwrap()["result"].as_array().unwrap().len(),
        3
    );
    let (reply, _) = ui.ask("command", json!({"name":"delete", "args":id})).await;
    assert!(reply.get("result").is_some(), "{reply}");
    assert!(!path.exists());
    ui.finish().await;
}

#[tokio::test]
async fn cleanup_only_removes_empty_sessions_when_they_are_left() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "empty-session", vec![], &[], 65536).await;
    let path = |v: &Value| PathBuf::from(v["params"]["session_path"].as_str().unwrap());
    let first = path(&ui.recv().await);
    ui.until(|v| kind(v) == "snapshot").await;
    let dir = ui.dir.join(".runes/sessions");
    let unrelated = Session::create_in(&dir, "", &ui.dir).await.unwrap();
    let untouched = unrelated.path().to_owned();
    drop(unrelated);

    ui.ask("clear", json!({})).await;
    assert!(first.exists(), "clear must leave the active log usable");
    let (_, events) = ui.ask("command", json!({"name":"new"})).await;
    let second = path(events.iter().find(|v| kind(v) == "hello").unwrap());
    assert!(!first.exists(), "empty log survived a session switch");
    assert!(second.exists());
    ui.ask("quit", json!({})).await;
    ui.server_ends(Duration::from_secs(3)).await;
    assert!(!second.exists(), "empty log survived quit");
    assert!(untouched.exists(), "cleanup must never scan other logs");
    ui.finish().await;
}

#[tokio::test]
async fn failed_switch_keeps_the_original_agent_and_busy_turns_refuse_changes() {
    let (url, _) = fake_provider(vec![vec![text("first"), after(5_000, text("last"))]]).await;
    let mut ui = connect(&url, "switch-error", vec![], &[], 65536).await;
    ui.until(|v| kind(v) == "snapshot").await;
    let dir = ui.dir.join(".runes/sessions");
    let saved = Session::create_in(&dir, "unknown-provider/model", &ui.dir)
        .await
        .unwrap();
    let (reply, events) = ui
        .ask("command", json!({"name":"resume", "args":saved.id}))
        .await;
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unknown provider"));
    assert!(!events.iter().any(|e| kind(e) == "hello"));
    ui.ask("prompt", json!({"text":"go"})).await;
    ui.until(|v| kind(v) == "text").await;
    for name in ["new", "resume", "rename", "delete"] {
        let (reply, _) = ui
            .ask("command", json!({"name":name, "args":saved.id}))
            .await;
        assert_eq!(reply["error"]["message"], busy().1);
    }
    ui.ask("cancel", json!({})).await;
    ui.until(is_turn_end).await;
    assert!(saved.path().exists());
    ui.finish().await;
}
