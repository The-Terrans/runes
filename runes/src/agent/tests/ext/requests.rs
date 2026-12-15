//! Extension tools and commands, and requests from extensions to runes.

use super::*;

#[tokio::test]
async fn the_model_calls_an_extension_tool() {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "c1", "shout", json!({"text": "hi"}))],
        vec![text("done")],
    ])
    .await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, tools=[{"name": "shout", "description": "Upper-case text",
                        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}}])
    elif m.get("method") == "tool/execute":
        p = m["params"]
        reply(m, {"content": p["args"]["text"].upper() + " (" + p["call_id"] + ")"})
"#;
    let mut r = rig(&url, "ext-tool", vec![fake("loud", body)]).await;

    r.agent.prompt("shout hi", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);

    let seen = seen.lock().unwrap().clone();
    let offered: Vec<_> = seen[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(offered, ["read", "write", "edit", "bash", "shout"]);
    assert_eq!(tool_result(&seen[1], "c1"), "HI (c1)");
    r.finish().await;
}

#[tokio::test]
async fn a_slow_extension_tool_times_out_and_gets_cancel() {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "c1", "wait", json!({}))],
        vec![text("done")],
    ])
    .await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, tools=[{"name": "wait", "description": "Never answers"}])
"#;
    let mut r = rig(
        &url,
        "tool-cancel",
        vec![with("lazy", json!({"timeouts": {"tools": 200}}), body)],
    )
    .await;

    r.agent.prompt("go", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);
    assert_eq!(
        tool_result(&seen.lock().unwrap()[1], "c1"),
        "Error: extension lazy did not answer within 200 ms"
    );

    let dir = r.dir.clone();
    eventually("cancel", || {
        received(&dir, "lazy")
            .iter()
            .any(|m| m["method"] == "cancel")
    })
    .await;
    let got = received(&dir, "lazy");
    let exec_id = got.iter().find(|m| m["method"] == "tool/execute").unwrap()["id"].clone();
    let cancel = got.iter().find(|m| m["method"] == "cancel").unwrap();
    assert_eq!(cancel["params"]["id"], exec_id);
    r.finish().await;
}

#[tokio::test]
async fn clashing_names_are_rejected() {
    let (url, _) = fake_provider(vec![]).await;
    let first = fake(
        "first",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, tools=[{"name": "bash"}, {"name": "dup"}],
             commands=[{"name": "help"}, {"name": "go", "description": "first go"}])
"#,
    );
    let second = fake(
        "second",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, tools=[{"name": "dup"}], commands=[{"name": "go"}])
"#,
    );
    let mut r = rig(&url, "clash", vec![first, second]).await;

    let tools: Vec<_> = r
        .host
        .tool_specs()
        .into_iter()
        .map(|t| t.function.name)
        .collect();
    assert_eq!(tools, ["dup"]);
    let commands = r.host.command_list();
    assert_eq!(commands.len(), 1);
    assert_eq!(
        (commands[0].name.as_str(), commands[0].from.as_str()),
        ("go", "first")
    );

    let rejected: Vec<_> = notices(&drain(&mut r.rx))
        .into_iter()
        .filter(|n| n.contains("rejected"))
        .collect();
    assert_eq!(rejected.len(), 4, "{rejected:?}");
    assert!(rejected.contains(
        &"extension first: tool `bash` rejected: clashes with a built-in tool".to_string()
    ));
    assert!(rejected
        .contains(&"extension second: command /go rejected: already added by first".to_string()));
    let log = std::fs::read_to_string(r.dir.join(".runes/logs/second.log")).unwrap();
    assert!(log.contains("tool `dup` rejected"), "{log}");
    r.finish().await;
}

const DEPLOY: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, commands=[{"name": "deploy", "description": "Deploy"},
                          {"name": "status", "description": "Show status"}])
    elif m.get("method") == "command":
        p = m["params"]
        if p["name"] == "deploy":
            reply(m, {"text": "deploying " + p["args"], "prompt": "Deploy to " + p["args"] + " now."})
        else:
            reply(m, {"text": "all good"})
"#;

/// Drive the engine like a UI: send one command, answer UI requests with `answer`,
/// and collect events until the work is done.
async fn drive(
    r: Rig,
    cmd: impl FnOnce(oneshot::Sender<Result<RunReply, String>>) -> Command,
    answer: impl Fn(&UiRequest) -> Option<UiReply>,
) -> (Result<RunReply, String>, Vec<Event>, Rig) {
    let Rig {
        agent,
        mut rx,
        dir,
        host,
    } = r;
    let (tx, commands) = mpsc::channel(8);
    let engine = tokio::spawn(run(agent, commands));
    let (reply_tx, mut reply_rx) = oneshot::channel();
    tx.send(cmd(reply_tx)).await.unwrap();

    let mut events = Vec::new();
    let mut reply = None;
    loop {
        tokio::select! {
            r = &mut reply_rx, if reply.is_none() => {
                let r: Result<RunReply, String> = r.unwrap();
                let turn = matches!(r, Ok(RunReply { turn: true, .. }));
                reply = Some(r);
                if !turn {
                    break;
                }
            }
            ev = rx.recv() => {
                let ev = ev.unwrap();
                if let Event::UiRequest { id, request, .. } = &ev {
                    if let Some(reply) = answer(request) {
                        tx.send(Command::Answer { id: *id, reply }).await.unwrap();
                    }
                }
                let end = matches!(ev, Event::TurnEnd { .. });
                events.push(ev);
                if end && reply.is_some() {
                    break;
                }
            }
        }
    }
    drop(tx);
    // `run` exits once its command channel closes; it owns the agent until then.
    let _ = engine.await;
    events.extend(drain(&mut rx));
    let agent_gone_rig = Rig {
        agent: stub_agent(&dir, host.clone()).await,
        rx,
        dir,
        host,
    };
    (reply.unwrap(), events, agent_gone_rig)
}

