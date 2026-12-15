//! Automatic compaction in the agent loop, with the fake provider.

use super::*;
use crate::compact::{self, Settings};

/// Window 1,000 tokens, compact past 800, keep ~100.
fn small_window() -> Settings {
    Settings {
        enabled: true,
        context_tokens: Some(1_000),
        threshold: 0.8,
        keep_tokens: 100,
    }
}

fn notices(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Notice(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

fn contents(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect()
}

fn log_types(agent: &Agent) -> Vec<String> {
    std::fs::read_to_string(agent.session.path())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["type"].to_string())
        .collect()
}

/// Two turns; the second reply's count (910) passes the limit (800).
fn two_turns_then(rest: Vec<Vec<Frame>>) -> Vec<Vec<Frame>> {
    let mut replies = vec![
        vec![text("a1"), usage(100, 10)],
        vec![text("a2"), usage(900, 10)],
    ];
    replies.extend(rest);
    replies
}

#[tokio::test]
async fn over_the_limit_compacts_before_the_next_call_and_resumes_compacted() {
    let (url, seen) = fake_provider(two_turns_then(vec![
        vec![text("the summary")],
        vec![text("a3"), usage(300, 10)],
    ]))
    .await;
    let (mut agent, mut rx, _) = agent(&url, "compact-ok").await;
    agent.enable_compaction(small_window());

    agent.prompt("u1", never_cancel()).await;
    agent.prompt("u2", never_cancel()).await;
    assert!(notices(&drain(&mut rx)).is_empty(), "no compaction yet");

    agent.prompt("u3", never_cancel()).await;
    let events = drain(&mut rx);
    assert_eq!(outcome(&events), Outcome::Done);
    assert_eq!(
        notices(&events),
        [
            "compacting the conversation (910 of 1k tokens)…",
            "compacted: 1 older messages summarised, 4 kept"
        ]
    );

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0]["stream_options"]["include_usage"], true);
    let summary_req = &seen[2];
    assert!(summary_req.get("tools").is_none());
    assert!(contents(summary_req)[1].contains("[user]\nu1"));
    let next = contents(&seen[3]);
    assert!(next[1].starts_with(compact::SUMMARY_HEADER));
    assert!(next[1].ends_with("the summary"));
    assert_eq!(next[2..], ["a1", "u2", "a2", "u3"]);

    assert!(log_types(&agent).contains(&"\"compaction\"".to_string()));
    let (_, resumed) = Session::resume(agent.session.path()).await.unwrap();
    assert_eq!(resumed[..], agent.msgs[1..]);
}

#[tokio::test]
async fn a_failed_summary_leaves_the_conversation_whole_and_the_turn_finishes() {
    let (url, seen) = fake_provider(two_turns_then(vec![
        vec![http_error(503, "overloaded")],
        vec![text("a3")],
    ]))
    .await;
    let (mut agent, mut rx, _) = agent(&url, "compact-fail").await;
    agent.enable_compaction(small_window());
    agent.prompt("u1", never_cancel()).await;
    agent.prompt("u2", never_cancel()).await;
    drain(&mut rx);

    agent.prompt("u3", never_cancel()).await;
    let events = drain(&mut rx);
    assert_eq!(outcome(&events), Outcome::Done);
    let n = notices(&events);
    assert!(
        n[1].starts_with("compaction failed: provider returned 503"),
        "{n:?}"
    );
    assert!(n[1].ends_with("continuing with the full conversation"));
    let next = contents(&seen.lock().unwrap()[3]);
    assert_eq!(next[1..], ["u1", "a1", "u2", "a2", "u3"]);
    assert!(!log_types(&agent).contains(&"\"compaction\"".to_string()));
}

