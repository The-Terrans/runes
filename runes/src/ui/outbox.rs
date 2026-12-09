//! The UI's queue and writer task. The server only appends, so a slow or frozen
//! UI never stalls the engine. Past 10 MB unwritten, the UI is cut off.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use runes_protocol::rpc;
use runes_protocol::ui::{method, Broadcast, Event};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

use crate::queue::{self, Queue};

const OPEN: u8 = 0;
/// Write what's queued, then stop.
const CLOSING: u8 = 1;
/// Overflowed or the pipe broke: nothing more is written.
const DEAD: u8 = 2;

pub struct Outbox {
    queue: Mutex<Queue>,
    wake: Notify,
    state: AtomicU8,
    dead: watch::Sender<bool>,
}

impl Outbox {
    /// Start the writer task on `w`.
    pub fn spawn<W>(mut w: W) -> (Arc<Outbox>, JoinHandle<()>)
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let out = Arc::new(Outbox {
            queue: Mutex::new(Queue::new(text_line)),
            wake: Notify::new(),
            state: AtomicU8::new(OPEN),
            dead: watch::channel(false).0,
        });
        let o = out.clone();
        let task = tokio::spawn(async move {
            loop {
                if o.state.load(Ordering::SeqCst) == DEAD {
                    break;
                }
                let next = o.queue.lock().unwrap().pop();
                match next {
                    Some(line) => {
                        if w.write_all(line.as_bytes()).await.is_err() {
                            o.die();
                            break;
                        }
                        o.queue.lock().unwrap().written();
                    }
                    None => {
                        // Batch: flush once the queue is empty, not per message.
                        if w.flush().await.is_err() {
                            o.die();
                            break;
                        }
                        if o.state.load(Ordering::SeqCst) != OPEN {
                            break;
                        }
                        o.wake.notified().await;
                    }
                }
            }
        });
        (out, task)
    }

    fn push(&self, f: impl FnOnce(&mut Queue)) {
        if self.state.load(Ordering::SeqCst) != OPEN {
            return;
        }
        let over = {
            let mut q = self.queue.lock().unwrap();
            f(&mut q);
            q.bytes() > queue::LIMIT
        };
        if over {
            self.die();
        } else {
            self.wake.notify_one();
        }
    }

    pub fn event(&self, ts: u64, event: Event) {
        match event {
            Event::Text { text } => self.push(|q| q.push_text(ts, &text)),
            event => self.line(rpc::notification(method::EVENT, Broadcast { ts, event })),
        }
    }

    pub fn line(&self, line: String) {
        self.push(|q| q.push_line(line));
    }

    /// Resolves once the UI is cut off: it stopped reading, or its pipe broke.
    pub async fn dead(&self) {
        let mut rx = self.dead.subscribe();
        let _ = rx.wait_for(|d| *d).await;
    }

    /// Write what's queued, then let the writer stop.
    pub fn close(&self) {
        let _ = self
            .state
            .compare_exchange(OPEN, CLOSING, Ordering::SeqCst, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn die(&self) {
        self.state.store(DEAD, Ordering::SeqCst);
        self.queue.lock().unwrap().clear();
        self.dead.send_replace(true);
        self.wake.notify_one();
    }
}

fn text_line(ts: u64, text: &str) -> String {
    rpc::notification(
        method::EVENT,
        Broadcast {
            ts,
            event: Event::Text { text: text.into() },
        },
    )
}
