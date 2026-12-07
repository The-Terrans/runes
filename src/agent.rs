use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;

use crate::config::Config;
use crate::provider::{self, Msg, Role};
use crate::session::Session;
use crate::tools;
use crate::ui;

const MAX_STEPS: usize = 40;
const CONTEXT_WARN_TOKENS: usize = 120_000;

pub struct Agent {
    pub cfg: Config,
    pub msgs: Vec<Msg>,
    pub cwd: PathBuf,
    pub session: Session,
}

impl Agent {
    pub fn new(cfg: Config, msgs: Vec<Msg>, cwd: PathBuf, session: Session) -> Self {
        let mut agent = Self {
            cfg,
            msgs,
            cwd,
            session,
        };
        if agent.msgs.is_empty() {
            agent.msgs.push(Msg::system(system_prompt(&agent.cwd)));
        }
        agent
    }

    pub async fn turn(&mut self, input: &str) -> Result<()> {
        self.push(Msg::user(input)).await;
        let specs = tools::specs();
        let started = Instant::now();

        for step in 0..MAX_STEPS {
            if step > 0 && self.approx_tokens() > CONTEXT_WARN_TOKENS {
                println!(
                    "{}",
                    ui::yellow(&format!(
                        "  context is ~{}k tokens; consider starting a new session",
                        self.approx_tokens() / 1000
                    ))
                );
            }

            let (text, calls) =
                provider::stream_chat(&self.cfg, &self.msgs, &specs, &mut ui::on_event).await?;

            let has_text = !text.is_empty();
            if has_text {
                println!();
            }

            let assistant = Msg {
                role: Role::Assistant,
                content: if has_text { Some(text) } else { None },
                tool_calls: if calls.is_empty() {
                    None
                } else {
                    Some(calls.clone())
                },
                tool_call_id: None,
            };
            self.push(assistant).await;

            if calls.is_empty() {
                ui::turn_done(started.elapsed());
                return Ok(());
            }

            for call in calls {
                let args: serde_json::Value = match serde_json::from_str(&call.function.arguments) {
                    Ok(v) => v,
                    Err(e) => {
                        let bad = format!(
                            "invalid JSON arguments for {}: {e}\nraw: {}",
                            call.function.name, call.function.arguments
                        );
                        ui::on_event(provider::Ev::ToolStart {
                            name: call.function.name.clone(),
                            args: call.function.arguments.clone(),
                        });
                        ui::on_event(provider::Ev::tool_end(
                            &call.function.name,
                            &Err(anyhow::anyhow!("{bad}")),
                        ));
                        self.push(Msg::tool(call.id, bad)).await;
                        continue;
                    }
                };

                ui::on_event(provider::Ev::ToolStart {
                    name: call.function.name.clone(),
                    args: call.function.arguments.clone(),
                });

                let result = tools::run(&call.function.name, &args, &self.cwd).await;
                ui::on_event(provider::Ev::tool_end(&call.function.name, &result));

                let body = match result {
                    Ok(s) => s,
                    Err(e) => format!("Error: {e:#}"),
                };
                self.push(Msg::tool(call.id, body)).await;
            }
        }

        println!(
            "{}",
            ui::yellow(&format!(
                "  stopped after {MAX_STEPS} steps without a final answer"
            ))
        );
        Ok(())
    }

    fn approx_tokens(&self) -> usize {
        self.msgs.iter().map(Msg::approx_tokens).sum()
    }

    async fn push(&mut self, m: Msg) {
        if let Err(e) = self.session.append(&m).await {
            eprintln!("{}", ui::dim(&format!("warning: session write failed: {e:#}")));
        }
        self.msgs.push(m);
    }
}

fn system_prompt(cwd: &std::path::Path) -> String {
    format!(
        "You are runes, a coding agent working in a terminal.

Working directory: {}
Platform: {}

Use the tools to act. Read a file before editing it, and copy old_text verbatim from what you read.
Prefer small, verifiable steps. After changing code, run the project's tests or build command.
Keep replies short: say what you did and what to run next.",
        cwd.display(),
        std::env::consts::OS
    )
}
