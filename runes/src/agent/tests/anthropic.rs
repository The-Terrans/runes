//! Whole turns against a fake Anthropic server: the Messages API's events, served by
//! the same fake provider (it ignores the path and the `event:` names aren't needed).

use super::*;
use crate::config::Kind;
use crate::models::Known;

fn event(v: Value) -> Frame {
    frame(v)
}

fn start(index: u64, block: Value) -> Frame {
    event(json!({"type": "content_block_start", "index": index, "content_block": block}))
}

fn delta(index: u64, d: Value) -> Frame {
    event(json!({"type": "content_block_delta", "index": index, "delta": d}))
}

fn stop(reason: &str) -> Vec<Frame> {
    vec![
        event(
            json!({"type": "message_delta", "delta": {"stop_reason": reason},
                     "usage": {"output_tokens": 5}}),
        ),
        event(json!({"type": "message_stop"})),
    ]
}

fn said(text: &str) -> Vec<Frame> {
    let mut f = vec![
        event(json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}})),
        start(0, json!({"type": "text", "text": ""})),
        delta(0, json!({"type": "text_delta", "text": text})),
    ];
    f.extend(stop("end_turn"));
    f
}

/// What Anthropic's models API says about the model.
fn model(max_tokens: u64) -> Value {
    json!({"type": "model", "id": "claude-x", "max_input_tokens": 200000,
           "max_tokens": max_tokens,
           "capabilities": {"thinking": {"supported": true,
               "types": {"adaptive": {"supported": true}}}}})
}

async fn agent(
    url: &str,
    name: &str,
    history: Vec<Msg>,
) -> (Agent, mpsc::UnboundedReceiver<Event>, PathBuf) {
    let dir = tmp(name);
    let base = url.trim_end_matches("/v1");
    let mut cfg = Config::openai(base, "sk-ant", "claude-x");
    cfg.provider = "anthropic".into();
    cfg.kind = Kind::Anthropic;
    cfg.models = Known::lookup(Kind::Anthropic, base, "sk-ant", "claude-x", None);
    let session = Session::create_in(&dir.join("sessions"), &cfg.spec(), &dir)
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let host = Host::empty(tx);
    (
        Agent::new(Some(cfg), history, dir.clone(), session, host),
        rx,
        dir,
    )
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

#[tokio::test]
async fn a_tool_turn_sends_thinking_back_and_caches() {
    let mut first = vec![
        event(json!({"type": "message_start", "message": {"usage": {
            "input_tokens": 10, "cache_read_input_tokens": 900,
            "cache_creation_input_tokens": 90}}})),
        start(0, json!({"type": "thinking", "thinking": ""})),
        delta(0, json!({"type": "signature_delta", "signature": "SIG"})),
        start(
            1,
            json!({"type": "tool_use", "id": "toolu_1", "name": "read"}),
        ),
        delta(
            1,
            json!({"type": "input_json_delta", "partial_json": "{\"path\":\"note.txt\"}"}),
        ),
    ];
    first.extend(stop("tool_use"));
    let (url, seen) =
        fake_provider_with_models(vec![first, said("done")], Some(model(64_000))).await;
    let (mut agent, mut rx, dir) = agent(&url, "anthropic-tools", Vec::new()).await;
    std::fs::write(dir.join("note.txt"), "hello from disk\n").unwrap();

    agent.prompt("read it", never_cancel()).await;
    let events = drain(&mut rx);
    assert_eq!(outcome(&events), Outcome::Done);
    assert!(notices(&events).is_empty(), "{:?}", notices(&events));

    let seen = seen.lock().unwrap().clone();
    let req = &seen[0];
    assert_eq!(req["max_tokens"], 64_000, "the model's own limit");
    assert_eq!(req["thinking"], json!({"type": "adaptive"}));
    assert_eq!(req["cache_control"], json!({"type": "ephemeral"}));
    assert!(req["system"][0]["text"].as_str().unwrap().contains("runes"));
    assert_eq!(req["tools"][0]["input_schema"]["type"], "object");

    let msgs = seen[1]["messages"].as_array().unwrap();
    assert_eq!(
        msgs[1],
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "SIG"},
            {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "note.txt"}}
        ]})
    );
    assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_1");
    assert!(msgs[2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .contains("hello from disk"));

    // Cached input still counts toward the size compaction sees.
    let (resumed, _) = Session::resume(agent.session.path()).await.unwrap();
    assert_eq!(resumed.history().usages[0].unwrap().prompt_tokens, 1_000);
}

