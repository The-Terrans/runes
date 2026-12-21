use super::*;

const CATALOG_PROVIDER: &str = r#"
name = os.path.basename(sys.argv[0]).split('.')[0]
models = [
    dict(id='alpha/one', context_tokens=32000),
    dict(id='beta/free', context_tokens=64000),
]
for m in messages():
    method = m.get('method')
    if method == 'initialize':
        init(m, providers=[dict(name=name, auth='browser', models=models)], events=['notice'])
    elif method == 'provider/stream':
        p = m['params']
        model = p['model']
        # Confirm no synthetic model-switch text ever entered the provider's messages.
        for msg in p['messages']:
            assert 'Switched model' not in (msg.get('content') or '')
        send(dict(method='provider/text', params=dict(id=m['id'], text=f'from:{model}')))
        reply(m, dict(calls=[]))
    elif method == 'shutdown':
        break
"#;

#[tokio::test]
async fn model_picker_switches_model_persists_to_session_and_keeps_conversation_clean() {
    let (url, seen) = fake_provider(vec![vec![text("first reply")]]).await;
    let mut ui = connect(
        &url,
        "model-picker",
        vec![],
        &[("openrouter", CATALOG_PROVIDER)],
        65536,
    )
    .await;
    let hello = ui.recv().await;
    let session_path = PathBuf::from(hello["params"]["session_path"].as_str().unwrap());
    ui.until(|v| kind(v) == "snapshot").await;

    // First turn uses the initial fake provider.
    ui.ask("prompt", json!({"text": "hello"})).await;
    ui.until(is_turn_end).await;
    assert_eq!(seen.lock().unwrap().len(), 1);

    // Open `/model` picker, choose `openrouter/beta/free`.
    let id = ui.call("command", json!({"name": "model"})).await;
    let picker = ui
        .until(|v| v["method"] == "ui/select")
        .await
        .pop()
        .unwrap();
    assert_eq!(picker["params"]["from"], "runes");
    assert_eq!(picker["params"]["title"], "Select model");
    assert_eq!(
        picker["params"]["options"],
        json!(["openrouter/alpha/one", "openrouter/beta/free"])
    );
    ui.write(&rpc::ok(
        picker["id"].clone(),
        json!({"choice": "openrouter/beta/free"}),
    ))
    .await;

    let mut saw_changed = false;
    let mut reply_text = None;
    for _ in 0..4 {
        let msg = ui.recv().await;
        if kind(&msg) == "model_changed" {
            assert_eq!(msg["params"]["model"], "openrouter/beta/free");
            saw_changed = true;
        } else if msg["id"] == id {
            reply_text = msg["result"]["text"].as_str().map(String::from);
        }
        if saw_changed && reply_text.is_some() {
            break;
        }
    }
    assert!(saw_changed, "expected model_changed event");
    assert_eq!(
        reply_text.as_deref(),
        Some("Switched model to openrouter/beta/free.")
    );

    // Next turn routes to `openrouter/beta/free` with the existing conversation intact.
    ui.ask("prompt", json!({"text": "second"})).await;
    let events = ui.until(is_turn_end).await;
    let streamed: String = events
        .iter()
        .filter(|e| kind(e) == "text")
        .map(|e| e["params"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(streamed, "from:beta/free");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "initial provider not called again"
    );

    // Session resume restores the switched model and preserves both turns.
    let (resumed, msgs) = Session::resume(&session_path).await.unwrap();
    assert_eq!(
        resumed.history().model.as_deref(),
        Some("openrouter/beta/free")
    );
    assert_eq!(msgs.len(), 4);
    assert!(msgs.iter().all(|m| !m
        .content
        .as_deref()
        .unwrap_or("")
        .contains("Switched model")));

    // Extension never saw a hook for the model switch.
    let ext_log = std::fs::read_to_string(ui.dir.join("openrouter.received.jsonl")).unwrap();
    assert!(!ext_log.contains("model_changed"));
    ui.finish().await;
}

#[tokio::test]
async fn model_supports_direct_switch_query_filter_and_cancellation() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(
        &url,
        "model-direct",
        vec![],
        &[("openrouter", CATALOG_PROVIDER)],
        65536,
    )
    .await;
    ui.until(|v| kind(v) == "snapshot").await;

    // Direct exact switch needs no picker.
    let (reply, events) = ui
        .ask(
            "command",
            json!({"name": "model", "args": "openrouter/alpha/one"}),
        )
        .await;
    assert_eq!(
        reply["result"]["text"],
        "Switched model to openrouter/alpha/one."
    );
    assert!(events
        .iter()
        .any(|e| kind(e) == "model_changed" && e["params"]["model"] == "openrouter/alpha/one"));

    // Query substring pre-filters the picker (including partial `beta/free` without provider prefix).
    let id = ui
        .call("command", json!({"name": "model", "args": "free"}))
        .await;
    let picker = ui
        .until(|v| v["method"] == "ui/select")
        .await
        .pop()
        .unwrap();
    assert_eq!(picker["params"]["options"], json!(["openrouter/beta/free"]));
    ui.write(&rpc::ok(picker["id"].clone(), json!({"choice": null})))
        .await;
    let done = ui.until(|v| v["id"] == id).await.pop().unwrap();
    assert_eq!(done["error"]["message"], "model selection cancelled");

    // Unknown model returns a clear error.
    let (reply, _) = ui
        .ask(
            "command",
            json!({"name": "model", "args": "openrouter/nope"}),
        )
        .await;
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unknown model openrouter/nope"));

    let (reply, _) = ui
        .ask("command", json!({"name": "model", "args": "zzz"}))
        .await;
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("No matching model"));

    ui.finish().await;
}

