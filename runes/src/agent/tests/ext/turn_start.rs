//! The provider's request prefix is history, including across a restart.

use super::*;

pub(super) const RULES: &str = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["turn_start"])
    event, data = hook(m)
    if event == "turn_start":
        prompt = data["prompt"]
        reply(m, {"system": prompt, "message": "for " + prompt, "context": "obsolete"})
"#;

#[tokio::test]
async fn request_prefix_only_grows_even_on_resume_with_reordered_config() {
    let (url, seen) = fake_provider(vec![
        vec![text("a")],
        vec![text("b")],
        vec![text("c")],
        vec![text("summary")],
        vec![text("d")],
    ])
    .await;
    let mut r = rig(&url, "prefix", vec![fake("z", RULES), fake("a", RULES)]).await;
    r.agent.prompt("one", never_cancel()).await;
    let events = drain(&mut r.rx);
    assert!(events.contains(&Event::TurnStart {
        prompt: "one".into()
    }));
    let tagged = "<extension name=\"z\">for one</extension>\n<extension name=\"a\">for one</extension>\n\none";
    assert_eq!(
        r.agent.transcript().lock().unwrap().messages[0],
        Msg::user(tagged)
    );
    r.agent.prompt("two", never_cancel()).await;
    let warnings = notices(&drain(&mut r.rx));
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("extension z") && warnings[1].contains("extension a"));

    let path = r.dir.join(".runes/config.json");
    let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    cfg["extensions"].as_array_mut().unwrap().reverse();
    std::fs::write(&path, cfg.to_string()).unwrap();
    r.resume(&url).await;
    r.agent.prompt("three", never_cancel()).await;
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        let before = pair[0]["messages"].as_array().unwrap();
        let after = pair[1]["messages"].as_array().unwrap();
        assert!(after.starts_with(before));
        assert_eq!(after.len(), before.len() + 2);
    }
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system
        .ends_with("<extension name=\"z\">one</extension>\n<extension name=\"a\">one</extension>"));
    assert!(!system.contains("obsolete"));
    assert_eq!(requests[0]["messages"][1]["content"], tagged);
    let starts = hooks(&r.dir, "z", "turn_start");
    assert_eq!(starts[0]["fresh"], "session_start");
    for start in &starts[1..] {
        assert_eq!(start.get("fresh"), Some(&Value::Null));
    }
    let log = std::fs::read_to_string(r.agent.session.path()).unwrap();
    assert_eq!(log.matches("\"system_section\"").count(), 2);

    // Only a successful compaction makes the new order apply. Removing the
    // extensions entirely on the next restart must not undo it.
    assert!(matches!(
        r.agent.compact(None, &mut never_cancel()).await,
        Ok(Some(_))
    ));
    r.agent.prompt("four", never_cancel()).await;
    let updated = seen.lock().unwrap()[4]["messages"][0]["content"].clone();
    assert!(updated.as_str().unwrap().ends_with(
        "<extension name=\"a\">four</extension>\n<extension name=\"z\">four</extension>"
    ));
    std::fs::write(path, "{}").unwrap();
    r.resume(&url).await;
    assert_eq!(r.agent.msgs[0].content.as_deref(), updated.as_str());
    r.finish().await;
}

#[tokio::test]
async fn every_block_is_reported_and_nothing_is_committed_until_retry() {
    let (url, seen) = fake_provider(vec![vec![text("done")]]).await;
    let guard = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["turn_start"], on_timeout={"turn_start": "block"})
    event, data = hook(m)
    if event == "turn_start":
        if data["prompt"] == "deny":
            reply(m, {"block": "no", "system": "never", "message": "never"})
        elif data["prompt"] != "timeout":
            reply(m, {})
"#;
    let [b, a] = ["b", "a"].map(|name| with(name, json!({"timeouts": {"events": 200}}), guard));
    let mut r = rig(&url, "block-turn", vec![fake("rules", RULES), b, a]).await;
    let before = std::fs::read_to_string(r.agent.session.path()).unwrap();
    for (prompt, why) in [
        ("deny", "no"),
        ("timeout", "the extension did not answer in time"),
    ] {
        r.agent.prompt(prompt, never_cancel()).await;
        let events = drain(&mut r.rx);
        assert_eq!(outcome(&events), Outcome::Failed);
        assert_eq!(
            errors(&events),
            ["b", "a"].map(|name| format!("turn blocked by extension {name}: {why}"))
        );
        assert_eq!(
            std::fs::read_to_string(r.agent.session.path()).unwrap(),
            before
        );
        assert!(r.agent.transcript().lock().unwrap().messages.is_empty());
        assert!(seen.lock().unwrap().is_empty());
    }
    r.agent.prompt("ok", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);
    assert!(hooks(&r.dir, "rules", "turn_start")
        .iter()
        .all(|d| d["fresh"] == "session_start"));
    let sent = seen.lock().unwrap()[0]["messages"].to_string();
    assert!(!sent.contains("never") && !sent.contains("deny") && !sent.contains("timeout"));
    r.finish().await;
}
