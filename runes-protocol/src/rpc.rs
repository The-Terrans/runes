//! JSON-RPC 2.0 framing: one JSON object per line.

use serde_json::{json, Value};

/// Error codes runes uses.
pub mod code {
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// The request was understood but can't be done now, e.g. a turn is running.
    pub const FAILED: i64 = -32000;
}

/// One incoming line, classified.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: Value,
        result: Result<Value, String>,
    },
}

impl Message {
    /// Parse one line. An error means the line isn't a JSON-RPC message.
    pub fn parse(line: &str) -> Result<Message, String> {
        let v: Value = serde_json::from_str(line).map_err(|e| format!("invalid JSON: {e}"))?;
        let Value::Object(mut m) = v else {
            return Err("not a JSON object".into());
        };
        let id = m.remove("id");
        if let Some(Value::String(method)) = m.remove("method") {
            let params = m.remove("params").unwrap_or_else(|| json!({}));
            return Ok(match id {
                Some(id) => Message::Request { id, method, params },
                None => Message::Notification { method, params },
            });
        }
        let id = id.ok_or("neither a method nor an id")?;
        let result = match m.remove("error") {
            Some(e) => Err(e
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| e.to_string(), String::from)),
            None => Ok(m.remove("result").unwrap_or(Value::Null)),
        };
        Ok(Message::Response { id, result })
    }
}

pub fn request(id: impl Into<Value>, method: &str, params: impl serde::Serialize) -> String {
    json!({"jsonrpc": "2.0", "id": id.into(), "method": method, "params": params}).to_string()
}

pub fn notification(method: &str, params: impl serde::Serialize) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

pub fn ok(id: Value, result: impl serde::Serialize) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

pub fn error(id: Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_requests_notifications_and_responses() {
        assert_eq!(
            Message::parse(r#"{"jsonrpc":"2.0","id":3,"method":"prompt","params":{"text":"hi"}}"#),
            Ok(Message::Request {
                id: json!(3),
                method: "prompt".into(),
                params: json!({"text": "hi"})
            })
        );
        assert_eq!(
            Message::parse(r#"{"jsonrpc":"2.0","method":"cancel"}"#),
            Ok(Message::Notification {
                method: "cancel".into(),
                params: json!({})
            })
        );
        assert_eq!(
            Message::parse(
                r#"{"jsonrpc":"2.0","id":"a","error":{"code":-32000,"message":"busy"}}"#
            ),
            Ok(Message::Response {
                id: json!("a"),
                result: Err("busy".into())
            })
        );
        assert!(Message::parse("nope").is_err());
        assert!(Message::parse("[1]").is_err());
        assert!(Message::parse(r#"{"result":1}"#).is_err());
    }

    #[test]
    fn builders_round_trip() {
        let line = error(json!(1), code::FAILED, "busy");
        assert_eq!(
            Message::parse(&line),
            Ok(Message::Response {
                id: json!(1),
                result: Err("busy".into())
            })
        );
        assert_eq!(
            Message::parse(&ok(json!(2), json!({}))),
            Ok(Message::Response {
                id: json!(2),
                result: Ok(json!({}))
            })
        );
    }
}
