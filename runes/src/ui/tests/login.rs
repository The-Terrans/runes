use super::*;

const PROVIDER: &str = r#"
name = os.path.basename(sys.argv[0]).split('.')[0]
for m in messages():
    method = m.get('method')
    if method == 'initialize':
        auth = m['params'].get('mode') == 'auth'
        if auth:
            assert 'session_id' not in m['params'] and 'model' not in m['params']
            assert m['params']['login_progress']
        init(m, providers=[dict(name=name, auth='browser')], events=['notice', 'ui_prompt'])
    elif method == 'provider/login':
        assert auth and m['params']['provider'] == name
        print('private diagnostic', file=sys.stderr)
        send(dict(method='provider/login_url', params=dict(id=m['id'], url='https://example.org/?state=secret')))
        if name == 'wait':
            continue
        send(dict(method='provider/login_progress', params=dict(id=m['id'], stage='fetching_models')))
        reply(m, dict(model_ids=['vendor/model']))
    elif method == 'shutdown':
        break
"#;

#[tokio::test]
async fn picker_only_offers_browser_providers_and_keeps_login_private() {
    let (url, seen) = fake_provider(vec![vec![text("hello")]]).await;
    let mut ui = connect(
        &url,
        "login-picker",
        vec![],
        &[("ops", OPS), ("wait", PROVIDER), ("mock", PROVIDER)],
        65536,
    )
    .await;
    let hello = ui.recv().await;
    let path = PathBuf::from(hello["params"]["session_path"].as_str().unwrap());
    ui.until(|v| kind(v) == "snapshot").await;
    let id = ui.call("command", json!({"name":"login"})).await;
    let picker = ui
        .until(|v| v["method"] == "ui/select")
        .await
        .pop()
        .unwrap();
    assert_eq!(picker["params"]["options"], json!(["wait", "mock"]));
    assert_eq!(picker["params"]["from"], "runes");
    ui.write(&rpc::ok(picker["id"].clone(), json!({"choice":"mock"})))
        .await;
    let link = ui.recv().await;
    assert_eq!(link["method"], "ui/login_url");
    assert_eq!(
        link["params"],
        json!({"id":id,"provider":"mock","url":"https://example.org/?state=secret"})
    );
    let progress = ui.recv().await;
    assert_eq!(progress["method"], "ui/notify");
    assert_eq!(progress["params"]["text"], "Fetching available models…");
    let done = ui.recv().await;
    assert_eq!(done["id"], id);
    assert_eq!(
        done["result"]["text"],
        "Signed in to mock. Current model unchanged."
    );
    assert!(seen.lock().unwrap().is_empty());
    ui.ask("prompt", json!({"text":"hi"})).await;
    ui.until(is_turn_end).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    for file in [
        path,
        ui.dir.join("wait.received.jsonl"),
        ui.dir.join(".runes/logs/mock.log"),
    ] {
        let contents = std::fs::read_to_string(file).unwrap();
        for private in [
            "secret",
            "private diagnostic",
            "Fetching available",
            "Signed in",
            "provider/login",
        ] {
            assert!(!contents.contains(private));
        }
    }
    ui.finish().await;
}

#[tokio::test]
async fn direct_login_is_cancellable_and_rejects_concurrent_turns() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "login-cancel", vec![], &[("wait", PROVIDER)], 65536).await;
    ui.until(|v| kind(v) == "snapshot").await;
    let id = ui
        .call("command", json!({"name":"login", "args":"wait"}))
        .await;
    ui.until(|v| v["method"] == "ui/login_url").await;
    let (reply, _) = ui.ask("prompt", json!({"text":"busy"})).await;
    assert_eq!(reply["error"]["code"], code::FAILED);
    ui.call("cancel", json!({})).await;
    let done = ui.until(|v| v["id"] == id).await.pop().unwrap();
    assert_eq!(done["error"]["message"], "login cancelled");
    let (reply, _) = ui
        .ask("command", json!({"name":"login", "args":"unknown"}))
        .await;
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Unknown browser provider"));
    let id = ui.call("command", json!({"name":"login"})).await;
    let picker = ui
        .until(|v| v["method"] == "ui/select")
        .await
        .pop()
        .unwrap();
    ui.write(&rpc::ok(picker["id"].clone(), json!({"choice":null})))
        .await;
    let done = ui.recv().await;
    assert_eq!(done["id"], id);
    assert_eq!(done["error"]["message"], "login cancelled");
    assert_eq!(ui.ask("clear", json!({})).await.0["result"], json!({}));
    ui.finish().await;
}

#[tokio::test]
async fn no_browser_providers_explains_how_to_enable_one() {
    let (url, _) = fake_provider(vec![]).await;
    let mut ui = connect(&url, "login-empty", vec![], &[], 65536).await;
    ui.until(|v| kind(v) == "snapshot").await;
    let (reply, events) = ui.ask("command", json!({"name":"login"})).await;
    assert!(events.is_empty());
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("config.json"));
    ui.finish().await;
}