/// `run` consumed the real agent; `finish` only needs the host and dir.
async fn stub_agent(dir: &Path, host: Arc<Host>) -> Agent {
    let session = Session::create_in(&dir.join("stub"), "mock", dir)
        .await
        .unwrap();
    let cfg = Config {
        base_url: String::new(),
        api_key: String::new(),
        model: "mock".into(),
        no_stream_options: Default::default(),
    };
    Agent::new(cfg, Vec::new(), dir.to_path_buf(), session, host)
}

fn run_cmd(
    name: &str,
    args: &str,
) -> impl FnOnce(oneshot::Sender<Result<RunReply, String>>) -> Command {
    let (name, args) = (name.to_string(), args.to_string());
    move |reply| Command::Run {
        name,
        args,
        cancel: never_cancel(),
        reply,
    }
}

#[tokio::test]
async fn a_command_can_start_a_turn() {
    let (url, seen) = fake_provider(vec![vec![text("deployed")]]).await;
    let r = rig(&url, "command-turn", vec![fake("ops", DEPLOY)]).await;

    let (reply, events, r) = drive(r, run_cmd("deploy", "staging"), |_| None).await;
    assert_eq!(
        reply,
        Ok(RunReply {
            text: Some("deploying staging".into()),
            turn: true
        })
    );
    assert!(events.contains(&Event::TurnStart {
        prompt: "Deploy to staging now.".into()
    }));
    assert_eq!(outcome(&events), Outcome::Done);
    let messages = seen.lock().unwrap()[0]["messages"].clone();
    assert_eq!(messages[1]["content"], "Deploy to staging now.");
    r.finish().await;
}

#[tokio::test]
async fn a_command_without_prompt_only_replies_and_unknown_ones_fail() {
    let (url, seen) = fake_provider(vec![]).await;
    let r = rig(&url, "command-text", vec![fake("ops", DEPLOY)]).await;

    let (reply, events, r) = drive(r, run_cmd("status", ""), |_| None).await;
    assert_eq!(
        reply,
        Ok(RunReply {
            text: Some("all good".into()),
            turn: false
        })
    );
    assert!(!events.iter().any(|e| matches!(e, Event::TurnStart { .. })));

    let (reply, _, r) = drive(r, run_cmd("nope", ""), |_| None).await;
    assert_eq!(reply, Err("unknown command /nope".into()));
    assert!(seen.lock().unwrap().is_empty(), "no model call");
    r.finish().await;
}

#[tokio::test]
async fn a_crash_during_a_command_then_its_commands_name_the_extension() {
    let (url, _) = fake_provider(vec![]).await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, commands=[{"name": "boom"}, {"name": "other"}])
    elif m.get("method") == "command":
        sys.exit(7)
"#;
    let r = rig(&url, "command-crash", vec![fake("fragile", body)]).await;

    let (reply, events, r) = drive(r, run_cmd("boom", ""), |_| None).await;
    assert_eq!(
        reply,
        Err("/boom: extension fragile stopped before answering".into())
    );
    assert!(
        errors(&events)
            .iter()
            .any(|e| e.contains("exited (exit status: 7)")),
        "{events:?}"
    );

    let (reply, _, r) = drive(r, run_cmd("other", ""), |_| None).await;
    assert_eq!(
        reply,
        Err("/other is unavailable: extension fragile is disabled".into())
    );
    r.finish().await;
}

