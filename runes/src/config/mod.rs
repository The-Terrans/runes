//! Which provider and model this run talks to, and how to reach it.

mod auth;
mod resolve;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use crate::models::{cache::Slot, Known};

pub use resolve::{built_in, resolve, validate, Env, OPENAI_URL};

/// Shown in the UI when starting with no model configured, and when a prompt or
/// compaction runs before one is chosen.
pub const NO_MODEL: &str =
    "No model selected. Run /model to pick one, /login to sign in, or set \"model\" in ~/.runes/config.json.";

/// The API format a provider speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// OpenAI-compatible chat completions.
    OpenAi,
    Anthropic,
    Gemini,
    Extension,
}

pub struct Config {
    /// The name before the `/` in `provider/model`: a built-in or one from config.json.
    pub provider: String,
    pub kind: Kind,
    pub base_url: String,
    /// Empty when the provider needs none. Never logged or sent to UIs or extensions.
    pub api_key: String,
    pub model: String,
    /// Set once the server rejects `stream_options`; then it is never sent again.
    pub no_stream_options: AtomicBool,
    /// The model's limits and thinking support, looked up on first use.
    pub models: Known,
    /// `"cache": "long"` in config.json: ask the provider to keep its prompt cache longer.
    pub cache_long: bool,
    /// Set once the user was told the output limit is unknown.
    pub warned_output_limit: AtomicBool,
}

/// Which model to use, first found wins: `-m`, the resumed session's own, `RUNES_MODEL`,
/// `"model"` in config.json. Empty values don't count; `None` starts without a model.
pub fn pick(
    flag: Option<String>,
    resumed: Option<String>,
    env: Option<String>,
    config: Option<String>,
) -> Option<String> {
    [flag, resumed, env, config]
        .into_iter()
        .flatten()
        .find(|m| !m.is_empty())
}

/// Never prints the key.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("provider", &self.provider)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("has_key", &!self.api_key.is_empty())
            .finish()
    }
}

impl Config {
    /// The built-in `openai` provider at `base_url`, for tests against a fake server.
    #[cfg(test)]
    pub fn openai(base_url: &str, api_key: &str, model: &str) -> Self {
        Self {
            provider: "openai".into(),
            kind: Kind::OpenAi,
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            no_stream_options: AtomicBool::new(false),
            models: Known::lookup(Kind::OpenAi, base_url, api_key, model, None),
            cache_long: false,
            warned_output_limit: AtomicBool::new(false),
        }
    }

    /// Look the model up through the cache file at `path`, keyed by `provider/model`.
    pub fn cache_models_in(&mut self, path: PathBuf) {
        let slot = Slot {
            path,
            key: self.spec(),
        };
        self.models = Known::lookup(
            self.kind,
            &self.base_url,
            &self.api_key,
            &self.model,
            Some(slot),
        );
    }

    /// `provider/model`, as the session log, UIs, and extensions see it.
    pub fn spec(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.into())
    }

    #[test]
    fn the_flag_beats_the_resumed_model_which_beats_env_and_config() {
        assert_eq!(pick(s("a/1"), s("b/2"), s("c/3"), s("d/4")), s("a/1"));
        assert_eq!(pick(None, s("b/2"), s("c/3"), s("d/4")), s("b/2"));
        assert_eq!(pick(None, None, s("c/3"), s("d/4")), s("c/3"));
        assert_eq!(pick(None, None, s(""), s("d/4")), s("d/4"));
        assert_eq!(pick(None, None, None, None), None);
        assert_eq!(pick(s(""), s(""), s(""), s("")), None);
    }

    #[test]
    fn debug_output_never_shows_the_key() {
        let cfg = Config::openai("http://x", "sk-secret", "m");
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("sk-secret"), "{shown}");
        assert!(shown.contains("has_key: true"), "{shown}");
    }
}
