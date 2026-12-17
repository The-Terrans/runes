//! Decode SSE as bytes until a complete line arrives, including across split UTF-8 characters.

use reqwest::Response;
use runes_protocol::provider::Completion;
use serde_json::Value;

use crate::{wire, Result};

const INVALID: &str = "Malformed ChatGPT stream";
const MAX_EVENT: usize = 16 * 1024 * 1024;

pub enum Update<'a> {
    Text(&'a str),
    Progress,
}

pub async fn read(mut response: Response, mut send: impl FnMut(Update)) -> Result<Completion> {
    let mut stream = Stream::default();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "ChatGPT connection interrupted")?
    {
        if let Some(reply) = stream.feed(&chunk, &mut send)? {
            return Ok(reply);
        }
    }
    Err("ChatGPT closed the stream before completing the reply")
}

#[derive(Default)]
struct Stream {
    line: Vec<u8>,
    data: Vec<u8>,
    text: String,
    items: Vec<Value>,
}

impl Stream {
    fn feed(&mut self, bytes: &[u8], send: &mut impl FnMut(Update)) -> Result<Option<Completion>> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if self.line.len() + self.data.len() + part.len() > MAX_EVENT {
                return Err(INVALID);
            }
            self.line.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            self.line.pop();
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            if self.line.is_empty() && !self.data.is_empty() {
                let event = serde_json::from_slice(&self.data).map_err(|_| INVALID)?;
                self.data.clear();
                if let Some(reply) = self.event(event, send)? {
                    return Ok(Some(reply));
                }
            } else if let Some(data) = self.line.strip_prefix(b"data:") {
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            self.line.clear();
        }
        Ok(None)
    }

    fn event(
        &mut self,
        mut event: Value,
        send: &mut impl FnMut(Update),
    ) -> Result<Option<Completion>> {
        let kind = event["type"].as_str().ok_or(INVALID)?;
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                let delta = event["delta"].as_str().ok_or(INVALID)?;
                if !delta.is_empty() {
                    self.text.push_str(delta);
                    send(Update::Text(delta));
                }
            }
            "response.output_item.done" => {
                self.items.push(event["item"].take());
                send(Update::Progress);
            }
            "response.function_call_arguments.delta" | "response.reasoning_summary_text.delta" => {
                if event["delta"].as_str().is_some_and(|s| !s.is_empty()) {
                    send(Update::Progress);
                }
            }
            "response.failed" | "error" => return Err("ChatGPT could not complete the request"),
            "response.completed" | "response.incomplete" => {
                let incomplete = kind == "response.incomplete";
                let response = &mut event["response"];
                if !response.is_object() || response["status"] == "failed" {
                    return Err(INVALID);
                }
                if response["output"].is_null()
                    || response["output"].as_array().is_some_and(Vec::is_empty)
                {
                    response["output"] = Value::Array(std::mem::take(&mut self.items));
                }
                // Use only finished argument strings, never partial deltas, to run tools.
                let (text, reply) = wire::finish(response, incomplete)?;
                if !text.is_empty() {
                    let suffix = text.strip_prefix(&self.text).ok_or(INVALID)?;
                    if !suffix.is_empty() {
                        send(Update::Text(suffix));
                    }
                } else if self.text.is_empty() && reply.calls.is_empty() && !incomplete {
                    return Err("ChatGPT returned no text or function calls");
                }
                return Ok(Some(reply));
            }
            _ => {}
        }
        Ok(None)
    }
}
