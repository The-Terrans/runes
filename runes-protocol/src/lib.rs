//! Messages shared by the engine, UIs and providers. No I/O or async runtime.

pub mod provider;
pub mod rpc;
mod transcript;
pub mod ui;

pub use transcript::{Function, Msg, Role, ToolCall};
