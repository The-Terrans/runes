//! Hook events that wait for an answer, and how several extensions' answers combine.

use std::sync::Arc;

use futures_util::future::join_all;
use serde_json::{json, Value};

use super::conn::{Ext, Fail, Wait};
use super::{now_ms, Host};
use crate::agent::{Event, Fresh};

/// Staged until every subscriber has answered. Names come from config, not replies.
#[derive(Default)]
pub struct TurnStart {
    pub system: Vec<(String, String)>,
    pub messages: Vec<(String, String)>,
}

/// The `tool_call` chain's verdict.
#[derive(Debug, PartialEq)]
pub enum Decision {
    /// Run with these args. `rewritten_by` names every extension that changed them.
    Allow {
        args: Value,
        rewritten_by: Vec<String>,
    },
    Block {
        by: String,
        reason: String,
    },
}

impl Host {
    /// Ask one extension about a hook event. An error is no usable answer (timeout,
    /// crash, or error reply), which the caller treats per `on_timeout`.
    async fn hook(&self, ext: &Ext, event: &str, mut data: Value) -> Result<Value, String> {
        data["ts"] = json!(now_ms());
        let params = json!({"event": event, "data": data});
        ext.request("hook", params, ext.events_timeout, Wait::Event)
            .await
            .map_err(|why| {
                if let Fail::Error(e) = &why {
                    ext.log(&format!("{event} hook failed: {e}"));
                }
                match why {
                    Fail::Timeout => "the extension did not answer in time".to_string(),
                    Fail::Gone => "the extension stopped before answering".to_string(),
                    Fail::Error(e) => format!("the extension failed: {e}"),
                }
            })
    }

    /// Ask everyone at once, but report every block in config order. None means
    /// the turn failed; no part of any reply should reach the conversation.
    pub async fn turn_start(&self, prompt: &str, fresh: Option<Fresh>) -> Option<TurnStart> {
        let subs: Vec<&Arc<Ext>> = self.exts.iter().filter(|e| e.wants("turn_start")).collect();
        let answers = join_all(
            subs.iter()
                .map(|e| self.hook(e, "turn_start", json!({"prompt": prompt, "fresh": fresh}))),
        )
        .await;
        let mut turn = TurnStart::default();
        let mut blocked = false;
        for (ext, answer) in subs.into_iter().zip(answers) {
            let name = &ext.name;
            let reason = match answer {
                Ok(v) => {
                    if let Some(text) = v["system"].as_str() {
                        if fresh.is_some() {
                            turn.system.push((name.clone(), text.into()));
                        } else {
                            self.emit(Event::Notice(format!(
                                "ignored system from extension {name}: turn_start is not fresh"
                            )));
                        }
                    }
                    if let Some(text) = v["message"].as_str() {
                        turn.messages.push((name.clone(), text.into()));
                    }
                    v["block"].as_str().map(String::from)
                }
                Err(why) if ext.blocks_on_timeout("turn_start") => Some(why),
                Err(_) => None,
            };
            if let Some(why) = reason {
                self.emit(Event::Error(format!(
                    "turn blocked by extension {name}: {why}"
                )));
                blocked = true;
            }
        }
        (!blocked).then_some(turn)
    }

    /// Keep sections from removed extensions after the configured ones, in saved order.
    pub fn config_order(&self, name: &str) -> usize {
        self.exts
            .iter()
            .position(|e| e.name == name)
            .unwrap_or(self.exts.len())
    }

    /// `tool_call`: config order. The first block wins; a rewrite feeds the next one.
    /// `skip` is the extension that asked for this call through `tools/execute`.
    pub async fn tool_call(
        &self,
        call_id: &str,
        name: &str,
        mut args: Value,
        skip: Option<usize>,
    ) -> Decision {
        let mut rewritten_by = Vec::new();
        for (i, ext) in self.exts.iter().enumerate() {
            if Some(i) == skip || !ext.wants("tool_call") {
                continue;
            }
            let data = json!({"call_id": call_id, "name": name, "args": args});
            match self.hook(ext, "tool_call", data).await {
                Ok(v) => match v.get("action").and_then(Value::as_str) {
                    Some("block") => {
                        let reason = v
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("no reason given");
                        return Decision::Block {
                            by: ext.name.clone(),
                            reason: reason.to_string(),
                        };
                    }
                    Some("rewrite") => match v.get("args") {
                        Some(new) => {
                            args = new.clone();
                            rewritten_by.push(ext.name.clone());
                        }
                        None => ext.log("rewrite without args, ignored"),
                    },
                    _ => {}
                },
                Err(reason) if ext.blocks_on_timeout("tool_call") => {
                    return Decision::Block {
                        by: ext.name.clone(),
                        reason,
                    }
                }
                Err(_) => {}
            }
        }
        Decision::Allow { args, rewritten_by }
    }

    /// `tool_result`: config order; each extension sees the previous one's output.
    pub async fn tool_result(
        &self,
        call_id: &str,
        name: &str,
        args: &Value,
        mut ok: bool,
        mut content: String,
        skip: Option<usize>,
    ) -> (bool, String) {
        for (i, ext) in self.exts.iter().enumerate() {
            if Some(i) == skip || !ext.wants("tool_result") {
                continue;
            }
            let data = json!({"call_id": call_id, "name": name, "args": args, "ok": ok, "content": content});
            match self.hook(ext, "tool_result", data).await {
                Ok(v) => {
                    if let Some(c) = v.get("content").and_then(Value::as_str) {
                        content = c.to_string();
                    }
                }
                Err(why) if ext.blocks_on_timeout("tool_result") => {
                    ok = false;
                    content = format!("Output withheld by extension {}: {why}", ext.name);
                }
                Err(_) => {}
            }
        }
        (ok, content)
    }
}
