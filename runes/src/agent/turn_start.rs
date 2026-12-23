//! Commit extension replies only after every turn_start check has passed.

use std::path::Path;

use serde::Serialize;
use tokio::sync::watch;

use super::{cancelled, system_prompt, Agent, Event, Msg, Outcome};
use crate::session;

/// The only boundaries where the system prompt can change.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fresh {
    SessionStart,
    Compacted,
}

impl Agent {
    pub async fn clear(&mut self) {
        if let Err(e) = self.session.append_clear().await {
            self.emit(Event::Notice(format!("session write failed: {e:#}")));
        }
        self.sections.clear();
        self.fresh = Some(Fresh::SessionStart);
        self.msgs = vec![Msg::system(system_prompt(&self.cwd))];
        self.thinking_text.clear();
        self.compaction.clear();
        self.settle();
        self.emit_context();
    }

    pub(super) async fn start_turn(
        &mut self,
        input: &str,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(), Outcome> {
        let turn = tokio::select! {
            biased;
            _ = cancelled(cancel) => return Err(Outcome::Cancelled),
            t = self.host.turn_start(input, self.fresh) => t.ok_or(Outcome::Failed)?,
        };
        if self.fresh.take().is_some() {
            let mut sections = self.sections.clone();
            for (name, text) in turn.system {
                session::set_section(&mut sections, &name, &text);
            }
            sections.sort_by_key(|(name, _)| self.host.config_order(name));
            if sections != self.sections {
                if let Err(e) = self
                    .session
                    .append_sections(&self.sections, &sections)
                    .await
                {
                    self.emit(Event::Notice(format!("session write failed: {e:#}")));
                }
                self.msgs[0] = system_message(&self.cwd, &sections);
                self.sections = sections;
            }
        }
        let mut prompt = tags(&turn.messages);
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str(input);
        self.push(Msg::user(prompt)).await;
        Ok(())
    }
}

pub(super) fn system_message(cwd: &Path, sections: &[(String, String)]) -> Msg {
    let mut base = system_prompt(cwd);
    if !sections.is_empty() {
        base.push_str("\n\n");
        base.push_str(&tags(sections));
    }
    Msg::system(base)
}

fn tags(parts: &[(String, String)]) -> String {
    parts
        .iter()
        .map(|(name, text)| format!("<extension name=\"{name}\">{text}</extension>"))
        .collect::<Vec<_>>()
        .join("\n")
}
