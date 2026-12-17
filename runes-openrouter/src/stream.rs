//! OpenRouter SSE. A complete finish reason and [DONE] are both needed before tools can run.

use reqwest::Response;
use runes_protocol::provider::Completion;

use crate::wire::{Reply, Update};
use crate::Result;

const INTERRUPTED: &str = "OpenRouter stream interrupted";
const MAX_FRAME: usize = 16 * 1024 * 1024;

pub async fn read(mut response: Response, mut send: impl FnMut(Update)) -> Result<Completion> {
    let mut stream = Stream::default();
    while let Some(chunk) = response.chunk().await.map_err(|_| INTERRUPTED)? {
        if stream.feed(&chunk, &mut send)? {
            return stream.reply.finish();
        }
    }
    Err(INTERRUPTED)
}

#[derive(Default)]
struct Stream {
    reply: Reply,
    line: Vec<u8>,
    data: Vec<u8>,
}

impl Stream {
    fn feed(&mut self, chunk: &[u8], send: &mut impl FnMut(Update)) -> Result<bool> {
        // Buffer bytes, not strings: a UTF-8 character can span HTTP reads.
        for piece in chunk.split_inclusive(|b| *b == b'\n') {
            if self.line.len() + self.data.len() + piece.len() > MAX_FRAME {
                return Err("OpenRouter stream frame too large");
            }
            self.line.extend_from_slice(piece);
            if !piece.ends_with(b"\n") {
                continue;
            }
            self.line.pop();
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            if self.line.is_empty() && !self.data.is_empty() {
                let data = self.data.trim_ascii();
                if data == b"[DONE]" {
                    return Ok(true);
                }
                let chunk =
                    serde_json::from_slice(data).map_err(|_| "Malformed OpenRouter event")?;
                self.reply.apply(chunk, send)?;
                self.data.clear();
            } else if let Some(data) = self.line.strip_prefix(b"data:") {
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            // Comments (including OPENROUTER PROCESSING) aren't model progress.
            self.line.clear();
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitrary_splits_survive_comments_utf8_and_usage_after_finish() {
        let input = concat!(
            ": OPENROUTER PROCESSING\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"héllo\"},\"finish_reason\":\"stop\"}]}\r\n\r\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut stream = Stream::default();
        let mut text = String::new();
        for (i, b) in input.as_bytes().iter().enumerate() {
            let done = stream
                .feed(&[*b], &mut |e| match e {
                    Update::Text(s) => text.push_str(s),
                    Update::Progress => panic!("comment should not count as progress"),
                })
                .unwrap();
            assert_eq!(done, i + 1 == input.len());
        }
        assert_eq!(text, "héllo");
        assert_eq!(stream.reply.finish().unwrap().usage.unwrap().total(), 12);
    }
}