#[tokio::test]
async fn tools_execute_skips_the_callers_own_hooks() {
    let (url, seen) = fake_provider(vec![vec![text("ok")]]).await;
    // Blocks every tool call it sees, so its own hook must not run for its request.
    let caller = fake(
        "caller",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"], commands=[{"name": "peek"}])
        continue
    event, data = hook(m)
    if event == "tool_call":
        reply(m, {"action": "block", "reason": "caller blocks everything"})
    elif m.get("method") == "command":
        r = call("tools/execute", {"name": "read", "args": {"path": "note.txt"}})
        reply(m, {"prompt": "ok=%s %s" % (r["ok"], r["content"])})
"#,
    );
    let watcher = fake(
        "watcher",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call", "tool_result"])
        continue
    event, data = hook(m)
    if event == "tool_call":
        reply(m, {})
    elif event == "tool_result":
        reply(m, {"content": data["content"] + "[seen by watcher]"})
"#,
    );
    let r = rig(&url, "tools-execute", vec![caller, watcher]).await;
    std::fs::write(r.dir.join("note.txt"), "hello from disk\n").unwrap();

    let (reply, events, r) = drive(r, run_cmd("peek", ""), |_| None).await;
    assert!(
        matches!(reply, Ok(RunReply { turn: true, .. })),
        "{reply:?}"
    );
    assert_eq!(outcome(&events), Outcome::Done);

    let prompt = seen.lock().unwrap()[0]["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(prompt.starts_with("ok=True"), "{prompt}");
    assert!(prompt.contains("hello from disk"), "{prompt}");
    assert!(prompt.ends_with("[seen by watcher]"), "{prompt}");
    assert!(hooks(&r.dir, "caller", "tool_call").is_empty());
    assert_eq!(hooks(&r.dir, "watcher", "tool_call")[0]["name"], "read");
    r.finish().await;
}

#[tokio::test]
async fn ui_confirm_pauses_the_event_timeout_and_sends_ui_prompt_to_others() {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "c1", "bash", json!({"command": "echo approved"}))],
        vec![text("done")],
    ])
    .await;
    let asker = with(
        "asker",
        json!({"timeouts": {"events": 300}}),
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call", "ui_prompt"])
        continue
    event, data = hook(m)
    if event == "tool_call":
        r = call("ui/confirm", {"text": "Run " + data["args"]["command"] + "?"})
        reply(m, {} if r["ok"] else {"action": "block", "reason": "user said no"})
"#,
    );
    let watcher = fake(
        "watcher",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["ui_prompt"])
"#,
    );
    let r = rig(&url, "ui-confirm", vec![asker, watcher]).await;

    let (tx, commands) = mpsc::channel(8);
    let Rig {
        agent,
        mut rx,
        dir,
        host,
    } = r;
    let engine = tokio::spawn(run(agent, commands));
    tx.send(Command::Prompt {
        text: "go".into(),
        cancel: never_cancel(),
    })
    .await
    .unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let Event::UiRequest { id, from, request } = &ev {
            assert_eq!(from, "asker");
            assert_eq!(
                request,
                &UiRequest::Confirm {
                    text: "Run echo approved?".into()
                }
            );
            // Longer than the 300 ms event timeout: a human is never timed out.
            tokio::time::sleep(Duration::from_millis(600)).await;
            tx.send(Command::Answer {
                id: *id,
                reply: UiReply::Confirm(true),
            })
            .await
            .unwrap();
        }
        let end = matches!(ev, Event::TurnEnd { .. });
        events.push(ev);
        if end {
            break;
        }
    }
    drop(tx);
    let _ = engine.await;

    assert_eq!(outcome(&events), Outcome::Done);
    assert!(tool_result(&seen.lock().unwrap()[1], "c1").contains("approved"));
    let prompts = hooks(&dir, "watcher", "ui_prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["kind"], "confirm");
    assert_eq!(prompts[0]["title"], "Run echo approved?");
    assert_eq!(prompts[0]["from"], "asker");
    assert!(
        hooks(&dir, "asker", "ui_prompt").is_empty(),
        "not sent to the asker"
    );
    let r = Rig {
        agent: stub_agent(&dir, host.clone()).await,
        rx,
        dir,
        host,
    };
    r.finish().await;
}

#[tokio::test]
async fn ui_select_notify_and_session_append() {
    let (url, _) = fake_provider(vec![]).await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, commands=[{"name": "pick"}])
    elif m.get("method") == "command":
        send({"method": "ui/notify", "params": {"text": "picking", "level": "warn"}})
        r = call("ui/select", {"title": "Which?", "options": ["a", "b"]})
        call("session/append", {"type": "choice", "data": {"picked": r["choice"]}})
        reply(m, {"text": "picked %s" % r["choice"]})
"#;
    let r = rig(&url, "ui-select", vec![fake("picker", body)]).await;
    let session_path = r.agent.session.path().to_path_buf();

    let (reply, events, r) = drive(r, run_cmd("pick", ""), |req| match req {
        UiRequest::Select { options, .. } => Some(UiReply::Select(Some(options[1].clone()))),
        _ => None,
    })
    .await;
    assert_eq!(
        reply,
        Ok(RunReply {
            text: Some("picked b".into()),
            turn: false
        })
    );
    assert!(events.contains(&Event::Notify {
        from: "picker".into(),
        level: "warn".into(),
        text: "picking".into(),
    }));

    let log = std::fs::read_to_string(&session_path).unwrap();
    let entry: Value = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["type"] == "custom")
        .expect("custom entry");
    assert_eq!(entry["from"], "picker");
    assert_eq!(entry["custom_type"], "choice");
    assert_eq!(entry["data"], json!({"picked": "b"}));
    r.finish().await;
}
