//! Outgoing messages for one extension or UI, waiting for its writer task.
//!
//! The engine only appends here, so a slow reader never stalls it. Consecutive
//! text pieces become one message; nothing else is merged or dropped.

/// Past this much unwritten output, the reader has stopped reading. Cut it off.
pub const LIMIT: usize = 10 * 1024 * 1024;

use std::collections::VecDeque;

enum Item {
    /// Streamed reply text. Keeps the `ts` of its first piece.
    Text { ts: u64, text: String },
    /// Any other message, already serialized.
    Line(String),
}

pub struct Queue {
    items: VecDeque<Item>,
    bytes: usize,
    /// Size of the message the writer took but hasn't finished writing.
    in_flight: usize,
    /// Serializes merged text as one line, without the newline.
    text_line: fn(u64, &str) -> String,
}

impl Queue {
    pub fn new(text_line: fn(u64, &str) -> String) -> Self {
        Self {
            items: VecDeque::new(),
            bytes: 0,
            in_flight: 0,
            text_line,
        }
    }

    pub fn push_text(&mut self, ts: u64, text: &str) {
        self.bytes += text.len();
        if let Some(Item::Text { text: last, .. }) = self.items.back_mut() {
            last.push_str(text);
            return;
        }
        self.items.push_back(Item::Text {
            ts,
            text: text.to_string(),
        });
    }

    pub fn push_line(&mut self, line: String) {
        self.bytes += line.len();
        self.items.push_back(Item::Line(line));
    }

    /// The next message as one newline-terminated line. It still counts toward
    /// `bytes` until the writer calls `written`.
    pub fn pop(&mut self) -> Option<String> {
        let (size, mut line) = match self.items.pop_front()? {
            Item::Text { ts, text } => (text.len(), (self.text_line)(ts, &text)),
            Item::Line(l) => (l.len(), l),
        };
        self.bytes -= size;
        self.in_flight = size;
        line.push('\n');
        Some(line)
    }

    /// The writer finished writing what `pop` returned.
    pub fn written(&mut self) {
        self.in_flight = 0;
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Roughly how much is not yet written: payload bytes, before JSON escaping.
    pub fn bytes(&self) -> usize {
        self.bytes + self.in_flight
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
        self.in_flight = 0;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn text_line(ts: u64, text: &str) -> String {
        json!({"text": text, "ts": ts}).to_string()
    }

    fn data(line: &str) -> Value {
        serde_json::from_str(line.trim_end()).unwrap()
    }

    #[test]
    fn consecutive_text_merges_and_keeps_the_first_ts() {
        let mut q = Queue::new(text_line);
        q.push_text(1, "Hel");
        q.push_text(2, "lo");
        q.push_text(3, " world");
        assert_eq!(q.bytes(), 11);

        let d = data(&q.pop().unwrap());
        assert_eq!(d["text"], "Hello world");
        assert_eq!(d["ts"], 1);
        assert!(q.pop().is_none());
        q.written();
        assert_eq!(q.bytes(), 0);
    }

    #[test]
    fn a_message_counts_until_written() {
        let mut q = Queue::new(text_line);
        q.push_line("abcd".into());
        q.pop().unwrap();
        assert_eq!(q.bytes(), 4, "the writer may be stuck on it");
        q.push_text(1, "xy");
        assert_eq!(q.bytes(), 6);
        q.written();
        assert_eq!(q.bytes(), 2);
    }

    #[test]
    fn other_messages_keep_their_order_and_split_text() {
        let mut q = Queue::new(text_line);
        q.push_text(1, "a");
        q.push_line(r#"{"tool":1}"#.into());
        q.push_text(2, "b");
        q.push_text(3, "c");
        q.push_line(r#"{"tool":2}"#.into());

        assert_eq!(data(&q.pop().unwrap())["text"], "a");
        assert_eq!(q.pop().unwrap(), "{\"tool\":1}\n");
        assert_eq!(data(&q.pop().unwrap())["text"], "bc");
        assert_eq!(q.pop().unwrap(), "{\"tool\":2}\n");
        assert!(q.pop().is_none());
    }

    #[test]
    fn lines_are_never_merged() {
        let mut q = Queue::new(text_line);
        q.push_line("x".into());
        q.push_line("x".into());
        assert_eq!(q.pop().unwrap(), "x\n");
        assert_eq!(q.pop().unwrap(), "x\n");
    }
}
