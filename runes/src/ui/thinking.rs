//! In-session thinking level selection (`/thinking [level]`).

use runes_protocol::provider::ThinkingLevel;

use super::*;

impl Server {
    pub(super) async fn start_thinking(
        &mut self,
        id: Option<Value>,
        args: &str,
    ) -> Result<(), (i64, String)> {
        let arg = args.trim();
        if !arg.is_empty() {
            let Some(level) = ThinkingLevel::parse(arg) else {
                return Err((
                    code::FAILED,
                    format!(
                        "unknown thinking level {arg:?}. Use: default, off, minimal, low, medium, high, xhigh, max"
                    ),
                ));
            };
            return self
                .start_command(id, |_, reply| Command::SetThinking { level, reply })
                .await;
        }

        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(Command::ThinkingOptions { reply: tx })
            .await
            .is_err()
        {
            return Err((code::FAILED, "the engine stopped".into()));
        }
        let levels = rx
            .await
            .map_err(|_| (code::FAILED, "the engine stopped".into()))?
            .map_err(|e| (code::FAILED, e))?;
        let options: Vec<String> = levels.into_iter().map(|l| l.as_str().into()).collect();
        self.open_thinking_picker(id, options)
    }

    fn open_thinking_picker(
        &mut self,
        id: Option<Value>,
        options: Vec<String>,
    ) -> Result<(), (i64, String)> {
        let choice = self.ask_select("Select thinking level", options);
        let (cancel, mut stop) = watch::channel(false);
        let (reply, rx) = oneshot::channel();
        self.busy = Some(cancel);
        self.command = Some((id.unwrap_or(Value::Null), rx));
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let picked = tokio::select! {
                _ = stop.changed() => Err("thinking selection cancelled".into()),
                result = tokio::time::timeout(Duration::from_secs(60), choice) => {
                    result
                        .map_err(|_| "thinking selection timed out".to_string())
                        .and_then(|r| {
                            r.ok()
                                .flatten()
                                .ok_or_else(|| "thinking selection cancelled".into())
                        })
                }
            };
            let chosen = match picked {
                Ok(raw) => match ThinkingLevel::parse(&raw) {
                    Some(level) => level,
                    None => {
                        let _ = reply.send(Err(format!("unknown thinking level {raw:?}")));
                        return;
                    }
                },
                Err(e) => {
                    let _ = reply.send(Err(e));
                    return;
                }
            };
            let _ = commands
                .send(Command::SetThinking {
                    level: chosen,
                    reply,
                })
                .await;
        });
        Ok(())
    }
}
