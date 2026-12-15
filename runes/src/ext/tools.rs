//! Tools and `/commands` added by extensions, and `tools/execute`.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use super::conn::{Ext, Fail, Wait};
use super::hooks::Decision;
use super::Host;
use crate::commands;
use crate::provider::{FnDef, ToolDef};
use crate::tools;
use runes_protocol::ui::{CommandInfo, ToolInfo};

/// Tools and commands accepted from extensions, in config order.
#[derive(Default)]
pub struct Registry {
    /// (owner, spec)
    tools: Vec<(usize, ToolDef)>,
    /// (owner, name, description)
    commands: Vec<(usize, String, String)>,
}
/// An extension's reply to a `/command`.
#[derive(Debug, PartialEq)]
pub struct CommandReply {
    /// Text for the UI to show.
    pub text: Option<String>,
    /// Start a turn with this, as if the user typed it.
    pub prompt: Option<String>,
}
impl Host {
    fn registry(&self) -> Option<&Registry> {
        self.registry.get()
    }

    /// Specs for the model: tools from extensions that are still running.
    pub fn tool_specs(&self) -> Vec<ToolDef> {
        self.registry()
            .map(|r| {
                r.tools
                    .iter()
                    .filter(|(i, _)| self.exts[*i].running())
                    .map(|(_, t)| t.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every tool the model can call, built-ins first, with who provides it.
    pub fn tool_list(&self) -> Vec<ToolInfo> {
        let builtin = tools::specs().into_iter().map(|t| ToolInfo {
            name: t.function.name,
            description: t.function.description,
            from: "runes".into(),
        });
        let added = self.registry().into_iter().flat_map(|r| {
            r.tools
                .iter()
                .filter(|(i, _)| self.exts[*i].running())
                .map(|(i, t)| ToolInfo {
                    name: t.function.name.clone(),
                    description: t.function.description.clone(),
                    from: self.exts[*i].name.clone(),
                })
        });
        builtin.chain(added).collect()
    }

    /// Every accepted `/command`. A disabled extension's commands stay listed and fail
    /// with an error naming it.
    pub fn command_list(&self) -> Vec<CommandInfo> {
        self.registry()
            .map(|r| {
                r.commands
                    .iter()
                    .map(|(i, n, d)| CommandInfo {
                        name: n.clone(),
                        description: d.clone(),
                        from: self.exts[*i].name.clone(),
                        args: None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tool_owner(&self, name: &str) -> Option<usize> {
        self.registry()?
            .tools
            .iter()
            .find(|(_, t)| t.function.name == name)
            .map(|(i, _)| *i)
    }

    fn command_owner(&self, name: &str) -> Option<usize> {
        self.registry()?
            .commands
            .iter()
            .find(|(_, n, _)| n == name)
            .map(|(i, ..)| *i)
    }

    /// Run a `/command` and return the extension's reply.
    pub async fn run_command(&self, name: &str, args: &str) -> Result<CommandReply> {
        let ext = &self.exts[self
            .command_owner(name)
            .ok_or_else(|| anyhow!("unknown command /{name}"))?];
        if !ext.running() {
            return Err(anyhow!(
                "/{name} is unavailable: extension {} is disabled",
                ext.name
            ));
        }
        let params = json!({"name": name, "args": args});
        let reply = ext
            .request("command", params, ext.commands_timeout, Wait::Work)
            .await
            .map_err(|e| match e {
                Fail::Timeout => anyhow!(
                    "/{name} didn't answer within {} s",
                    ext.commands_timeout.as_secs_f64()
                ),
                Fail::Error(msg) => anyhow!("/{name} failed: {msg}"),
                Fail::Gone => anyhow!("/{name}: extension {} stopped before answering", ext.name),
            })?;
        let field = |k: &str| reply.get(k).and_then(Value::as_str).map(String::from);
        Ok(CommandReply {
            text: field("text"),
            prompt: field("prompt"),
        })
    }

    /// Run a tool with no hooks: an extension's tool, or a built-in one.
    pub async fn execute(
        &self,
        name: &str,
        args: &Value,
        call_id: &str,
        cwd: &Path,
    ) -> Result<String> {
        let Some(owner) = self.tool_owner(name) else {
            return tools::run(name, args, cwd).await;
        };
        let ext = &self.exts[owner];
        let params = json!({"name": name, "args": args, "call_id": call_id});
        let reply = ext
            .request("tool/execute", params, ext.tools_timeout, Wait::Work)
            .await
            .map_err(|e| match e {
                Fail::Error(msg) => anyhow!("{msg}"),
                Fail::Timeout => anyhow!(
                    "extension {} did not answer within {} ms",
                    ext.name,
                    ext.tools_timeout.as_millis()
                ),
                Fail::Gone => anyhow!("extension {} is not running", ext.name),
            })?;
        Ok(match reply.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        })
    }
}

/// Accept tools and commands in config order. Names that clash with a built-in or
/// an earlier extension are rejected, logged, and returned as warnings.
pub fn register(exts: &[Arc<Ext>]) -> (Registry, Vec<String>) {
    let mut reg = Registry::default();
    let mut warnings = Vec::new();
    let builtin_tools: Vec<String> = tools::specs()
        .into_iter()
        .map(|t| t.function.name)
        .collect();

    for (i, ext) in exts.iter().enumerate() {
        let Some(spec) = ext.spec.get().filter(|_| ext.running()) else {
            continue;
        };
        let mut reject = |what: &str, why: String| {
            let msg = format!("extension {}: {what} rejected: {why}", ext.name);
            ext.log(&msg);
            warnings.push(msg);
        };

        for t in &spec.tools {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            let valid = !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !valid {
                reject(&format!("tool {name:?}"), "invalid name".into());
            } else if builtin_tools.iter().any(|b| b == name) {
                reject(
                    &format!("tool `{name}`"),
                    "clashes with a built-in tool".into(),
                );
            } else if let Some((j, _)) = reg.tools.iter().find(|(_, d)| d.function.name == name) {
                reject(
                    &format!("tool `{name}`"),
                    format!("already added by {}", exts[*j].name),
                );
            } else {
                reg.tools.push((
                    i,
                    ToolDef {
                        kind: "function",
                        function: FnDef {
                            name: name.to_string(),
                            description: t
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            parameters: t
                                .get("parameters")
                                .cloned()
                                .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                        },
                    },
                ));
            }
        }

        for c in &spec.commands {
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            if !commands::valid_name(name) {
                reject(&format!("command {name:?}"), "invalid name".into());
            } else if commands::BUILTIN.contains(&name) {
                reject(
                    &format!("command /{name}"),
                    "clashes with a built-in command".into(),
                );
            } else if let Some((j, ..)) = reg.commands.iter().find(|(_, n, _)| n == name) {
                reject(
                    &format!("command /{name}"),
                    format!("already added by {}", exts[*j].name),
                );
            } else {
                let desc = c.get("description").and_then(Value::as_str).unwrap_or("");
                reg.commands.push((i, name.to_string(), desc.to_string()));
            }
        }
    }
    (reg, warnings)
}
impl Host {
    /// A tool call an extension asked for with `tools/execute`. Runs through every
    /// other extension's `tool_call` and `tool_result` hooks, but not the caller's.
    pub(super) async fn execute_for(&self, caller: usize, params: &Value) -> Result<Value, String> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or("missing `name`")?;
        let args = params.get("args").cloned().unwrap_or_else(|| json!({}));
        if self.tool_owner(name) == Some(caller) {
            return Err(format!("`{name}` is your own tool; call it directly"));
        }
        let call_id = format!("ext_{}", self.next_call.fetch_add(1, Ordering::SeqCst));
        let args = match self.tool_call(&call_id, name, args, Some(caller)).await {
            Decision::Block { by, reason } => {
                return Ok(
                    json!({"ok": false, "content": format!("Blocked by extension {by}: {reason}")}),
                )
            }
            Decision::Allow { args, .. } => args,
        };
        let (ok, content) = match self.execute(name, &args, &call_id, &self.ctx.cwd).await {
            Ok(out) => (true, out),
            Err(e) => (false, format!("Error: {e:#}")),
        };
        let (ok, content) = self
            .tool_result(&call_id, name, &args, ok, content, Some(caller))
            .await;
        Ok(json!({"ok": ok, "content": content}))
    }
}
