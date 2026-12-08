//! Line-by-line REPL for when stdin or stdout is not a terminal (pipes, scripts, CI).

use std::io::Write;

use anyhow::Result;
use tokio::io::AsyncBufReadExt;
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::{Command, CommandInfo, Event, Outcome, UiRequest};
use crate::commands::{self, Slash};
use crate::tools;
use crate::Info;

const RESET: &str = "\x1b[0m";

fn dim(s: &str) -> String {
    format!("\x1b[2m{s}{RESET}")
}
fn bold(s: &str) -> String {
    format!("\x1b[1m{s}{RESET}")
}
fn cyan(s: &str) -> String {
    format!("\x1b[36m{s}{RESET}")
}
fn green(s: &str) -> String {
    format!("\x1b[32m{s}{RESET}")
}
fn red(s: &str) -> String {
    format!("\x1b[31m{s}{RESET}")
}
fn yellow(s: &str) -> String {
    format!("\x1b[33m{s}{RESET}")
}

pub async fn run(
    info: &Info,
    resumed_prompts: usize,
    warning: Option<String>,
    commands: mpsc::Sender<Command>,
    mut events: mpsc::UnboundedReceiver<Event>,
) -> Result<()> {
    if let Some(w) = warning {
        eprintln!("warning: {w}");
    }
    banner(info);
    if resumed_prompts > 0 {
        println!("{}", dim(&format!("  resumed: {resumed_prompts} earlier prompt(s)")));
    }

    let mut printer = Printer::default();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("\n{} ", cyan("❯"));
        let _ = std::io::stdout().flush();

        // Keep handling events while waiting for input: extensions can ask or
        // notify at any time, and their questions must be answered at once.
        let line = loop {
            tokio::select! {
                line = lines.next_line() => break line?,
                Some(ev) = events.recv() => handle(&mut printer, ev, &commands).await,
            }
        };
        let Some(line) = line else {
            println!();
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        // Plain mode has no Esc; the sender just has to outlive the turn.
        let (_cancel, cancel_rx) = watch::channel(false);
        match commands::parse(&line) {
            None => {
                commands
                    .send(Command::Prompt {
                        text: line,
                        cancel: cancel_rx,
                    })
                    .await?;
                wait_for_turn_end(&mut printer, &mut events, &commands).await;
            }
            Some(Slash::Quit) => {
                println!();
                break;
            }
            Some(Slash::Help) => println!("{}", commands::help(&printer.commands)),
            Some(Slash::Tools) => {
                for spec in tools::specs() {
                    println!(
                        "  {} {}",
                        bold(&spec.function.name),
                        dim(&spec.function.description)
                    );
                }
            }
            Some(Slash::Session) => println!("  {}", info.session_path.display()),
            Some(Slash::Clear) => {
                commands.send(Command::Clear).await?;
                println!("{}", dim("  cleared conversation (session log kept)"));
            }
            // Not ours: the engine knows the extensions' commands, or says it's unknown.
            Some(Slash::Unknown(name)) => {
                let (reply_tx, mut reply) = oneshot::channel();
                commands
                    .send(Command::Run {
                        name,
                        args: commands::args(&line).to_string(),
                        cancel: cancel_rx,
                        reply: reply_tx,
                    })
                    .await?;
                let result = loop {
                    tokio::select! {
                        r = &mut reply => break r.unwrap_or_else(|_| Err("the agent stopped".into())),
                        Some(ev) = events.recv() => handle(&mut printer, ev, &commands).await,
                    }
                };
                match result {
                    Err(e) => println!("{} {e}", red("error:")),
                    Ok(r) => {
                        if let Some(text) = r.text {
                            println!("{text}");
                        }
                        if r.turn {
                            wait_for_turn_end(&mut printer, &mut events, &commands).await;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

async fn wait_for_turn_end(
    printer: &mut Printer,
    events: &mut mpsc::UnboundedReceiver<Event>,
    commands: &mpsc::Sender<Command>,
) {
    while let Some(ev) = events.recv().await {
        let done = matches!(ev, Event::TurnEnd { .. });
        handle(printer, ev, commands).await;
        if done {
            break;
        }
    }
}

/// Print an event. Questions from extensions get "no" at once: plain mode can't
/// show a dialog, and making them wait 60 s would stall the extension.
async fn handle(printer: &mut Printer, ev: Event, commands: &mpsc::Sender<Command>) {
    if let Event::UiRequest { id, request, .. } = &ev {
        let reply = request.no_answer();
        let _ = commands.send(Command::Answer { id: *id, reply }).await;
    }
    printer.print(ev);
}

fn banner(info: &Info) {
    println!("{} {}", bold("runes"), dim("— rust harness"));
    println!("  {} {}", dim("model   "), info.model);
    println!("  {} {}", dim("endpoint"), info.base_url);
    println!("  {} {}", dim("cwd     "), info.cwd.display());
    println!("  {} {}", dim("session "), info.session_id);
    println!("{}", dim("  /help for commands, ctrl-d to quit"));
}

#[derive(Default)]
struct Printer {
    /// True when streamed text left the cursor mid-line.
    mid_line: bool,
    /// Extension commands, for `/help`.
    commands: Vec<(String, String)>,
}

impl Printer {
    fn print(&mut self, ev: Event) {
        if !matches!(ev, Event::Text(_)) && self.mid_line {
            println!();
            self.mid_line = false;
        }
        match ev {
            Event::Text(t) => {
                print!("{t}");
                let _ = std::io::stdout().flush();
                self.mid_line = !t.ends_with('\n');
            }
            Event::ToolStart { name, args, .. } => {
                println!("  {} {}", yellow("⚙"), bold(&name));
                println!("    {}", dim(&clip(&args, 160)));
            }
            Event::ToolEnd { ok, summary, .. } => {
                let mark = if ok { green("✓") } else { red("✗") };
                println!("  {mark} {}", dim(&summary));
            }
            Event::Notice(n) => println!("{}", yellow(&format!("  {n}"))),
            Event::Error(e) => println!("{} {e}", red("error:")),
            Event::TurnStart { .. } => {}
            Event::Commands(list) => {
                self.commands = list.into_iter().map(|c: CommandInfo| (c.name, c.description)).collect();
            }
            Event::UiRequest { from, request, .. } => {
                let question = match request {
                    UiRequest::Confirm { text } => text,
                    UiRequest::Select { title, .. } => title,
                };
                println!(
                    "{}",
                    yellow(&format!("  {from} asks: {question} · answered no (plain mode has no dialogs)"))
                );
            }
            Event::Notify { from, level, text } => {
                let line = format!("  {from}: {text}");
                println!("{}", if level == "error" { red(&line) } else { yellow(&line) });
            }
            Event::TurnEnd { elapsed, outcome } => {
                let secs = format!("{:.1}s", elapsed.as_secs_f64());
                let note = match outcome {
                    Outcome::Done => secs,
                    Outcome::Cancelled => format!("stopped after {secs}"),
                    Outcome::StepLimit => format!("hit the step limit after {secs}"),
                    Outcome::Failed => format!("failed after {secs}"),
                };
                println!("{}", dim(&format!("  · {note}")));
            }
        }
    }
}

fn clip(s: &str, n: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        flat
    } else {
        let mut out: String = flat.chars().take(n).collect();
        out.push('…');
        out
    }
}
