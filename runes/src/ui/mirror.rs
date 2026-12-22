//! The turn in progress, rebuilt from engine events, for `snapshot.running`.

use runes_protocol::ui::{Event, Running, RunningTool, ToolState};

#[derive(Default)]
pub struct Mirror {
    running: Option<Running>,
}

impl Mirror {
    /// Follow one wire event. `ts` is when it happened.
    pub fn apply(&mut self, ts: u64, ev: &Event) {
        match ev {
            Event::TurnStart { prompt } => {
                self.running = Some(Running {
                    prompt: prompt.clone(),
                    started_ts: ts,
                    text: String::new(),
                    thinking: String::new(),
                    tools: Vec::new(),
                })
            }
            Event::TurnEnd { .. } => self.running = None,
            _ => {
                let Some(r) = self.running.as_mut() else {
                    return;
                };
                match ev {
                    Event::Text { text } => r.text.push_str(text),
                    Event::Thinking { text } => r.thinking.push_str(text),
                    Event::ToolStart { id, name, args } => r.tools.push(RunningTool {
                        id: id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                        state: ToolState::Running,
                        summary: String::new(),
                    }),
                    Event::ToolEnd { id, ok, summary } => {
                        if let Some(t) = r.tools.iter_mut().rev().find(|t| &t.id == id) {
                            t.state = if *ok {
                                ToolState::Ok
                            } else {
                                ToolState::Failed
                            };
                            t.summary = summary.clone();
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn running(&self) -> Option<Running> {
        self.running.clone()
    }
}

#[cfg(test)]
mod tests {
    use runes_protocol::ui::Outcome;
    use serde_json::json;

    use super::*;

    #[test]
    fn tracks_the_turn_in_progress_and_forgets_it_at_the_end() {
        let mut m = Mirror::default();
        m.apply(
            1,
            &Event::Text {
                text: "ignored: no turn".into(),
            },
        );
        assert_eq!(m.running(), None);

        m.apply(
            10,
            &Event::TurnStart {
                prompt: "go".into(),
            },
        );
        m.apply(11, &Event::Text { text: "Hel".into() });
        m.apply(12, &Event::Text { text: "lo".into() });
        m.apply(
            13,
            &Event::ToolStart {
                id: "c1".into(),
                name: "read".into(),
                args: json!({"path": "a"}),
            },
        );
        m.apply(
            14,
            &Event::ToolStart {
                id: "c2".into(),
                name: "bash".into(),
                args: json!({}),
            },
        );
        m.apply(
            15,
            &Event::ToolEnd {
                id: "c1".into(),
                ok: false,
                summary: "missing".into(),
            },
        );

        let r = m.running().unwrap();
        assert_eq!(
            (r.prompt.as_str(), r.started_ts, r.text.as_str()),
            ("go", 10, "Hello")
        );
        assert_eq!(r.tools[0].state, ToolState::Failed);
        assert_eq!(r.tools[0].summary, "missing");
        assert_eq!(r.tools[1].state, ToolState::Running);

        m.apply(
            20,
            &Event::TurnEnd {
                outcome: Outcome::Done,
                elapsed_ms: 10,
            },
        );
        assert_eq!(m.running(), None);
    }
}
