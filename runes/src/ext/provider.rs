//! Route one completion to the extension that owns the selected provider name.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use runes_protocol::provider::{Completion, Registration, Request, Text};
use serde_json::Value;

use super::{Ext, Fail, Host};
use crate::provider::{Msg, Reply, ToolDef};

impl Host {
    async fn registered(&self, name: &str) -> Option<(&Ext, &Registration)> {
        self.ready().await;
        let ext = self.exts.iter().find(|e| e.name == name && e.running())?;
        Some((ext, ext.spec.get()?.provider.as_ref()?))
    }

    pub async fn registration(&self, name: &str) -> Option<&Registration> {
        self.registered(name).await.map(|(_, r)| r)
    }

    pub async fn stream_provider(
        &self,
        provider: &str,
        model: &str,
        messages: &[Msg],
        tools: &[ToolDef],
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<Reply> {
        let (ext, registration) = self
            .registered(provider)
            .await
            .ok_or_else(|| anyhow!("provider {provider} is not registered or stopped running"))?;
        if let Some(models) = &registration.models {
            ensure!(
                models.iter().any(|m| m.id == model),
                "unknown model {provider}/{model}"
            );
        }
        let params = serde_json::to_value(Request {
            provider: provider.into(),
            model: model.into(),
            messages,
            tools,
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
                            on_text(&piece.text);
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
