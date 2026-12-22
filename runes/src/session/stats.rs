//! Whole-log statistics. Replay intentionally forgets messages after clear or compaction;
//! neither operation undoes the work or tokens already spent.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

#[derive(Default)]
pub struct Stats {
    pub name: Option<String>,
    pub messages: usize,
    pub user: usize,
    pub assistant: usize,
    pub calls: usize,
    pub results: usize,
    pub reported: usize,
    pub input: u64,
    pub output: u64,
    pub by_model: BTreeMap<String, u64>,
}

pub fn stats(path: &Path) -> Result<Stats> {
    let file = File::open(path).with_context(|| format!("opening session {}", path.display()))?;
    let mut stats = Stats::default();
    for line in BufReader::new(file).split(b'\n') {
        // Like replay, tolerate an incomplete line at the end of a running session.
        let Ok(entry) = serde_json::from_slice::<Value>(&line?) else {
            continue;
        };
        match entry["type"].as_str() {
            Some("title") => {
                if let Some(name) = entry["title"].as_str().filter(|s| !s.trim().is_empty()) {
                    stats.name = Some(name.to_owned());
                }
            }
            Some("message") => {
                let msg = &entry["message"];
                match msg["role"].as_str() {
                    Some("user") => stats.user += 1,
                    Some("tool") => stats.results += 1,
                    Some("assistant") => {
                        stats.assistant += 1;
                        stats.calls += msg["tool_calls"].as_array().map_or(0, Vec::len);
                        stats.record_usage(msg, &entry["usage"]);
                    }
                    Some("system") => {}
                    _ => continue,
                }
                stats.messages += 1;
            }
            _ => {}
        }
    }
    Ok(stats)
}

impl Stats {
    fn record_usage(&mut self, msg: &Value, usage: &Value) {
        let (Some(input), Some(output)) = (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) else {
            return;
        };
        self.reported += 1;
        self.input = self.input.saturating_add(input);
        self.output = self.output.saturating_add(output);
        let key = match (msg["provider"].as_str(), msg["model"].as_str()) {
            (Some(provider), Some(model)) => format!("{provider}/{model}"),
            _ => "Unattributed".into(),
        };
        let tokens = self.by_model.entry(key).or_default();
        *tokens = tokens.saturating_add(input).saturating_add(output);
    }
}
