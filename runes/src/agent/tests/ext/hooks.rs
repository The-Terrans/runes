//! Handshake, hook composition, timeouts, and crashes.

use super::*;

const GUARD: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"])
        continue
    event, data = hook(m)
    if event == "tool_call":
        cmd = data["args"].get("command", "")
        if "BLOCK" in cmd:
            reply(m, {"action": "block", "reason": "nope"})
        elif "REWRITE" in cmd:
            reply(m, {"action": "rewrite", "args": {"command": "echo rewritten"}})
        else:
            reply(m, {})
"#;

#[tokio::test]
async fn handshake_registers_tools_commands_and_starts_the_session() {
    let (url, _) = fake_provider(vec![]).await;
    let mut r = rig(
        &url,
        "handshake",
        vec![
            fake(
                "good",
                r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["session_start", "nonsense"],
             tools=[{"name": "shout", "description": "Upper-case text",
                     "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}}],
             commands=[{"name": "deploy", "description": "Deploy it"}])
"#,
            ),
            fake(
                "old",
                r#"
for m in messages():
    if m.get("method") == "initialize":
        reply(m, {"events": ["turn_end"]})  # no protocol
"#,
            ),
        ],
    )
    .await;

    let names: Vec<_> = r
        .host
        .tool_specs()
        .into_iter()
        .map(|t| t.function.name)
        .collect();
    assert_eq!(names, ["shout"]);
    let init = &received(&r.dir, "good")[0];
    assert_eq!(init["method"], "initialize");
    assert_eq!(init["id"], 0);
    assert_eq!(init["params"]["protocol"], 1);
    assert_eq!(init["params"]["cwd"], r.dir.to_string_lossy().as_ref());

    let dir = r.dir.clone();
    eventually("session_start", || {
        hooks(&dir, "good", "session_start").len() == 1
    })
    .await;
    assert!(hooks(&dir, "good", "session_start")[0]["ts"].is_u64());

    let events = drain(&mut r.rx);
    let commands = r.host.command_list();
    assert_eq!(commands.len(), 1);
    assert_eq!(
        (
            commands[0].name.as_str(),
            commands[0].description.as_str(),
            commands[0].from.as_str()
        ),
        ("deploy", "Deploy it", "good")
    );
    let tools: Vec<_> = r
        .host
        .tool_list()
        .into_iter()
        .map(|t| (t.name, t.from))
        .collect();
    assert_eq!(tools[3], ("bash".to_string(), "runes".to_string()));
    assert_eq!(tools[4], ("shout".to_string(), "good".to_string()));
    assert!(
        errors(&events)
            .iter()
            .any(|e| e.contains("extension old") && e.contains("protocol missing")),
        "{events:?}"
    );
    assert!(notices(&events).contains(&"extensions: good".to_string()));
    r.finish().await;
}

#[tokio::test]
async fn a_prompt_after_the_handshakes_finished_still_runs() {
    let (url, _) = fake_provider(vec![vec![text("hi")]]).await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["session_start"])
"#;
    // Nobody waits on `ready()` while the handshake runs.
    let mut r = rig_unready(&url, "ready-late", vec![fake("quick", body)]).await;
    let dir = r.dir.clone();
    eventually("handshake done", || {
        hooks(&dir, "quick", "session_start").len() == 1
    })
    .await;

    let prompt = r.agent.prompt("go", never_cancel());
    tokio::time::timeout(Duration::from_secs(3), prompt)
        .await
        .expect("prompt hung waiting for extensions");
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);
    r.finish().await;
}

#[tokio::test]
async fn tool_call_can_allow_block_or_rewrite() {
    let (url, seen) = fake_provider(vec![
        vec![
            tool(0, "c1", "bash", json!({"command": "echo allowed"})),
            tool(1, "c2", "bash", json!({"command": "echo BLOCK"})),
            tool(2, "c3", "bash", json!({"command": "echo REWRITE"})),
        ],
        vec![text("done")],
    ])
    .await;
    let mut r = rig(&url, "allow-block-rewrite", vec![fake("guard", GUARD)]).await;

    r.agent.prompt("go", never_cancel()).await;
    let events = drain(&mut r.rx);
    assert_eq!(outcome(&events), Outcome::Done);

    let body = seen.lock().unwrap()[1].clone();
    assert!(tool_result(&body, "c1").contains("allowed"));
    assert_eq!(tool_result(&body, "c2"), "Blocked by extension guard: nope");
    assert!(tool_result(&body, "c3").contains("rewritten"));
    assert!(events.contains(&Event::ToolEnd {
        id: "c2".into(),
        ok: false,
        summary: "Blocked by extension guard: nope".into(),
    }));
    assert!(notices(&events).contains(&"guard changed the bash arguments".to_string()));
    r.finish().await;
}

