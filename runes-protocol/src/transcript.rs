//! The conversation as the model sees it, and as the session log and `snapshot` store it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Msg {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// On assistant messages: the provider and model that wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Data only the provider that wrote this message can read, such as a Gemini
    /// `thoughtSignature`. Sent back only to that same provider and model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

impl Msg {
    pub fn system(s: impl Into<String>) -> Self {
        Self::text(Role::System, s)
    }
    pub fn user(s: impl Into<String>) -> Self {
        Self::text(Role::User, s)
    }
    pub fn text(role: Role, s: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(s.into()),
            tool_calls: None,
            tool_call_id: None,
            provider: None,
            model: None,
            extra: None,
        }
    }
    pub fn tool(call_id: impl Into<String>, s: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(call_id.into()),
            ..Self::text(Role::Tool, s)
        }
    }
    /// A reply from the model. Empty text and an empty call list are left out.
    pub fn assistant(text: String, calls: Vec<ToolCall>) -> Self {
        Self {
            content: (!text.is_empty()).then_some(text),
            tool_calls: (!calls.is_empty()).then_some(calls),
            ..Self::text(Role::Assistant, "")
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
    /// Like `Msg::extra`, for data the provider attached to this one call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}
