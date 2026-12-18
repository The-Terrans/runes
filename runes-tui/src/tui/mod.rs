//! Full-screen terminal UI over the runes UI protocol.

pub mod app;
mod input;
#[cfg(test)]
mod login_tests;
mod view;
mod wrap;

use std::collections::HashMap;
use std::io::stdout;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::DefaultTerminal;
use runes_protocol::ui::{method, CommandResult};
use serde_json::json;
use tokio::sync::mpsc;

use crate::client::{Client, Incoming};
use crate::commands::{self, Slash};
use app::{Action, App, Entry};

/// How long quitting waits for runes to stop the turn and hang up.
const QUIT_GRACE: Duration = Duration::from_secs(3);
/// Redraw at least this often, so the elapsed timer moves.
const TICK: Duration = Duration::from_millis(250);

pub async fn run(client: Client, incoming: mpsc::UnboundedReceiver<Incoming>) -> Result<()> {
    let mut app = App::new();
    // Installs a panic hook that restores the terminal, so a crash never leaves it raw.
    let mut terminal = ratatui::try_init()?;
    let _ = execute!(stdout(), EnableBracketedPaste);
    let result = event_loop(&mut terminal, &mut app, client, incoming).await;
    let _ = execute!(stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

/// Requests we sent that need handling when their reply comes.
enum Sent {
    Prompt,
    Command,
    Login,
    Clear,
    /// cancel, quit: nothing to do with the reply.
    Other,
}

struct Loop {
    client: Client,
    sent: HashMap<u64, Sent>,
    quit_by: Option<Instant>,
}

async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    client: Client,
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
) -> Result<()> {
    let mut input = spawn_input_reader();
    let mut tick = tokio::time::interval(TICK);
    let mut l = Loop {
        client,
        sent: HashMap::new(),
        quit_by: None,
    };
    let mut connected = true;

    loop {
        terminal.draw(|f| view::draw(f, app))?;
        if let Some(deadline) = l.quit_by {
            if !connected || Instant::now() >= deadline {
                return Ok(());
            }
        }

        tokio::select! {
            msg = incoming.recv(), if connected => match msg {
                Some(msg) => {
                    l.on_incoming(app, msg);
                    // Text arrives in bursts; draw once per burst, not per delta.
                    while let Ok(msg) = incoming.try_recv() {
                        l.on_incoming(app, msg);
                    }
                }
                None => {
                    connected = false;
                    if l.quit_by.is_none() {
                        app.disconnected();
                    }
                }
            },
            term = input.recv() => match term {
                Some(TermEvent::Key(key)) if key.kind != KeyEventKind::Release => {
                    let action = app.key(key);
                    l.act(app, action);
                }
                Some(TermEvent::Paste(text)) => app.paste(&text),
                Some(_) => {} // resize, focus: the redraw at the top of the loop handles it
                None => return Ok(()), // terminal input is gone
            },
            _ = tick.tick() => {}
        }
    }
}

impl Loop {
    fn on_incoming(&mut self, app: &mut App, msg: Incoming) {
        match msg {
            Incoming::Event(b) => app.apply(b.event),
            Incoming::Question { id, from, question } => app.question(id, from, question),
            Incoming::Notify(n) => app.notify(&n.from, &n.level, &n.text),
            Incoming::LoginUrl { id, provider, url } => {
                if matches!(self.sent.get(&id), Some(Sent::Login)) {
                    app.login_url(&provider, &url);
                }
            }
            Incoming::Reply { id, result } => match (self.sent.remove(&id), result) {
                (Some(Sent::Prompt), Err(e)) => app.refused(&e),
                (Some(kind @ (Sent::Command | Sent::Login)), r) => {
                    if matches!(kind, Sent::Login) {
                        app.clear_login();
                    }
                    app.command_done(r.map(|v| {
                        serde_json::from_value::<CommandResult>(v)
                            .ok()
                            .and_then(|c| c.text)
                    }));
                }
                (Some(Sent::Clear), Ok(_)) => {
                    app.entries.clear();
                    app.entries.push(Entry::Notice(
                        "conversation cleared · the session log keeps everything".into(),
                    ));
                }
                (Some(Sent::Clear), Err(e)) => app.entries.push(Entry::Error(e)),
                _ => {}
            },
        }
    }

    fn send(&mut self, m: &str, params: serde_json::Value, kind: Sent) {
        let id = self.client.request(m, params);
        self.sent.insert(id, kind);
    }

    fn act(&mut self, app: &mut App, action: Action) {
        match action {
            Action::None => {}
            Action::Submit(text) => {
                app.start_turn(text.clone());
                self.send(method::PROMPT, json!({ "text": text }), Sent::Prompt);
            }
            Action::Run { name, args } => {
                let line = if args.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {args}")
                };
                app.start_turn(line);
                let kind = if name == "login" {
                    Sent::Login
                } else {
                    Sent::Command
                };
                self.send(method::COMMAND, json!({ "name": name, "args": args }), kind);
            }
            Action::Answer { id, reply } => self.client.answer(id, reply),
            Action::Cancel => {
                self.send(method::CANCEL, json!({}), Sent::Other);
                app.flash = Some("stopping…".into());
            }
            Action::Quit => self.quit(app),
            Action::Slash(cmd) => match cmd {
                Slash::Quit => self.quit(app),
                Slash::Help => app
                    .entries
                    .push(Entry::Notice(commands::help(&app.commands))),
                Slash::Tools => {
                    let list = app
                        .hello
                        .iter()
                        .flat_map(|h| &h.tools)
                        .map(|t| {
                            let from = if t.from == "runes" {
                                String::new()
                            } else {
                                format!(" ({})", t.from)
                            };
                            format!("{}{from} — {}", t.name, t.description)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    app.entries.push(Entry::Notice(list));
                }
                Slash::Session => {
                    if let Some(h) = &app.hello {
                        app.entries.push(Entry::Notice(format!(
                            "session {} · {}",
                            h.session_id, h.session_path
                        )));
                    }
                }
                Slash::Clear => self.send(method::COMMAND, json!({ "name": "clear" }), Sent::Clear),
                Slash::Compact(focus) => {
                    let line = if focus.is_empty() {
                        "/compact".to_string()
                    } else {
                        format!("/compact {focus}")
                    };
                    // Busy until the reply; Esc cancels it like a turn.
                    app.start_turn(line);
                    self.send(
                        method::COMMAND,
                        json!({ "name": "compact", "args": focus }),
                        Sent::Command,
                    );
                }
                Slash::Unknown(name) => app.entries.push(Entry::Notice(format!(
                    "unknown command /{name} · /help lists commands"
                ))),
            },
        }
    }

    /// Ask runes to stop the turn and exit; leave once it hangs up or the grace runs out.
    fn quit(&mut self, app: &mut App) {
        if self.quit_by.is_none() {
            self.send(method::COMMAND, json!({ "name": "quit" }), Sent::Other);
            app.flash = Some("quitting…".into());
            self.quit_by = Some(Instant::now() + QUIT_GRACE);
        }
    }
}

/// Terminal input is read on a plain thread: `event::read` blocks.
fn spawn_input_reader() -> mpsc::UnboundedReceiver<TermEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if tx.send(ev).is_err() {
                break;
            }
        }
    });
    rx
}
