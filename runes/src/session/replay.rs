//! Rebuild a session from its log: messages, the provider's counts, compactions, and saved
//! context windows.

use runes_protocol::ui::ThinkingText;
use serde_json::Value;

use crate::agent::{close_dangling_tool_calls, rebase_thinking_after_compaction};
use crate::compact;
use crate::provider::{Msg, Role, ThinkingLevel, Usage};

/// What a log holds, as of its last line.
#[derive(Default, Debug)]
pub struct History {
    /// The meta line's model: `provider/model`, or a bare name from before 0.5.
    pub model: Option<String>,
    /// Last thinking level chosen via `/thinking`.
    pub thinking: Option<ThinkingLevel>,
    pub msgs: Vec<Msg>,
    /// UI-only streamed thinking blocks positioned against `msgs` (excluding system).
    pub thinking_text: Vec<ThinkingText>,
    /// Extension names and system text in the order last sent, independent of config.
    pub sections: Vec<(String, String)>,
    /// The provider's count for each assistant message in `msgs`, in order.
    pub usages: Vec<Option<Usage>>,
    /// The newest count. `None` before any, or right after a compaction.
    pub last_usage: Option<Usage>,
    /// `(provider, model, context_tokens)` for every `context_window` line, oldest first.
    pub windows: Vec<(String, String, u64)>,
}

impl History {
    /// The newest saved window for this provider and model.
    pub fn window(&self, provider: &str, model: &str) -> Option<u64> {
        self.windows
            .iter()
            .rev()
            .find(|(p, m, _)| p == provider && m == model)
            .map(|(_, _, n)| *n)
    }
}

/// Read a log line by line. Lines that don't parse are skipped, as before.
pub fn parse(raw: &str) -> History {
    let mut h = History::default();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("meta" | "model") => {
                if let Some(m) = v["model"].as_str().filter(|s| !s.is_empty()) {
                    h.model = Some(m.to_string());
                }
            }
            Some("thinking") => {
                if let Some(level) = v["thinking"].as_str().and_then(ThinkingLevel::parse) {
                    h.thinking = Some(level);
                }
            }
            Some("thinking_text") => {
                if let Some(text) = v["text"].as_str().filter(|s| !s.is_empty()) {
                    let before = h.msgs.iter().filter(|m| m.role != Role::System).count();
                    h.thinking_text.push(ThinkingText {
                        before,
                        text: text.to_string(),
                    });
                }
            }
            Some("message") => message(&mut h, &v),
            Some("system_section") => {
                if let (Some(name), Some(text)) = (v["from"].as_str(), v["text"].as_str()) {
                    super::set_section(&mut h.sections, name, text);
                }
            }
            Some("clear") => {
                h.msgs.clear();
                h.thinking_text.clear();
                h.sections.clear();
                h.usages.clear();
                h.last_usage = None;
            }
            Some("compaction") => compaction(&mut h, &v),
            Some("context_window") => window(&mut h, &v),
            _ => {}
        }
    }
    h
}

fn message(h: &mut History, v: &Value) {
    let Ok(m) = serde_json::from_value::<Msg>(v["message"].clone()) else {
        return;
    };
    if m.role == Role::Assistant {
        let usage = serde_json::from_value::<Usage>(v["usage"].clone()).ok();
        h.usages.push(usage);
        if usage.is_some() {
            h.last_usage = usage;
        }
    }
    h.msgs.push(m);
}

/// Replace the messages so far with the summary plus the last `kept` of them. The agent
/// counted `kept` after repairing unfinished tool calls, so repair first, the same way.
fn compaction(h: &mut History, v: &Value) {
    let (Some(summary), Some(kept)) = (v["summary"].as_str(), v["kept"].as_u64()) else {
        return;
    };
    close_dangling_tool_calls(&mut h.msgs, &mut h.thinking_text);
    let kept = (kept as usize).min(h.msgs.len());
    let split_at = h.msgs.len() - kept;
    let dropped = h.msgs[..split_at]
        .iter()
        .filter(|m| m.role != Role::System)
        .count();
    let tail = h.msgs.split_off(split_at);
    let replies = tail.iter().filter(|m| m.role == Role::Assistant).count();
    h.usages = h.usages.split_off(h.usages.len().saturating_sub(replies));
    rebase_thinking_after_compaction(&mut h.thinking_text, dropped);
    h.msgs = vec![compact::summary_msg(summary)];
    h.msgs.extend(tail);
    h.last_usage = None;
}

