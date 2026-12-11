//! Requests from an extension to runes: `ui/*`, `session/append`, `tools/execute`.
//! Each runs in its own task, so the extension's reader keeps going meanwhile.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use super::Host;
use crate::agent::{Event, UiReply, UiRequest};

/// Handle one message from extension `from`. `id` is `None` for a notification,
/// which gets no reply.
pub async fn handle(
    host: Arc<Host>,
    from: usize,
    id: Option<Value>,
    method: String,
    params: Value,
) {
    let ext = &host.exts[from];
    let str_param = |k: &str| {
        params
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };

    let result: Result<Value, String> = match method.as_str() {
        "ui/notify" => {
            let level = params
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or("info");
            host.emit(Event::Notify {
                from: ext.name.clone(),
                level: level.to_string(),
                text: str_param("text"),
            });
            Ok(json!({}))
        }
        "ui/confirm" => {
            let request = UiRequest::Confirm {
                text: str_param("text"),
            };
            let ok = matches!(host.ui_request(ext, request).await, UiReply::Confirm(true));
            Ok(json!({"ok": ok}))
        }
        "ui/select" => {
            let options: Vec<String> = params
                .get("options")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let request = UiRequest::Select {
                title: str_param("title"),
                options: options.clone(),
            };
            let choice = match host.ui_request(ext, request).await {
                // Only accept one of the offered options.
                UiReply::Select(Some(c)) if options.contains(&c) => Some(c),
                _ => None,
            };
            Ok(json!({"choice": choice}))
        }
        "session/append" => append(&host, &ext.name, &params).await,
        "tools/execute" => host.execute_for(from, &params).await,
        other => Err(format!("unknown method {other}")),
    };

    match id {
        Some(id) => ext.respond(id, result),
        None => {
            if let Err(e) = result {
                ext.log(&format!("notification {method} failed: {e}"));
            }
        }
    }
}

/// Write `{"type":"custom","from":..,"custom_type":..,"data":..}` to the session log.
/// Resume reads only `message` entries, so these never reach the model.
async fn append(host: &Host, from: &str, params: &Value) -> Result<Value, String> {
    let kind = params
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or("missing `type`")?;
    let entry = json!({
        "type": "custom",
        "from": from,
        "custom_type": kind,
        "data": params.get("data").cloned().unwrap_or(Value::Null),
        "ts": super::now_ms(),
    });
    // O_APPEND and one write per line, so this never splits the engine's own lines.
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&host.ctx.session_path)
        .await
        .map_err(|e| format!("session log: {e}"))?;
    file.write_all(format!("{entry}\n").as_bytes())
        .await
        .map_err(|e| format!("session log: {e}"))?;
    file.flush()
        .await
        .map_err(|e| format!("session log: {e}"))?;
    Ok(json!({}))
}
