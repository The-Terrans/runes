//! Provider extension payloads. See docs/0.6-PROVIDER_EXTENSIONS_DESIGN.md.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Msg, ToolCall};

#[derive(Serialize, Deserialize, Debug)]
pub struct Registration {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
    /// Omitted for providers that check model IDs on first use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<Model>>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    Browser,
}

/// Ordered stages for optional `provider/login_progress` notifications. The CLI
/// supplies the display text so an extension cannot accidentally print credentials.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum LoginStage {
    CallbackValidated,
    ExchangingCodeForKey,
    FetchingModels,
    FilteringModels,
    SavingCredentials,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Model {
    pub id: String,
    #[serde(flatten)]
    pub info: Info,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Info {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Thinking {
    Adaptive,
    Budget,
    Default,
    None,
}

/// The engine serializes borrowed slices; an extension can read the owned defaults.
#[derive(Serialize, Deserialize)]
pub struct Request<M = Vec<Msg>, T = Vec<Value>> {
    pub provider: String,
    pub model: String,
    pub messages: M,
    pub tools: T,
}

#[derive(Serialize, Deserialize)]
pub struct Text {
    pub id: u64,
    pub text: String,
}

/// Text has already arrived in `provider/text` notifications.
#[derive(Serialize, Deserialize, Default)]
pub struct Completion {
    pub calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub extra: Option<Value>,
    #[serde(default)]
    pub notices: Vec<String>,
    pub cut_off: Option<String>,
}

/// Prompt tokens include cached input.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}