fn window(h: &mut History, v: &Value) {
    let (Some(p), Some(m), Some(n)) = (
        v["provider"].as_str(),
        v["model"].as_str(),
        v["context_tokens"].as_u64(),
    ) else {
        return;
    };
    h.windows.push((p.into(), m.into(), n));
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn lines(vs: &[Value]) -> String {
        vs.iter().map(|v| format!("{v}\n")).collect()
    }

    fn msg(role: &str, text: &str) -> Value {
        json!({"type": "message", "message": {"role": role, "content": text}})
    }

    fn reply(text: &str, prompt: u64) -> Value {
        json!({"type": "message", "message": {"role": "assistant", "content": text},
               "usage": {"prompt_tokens": prompt, "completion_tokens": 10}})
    }

    fn texts(h: &History) -> Vec<String> {
        h.msgs
            .iter()
            .map(|m| m.content.clone().unwrap_or_default())
            .collect()
    }

    #[test]
    fn counts_are_read_per_reply_and_the_newest_is_last() {
        let h = parse(&lines(&[
            json!({"type": "meta", "model": "m"}),
            msg("user", "a"),
            reply("b", 100),
            msg("user", "c"),
            msg("assistant", "d"),
        ]));
        assert_eq!(texts(&h), ["a", "b", "c", "d"]);
        assert_eq!(h.usages.len(), 2);
        assert_eq!(h.usages[0].unwrap().prompt_tokens, 100);
        assert_eq!(h.usages[1], None);
        assert_eq!(
            h.last_usage.unwrap().prompt_tokens,
            100,
            "a message without a count (cut off by the user) keeps the newest count"
        );
    }

    #[test]
    fn the_meta_model_and_each_reply_writer_are_read_back() {
        let h = parse(&lines(&[
            json!({"type": "meta", "model": "gemini/gemini-3-pro"}),
            msg("user", "a"),
            json!({"type": "message", "message": {
                "role": "assistant", "content": "b",
                "provider": "gemini", "model": "gemini-3-pro",
                "extra": {"thoughtSignature": "s1"},
                "tool_calls": [{"id": "c", "type": "function",
                                "function": {"name": "read", "arguments": "{}"},
                                "extra": {"thoughtSignature": "s2"}}]
            }}),
        ]));
        assert_eq!(h.model.as_deref(), Some("gemini/gemini-3-pro"));
        let written = &h.msgs[1];
        assert_eq!(written.provider.as_deref(), Some("gemini"));
        assert_eq!(written.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(written.extra, Some(json!({"thoughtSignature": "s1"})));
        let call = &written.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.extra, Some(json!({"thoughtSignature": "s2"})));

        // A 0.4 log: bare model, replies without a writer.
        let old = parse(&lines(&[
            json!({"type": "meta", "model": "gpt-4o-mini"}),
            reply("x", 1),
        ]));
        assert_eq!(old.model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(old.msgs[0].provider, None);
    }

    #[test]
    fn one_and_two_compactions_replay_to_summary_plus_kept() {
        let first = [
            msg("user", "a"),
            reply("b", 100),
            msg("user", "c"),
            reply("d", 200),
            json!({"type": "compaction", "summary": "S1", "kept": 2, "before_tokens": 210}),
        ];
        let h = parse(&lines(&first));
        assert_eq!(texts(&h)[1..], ["c", "d"]);
        assert!(compact::is_summary(&h.msgs[0]));
        assert!(h.msgs[0].content.as_deref().unwrap().ends_with("S1"));
        assert_eq!(h.usages.len(), 1);
        assert_eq!(h.usages[0].unwrap().prompt_tokens, 200);
        assert_eq!(h.last_usage, None, "unknown until the next reply");

        let mut second = first.to_vec();
        second.extend([
            msg("user", "e"),
            reply("f", 50),
            json!({"type": "compaction", "summary": "S2", "kept": 2}),
            msg("user", "g"),
            reply("h", 70),
        ]);
        let h = parse(&lines(&second));
        assert_eq!(texts(&h)[1..], ["e", "f", "g", "h"]);
        assert!(h.msgs[0].content.as_deref().unwrap().ends_with("S2"));
        assert_eq!(h.usages.len(), 2);
        assert_eq!(h.last_usage.unwrap().prompt_tokens, 70);
    }

    #[test]
    fn kept_counts_repaired_tool_results_like_the_agent_did() {
        // The run crashed mid-tool; the next run repaired c1 in memory, then compacted
        // keeping 4 messages: the tool call, its repaired result, "next", and "ok".
        let h = parse(&lines(&[
            msg("user", "a"),
            json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
            ]}}),
            msg("user", "next"),
            reply("ok", 10),
            json!({"type": "compaction", "summary": "S", "kept": 4}),
        ]));
        assert_eq!(h.msgs.len(), 5);
        assert_eq!(h.msgs[1].role, Role::Assistant);
        assert_eq!(h.msgs[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(texts(&h)[3..], ["next", "ok"]);
    }

    #[test]
    fn the_newest_window_for_the_same_provider_and_model_wins() {
        let h = parse(&lines(&[
            json!({"type": "context_window", "provider": "openai", "model": "m", "context_tokens": 100}),
            json!({"type": "context_window", "provider": "openai", "model": "other", "context_tokens": 5}),
            json!({"type": "context_window", "provider": "openai", "model": "m", "context_tokens": 200}),
        ]));
        assert_eq!(h.window("openai", "m"), Some(200));
        assert_eq!(h.window("openai", "nope"), None);
    }

    #[test]
    fn model_events_update_the_resumed_model_and_survive_clear() {
        let h = parse(&lines(&[
            json!({"type": "meta", "model": "openai/gpt-4o-mini"}),
            msg("user", "hi"),
            json!({"type": "model", "model": "openrouter/openrouter/free"}),
            json!({"type": "clear"}),
            json!({"type": "model", "model": ""}),
        ]));
        assert_eq!(h.model.as_deref(), Some("openrouter/openrouter/free"));
        assert!(h.msgs.is_empty());
    }

    #[test]
    fn thinking_text_replays_at_exact_boundaries_and_clears() {
        let h = parse(&lines(&[
            msg("user", "u1"),
            json!({"type": "thinking_text", "text": ""}),
            json!({"type": "thinking_text", "text": "t1a"}),
            json!({"type": "thinking_text", "text": "t1b"}),
            reply("a1", 50),
            msg("user", "u2"),
            json!({"type": "thinking_text", "text": "trailing"}),
        ]));
        assert_eq!(texts(&h), ["u1", "a1", "u2"]);
        assert_eq!(
            h.thinking_text,
            [
                ThinkingText {
                    before: 1,
                    text: "t1a".into(),
                },
                ThinkingText {
                    before: 1,
                    text: "t1b".into(),
                },
                ThinkingText {
                    before: 3,
                    text: "trailing".into(),
                },
            ]
        );

        let cleared = parse(&lines(&[
            msg("user", "u1"),
            json!({"type": "thinking_text", "text": "old"}),
            reply("a1", 50),
            json!({"type": "clear"}),
            msg("user", "u2"),
            json!({"type": "thinking_text", "text": "fresh"}),
        ]));
        assert_eq!(texts(&cleared), ["u2"]);
        assert_eq!(
            cleared.thinking_text,
            [ThinkingText {
                before: 1,
                text: "fresh".into(),
            }]
        );
    }

    #[test]
    fn compaction_rebases_kept_thinking_text_and_drops_summarised() {
        let h = parse(&lines(&[
            msg("user", "u1"),
            json!({"type": "thinking_text", "text": "dropped"}),
            reply("a1", 100),
            msg("user", "u2"),
            json!({"type": "thinking_text", "text": "kept-before-a2"}),
            reply("a2", 200),
            json!({"type": "thinking_text", "text": "trailing"}),
            json!({"type": "compaction", "summary": "S1", "kept": 2}),
        ]));
        // Summary at 0, kept [u2, a2] at 1..=2.
        assert_eq!(texts(&h)[1..], ["u2", "a2"]);
        assert_eq!(
            h.thinking_text,
            [
                ThinkingText {
                    before: 2,
                    text: "kept-before-a2".into(),
                },
                ThinkingText {
                    before: 3,
                    text: "trailing".into(),
                },
            ]
        );

        // Dangling tool call repair before compaction shifts later thinking indices.
        let repaired = parse(&lines(&[
            msg("user", "a"),
            json!({"type": "thinking_text", "text": "t1"}),
            json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
            ]}}),
            msg("user", "next"),
            json!({"type": "thinking_text", "text": "t2"}),
            reply("ok", 10),
            json!({"type": "compaction", "summary": "S", "kept": 4}),
        ]));
        // [summary, assistant(c1), tool(c1), user(next), assistant(ok)]
        assert_eq!(repaired.msgs.len(), 5);
        assert_eq!(
            repaired.thinking_text,
            [
                ThinkingText {
                    before: 1,
                    text: "t1".into(),
                },
                ThinkingText {
                    before: 4,
                    text: "t2".into(),
                },
            ]
        );
    }
}
