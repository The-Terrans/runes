//! Route one completion to the extension that owns the selected provider name.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use runes_protocol::provider::{Completion, Registration, Request, Text, ThinkingLevel};
use serde_json::Value;

use super::{Ext, Fail, Host};
use crate::provider::{Msg, Reply, StreamDelta, ToolDef};

impl Host {
    async fn registered(&self, name: &str) -> Option<(&Ext, &Registration)> {
        self.ready().await;
        let ext = self.exts.iter().find(|e| e.name == name && e.running())?;
        Some((ext, ext.spec.get()?.provider.as_ref()?))
    }

    pub async fn registration(&self, name: &str) -> Option<&Registration> {
        self.registered(name).await.map(|(_, r)| r)
    }

    /// Record models discovered after an in-session `/login` so `/model` and streaming see them.
    pub fn set_provider_models(&self, provider: &str, models: Vec<String>) {
        if !models.is_empty() {
            self.provider_models
                .lock()
                .unwrap()
                .insert(provider.to_string(), models);
        }
    }

    /// Every `provider/model` offered by currently running provider extensions.
    pub fn provider_models(&self) -> Vec<String> {
        let overrides = self.provider_models.lock().unwrap();
        let mut out = Vec::new();
        for ext in &self.exts {
            if !ext.running() {
                continue;
            }
            let Some(provider) = ext.spec.get().and_then(|s| s.provider.as_ref()) else {
                continue;
            };
            if let Some(ids) = overrides.get(&provider.name) {
                for id in ids {
                    out.push(format!("{}/{id}", provider.name));
                }
            } else if let Some(models) = &provider.models {
                for m in models {
                    out.push(format!("{}/{}", provider.name, m.id));
                }
            }
        }
        out
    }

    /// Verify that a provider extension is running and, if it has a catalog, lists `model`.
    /// Call after `ready()` has completed.
    pub fn provider_model_allowed(&self, provider: &str, model: &str) -> Result<()> {
        let registration = self
            .exts
            .iter()
            .find(|e| e.name == provider && e.running())
            .and_then(|e| e.spec.get()?.provider.as_ref())
            .ok_or_else(|| anyhow!("provider {provider} is not registered or stopped running"))?;
        self.check_model(provider, registration, model)
    }

    fn check_model(&self, provider: &str, registration: &Registration, model: &str) -> Result<()> {
        if let Some(ids) = self.provider_models.lock().unwrap().get(provider) {
            ensure!(
                ids.iter().any(|id| id == model),
                "unknown model {provider}/{model}"
            );
        } else if let Some(models) = &registration.models {
            ensure!(
                models.iter().any(|m| m.id == model),
                "unknown model {provider}/{model}"
            );
        }
        Ok(())
    }

    pub async fn stream_provider(
        &self,
        provider: &str,
        model: &str,
        messages: &[Msg],
        tools: &[ToolDef],
        thinking: ThinkingLevel,
        on_delta: &mut (dyn FnMut(StreamDelta<'_>) + Send),
    ) -> Result<Reply> {
        let (ext, registration) = self
            .registered(provider)
            .await
            .ok_or_else(|| anyhow!("provider {provider} is not registered or stopped running"))?;
        self.check_model(provider, registration, model)?;
        let params = serde_json::to_value(Request {
            provider: provider.into(),
            model: model.into(),
            messages,
            tools,
            thinking: (thinking != ThinkingLevel::Default).then_some(thinking),
        })?;
        let mut text = String::new();
        let result = ext
            .stream(
                "provider/stream",
                params,
                Duration::from_secs(120),
                |method, data| {
                    match method {
                        "provider/text" => {
                            let piece = serde_json::from_value::<Text>(data)
                                .ok()
                                .filter(|p| !p.text.is_empty())
                                .ok_or_else(|| Fail::Error("invalid text fragment".into()))?;
                            text.push_str(&piece.text);
                            on_delta(StreamDelta::Text(&piece.text));
                        }
                        "provider/thinking" => {
                            let piece = serde_json::from_value::<Text>(data)
                                .ok()
                                .filter(|p| !p.text.is_empty())
                                .ok_or_else(|| Fail::Error("invalid thinking fragment".into()))?;
                            on_delta(StreamDelta::Thinking(&piece.text));
                        }
                        "provider/progress" => {}
                        _ => return Err(Fail::Error("unexpected provider notification".into())),
                    }
                    Ok(())
                },
            )
            .await
            .map_err(|e| anyhow!("provider {provider}: {e}"))?;
        finish(text, result).with_context(|| format!("invalid reply from provider {provider}"))
    }
}

fn finish(text: String, result: Value) -> Result<Reply> {
    let mut completion: Completion = serde_json::from_value(result)?;
    if completion.cut_off.is_some() {
        completion.calls.clear();
    }
    let mut ids = HashSet::new();
    for call in &completion.calls {
        ensure!(
            call.kind == "function"
                && !call.id.is_empty()
                && ids.insert(&call.id)
                && !call.function.name.is_empty(),
            "invalid or duplicate tool call"
        );
    }
    Ok(Reply {
        text,
        calls: completion.calls,
        usage: completion.usage,
        extra: completion.extra,
        notices: completion.notices,
        cut_off: completion.cut_off,
    })
}
