//! Per-session pending steering and follow-up messages.
//!
//! Lives on the engine so disconnecting a UI does not lose queued messages.
//! Steering messages are drained between provider calls during a turn;
//! follow-ups are popped one at a time after a turn finishes cleanly.

use std::fmt;

use runes_protocol::ui::{QueueKind, QueuedMessage};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    EmptyText,
    NotFound(u64),
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueueError::EmptyText => f.write_str("queued message text cannot be empty"),
            QueueError::NotFound(id) => write!(f, "queued message {id} not found"),
        }
    }
}

#[derive(Debug)]
pub struct PendingQueue {
    next_id: u64,
    messages: Vec<QueuedMessage>,
}

impl Default for PendingQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingQueue {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            messages: Vec::new(),
        }
    }

    pub fn add(&mut self, kind: QueueKind, text: String) -> Result<QueuedMessage, QueueError> {
        if text.trim().is_empty() {
            return Err(QueueError::EmptyText);
        }
        let msg = QueuedMessage {
            id: self.next_id,
            kind,
            text,
        };
        self.next_id += 1;
        self.messages.push(msg.clone());
        Ok(msg)
    }

    pub fn edit(&mut self, id: u64, text: String) -> Result<(), QueueError> {
        if text.trim().is_empty() {
            return Err(QueueError::EmptyText);
        }
        let Some(msg) = self.messages.iter_mut().find(|m| m.id == id) else {
            return Err(QueueError::NotFound(id));
        };
        msg.text = text;
        Ok(())
    }

    pub fn remove(&mut self, id: u64) -> Result<(), QueueError> {
        let Some(pos) = self.messages.iter().position(|m| m.id == id) else {
            return Err(QueueError::NotFound(id));
        };
        self.messages.remove(pos);
        Ok(())
    }

    pub fn snapshot(&self) -> Vec<QueuedMessage> {
        self.messages.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Take all pending steering messages in FIFO order, leaving follow-ups untouched.
    pub fn drain_steers(&mut self) -> Vec<QueuedMessage> {
        let mut steers = Vec::new();
        let mut rest = Vec::with_capacity(self.messages.len());
        for msg in self.messages.drain(..) {
            if msg.kind == QueueKind::Steer {
                steers.push(msg);
            } else {
                rest.push(msg);
            }
        }
        self.messages = rest;
        steers
    }

    /// Take the next message to run as a new turn after a turn finishes.
    /// Any late steering message goes first, otherwise the oldest follow-up.
    pub fn pop_next_after_turn(&mut self) -> Option<QueuedMessage> {
        if let Some(pos) = self
            .messages
            .iter()
            .position(|m| m.kind == QueueKind::Steer)
        {
            return Some(self.messages.remove(pos));
        }
        if let Some(pos) = self
            .messages
            .iter()
            .position(|m| m.kind == QueueKind::FollowUp)
        {
            return Some(self.messages.remove(pos));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_monotonic_and_edit_remove_preserve_order() {
        let mut q = PendingQueue::new();
        let m1 = q.add(QueueKind::FollowUp, "first".into()).unwrap();
        let m2 = q.add(QueueKind::Steer, "second".into()).unwrap();
        let m3 = q.add(QueueKind::FollowUp, "third".into()).unwrap();
        assert_eq!((m1.id, m2.id, m3.id), (1, 2, 3));

        q.edit(2, "second edited".into()).unwrap();
        assert_eq!(q.snapshot()[1].text, "second edited");
        assert_eq!(q.snapshot()[1].kind, QueueKind::Steer);

        q.remove(1).unwrap();
        let m4 = q.add(QueueKind::FollowUp, "fourth".into()).unwrap();
        assert_eq!(m4.id, 4);
        assert_eq!(
            q.snapshot().iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
    }

    #[test]
    fn rejects_empty_text_and_unknown_ids() {
        let mut q = PendingQueue::new();
        assert_eq!(
            q.add(QueueKind::Steer, "   ".into()),
            Err(QueueError::EmptyText)
        );
        assert_eq!(q.edit(99, "ok".into()), Err(QueueError::NotFound(99)));
        assert_eq!(q.remove(99), Err(QueueError::NotFound(99)));

        let m = q.add(QueueKind::FollowUp, "keep".into()).unwrap();
        assert_eq!(q.edit(m.id, "".into()), Err(QueueError::EmptyText));
        assert_eq!(q.snapshot()[0].text, "keep");
    }

    #[test]
    fn drain_steers_leaves_follow_ups_and_pop_next_runs_fifo() {
        let mut q = PendingQueue::new();
        q.add(QueueKind::FollowUp, "f1".into()).unwrap();
        q.add(QueueKind::Steer, "s1".into()).unwrap();
        q.add(QueueKind::FollowUp, "f2".into()).unwrap();
        q.add(QueueKind::Steer, "s2".into()).unwrap();

        let steers = q.drain_steers();
        assert_eq!(
            steers.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            vec!["s1", "s2"]
        );
        assert_eq!(
            q.snapshot()
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            vec!["f1", "f2"]
        );

        assert_eq!(q.pop_next_after_turn().unwrap().text, "f1");
        assert_eq!(q.pop_next_after_turn().unwrap().text, "f2");
        assert!(q.pop_next_after_turn().is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn late_steer_goes_before_follow_up_at_turn_end() {
        let mut q = PendingQueue::new();
        q.add(QueueKind::FollowUp, "f1".into()).unwrap();
        q.add(QueueKind::Steer, "late steer".into()).unwrap();

        assert_eq!(q.pop_next_after_turn().unwrap().text, "late steer");
        assert_eq!(q.pop_next_after_turn().unwrap().text, "f1");
    }
}
