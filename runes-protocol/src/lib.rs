//! Message types shared by the runes engine and its UIs. Types and JSON framing
//! only: no I/O, no async runtime. See docs/0.3-UI_DESIGN.md for the protocol.

pub mod rpc;
mod transcript;
pub mod ui;

pub use transcript::{Function, Msg, Role, ToolCall};
