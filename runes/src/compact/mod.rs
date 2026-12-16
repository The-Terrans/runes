//! Compaction: when the conversation nears the model's context window, summarise the older
//! part and keep the newest messages word for word. See docs/0.4-COMPACTION_DESIGN.md.
//!
//! This module holds the pure parts: where to cut, what to ask the model, and what the
//! summary looks like. The agent runs the request and rewrites its history.

pub mod settings;
pub mod state;
pub mod window;

use crate::provider::{Msg, Role, Usage};

pub use settings::Settings;
pub use state::State;

/// The first line of the message that replaces the summarised part.
pub const SUMMARY_HEADER: &str =
    "[Summary of the earlier conversation, written by runes when it got too long]";

/// Tool results and tool arguments longer than this are cut in the summary request.
const CUT_CHARS: usize = 2_000;

const SUMMARY_PROMPT: &str = "You are summarising a coding session so another agent can \
continue it without the original messages. Write a summary that keeps:

- the user's goal and every request they made;
- decisions made, and why;
- files read or changed, with their paths;
- commands run and their results;
- errors still open;
- what was about to happen next.

If the conversation starts with an earlier summary, merge it into yours. Be specific: names, \
paths, numbers. Write only the summary, no preamble.";

/// The message the summary becomes.
pub fn summary_msg(summary: &str) -> Msg {
    Msg::user(format!("{SUMMARY_HEADER}\n\n{}", summary.trim()))
}

pub fn is_summary(m: &Msg) -> bool {
    m.role == Role::User
        && m.content
            .as_deref()
            .is_some_and(|c| c.starts_with(SUMMARY_HEADER))
}

/// Where the kept part starts in `msgs` (system prompt at 0), or `None` if there is
/// nothing older to summarise.
///
/// `usages` holds the provider's count for each assistant message, in order. A reply's
/// `prompt_tokens` is the size of everything before it, so `last - prompt_tokens` is the
/// size from that reply to the end. Walk back until that reaches `keep_tokens`. With too
/// few counts, keep the newest turn, from the last `user` message.
///
/// The cut always falls before a `user` or `assistant` message, never before a `tool`
/// message, so a tool call and its results stay together.
pub fn split(
    msgs: &[Msg],
    usages: &[Option<Usage>],
    last: Option<Usage>,
    keep_tokens: u64,
) -> Option<usize> {
    let replies = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::Assistant)
        .map(|(i, _)| i);
    let by_count = last.and_then(|last| {
        // Line counts up from the end: the newest reply pairs with the newest count.
        replies
            .rev()
            .zip(usages.iter().rev())
            .map_while(|(i, u)| u.map(|u| (i, u)))
            .find(|(_, u)| last.total().saturating_sub(u.prompt_tokens) >= keep_tokens)
            .map(|(i, _)| i)
    });
    let cut = by_count.or_else(|| {
        msgs.iter()
            .rposition(|m| m.role == Role::User)
            .filter(|&i| i > 0)
    })?;

    let older = msgs.get(1..cut)?;
    let only_a_summary = older.len() == 1 && is_summary(&older[0]);
    (!older.is_empty() && !only_a_summary).then_some(cut)
}

/// The request that asks the model for a summary of `older`. The older part goes in as
/// plain text, not as tool messages, so the request needs no tools and works with any
/// provider. Long tool results and arguments are cut.
pub fn summary_request(older: &[Msg], focus: Option<&str>) -> Vec<Msg> {
    let mut system = SUMMARY_PROMPT.to_string();
    if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
        system.push_str("\n\nThe user asked for this focus: ");
        system.push_str(focus);
    }
    let mut text = String::from("The conversation so far:\n");
    for m in older {
        text.push_str(&render(m));
    }
    text.push_str("\nWrite the summary now.");
    vec![Msg::system(system), Msg::user(text)]
}

fn render(m: &Msg) -> String {
    let body = m.content.as_deref().unwrap_or("").trim();
    let mut out = match m.role {
        Role::System => format!("\n[system]\n{body}\n"),
        Role::User => format!("\n[user]\n{body}\n"),
        Role::Assistant => format!("\n[assistant]\n{body}\n"),
        Role::Tool => format!("\n[tool result]\n{}\n", cut(body)),
    };
    for call in m.tool_calls.iter().flatten() {
        out.push_str(&format!(
            "[tool call: {} {}]\n",
            call.function.name,
            cut(&call.function.arguments)
        ));
    }
    out
}

fn cut(s: &str) -> String {
    let total = s.chars().count();
    if total <= CUT_CHARS {
        return s.to_string();
    }
    let head: String = s.chars().take(CUT_CHARS).collect();
    format!("{head}\n[… {} characters cut]", total - CUT_CHARS)
}

/// `812400` → `812k`, `1000000` → `1M`, `1500000` → `1.5M`.
pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        let m = format!("{:.1}", n as f64 / 1_000_000.0);
        format!("{}M", m.trim_end_matches(".0"))
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests;
