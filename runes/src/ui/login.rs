//! Login belongs to one UI connection. Neither its picker nor its link goes through
//! the agent, transcript, extension hooks or broadcast queue.

use super::*;
use crate::ext::auth::{self, Update};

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
        let choice = if name.is_empty() {
            let options = providers.iter().map(|p| p.name.clone()).collect();
            Some(self.ask_select("Sign in to a provider", options))
        } else {
            None
        };
        let (cancel, mut stop) = watch::channel(false);
        let (reply, rx) = oneshot::channel();
        self.busy = Some(cancel);
        self.command = Some((id.clone(), rx));
        let host = self.host.clone();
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
                let (message, models) =
                    auth::execute(cfg, &cwd, "login", false, stop.changed(), report)
                        .await
                        .map_err(|e| e.to_string())?;
                host.set_provider_models(&name, models);
                Ok(RunReply {
                    text: Some(format!("{message} Current model unchanged.")),
                    turn: false,
                })
            }
            .await;
            let _ = reply.send(result);
        });
        self.login = Some(task);
        Ok(())
    }
}