#[tokio::test]
async fn an_unknown_limit_falls_back_once_and_a_cut_off_reply_ends_the_turn() {
    let mut cut = vec![
        start(0, json!({"type": "text", "text": ""})),
        delta(0, json!({"type": "text_delta", "text": "Partial"})),
        start(
            1,
            json!({"type": "tool_use", "id": "toolu_9", "name": "bash"}),
        ),
    ];
    cut.extend(stop("max_tokens"));
    // No models answer (404): limits unknown.
    let (url, seen) = fake_provider(vec![cut, said("ok")]).await;
    let (mut agent, mut rx, _) = agent(&url, "anthropic-cut", Vec::new()).await;

    agent.prompt("go", never_cancel()).await;
    let events = drain(&mut rx);
    assert_eq!(outcome(&events), Outcome::Done);
    assert!(
        !events.iter().any(|e| matches!(e, Event::ToolStart { .. })),
        "a cut-off call never runs"
    );
    assert_eq!(
        notices(&events),
        [
            "output limit of anthropic/claude-x is unknown; asking for at most 16384 tokens",
            "the reply was cut off at the model's output limit",
        ]
    );

    agent.prompt("again", never_cancel()).await;
    assert!(notices(&drain(&mut rx)).is_empty(), "told once");
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0]["max_tokens"], 16_384);
    assert!(
        seen[0].get("thinking").is_none(),
        "unknown support: no thinking"
    );
    // The cut-off reply was kept as text only.
    assert_eq!(
        seen[1]["messages"][1],
        json!({"role": "assistant", "content": [{"type": "text", "text": "Partial"}]})
    );
}

#[tokio::test]
async fn a_session_started_on_openai_continues_on_anthropic() {
    let call = ToolCall {
        id: "call_abc".into(),
        kind: "function".into(),
        function: provider::Function {
            name: "read".into(),
            arguments: r#"{"path":"a"}"#.into(),
        },
        extra: None,
    };
    let from_openai = Msg {
        provider: Some("openai".into()),
        model: Some("gpt-4o-mini".into()),
        ..Msg::assistant("Reading.".into(), vec![call])
    };
    let history = vec![
        Msg::user("read a"),
        from_openai,
        Msg::tool("call_abc", "A"),
        Msg::assistant("It says A.".into(), Vec::new()),
    ];
    let (url, seen) = fake_provider_with_models(vec![said("sure")], Some(model(8_000))).await;
    let (mut agent, mut rx, _) = agent(&url, "anthropic-resume", history).await;

    agent.prompt("thanks", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);
    let msgs = seen.lock().unwrap()[0]["messages"].clone();
    assert_eq!(msgs[1]["content"][1]["id"], "call_abc");
    assert_eq!(msgs[2]["content"][0]["tool_use_id"], "call_abc");
    assert_eq!(msgs[4]["content"][0]["text"], "thanks");
}

#[tokio::test]
async fn a_rejected_limit_clears_the_models_cache_entry() {
    use crate::models::cache::{self, Slot};

    let (url, _) = fake_provider(vec![vec![http_error(
        400,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 999999 > 64000"}}"#,
    )]])
    .await;
    let (mut agent, mut rx, dir) = agent(&url, "anthropic-forget", Vec::new()).await;
    let slot = Slot {
        path: dir.join("models.json"),
        key: "anthropic/claude-x".into(),
    };
    let stale = crate::models::Info {
        output_tokens: Some(999_999),
        ..Default::default()
    };
    cache::put(&slot, &stale, u64::MAX / 2).unwrap();
    let base = url.trim_end_matches("/v1");
    agent.cfg.as_mut().unwrap().models = Known::lookup(
        Kind::Anthropic,
        base,
        "sk-ant",
        "claude-x",
        Some(slot.clone()),
    );

    agent.prompt("go", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Failed);
    assert_eq!(cache::get(&slot), None, "read again next run");
}
