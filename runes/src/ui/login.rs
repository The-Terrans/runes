//! Login belongs to one UI connection. Neither its picker nor its link goes through
//! the agent, transcript, extension hooks or broadcast queue.

use super::*;
use crate::ext::auth::{self, Update};

pub(super) struct Login {
    picker: Option<(u64, oneshot::Sender<Option<String>>)>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Login {
    pub fn answer(&mut self, id: &Value, result: &Result<Value, String>) -> bool {
        let Some((picker_id, _)) = &self.picker else {
            return false;
        };
        if id.as_u64() != Some(*picker_id) {
            return false;
        }
        let (_, tx) = self.picker.take().unwrap();
        let choice = result.as_ref().ok().and_then(|v| v["choice"].as_str());
        let _ = tx.send(choice.map(String::from));
        true
    }
}

impl Server {
    pub(super) fn start_login(
        &mut self,
        id: Option<Value>,
        args: &str,
    ) -> Result<(), (i64, String)> {
        let Some(id) = id.filter(|id| !id.is_null()) else {
            return Err((code::INVALID_PARAMS, "login requires a request id".into()));
        };
        let providers = self.host.login_providers();
        if providers.is_empty() {
            return Err((
                code::FAILED,
                "No browser login providers. Enable a provider extension in ~/.runes/config.json and restart runes.".into(),
            ));
        }
        let name = args.trim().to_string();
        let (picker, choice) = if name.is_empty() {
            let picker_id = self.next_id;
            self.next_id += 1;
            let options = providers.iter().map(|p| p.name.clone()).collect();
            self.outbox.line(rpc::request(
                picker_id,
                method::SELECT,
                SelectParams {
                    title: "Sign in to a provider".into(),
                    options,
                    from: "runes".into(),
                },
            ));
            let (tx, rx) = oneshot::channel();
            (Some((picker_id, tx)), Some(rx))
        } else {
            (None, None)
        };
        let (cancel, mut stop) = watch::channel(false);
        let (reply, rx) = oneshot::channel();
        self.busy = Some(cancel);
        self.command = Some((id.clone(), rx));
        let out = self.outbox.clone();
        let cwd = self.cwd.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let name = if let Some(choice) = choice {
                    tokio::select! {
                        _ = stop.changed() => return Err("login cancelled".into()),
                        result = tokio::time::timeout(Duration::from_secs(60), choice) => {
                            result.map_err(|_| "provider selection timed out")?
                                .ok().flatten().ok_or("login cancelled")?
                        }
                    }
                } else {
                    name
                };
                let cfg = providers
                    .iter()
                    .find(|p| p.name == name)
                    .ok_or("Unknown browser provider. Use /login to choose one.")?;
                let report = |update: Update<'_>| {
                    let line = match update {
                        Update::Url(url) => rpc::notification(
                            method::LOGIN_URL,
                            wire::LoginUrl {
                                id: id.clone(),
                                provider: name.clone(),
                                url: url.into(),
                            },
                        ),
                        Update::Progress(text) => rpc::notification(
                            method::NOTIFY,
                            NotifyParams {
                                from: "runes".into(),
                                level: "info".into(),
                                text: text.into(),
                            },
                        ),
                    };
                    out.line(line);
                };
                let (message, _) = auth::execute(cfg, &cwd, "login", false, stop.changed(), report)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(RunReply {
                    text: Some(format!("{message} Current model unchanged.")),
                    turn: false,
                })
            }
            .await;
            let _ = reply.send(result);
        });
        self.login = Some(Login { picker, task });
        Ok(())
    }
}
