//! Full-screen terminal UI. Used when stdin and stdout are both terminals.

mod app;
mod input;
mod view;
mod wrap;

use std::io::stdout;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::DefaultTerminal;
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{Command, Event, RunReply};
use crate::commands::{self, Slash};
use crate::provider::Msg;
use crate::tools;
use crate::Info;
use app::{Action, App, Entry};

/// How long quitting waits for a running turn to stop and write its log entries.
const QUIT_GRACE: Duration = Duration::from_secs(2);
/// Redraw at least this often, so the elapsed timer moves.
const TICK: Duration = Duration::from_millis(250);

pub async fn run(
    info: &Info,
    history: &[Msg],
    warning: Option<String>,
    commands: mpsc::Sender<Command>,
    mut events: mpsc::UnboundedReceiver<Event>,
) -> Result<()> {
    let mut app = App::new();
    app.load_history(history);
    if let Some(w) = warning {
        app.entries.push(Entry::Error(w));
    }

    // Installs a panic hook that restores the terminal, so a crash never leaves it raw.
    let mut terminal = ratatui::try_init()?;
    let _ = execute!(stdout(), EnableBracketedPaste);
    let result = event_loop(&mut terminal, &mut app, info, commands, &mut events).await;
    let _ = execute!(stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

struct Turn {
    cancel: Option<watch::Sender<bool>>,
    quit_by: Option<Instant>,
    /// The engine's answer to a running `/command`.
    command: Option<oneshot::Receiver<Result<RunReply, String>>>,
}

async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    info: &Info,
    commands: mpsc::Sender<Command>,
    events: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<()> {
    let mut input = spawn_input_reader();
    let mut tick = tokio::time::interval(TICK);
    let mut turn = Turn {
        cancel: None,
        quit_by: None,
        command: None,
    };
    let mut agent_alive = true;

    loop {
        terminal.draw(|f| view::draw(f, app, info))?;
        if let Some(deadline) = turn.quit_by {
            if app.busy.is_none() || Instant::now() >= deadline {
                return Ok(());
            }
        }

        tokio::select! {
            ev = events.recv(), if agent_alive => match ev {
                Some(ev) => {
                    apply(app, &mut turn, ev);
                    // Text arrives in bursts; draw once per burst, not per delta.
                    while let Ok(ev) = events.try_recv() {
                        apply(app, &mut turn, ev);
                    }
                }
                None => {
                    agent_alive = false;
                    turn.cancel = None;
                    app.agent_gone();
                }
            },
            term = input.recv() => match term {
                Some(TermEvent::Key(key)) if key.kind != KeyEventKind::Release => {
                    let action = app.key(key);
                    act(app, &mut turn, action, info, &commands).await;
                }
                Some(TermEvent::Paste(text)) => app.paste(&text),
                Some(_) => {} // resize, focus: the redraw at the top of the loop handles it
                None => return Ok(()), // terminal input is gone
            },
            r = async { turn.command.as_mut().unwrap().await }, if turn.command.is_some() => {
                turn.command = None;
                let r = r.unwrap_or_else(|_| Err("the agent stopped".into()));
                if !matches!(r, Ok(RunReply { turn: true, .. })) {
                    turn.cancel = None;
                }
                app.command_done(r);
            }
            _ = tick.tick() => {}
        }
    }
}

fn apply(app: &mut App, turn: &mut Turn, ev: Event) {
    let ended = matches!(ev, Event::TurnEnd { .. });
    app.apply(ev);
    if ended {
        turn.cancel = None;
    }
}

async fn act(
    app: &mut App,
    turn: &mut Turn,
    action: Action,
    info: &Info,
    commands: &mpsc::Sender<Command>,
) {
    match action {
        Action::None => {}
        Action::Submit(text) => {
            let (tx, rx) = watch::channel(false);
            app.start_turn(text.clone());
            let sent = commands
                .send(Command::Prompt { text, cancel: rx })
                .await;
            if sent.is_err() {
                app.agent_gone();
                return;
            }
            turn.cancel = Some(tx);
        }
        Action::Run { name, args } => {
            let (tx, rx) = watch::channel(false);
            let (reply_tx, reply_rx) = oneshot::channel();
            let line = if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") };
            app.start_turn(line);
            let sent = commands
                .send(Command::Run {
                    name,
                    args,
                    cancel: rx,
                    reply: reply_tx,
                })
                .await;
            if sent.is_err() {
                app.agent_gone();
                return;
            }
            turn.cancel = Some(tx);
            turn.command = Some(reply_rx);
        }
        Action::Answer { id, reply } => {
            if commands.send(Command::Answer { id, reply }).await.is_err() {
                app.agent_gone();
            }
        }
        Action::Cancel => {
            if let Some(tx) = &turn.cancel {
                let _ = tx.send(true);
                app.flash = Some("stopping…".into());
            }
        }
        Action::Quit => quit(app, turn),
        Action::Slash(cmd) => match cmd {
            Slash::Quit => quit(app, turn),
            Slash::Help => {
                let extra: Vec<(String, String)> = app
                    .commands
                    .iter()
                    .map(|c| (c.name.clone(), format!("{} ({})", c.description, c.from)))
                    .collect();
                app.entries.push(Entry::Notice(commands::help(&extra)));
            }
            Slash::Tools => {
                let list = tools::specs()
                    .into_iter()
                    .map(|t| format!("{} — {}", t.function.name, t.function.description))
                    .collect::<Vec<_>>()
                    .join("\n");
                app.entries.push(Entry::Notice(list));
            }
            Slash::Session => app.entries.push(Entry::Notice(format!(
                "session {} · {}",
                info.session_id,
                info.session_path.display()
            ))),
            Slash::Clear => {
                let _ = commands.send(Command::Clear).await;
                app.entries.clear();
                app.entries.push(Entry::Notice(
                    "conversation cleared · the session log keeps everything".into(),
                ));
            }
            Slash::Unknown(name) => app.entries.push(Entry::Notice(format!(
                "unknown command /{name} · /help lists commands"
            ))),
        },
    }
}

/// Stop any running turn, then leave once it has finished or the grace period runs out.
fn quit(app: &mut App, turn: &mut Turn) {
    if let Some(tx) = &turn.cancel {
        let _ = tx.send(true);
        app.flash = Some("stopping, then quitting…".into());
    }
    turn.quit_by = Some(Instant::now() + QUIT_GRACE);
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
