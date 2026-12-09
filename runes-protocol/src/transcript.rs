//! The conversation as the model sees it, and as the session log and `snapshot` store it.

use serde::{Deserialize, Serialize};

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
        }
    }
    pub fn tool(call_id: impl Into<String>, s: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(s.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
        }
    }

    /// Rough token estimate: 4 bytes per token. Good enough for a context guard.
    pub fn approx_tokens(&self) -> usize {
        let body = self.content.as_deref().unwrap_or("").len();
        let calls = self
            .tool_calls
            .as_ref()
            .map(|c| {
                c.iter()
                    .map(|c| c.function.name.len() + c.function.arguments.len())
                    .sum::<usize>()
            })
            .unwrap_or(0);
        (body + calls) / 4 + 4
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}