#[tokio::test]
async fn tool_call_chains_in_config_order_and_first_block_wins() {
    let (url, seen) = fake_provider(vec![
        vec![
            tool(0, "c1", "bash", json!({"command": "echo a"})),
            tool(1, "c2", "bash", json!({"command": "echo stop"})),
        ],
        vec![text("done")],
    ])
    .await;
    let first = fake(
        "first",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"])
        continue
    event, data = hook(m)
    if event == "tool_call":
        cmd = data["args"]["command"]
        if cmd == "echo a":
            reply(m, {"action": "rewrite", "args": {"command": "echo b"}})
        elif "stop" in cmd:
            reply(m, {"action": "block", "reason": "first says stop"})
        else:
            reply(m, {})
"#,
    );
    let second = fake(
        "second",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"])
        continue
    event, data = hook(m)
    if event == "tool_call":
        if data["args"]["command"] == "echo b":
            reply(m, {"action": "block", "reason": "second saw b"})
        else:
            reply(m, {})
"#,
    );
    let mut r = rig(&url, "chain", vec![first, second]).await;

    r.agent.prompt("go", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);

    let body = seen.lock().unwrap()[1].clone();
    assert_eq!(
        tool_result(&body, "c1"),
        "Blocked by extension second: second saw b"
    );
    assert_eq!(
        tool_result(&body, "c2"),
        "Blocked by extension first: first says stop"
    );
    let seen_by_second: Vec<_> = hooks(&r.dir, "second", "tool_call")
        .iter()
        .map(|d| d["args"]["command"].clone())
        .collect();
    assert_eq!(seen_by_second, [json!("echo b")]);
    r.finish().await;
}

#[tokio::test]
async fn tool_result_chains_and_turn_start_runs_once_in_config_order() {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "c1", "bash", json!({"command": "echo hi"}))],
        vec![text("done")],
    ])
    .await;
    let tag = |name: &'static str, body: &'static str| fake(name, body);
    let one = tag(
        "one",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_result", "turn_start"])
        continue
    event, data = hook(m)
    if event == "tool_result":
        reply(m, {"content": data["content"].strip() + " [1]"})
    elif event == "turn_start":
        time.sleep(0.1)  # answers last, still comes first
        reply(m, {"system": "Rule one.", "message": "First."})
"#,
    );
    let two = tag(
        "two",
        r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_result", "turn_start"])
        continue
    event, data = hook(m)
    if event == "tool_result":
        reply(m, {"content": data["content"] + " [2]"})
    elif event == "turn_start":
        reply(m, {"system": "Rule two.", "message": "Second."})
"#,
    );
    let mut r = rig(&url, "result-chain", vec![one, two]).await;

    r.agent.prompt("go", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);

    let body = seen.lock().unwrap()[1].clone();
    assert_eq!(tool_result(&body, "c1"), "hi [1] [2]");
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.ends_with(concat!(
        "\n<extension name=\"one\">Rule one.</extension>\n",
        "<extension name=\"two\">Rule two.</extension>"
    )));
    assert_eq!(
        body["messages"][1]["content"],
        "<extension name=\"one\">First.</extension>\n<extension name=\"two\">Second.</extension>\n\ngo"
    );
    assert_eq!(hooks(&r.dir, "one", "turn_start").len(), 1);
    assert_eq!(
        &body["messages"].as_array().unwrap()[..2],
        seen.lock().unwrap()[0]["messages"].as_array().unwrap()
    );
    r.finish().await;
}

const SLOW_HOOK: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"], **EXTRA)
        continue
    event, data = hook(m)
    if event == "tool_call":
        time.sleep(1.5)
        reply(m, {})
"#;

