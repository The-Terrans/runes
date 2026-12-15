use std::sync::atomic::AtomicBool;

use anyhow::Result;

pub struct Config {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Set once the server rejects `stream_options`; then it is never sent again.
    pub no_stream_options: AtomicBool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let base_url =
            std::env::var("RUNES_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
        let api_key = std::env::var("RUNES_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .unwrap_or_default();
        let model = std::env::var("RUNES_MODEL").unwrap_or_else(|_| "gpt-4o-mini".into());
        Ok(Self {
            base_url,
            api_key,
            model,
            no_stream_options: AtomicBool::new(false),
        })
    }

    /// A warning to show when the public API is used without a key. The caller
    /// decides where to show it, since the TUI owns the screen.
    pub fn warning(&self) -> Option<String> {
        (self.api_key.is_empty() && self.base_url.contains("api.openai.com")).then(|| {
            format!(
                "no RUNES_API_KEY or OPENAI_API_KEY set; requests to {} will fail",
                self.base_url
            )
        })
    }
}
