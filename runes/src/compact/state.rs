//! What the agent knows about sizes: the provider's counts and the model's context window.

use tokio::task::JoinHandle;

use super::{fmt_tokens, window, Settings};
use crate::config::{Config, Kind};
use crate::provider::Usage;
use crate::session::{History, Session};

enum Window {
    Known(u64),
    /// The models-API lookup, started with the run. `saved` is the log's value for
    /// this provider and model, used if the lookup finds nothing.
    Pending {
        task: JoinHandle<Option<u64>>,
        saved: Option<u64>,
    },
    /// Unknown, or unusable: automatic compaction is off for this run.
    Off,
}

pub struct State {
    pub settings: Settings,
    provider: String,
    model: String,
    window: Window,
    /// The provider's count for each assistant message in the history, in order.
    pub usages: Vec<Option<Usage>>,
    /// The newest reply's count. `None` right after compacting or clearing.
    pub last: Option<Usage>,
    /// Set by a compaction: the next count is checked once against the limit.
    check_next: bool,
    warned_no_usage: bool,
}

impl State {
    /// Automatic compaction off; counts from the log, if resumed.
    pub fn new(provider: &str, model: &str, history: &History) -> Self {
        Self {
            settings: Settings::off(),
            provider: provider.to_string(),
            model: model.to_string(),
            window: Window::Off,
            usages: history.usages.clone(),
            last: history.last_usage,
            check_next: false,
            warned_no_usage: false,
        }
    }

    /// Use `settings`, and start finding the window unless config gives it.
    pub fn start(&mut self, settings: Settings, cfg: &Config, history: &History) {
        self.window = match settings.context_tokens {
            _ if !settings.enabled => Window::Off,
            Some(n) => Window::Known(n),
            None => {
                let (url, key, model) =
                    (cfg.base_url.clone(), cfg.api_key.clone(), cfg.model.clone());
                // Only the OpenAI-style models API is known so far.
                let openai = cfg.kind == Kind::OpenAi;
                Window::Pending {
                    task: tokio::spawn(async move {
                        if openai {
                            window::lookup(&url, &key, &model).await
                        } else {
                            None
                        }
                    }),
                    saved: history.window(&cfg.provider, &cfg.model),
                }
            }
        };
        self.settings = settings;
    }

    /// The model's window, once known. Waits for the lookup the first time, saves a
    /// newly reported window in the log, and reports via `notice` when it stays unknown.
    pub async fn window(
        &mut self,
        session: &mut Session,
        notice: &mut (dyn FnMut(String) + Send),
    ) -> Option<u64> {
        if let Window::Pending { task, saved } = &mut self.window {
            let saved = *saved;
            let found = task.await.ok().flatten();
            self.window = match found.or(saved) {
                Some(n) => match self.settings.check_window(n) {
                    Some(problem) => {
                        notice(format!(
                            "automatic compaction is off: {problem} for {}/{}",
                            self.provider, self.model
                        ));
                        Window::Off
                    }
                    None => Window::Known(n),
                },
                None => {
                    notice(format!(
                        "context window of {}/{} is unknown; automatic compaction is \
                         off. Set \"context_tokens\" for it in ~/.runes/config.json to turn it on",
                        self.provider, self.model
                    ));
                    Window::Off
                }
            };
            if let Some(n) = found.filter(|&n| Some(n) != saved) {
                if let Err(e) = session.append_window(&self.provider, &self.model, n).await {
                    notice(format!("session write failed: {e:#}"));
                }
            }
        }
        match self.window {
            Window::Known(n) => Some(n),
            _ => None,
        }
    }

    /// A reply arrived with this count (or none).
    pub fn on_reply(&mut self, usage: Option<Usage>, notice: &mut dyn FnMut(String)) {
        self.usages.push(usage);
        match usage {
            Some(u) => {
                self.last = Some(u);
                if std::mem::take(&mut self.check_next) {
                    if let Window::Known(w) = self.window {
                        if u.total() > self.settings.limit(w) {
                            notice(format!(
                                "conversation is still {} of {} tokens after compaction; the \
                                 newest messages alone are too big",
                                fmt_tokens(u.total()),
                                fmt_tokens(w)
                            ));
                        }
                    }
                }
            }
            None => {
                self.last = None;
                let possible = self.settings.enabled && !matches!(self.window, Window::Off);
                if possible && !std::mem::replace(&mut self.warned_no_usage, true) {
                    notice(
                        "the provider sent no token count; automatic compaction is off until \
                         it does"
                            .into(),
                    );
                }
            }
        }
    }

    /// An assistant message that isn't a full reply (cut off by the user).
    pub fn on_partial(&mut self) {
        self.usages.push(None);
    }

    /// The history became the summary plus `kept_replies` of the old assistant messages.
    pub fn compacted(&mut self, kept_replies: usize) {
        let drop = self.usages.len().saturating_sub(kept_replies);
        self.usages.drain(..drop);
        self.last = None;
        self.check_next = true;
    }

    pub fn clear(&mut self) {
        self.usages.clear();
        self.last = None;
        self.check_next = false;
    }
}
