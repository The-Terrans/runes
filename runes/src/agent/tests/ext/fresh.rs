//! Which prompts may change the system prompt, and when a boundary is consumed.

use super::turn_start::RULES;
use super::*;
use crate::agent::tests::compaction::small_window;

#[tokio::test]
async fn compaction_precedes_the_hook_and_a_block_keeps_it_fresh() {
    let (url, seen) = fake_provider(vec![
        vec![text("a1"), usage(100, 10)],
        vec![text("a2"), usage(900, 10)],
        vec![text("summary")],
        vec![text("a3"), usage(300, 10)],
    ])
    .await;
    let guard = r#"
for m in messages():
    if m.get("method") == "initialize":
        init(m, events=["turn_start"])
    event, data = hook(m)
    if event == "turn_start":
        if data["prompt"] == "stop":
            reply(m, {"block": "not yet"})
        elif data["fresh"] == "compacted":
            reply(m, {"system": ""})
        elif data["fresh"]:
            reply(m, {"system": "temporary"})
        else:
            reply(m, {})
"#;
    let mut r = rig(
        &url,
        "fresh-compact",
        vec![fake("rules", RULES), fake("guard", guard)],
    )
    .await;
    r.agent.enable_compaction(small_window());
    for prompt in ["u1", "u2", "stop"] {
        r.agent.prompt(prompt, never_cancel()).await;
    }
    assert_eq!(seen.lock().unwrap().len(), 3, "only the summary ran");
    assert!(r.agent.msgs[0]
        .content
        .as_ref()
        .unwrap()
        .contains("temporary"));
    let log = std::fs::read_to_string(r.agent.session.path()).unwrap();
    assert!(!log.contains("stop"));
    r.agent.prompt("u3", never_cancel()).await;
    let starts = hooks(&r.dir, "guard", "turn_start");
    assert_eq!(starts[2]["fresh"], "compacted");
    assert_eq!(starts[3]["fresh"], "compacted");
    let next = seen.lock().unwrap()[3]["messages"].clone();
    assert!(next[0]["content"]
        .as_str()
        .unwrap()
        .ends_with("<extension name=\"rules\">u3</extension>"));
    assert!(next[1]["content"].as_str().unwrap().ends_with("summary"));
    r.resume(&url).await;
    assert_eq!(
        r.agent.msgs[0].content.as_deref(),
        next[0]["content"].as_str()
    );
    r.finish().await;
}

#[tokio::test]
async fn a_mid_tool_compaction_is_fresh_only_on_the_next_prompt() {
    let (url, seen) = fake_provider(vec![
        vec![text("a1"), usage(100, 10)],
        vec![
            tool(0, "c1", "bash", json!({"command": "echo ok"})),
            usage(900, 10),
        ],
        vec![text("summary")],
        vec![text("a2"), usage(300, 10)],
        vec![text("a3"), usage(400, 10)],
    ])
    .await;
    let mut r = rig(&url, "fresh-tool", vec![fake("rules", RULES)]).await;
    r.agent.enable_compaction(small_window());
    for prompt in ["u1", "u2", "u3"] {
        r.agent.prompt(prompt, never_cancel()).await;
        assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);
    }
    let starts = hooks(&r.dir, "rules", "turn_start");
    assert_eq!(starts.len(), 3);
    assert_eq!(starts[2]["fresh"], "compacted");
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[1]["messages"][0], requests[3]["messages"][0]);
    assert_ne!(requests[3]["messages"][0], requests[4]["messages"][0]);
    r.finish().await;
}

#[tokio::test]
async fn clear_starts_a_new_conversation_without_replaying_old_sections() {
    let (url, seen) = fake_provider(vec![vec![text("old")], vec![text("new")]]).await;
    let mut r = rig(&url, "fresh-clear", vec![fake("rules", RULES)]).await;
    r.agent.prompt("before", never_cancel()).await;
    r.agent.clear().await;
    assert_eq!(r.agent.msgs, [Msg::system(system_prompt(&r.dir))]);
    r.agent.prompt("after", never_cancel()).await;
    assert_eq!(
        hooks(&r.dir, "rules", "turn_start")[1]["fresh"],
        "session_start"
    );
    assert_eq!(
        seen.lock().unwrap()[1]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let expected = r.agent.msgs.clone();
    r.resume(&url).await;
    assert_eq!(r.agent.msgs, expected);
    r.finish().await;
}