#[tokio::test]
async fn model_without_registered_providers_explains_direct_usage() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "model-empty", vec![], &[], 65536).await;
    ui.until(|v| kind(v) == "snapshot").await;

    let (reply, events) = ui.ask("command", json!({"name": "model"})).await;
    assert!(events.is_empty());
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("/model <provider/model>"));
    ui.finish().await;
}

#[tokio::test]
async fn starting_without_a_model_notifies_blocks_prompts_and_recovers_via_model() {
    let dir = tmp("ui-no-model");
    let runes = dir.join(".runes");
    std::fs::create_dir_all(&runes).unwrap();
    let script = dir.join("openrouter.py");
    std::fs::write(&script, format!("{PRELUDE}\n{CATALOG_PROVIDER}")).unwrap();
    std::fs::write(
        runes.join("config.json"),
        json!({
            "extensions": [{
                "name": "openrouter",
                "command": ["python3", script],
                "env": {"EXT_LOG": dir.join("openrouter.received.jsonl")}
            }]
        })
        .to_string(),
    )
    .unwrap();

    let session = Session::create_in(&runes.join("sessions"), "", &dir)
        .await
        .unwrap();
    let session_path = session.path().to_path_buf();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (command_tx, command_rx) = mpsc::channel(8);
    let ctx = Ctx {
        session_id: session.id.clone(),
        session_path: session_path.clone(),
        cwd: dir.clone(),
        model: String::new(),
    };
    let engine_info = (session.id.clone(), session_path.clone());
    let host = Host::load(&runes, ctx, event_tx);
    let mut agent = Agent::new(None, vec![], dir.clone(), session, host.clone());
    agent.enable_compaction(crate::compact::Settings::off());
    let transcript = agent.transcript();
    let engine_task = tokio::spawn(agent::run(agent, command_rx));

    let engine = Engine {
        host: host.clone(),
        commands: command_tx,
        events: event_rx,
        transcript,
        session_id: engine_info.0,
        session_path: engine_info.1,
        model: String::new(),
        cwd: dir.clone(),
        log: runes.join("logs/runes.log"),
    };
    let (ui_side, server_side) = tokio::io::duplex(65536);
    let (sr, sw) = tokio::io::split(server_side);
    let server = tokio::spawn(serve(engine, sr, sw, std::future::pending()));
    let (ur, uw) = tokio::io::split(ui_side);
    let mut ui = TestUi {
        to: uw,
        from: BufReader::new(ur).lines(),
        server: Some(server),
        engine: engine_task,
        host,
        dir,
        next_id: 1,
    };

    let hello = ui.recv().await;
    assert_eq!(kind(&hello), "hello");
    assert_eq!(hello["params"]["model"], "");
    assert_eq!(kind(&ui.recv().await), "snapshot");
    let notice = ui.recv().await;
    assert_eq!(kind(&notice), "notice");
    assert_eq!(notice["params"]["text"], crate::config::NO_MODEL);

    // Prompts fail cleanly without polluting the session transcript.
    ui.ask("prompt", json!({"text": "hello"})).await;
    let events = ui.until(is_turn_end).await;
    assert!(events
        .iter()
        .any(|e| kind(e) == "error" && e["params"]["text"] == crate::config::NO_MODEL));
    assert_eq!(events.last().unwrap()["params"]["outcome"], "failed");
    let (_, msgs) = Session::resume(&session_path).await.unwrap();
    assert!(msgs.is_empty());

    // `/compact` also reports the missing model instead of panicking.
    let (reply, _) = ui.ask("compact", json!({})).await;
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains(crate::config::NO_MODEL));

    // Selecting a model recovers the session and lets prompts run.
    let (reply, events) = ui
        .ask(
            "command",
            json!({"name": "model", "args": "openrouter/alpha/one"}),
        )
        .await;
    assert_eq!(
        reply["result"]["text"],
        "Switched model to openrouter/alpha/one."
    );
    assert!(events
        .iter()
        .any(|e| kind(e) == "model_changed" && e["params"]["model"] == "openrouter/alpha/one"));

    ui.ask("prompt", json!({"text": "now"})).await;
    let events = ui.until(is_turn_end).await;
    let streamed: String = events
        .iter()
        .filter(|e| kind(e) == "text")
        .map(|e| e["params"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(streamed, "from:alpha/one");

    let (resumed, msgs) = Session::resume(&session_path).await.unwrap();
    assert_eq!(
        resumed.history().model.as_deref(),
        Some("openrouter/alpha/one")
    );
    assert_eq!(msgs.len(), 2);
    ui.finish().await;
}
