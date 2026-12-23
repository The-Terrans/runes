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
        .ask("command", json!({"name":"name", "args":"Fix tests"}))
        .await;
    assert!(reply.get("result").is_some(), "{reply}");
    let (list, _) = ui.ask("sessions/list", json!({})).await;
    let rows = list["result"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let current_row = rows.iter().find(|r| r["id"] == *current).unwrap();
    assert_eq!(current_row["title"], "Fix tests");
    assert_eq!(current_row["running"], true);
    assert_eq!(current_row["attached"], true);
    assert!(current_row.get("busy").is_none());
    let stopped_row = rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(stopped_row["title"], "earlier turn");
    assert!(stopped_row.get("running").is_none());
    assert!(stopped_row.get("busy").is_none());
    assert!(stopped_row.get("attached").is_none());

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
async fn switching_back_replays_thinking_without_changing_the_next_request() {
    use crate::agent::tests::{frame, tool};
    let thinking = |s: &str| frame(json!({"choices":[{"delta":{"reasoning_content":s}}]}));
    let (url, seen) = fake_provider(vec![
        vec![
            thinking("before "),
            thinking("tool"),
            tool(0, "call1", "read", json!({"path":"missing"})),
        ],
        vec![thinking("after tool"), text("answer")],
        vec![thinking("partial"), after(5000, text("not finished"))],
        vec![text("continued")],
    ])
    .await;
    let mut ui = connect(&url, "thinking-replay", vec![], &[], 65536).await;
    let original = ui.recv().await["params"]["session_id"].clone();
    ui.until(|e| kind(e) == "snapshot").await;
    std::fs::write(
        ui.dir.join(".runes/config.json"),
        json!({
            "providers": {"openai": {"base_url": url}}
        })
        .to_string(),
    )
    .unwrap();
    ui.ask("prompt", json!({"text":"start"})).await;
    ui.until(is_turn_end).await;
    ui.ask("prompt", json!({"text":"interrupt"})).await;
    ui.until(|e| kind(e) == "thinking").await;
    ui.ask("cancel", json!({})).await;
    ui.until(is_turn_end).await;

    let (_, events) = ui.ask("command", json!({"name":"new"})).await;
    let fresh = events.iter().find(|e| kind(e) == "snapshot").unwrap();
    assert!(fresh["params"].get("thinking_text").is_none());
    let (reply, events) = ui
        .ask("command", json!({"name":"resume", "args":original}))
        .await;
    assert_eq!(reply["result"], json!({}), "{reply}");
    let snap = &events.iter().find(|e| kind(e) == "snapshot").unwrap()["params"];
    assert_eq!(
        snap["thinking_text"],
        json!([
            {"before":1,"text":"before tool"},
            {"before":3,"text":"after tool"},
            {"before":5,"text":"partial"}
        ])
    );
    assert_eq!(snap["messages"].as_array().unwrap().len(), 5);
    ui.ask("prompt", json!({"text":"continue"})).await;
    ui.until(is_turn_end).await;
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    let sent = requests[3]["messages"].as_array().unwrap();
    let previous = requests[2]["messages"].as_array().unwrap();
    assert!(sent.starts_with(previous));
    assert_eq!(sent.len(), previous.len() + 1);
    for display in ["before tool", "after tool", "partial"] {
        assert!(!requests[3]["messages"].to_string().contains(display));
    }
    ui.finish().await;
}

#[tokio::test]
async fn info_reports_whole_log_across_clear_and_model_changes_without_adding_messages() {
    use crate::provider::{Function, ToolCall, Usage};

    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "session-info", vec![], &[], 65536).await;
    ui.until(|v| kind(v) == "snapshot").await;
    let dir = ui.dir.join(".runes/sessions");
    let mut saved = Session::create_in(&dir, "", &ui.dir).await.unwrap();
    let id = saved.id.clone();
    let path = saved.path().to_owned();
    saved.append(&Msg::user("private prompt")).await.unwrap();
    let call = ToolCall {
        id: "t1".into(),
        kind: "function".into(),
        function: Function {
            name: "read".into(),
            arguments: "{}".into(),
        },
        extra: None,
    };
    let mut reply = Msg::assistant(String::new(), vec![call]);
    reply.provider = Some("example".into());
    reply.model = Some("first".into());
    let usage = Usage {
        prompt_tokens: 12_500,
        completion_tokens: 1_250,
    };
    saved.append_reply(&reply, Some(usage)).await.unwrap();
    saved
        .append(&Msg::tool("t1", "private result"))
        .await
        .unwrap();
    saved
        .append(&Msg::assistant("no usage".into(), vec![]))
        .await
        .unwrap();
    saved.append_clear().await.unwrap();
    saved.append(&Msg::user("another prompt")).await.unwrap();
    reply.model = Some("second".into());
    reply.tool_calls = None;
    reply.content = Some("done".into());
    saved.append_reply(&reply, Some(usage)).await.unwrap();
    drop(saved);
    ui.ask("command", json!({"name":"resume", "args":id})).await;
    ui.ask("command", json!({"name":"name", "args":"Parser work"}))
        .await;
    let before = std::fs::read(&path).unwrap();
    let (result, _) = ui.ask("command", json!({"name":"info"})).await;
    let text = result["result"]["text"].as_str().unwrap();
    assert!(text.contains(&format!(
        "Name: Parser work\nFile: {}\nID: {id}",
        path.display()
    )));
    assert!(
        text.contains("Messages\nTotal: 6\nUser: 2\nAssistant: 3\nTool calls: 1\nTool results: 1")
    );
    assert!(
        text.contains("Reported for 2 of 3 replies\nInput: 25.000\nOutput: 2.500\nTotal: 27.500")
    );
    assert!(text.contains("example/first: 13.750 tokens"));
    assert!(text.contains("example/second: 13.750 tokens"));
    assert!(!text.contains("private"));
    assert_eq!(std::fs::read(path).unwrap(), before);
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
    let (info, _) = ui.ask("command", json!({"name":"info"})).await;
    assert!(info["result"]["text"].as_str().unwrap().contains("User: 1"));
    for name in ["new", "resume", "name", "delete"] {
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