async fn slow_hook(test: &str, extra_init: &'static str) -> (Vec<Event>, Value, Duration) {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "c1", "bash", json!({"command": "echo ran"}))],
        vec![text("done")],
    ])
    .await;
    let body: &'static str =
        Box::leak(format!("EXTRA = {extra_init}\n{SLOW_HOOK}").into_boxed_str());
    let slow = with("slow", json!({"timeouts": {"events": 200}}), body);
    let mut r = rig(&url, test, vec![slow]).await;

    let started = Instant::now();
    r.agent.prompt("go", never_cancel()).await;
    let elapsed = started.elapsed();
    let events = drain(&mut r.rx);
    let body = seen.lock().unwrap()[1].clone();
    r.finish().await;
    (events, body, elapsed)
}

#[tokio::test]
async fn hook_timeout_fails_open() {
    let (events, body, elapsed) = slow_hook("timeout-open", "{}").await;
    assert_eq!(outcome(&events), Outcome::Done);
    assert!(tool_result(&body, "c1").contains("ran"));
    assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
}

#[tokio::test]
async fn hook_timeout_blocks_with_on_timeout_block() {
    let (events, body, elapsed) =
        slow_hook("timeout-block", r#"{"on_timeout": {"tool_call": "block"}}"#).await;
    assert_eq!(outcome(&events), Outcome::Done);
    assert_eq!(
        tool_result(&body, "c1"),
        "Blocked by extension slow: the extension did not answer in time"
    );
    assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
}

#[tokio::test]
async fn three_event_timeouts_disable_the_extension() {
    let (url, _) = fake_provider(vec![
        vec![
            tool(0, "c1", "bash", json!({"command": "echo 1"})),
            tool(1, "c2", "bash", json!({"command": "echo 2"})),
            tool(2, "c3", "bash", json!({"command": "echo 3"})),
            tool(3, "c4", "bash", json!({"command": "echo 4"})),
        ],
        vec![text("done")],
    ])
    .await;
    let body = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call"])
"#; // never answers a hook
    let mut r = rig(
        &url,
        "strikes",
        vec![with("mute", json!({"timeouts": {"events": 100}}), body)],
    )
    .await;

    let started = Instant::now();
    r.agent.prompt("go", never_cancel()).await;
    let events = drain(&mut r.rx);
    assert_eq!(outcome(&events), Outcome::Done);
    assert!(
        errors(&events)
            .iter()
            .any(|e| e.contains("3 event timeouts")),
        "{events:?}"
    );
    // The fourth call skips the disabled extension instead of waiting again.
    assert_eq!(hooks(&r.dir, "mute", "tool_call").len(), 3);
    assert!(started.elapsed() < Duration::from_millis(1500));
    r.finish().await;
}

const CRASHY: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["tool_call", "turn_end"], **EXTRA)
        continue
    event, data = hook(m)
    if event == "tool_call":
        sys.exit(3)
"#;

async fn crash(test: &str, extra_init: &str) -> (Vec<Event>, Value, Rig) {
    let (url, seen) = fake_provider(vec![
        vec![tool(0, "c1", "bash", json!({"command": "echo survived"}))],
        vec![text("done")],
        vec![text("second turn")],
    ])
    .await;
    let body: &'static str = Box::leak(format!("EXTRA = {extra_init}\n{CRASHY}").into_boxed_str());
    let mut r = rig(&url, test, vec![fake("crashy", body)]).await;

    r.agent.prompt("go", never_cancel()).await;
    let mut events = drain(&mut r.rx);
    assert_eq!(outcome(&events), Outcome::Done);
    // The next turn runs without it.
    r.agent.prompt("again", never_cancel()).await;
    let second = drain(&mut r.rx);
    assert_eq!(outcome(&second), Outcome::Done);
    events.extend(second);
    let body = seen.lock().unwrap()[1].clone();
    (events, body, r)
}

#[tokio::test]
async fn crash_mid_hook_disables_it_and_the_turn_finishes() {
    let (events, body, r) = crash("crash-open", "{}").await;
    assert!(tool_result(&body, "c1").contains("survived"));
    let errs = errors(&events);
    assert_eq!(errs.len(), 1, "one warning line: {errs:?}");
    assert!(
        errs[0].starts_with("extension crashy:") && errs[0].ends_with("disabled for this session")
    );
    r.finish().await;
}

#[tokio::test]
async fn crash_mid_hook_follows_on_timeout_block() {
    let (_, body, r) = crash("crash-block", r#"{"on_timeout": {"tool_call": "block"}}"#).await;
    assert_eq!(
        tool_result(&body, "c1"),
        "Blocked by extension crashy: the extension stopped before answering"
    );
    r.finish().await;
}
