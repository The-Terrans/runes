//! The connection to runes: JSON-RPC lines over the socket in `RUNES_SOCKET`.
//! Reading and writing run in their own tasks, so the screen never waits on the socket.

use runes_protocol::rpc::{self, code, Message};
use runes_protocol::ui::{method, Broadcast, ConfirmParams, LoginUrl, NotifyParams, SelectParams};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::tui::app::{Answer, Question};

/// Something runes said.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    Event(Broadcast),
    /// `ui/confirm` or `ui/select`; answer with `Client::answer`.
    Question {
        id: u64,
        from: String,
        question: Question,
    },
    Notify(NotifyParams),
    LoginUrl {
        id: u64,
        provider: String,
        url: String,
    },
    /// The reply to one of our requests.
    Reply {
        id: u64,
        result: Result<Value, String>,
    },
}

pub struct Client {
    out: mpsc::UnboundedSender<String>,
    next_id: u64,
}

impl Client {
    /// Start the reader and writer tasks. The receiver closes when runes hangs up.
    pub fn start(stream: UnixStream) -> (Client, mpsc::UnboundedReceiver<Incoming>) {
        let (reader, mut writer) = stream.into_split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if writer
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let (tx, rx) = mpsc::unbounded_channel();
        let replies = out.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                match classify(&line) {
                    Ok(Some(msg)) => {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    // runes asked something we don't know: say so, so it doesn't wait.
                    Err((Some(id), why)) => {
                        let _ = replies.send(rpc::error(id, code::METHOD_NOT_FOUND, &why));
                    }
                    Err((None, _)) => {} // nothing useful to do with a bad line
                }
            }
        });
        (Client { out, next_id: 1 }, rx)
    }

    /// Send a request; returns its id, which comes back in `Incoming::Reply`.
    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.out.send(rpc::request(id, method, params));
        id
    }

    pub fn answer(&self, id: u64, answer: Answer) {
        let result = match answer {
            Answer::Confirm(ok) => serde_json::json!({ "ok": ok }),
            Answer::Select(choice) => serde_json::json!({ "choice": choice }),
        };
        let _ = self.out.send(rpc::ok(id.into(), result));
    }
}

type Refusal = (Option<Value>, String);

/// Sort one line from runes. `Ok(None)` is something to ignore.
fn classify(line: &str) -> Result<Option<Incoming>, Refusal> {
    let msg = Message::parse(line).map_err(|e| (None, e))?;
    Ok(Some(match msg {
        Message::Notification { method, params } if method == method::EVENT => {
            match serde_json::from_value(params) {
                Ok(b) => Incoming::Event(b),
                // An event type from a newer runes: skip it.
                Err(_) => return Ok(None),
            }
        }
        Message::Notification { method, params } if method == method::LOGIN_URL => {
            let Ok(link) = serde_json::from_value::<LoginUrl>(params) else {
                return Ok(None);
            };
            let Some(id) = link.id.as_u64() else {
                return Ok(None);
            };
            Incoming::LoginUrl {
                id,
                provider: link.provider,
                url: link.url,
            }
        }
        Message::Notification { method, params } if method == method::NOTIFY => {
            match serde_json::from_value(params) {
                Ok(n) => Incoming::Notify(n),
                Err(_) => return Ok(None),
            }
        }
        Message::Notification { .. } => return Ok(None),
        Message::Request { id, method, params } => {
            let bad = |e: serde_json::Error| (Some(id.clone()), format!("invalid params: {e}"));
            let Some(n) = id.as_u64() else {
                return Err((Some(id), "expected a numeric id".into()));
            };
            match method.as_str() {
                method::CONFIRM => {
                    let p: ConfirmParams = serde_json::from_value(params).map_err(bad)?;
                    Incoming::Question {
                        id: n,
                        from: p.from,
                        question: Question::Confirm { text: p.text },
                    }
                }
                method::SELECT => {
                    let p: SelectParams = serde_json::from_value(params).map_err(bad)?;
                    Incoming::Question {
                        id: n,
                        from: p.from,
                        question: Question::Select {
                            title: p.title,
                            options: p.options,
                        },
                    }
                }
                other => return Err((Some(id), format!("unknown method {other}"))),
            }
        }
        Message::Response { id, result } => match id.as_u64() {
            Some(id) => Incoming::Reply { id, result },
            None => return Ok(None),
        },
    }))
}

#[cfg(test)]
mod tests {
    use runes_protocol::ui::Event;
    use serde_json::json;

    use super::*;

    #[test]
    fn sorts_events_questions_notifications_and_replies() {
        let ev = classify(
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"text","ts":3,"text":"hi"}}"#,
        );
        assert_eq!(
            ev,
            Ok(Some(Incoming::Event(Broadcast {
                ts: 3,
                event: Event::Text { text: "hi".into() }
            })))
        );
        let q = classify(
            r#"{"jsonrpc":"2.0","id":4,"method":"ui/select","params":{"title":"T","options":["a"],"from":"x"}}"#,
        );
        assert_eq!(
            q,
            Ok(Some(Incoming::Question {
                id: 4,
                from: "x".into(),
                question: Question::Select {
                    title: "T".into(),
                    options: vec!["a".into()]
                }
            }))
        );
        let r = classify(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"busy"}}"#);
        assert_eq!(
            r,
            Ok(Some(Incoming::Reply {
                id: 2,
                result: Err("busy".into())
            }))
        );
    }

    #[test]
    fn unknown_events_are_skipped_and_unknown_requests_refused() {
        let future =
            classify(r#"{"jsonrpc":"2.0","method":"event","params":{"type":"from_v9","ts":1}}"#);
        assert_eq!(future, Ok(None));
        let req = classify(r#"{"jsonrpc":"2.0","id":5,"method":"ui/draw_a_cat","params":{}}"#);
        assert!(matches!(req, Err((Some(id), _)) if id == json!(5)));
    }
}
