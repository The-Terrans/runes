use super::*;
use crate::provider::{Function, ToolCall};

fn usage(prompt: u64) -> Option<Usage> {
    Some(Usage {
        prompt_tokens: prompt,
        completion_tokens: 0,
    })
}

fn reply(text: &str) -> Msg {
    Msg::text(Role::Assistant, text)
}

fn call(id: &str) -> Msg {
    Msg {
        role: Role::Assistant,
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: "bash".into(),
                arguments: "{}".into(),
            },
        }]),
        tool_call_id: None,
    }
}

/// system, then 3 turns of user + reply; reply k saw `100 * k` tokens before it.
fn three_turns() -> (Vec<Msg>, Vec<Option<Usage>>) {
    let msgs = vec![
        Msg::system("sys"),
        Msg::user("u1"),
        reply("a1"),
        Msg::user("u2"),
        reply("a2"),
        Msg::user("u3"),
        reply("a3"),
    ];
    (msgs, vec![usage(100), usage(200), usage(300)])
}

#[test]
fn split_keeps_about_keep_tokens_measured_by_counts() {
    let (msgs, usages) = three_turns();
    // last total 310: a3 starts 10 from the end, a2 110, a1 210.
    assert_eq!(
        split(&msgs, &usages, usage(310), 100),
        Some(4),
        "cut before a2"
    );
    assert_eq!(
        split(&msgs, &usages, usage(310), 5),
        Some(6),
        "cut before a3"
    );
    assert_eq!(
        split(&msgs, &usages, usage(310), 205),
        Some(2),
        "cut before a1"
    );
    assert_eq!(
        split(&msgs, &usages, usage(310), 500),
        Some(5),
        "all of it is newer than keep_tokens: keep the newest turn"
    );
}

#[test]
fn split_falls_back_to_the_newest_turn_without_counts() {
    let (msgs, _) = three_turns();
    assert_eq!(split(&msgs, &[], None, 100), Some(5), "cut before u3");
    assert_eq!(split(&msgs, &[None, None, None], usage(310), 100), Some(5));
}

#[test]
fn split_never_cuts_before_a_tool_result() {
    let msgs = vec![
        Msg::system("sys"),
        Msg::user("u1"),
        call("c1"),
        Msg::tool("c1", "out"),
        call("c2"),
        Msg::tool("c2", "out"),
        reply("done"),
    ];
    let usages = [usage(100), usage(200), usage(300)];
    for keep in [1, 50, 150, 250] {
        if let Some(cut) = split(&msgs, &usages, usage(310), keep) {
            assert_ne!(msgs[cut].role, Role::Tool, "keep {keep} cut at {cut}");
        }
    }
}

#[test]
fn split_skips_when_only_a_summary_is_older() {
    // Right after a compaction that kept only a reply.
    let msgs = vec![Msg::system("sys"), summary_msg("S"), reply("a")];
    assert_eq!(split(&msgs, &[usage(100)], usage(110), 1), None);
    assert_eq!(split(&msgs, &[], None, 1), None);
    // An older summary plus a newer message is worth summarising again.
    let msgs = vec![
        Msg::system("sys"),
        summary_msg("S"),
        Msg::user("u"),
        reply("a"),
    ];
    assert_eq!(split(&msgs, &[usage(100)], usage(110), 1), Some(3));
}

#[test]
fn summary_request_is_plain_text_with_long_tool_output_cut() {
    let long = "x".repeat(CUT_CHARS + 500);
    let older = [Msg::user("fix it"), call("c1"), Msg::tool("c1", long)];
    let req = summary_request(&older, Some("keep the migration plan"));
    assert_eq!(req.len(), 2);
    assert_eq!(req[0].role, Role::System);
    assert!(req[0]
        .content
        .as_deref()
        .unwrap()
        .ends_with("keep the migration plan"));
    let text = req[1].content.as_deref().unwrap();
    assert!(text.contains("[user]\nfix it"));
    assert!(text.contains("[tool call: bash {}]"));
    assert!(text.contains("[… 500 characters cut]"));
    assert!(req
        .iter()
        .all(|m| m.tool_calls.is_none() && m.role != Role::Tool));
}

#[test]
fn tokens_read_like_people_say_them() {
    assert_eq!(fmt_tokens(812_400), "812k");
    assert_eq!(fmt_tokens(1_000_000), "1M");
    assert_eq!(fmt_tokens(1_500_000), "1.5M");
    assert_eq!(fmt_tokens(950), "950");
}
