//! Drive provider extensions through the normal agent loop and its cancellation path.

use super::*;
use crate::config::Kind;
use crate::models::{cache, Known};

async fn setup(test: &str, body: &'static str) -> Rig {
    let mut r = rig("", test, vec![fake("mock", body)]).await;
    let cfg = r.agent.cfg.as_mut().unwrap();
    cfg.kind = Kind::Extension;
    cfg.provider = "mock".into();
    r
}

#[tokio::test]
async fn tools_round_trip_and_cut_off_calls_never_run() {
    let mut r = setup(
        "provider-tools",
        r#"
call = dict(id='c1', type='function', function=dict(name='read', arguments='{"path":"input"}'))
for m in messages():
    if m.get('method') == 'initialize':
        init(m, providers=[dict(name='mock')])
    elif m.get('method') == 'provider/stream':
        p = m['params']
        if p['messages'][-1]['role'] == 'user':
            send(dict(method='provider/progress', params=dict(id=m['id'])))
            reply(m, dict(calls=[call], extra={'signature':'saved'}))
        else:
            send(dict(method='provider/text', params=dict(id=m['id'], text='done')))
            reply(m, dict(calls=[call], notices=['note'], cut_off='limit'))
"#,
    )
    .await;
    std::fs::write(r.dir.join("input"), "hello world").unwrap();
    r.agent.prompt("go", never_cancel()).await;
    let events = drain(&mut r.rx);
    assert_eq!(outcome(&events), Outcome::Done);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolStart { .. }))
            .count(),
        1
    );
    assert!(notices(&events).ends_with(&["note".into(), "limit".into()]));
    let requests: Vec<_> = received(&r.dir, "mock")
        .into_iter()
        .filter(|m| m["method"] == "provider/stream")
        .collect();
    assert_eq!(requests.len(), 2);
    let second = &requests[1]["params"];
    assert!(tool_result(second, "c1").contains("hello world"));
    assert_eq!(second["messages"][2]["extra"]["signature"], "saved");
    assert!(r.agent.msgs.last().unwrap().tool_calls.is_none());
    r.finish().await;
}

#[tokio::test]
async fn cancellation_discards_late_data_and_the_next_request_works() {
    let mut r = setup(
        "provider-cancel",
        r#"
first = True
for m in messages():
    if m.get('method') == 'initialize':
        init(m, providers=[dict(name='mock')])
    elif m.get('method') == 'provider/stream':
        if first:
            first = False
            old = m
            send(dict(method='provider/text', params=dict(id=m['id'], text='partial')))
        else:
            send(dict(method='provider/text', params=dict(id=old['id'], text='late')))
            reply(old, dict(calls=[]))
            send(dict(method='provider/text', params=dict(id=m['id'], text='next')))
            reply(m, dict(calls=[]))
"#,
    )
    .await;
    let (events, _) = tokio::time::timeout(
        Duration::from_secs(5),
        prompt_then_cancel(&mut r.agent, &mut r.rx, "go", |e| {
            matches!(e, Event::Text(_))
        }),
    )
    .await
    .unwrap();
    assert_eq!(outcome(&events), Outcome::Cancelled);
    r.agent.prompt("again", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Done);
    assert_eq!(
        r.agent.msgs.last().unwrap().content.as_deref(),
        Some("next")
    );
    let log = received(&r.dir, "mock");
    let first = log
        .iter()
        .find(|m| m["method"] == "provider/stream")
        .unwrap();
    assert!(log
        .iter()
        .any(|m| m["method"] == "cancel" && m["params"]["id"] == first["id"]));
    r.finish().await;
}

#[tokio::test]
async fn a_malformed_fragment_and_a_crash_both_fail_the_turn() {
    let mut r = setup(
        "provider-crash",
        r#"
for m in messages():
    if m.get('method') == 'initialize':
        init(m, providers=[dict(name='mock')])
    elif m.get('method') == 'provider/stream':
        if m['params']['messages'][-1]['content'] == 'crash':
            sys.exit(2)
        send(dict(method='provider/text', params=dict(id=m['id'], text=42)))
        reply(m, dict(calls=[]))
"#,
    )
    .await;
    for input in ["malformed", "crash"] {
        r.agent.prompt(input, never_cancel()).await;
        let events = drain(&mut r.rx);
        assert_eq!(outcome(&events), Outcome::Failed);
        assert!(errors(&events).iter().any(|s| s.contains("mock")));
    }
    r.finish().await;
}

#[tokio::test]
async fn bad_registration_evicts_only_its_catalog_and_never_receives_messages() {
    let mut r = setup(
        "provider-stale",
        r#"
for m in messages():
    if m.get('method') == 'initialize':
        init(m, providers=[dict(name='mock', models=[dict(id='a'), dict(id='a')])])
"#,
    )
    .await;
    let path = r.dir.join("models.json");
    std::fs::write(
        &path,
        json!({
            "mock/mock":{"source":"extension:mock", "fetched_at":1,"context_tokens":100},
            "other/m":{"source":"api", "fetched_at":1}
        })
        .to_string(),
    )
    .unwrap();
    let slot = cache::Slot {
        path: path.clone(),
        key: "mock/mock".into(),
    };
    let known = Known::registered(r.host.clone(), slot.clone());
    assert_eq!(known.get().await.context_tokens, None);
    assert!(cache::get(&slot).is_none());
    assert!(cache::get(&cache::Slot {
        path,
        key: "other/m".into()
    })
    .is_some());
    r.agent.prompt("private", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut r.rx)), Outcome::Failed);
    assert!(!received(&r.dir, "mock")
        .iter()
        .any(|m| m["method"] == "provider/stream"));
    r.finish().await;
}

#[tokio::test]
async fn usage_triggers_a_quiet_summary_without_tools() {
    let mut r = setup(
        "provider-compact",
        r#"
for m in messages():
    if m.get('method') == 'initialize':
        init(m, providers=[dict(name='mock')])
    elif m.get('method') == 'provider/stream':
        p = m['params']
        text = 'reply' if p['tools'] else 'summary'
        send(dict(method='provider/text', params=dict(id=m['id'], text=text)))
        count = 900 if p['messages'][-1]['content'] == 'two' else 100
        reply(m, dict(calls=[], usage=dict(prompt_tokens=count, completion_tokens=10)))
"#,
    )
    .await;
    r.agent.enable_compaction(compaction::small_window());
    for prompt in ["one", "two", "three"] {
        r.agent.prompt(prompt, never_cancel()).await;
        let events = drain(&mut r.rx);
        assert_eq!(outcome(&events), Outcome::Done);
        assert!(!events
            .iter()
            .any(|e| matches!(e, Event::Text(t) if t == "summary")));
    }
    assert!(r.agent.msgs[1]
        .content
        .as_ref()
        .unwrap()
        .ends_with("summary"));
    r.finish().await;
}
