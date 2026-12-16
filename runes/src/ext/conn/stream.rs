//! A provider's notifications and final result share one FIFO per request. Never spawn
//! a task per fragment: it could run after the terminal reply or after cancellation.

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::{Ext, Fail, Forget};

pub(super) enum Pending {
    Single(oneshot::Sender<Result<Value, String>>),
    Stream(mpsc::Sender<Frame>),
}

pub(super) enum Frame {
    Notification(String, Value),
    Reply(Result<Value, String>),
}

impl Pending {
    pub(super) fn finish(self, result: Result<Value, String>) {
        match self {
            Self::Single(tx) => {
                let _ = tx.send(result);
            }
            Self::Stream(tx) => {
                // On overflow the receiver sees a closed channel, never a partial success.
                let _ = tx.try_send(Frame::Reply(result));
            }
        }
    }
}

impl Ext {
    pub(super) fn stream_event(&self, method: &str, params: Value, notification: bool) {
        let Some(id) = params.get("id").and_then(Value::as_u64) else {
            self.fail_malformed_stream();
            return;
        };
        let mut pending = self.pending.lock().unwrap();
        let Some(Pending::Stream(tx)) = pending.get(&id) else {
            return; // Late or unrelated.
        };
        let frame = if notification {
            Frame::Notification(method.into(), params)
        } else {
            Frame::Reply(Err("expected a provider notification".into()))
        };
        if tx.try_send(frame).is_err() {
            pending.remove(&id);
            drop(pending);
            self.notify("cancel", json!({"id": id}));
        }
    }

    pub(super) fn fail_malformed_stream(&self) -> bool {
        let pending = self.pending.lock().unwrap();
        let mut found = false;
        for request in pending.values() {
            if let Pending::Stream(tx) = request {
                found = true;
                if tx
                    .try_send(Frame::Reply(Err("malformed provider frame".into())))
                    .is_err()
                {
                    drop(pending);
                    self.disable("provider stream overflow");
                    return true;
                }
            }
        }
        found
    }

    /// Only a validated update resets the idle deadline. Dropping this future cancels work.
    pub(crate) async fn stream(
        &self,
        method: &str,
        params: Value,
        idle: Duration,
        mut update: impl FnMut(&str, Value) -> Result<(), Fail> + Send,
    ) -> Result<Value, Fail> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, mut rx) = mpsc::channel(1024);
        {
            let mut pending = self.pending.lock().unwrap();
            if !self.running() {
                return Err(Fail::Gone);
            }
            pending.insert(id, Pending::Stream(tx));
        }
        let _forget = Forget {
            ext: self,
            id,
            cancel: true,
        };
        self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}));
        loop {
            match tokio::time::timeout(idle, rx.recv()).await {
                Ok(Some(Frame::Notification(method, params))) => update(&method, params)?,
                Ok(Some(Frame::Reply(result))) => return result.map_err(Fail::Error),
                Ok(None) => return Err(Fail::Gone),
                Err(_) => return Err(Fail::Timeout),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ExtConfig;

    #[tokio::test]
    async fn unrelated_updates_do_not_prevent_idle_cancel() {
        let cfg: ExtConfig = serde_json::from_value(json!({
            "name": "mock", "command": ["python3", "-u", "-c", r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m['method'] == 'provider/stream':
        for _ in range(3):
            print(json.dumps(dict(jsonrpc='2.0',method='provider/progress',params=dict(id=m['id']+1))))
    if m['method'] == 'cancel':
        print(json.dumps(dict(jsonrpc='2.0',method='cancel_received',params=m['params'])))
"#]})).unwrap();
        let (ext, io) = Ext::spawn(&cfg, std::path::Path::new("."), None, Box::new(|_| {}));
        let (stdin, stdout) = io.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        ext.spawn_writer(stdin);
        ext.spawn_reader(stdout, move |_, method, params| {
            let _ = tx.send((method, params));
        });
        let result = ext
            .stream(
                "provider/stream",
                json!({}),
                Duration::from_millis(100),
                |_, _| panic!("unrelated updates must not reach this stream"),
            )
            .await;
        assert!(matches!(result, Err(Fail::Timeout)));
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap();
        assert_eq!(event, Some(("cancel_received".into(), json!({"id":0}))));
        ext.stop(Duration::from_secs(1)).await;
    }
}