#[tokio::test]
async fn esc_during_the_summary_changes_nothing() {
    let (url, _) = fake_provider(two_turns_then(vec![vec![after(5_000, text("too late"))]])).await;
    let (mut agent, mut rx, _) = agent(&url, "compact-cancel").await;
    agent.enable_compaction(small_window());
    agent.prompt("u1", never_cancel()).await;
    agent.prompt("u2", never_cancel()).await;
    drain(&mut rx);
    let before: Vec<Msg> = agent.msgs.clone();

    let (events, elapsed) = prompt_then_cancel(
        &mut agent,
        &mut rx,
        "u3",
        |e| matches!(e, Event::Notice(t) if t.starts_with("compacting")),
    )
    .await;
    assert_eq!(outcome(&events), Outcome::Cancelled);
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    assert_eq!(agent.msgs[..before.len()], before[..]);
    assert_eq!(agent.msgs.len(), before.len() + 1, "only u3 was added");
    assert!(!log_types(&agent).contains(&"\"compaction\"".to_string()));
}

#[tokio::test]
async fn an_unknown_window_turns_compaction_off_with_one_notice() {
    let (url, seen) = fake_provider(two_turns_then(vec![vec![text("a3")]])).await;
    let (mut agent, mut rx, _) = agent(&url, "compact-unknown").await;
    agent.enable_compaction(Settings {
        context_tokens: None,
        ..small_window()
    });
    for p in ["u1", "u2", "u3"] {
        agent.prompt(p, never_cancel()).await;
    }
    let n = notices(&drain(&mut rx));
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(n[0].starts_with("context window of openai/mock is unknown"));
    assert_eq!(seen.lock().unwrap().len(), 3, "no summary request");
}

#[tokio::test]
async fn the_providers_window_is_used_and_saved_once() {
    let models = json!({"data": [{"id": "mock", "context_length": 1000}]});
    let (url, seen) = fake_provider_with_models(
        two_turns_then(vec![vec![text("S")], vec![text("a3")]]),
        Some(models),
    )
    .await;
    let (mut agent, mut rx, _) = agent(&url, "compact-window").await;
    agent.enable_compaction(Settings {
        context_tokens: None,
        ..small_window()
    });
    for p in ["u1", "u2", "u3"] {
        agent.prompt(p, never_cancel()).await;
    }
    assert!(notices(&drain(&mut rx))[0].starts_with("compacting"));
    assert_eq!(seen.lock().unwrap().len(), 4, "summary request made");
    let windows = log_types(&agent)
        .iter()
        .filter(|t| *t == "\"context_window\"")
        .count();
    assert_eq!(windows, 1);
    let (session, _) = Session::resume(agent.session.path()).await.unwrap();
    assert_eq!(session.history().window("openai", "mock"), Some(1_000));
}

#[tokio::test]
async fn a_provider_without_counts_turns_compaction_off_with_one_notice() {
    let (url, _) = fake_provider(vec![vec![text("a1")], vec![text("a2")]]).await;
    let (mut agent, mut rx, _) = agent(&url, "compact-nousage").await;
    agent.enable_compaction(small_window());
    agent.prompt("u1", never_cancel()).await;
    agent.prompt("u2", never_cancel()).await;
    let n = notices(&drain(&mut rx));
    assert_eq!(
        n,
        ["the provider sent no token count; automatic compaction is off until it does"]
    );
}

#[tokio::test]
async fn a_server_that_rejects_stream_options_gets_one_retry_and_never_sees_it_again() {
    let (url, seen) = fake_provider(vec![
        vec![http_error(
            400,
            "Unrecognized request argument supplied: stream_options",
        )],
        vec![text("a1")],
        vec![text("a2")],
        vec![http_error(400, "bad model")],
    ])
    .await;
    let (mut agent, mut rx, _) = agent(&url, "stream-options").await;
    for p in ["u1", "u2"] {
        agent.prompt(p, never_cancel()).await;
        assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);
    }
    agent.prompt("u3", never_cancel()).await;
    let events = drain(&mut rx);
    assert_eq!(outcome(&events), Outcome::Failed);
    assert!(events.contains(&Event::Error(
        "provider returned 400 Bad Request: bad model".into()
    )));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].get("stream_options").is_some());
    assert!(seen[1..].iter().all(|b| b.get("stream_options").is_none()));
}
