//! Compaction settings from `~/.runes/config.json`: the top-level `compaction` block, then
//! `providers.<provider>.compaction`, then `providers.<provider>.models.<model>.compaction`.
//! The most specific block wins, field by field.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

const DEFAULT_THRESHOLD: f64 = 0.8;
const DEFAULT_KEEP_TOKENS: u64 = 20_000;

/// The settings for one provider and model, every field resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    /// From config only. `None` means: ask the provider.
    pub context_tokens: Option<u64>,
    pub threshold: f64,
    pub keep_tokens: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            context_tokens: None,
            threshold: DEFAULT_THRESHOLD,
            keep_tokens: DEFAULT_KEEP_TOKENS,
        }
    }
}

impl Settings {
    /// Automatic compaction off, for tests and callers that never compact.
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Why `keep_tokens` can't work with this window, or `None` if it can.
    pub fn check_window(&self, window: u64) -> Option<String> {
        let limit = self.limit(window);
        (self.keep_tokens >= limit).then(|| {
            format!(
                "keep_tokens ({}) must be below threshold × context_tokens ({limit})",
                self.keep_tokens
            )
        })
    }

    /// Compact when the provider's count passes this.
    pub fn limit(&self, window: u64) -> u64 {
        (window as f64 * self.threshold) as u64
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Block {
    enabled: Option<bool>,
    context_tokens: Option<u64>,
    threshold: Option<f64>,
    keep_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct ProviderEntry {
    #[serde(default)]
    compaction: Option<Value>,
    #[serde(default)]
    models: BTreeMap<String, ModelEntry>,
}

#[derive(Deserialize, Default)]
struct ModelEntry {
    #[serde(default)]
    compaction: Option<Value>,
}

/// Resolve the settings for `provider`/`model`. Only that provider's entry is read, so
/// other providers' keys (connection settings from 0.5 on) never fail here.
/// An error names the block, e.g. `providers.openai.compaction: ...`.
pub fn resolve(
    top: Option<&Value>,
    providers: Option<&BTreeMap<String, Value>>,
    provider: &str,
    model: &str,
) -> Result<Settings, String> {
    let mut blocks = Vec::new();
    if let Some(v) = top {
        let b = block(v, "compaction")?;
        if b.context_tokens.is_some() {
            return Err(
                "compaction: context_tokens is not allowed here, since no one size \
                        fits every model; set it per provider or model"
                    .into(),
            );
        }
        blocks.push(("compaction".to_string(), b));
    }
    if let Some(entry) = providers.and_then(|p| p.get(provider)) {
        let at = format!("providers.{provider}");
        let entry: ProviderEntry =
            serde_json::from_value(entry.clone()).map_err(|e| format!("{at}: {e}"))?;
        if let Some(v) = &entry.compaction {
            let at = format!("{at}.compaction");
            blocks.push((at.clone(), block(v, &at)?));
        }
        if let Some(v) = entry.models.get(model).and_then(|m| m.compaction.as_ref()) {
            let at = format!("{at}.models.{model}.compaction");
            blocks.push((at.clone(), block(v, &at)?));
        }
    }

    let mut s = Settings::default();
    for (at, b) in blocks {
        if let Some(t) = b.threshold {
            if !(0.1..=0.95).contains(&t) {
                return Err(format!("{at}: threshold must be between 0.1 and 0.95"));
            }
            s.threshold = t;
        }
        s.enabled = b.enabled.unwrap_or(s.enabled);
        s.context_tokens = b.context_tokens.or(s.context_tokens);
        s.keep_tokens = b.keep_tokens.unwrap_or(s.keep_tokens);
        if let Some(problem) = s.context_tokens.and_then(|w| s.check_window(w)) {
            return Err(format!("{at}: {problem}"));
        }
    }
    Ok(s)
}

fn block(v: &Value, at: &str) -> Result<Block, String> {
    serde_json::from_value(v.clone()).map_err(|e| format!("{at}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str, model: &str) -> Result<Settings, String> {
        let v: Value = serde_json::from_str(json).unwrap();
        let providers: Option<BTreeMap<String, Value>> = v
            .get("providers")
            .map(|p| serde_json::from_value(p.clone()).unwrap());
        resolve(v.get("compaction"), providers.as_ref(), "openai", model)
    }

    const EXAMPLE: &str = r#"{
      "compaction": { "threshold": 0.8, "keep_tokens": 20000 },
      "providers": {
        "openai": {
          "compaction": { "context_tokens": 1000000 },
          "models": { "gpt-4o-mini": { "compaction": { "context_tokens": 128000 } } }
        },
        "ollama": { "kind": "openai", "base_url": "x", "compaction": { "enabled": "nonsense" } }
      }
    }"#;

    #[test]
    fn model_beats_provider_beats_top_level_beats_default() {
        let mini = parse(EXAMPLE, "gpt-4o-mini").unwrap();
        assert_eq!(mini.context_tokens, Some(128_000));
        assert_eq!(mini.keep_tokens, 20_000);
        assert!(mini.enabled);
        let other = parse(EXAMPLE, "gpt-5").unwrap();
        assert_eq!(other.context_tokens, Some(1_000_000));
        assert_eq!(other.threshold, 0.8);
    }

    #[test]
    fn no_config_means_defaults_and_ask_the_provider() {
        assert_eq!(parse("{}", "m").unwrap(), Settings::default());
    }

    #[test]
    fn context_tokens_at_the_top_level_is_rejected() {
        let e = parse(r#"{"compaction": {"context_tokens": 1}}"#, "m").unwrap_err();
        assert!(e.starts_with("compaction: context_tokens"), "{e}");
    }

    #[test]
    fn bad_values_name_their_block() {
        let e = parse(
            r#"{"providers": {"openai": {"models": {"m": {"compaction": {"threshold": 2}}}}}}"#,
            "m",
        )
        .unwrap_err();
        assert_eq!(
            e,
            "providers.openai.models.m.compaction: threshold must be between 0.1 and 0.95"
        );
        let e = parse(
            r#"{"providers": {"openai": {"compaction": {"context_tokens": 10000}}}}"#,
            "m",
        )
        .unwrap_err();
        assert!(
            e.starts_with("providers.openai.compaction: keep_tokens"),
            "{e}"
        );
        let e = parse(r#"{"compaction": {"threshhold": 0.5}}"#, "m").unwrap_err();
        assert!(e.contains("threshhold"), "{e}");
    }
}
