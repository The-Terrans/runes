//! Line-by-line REPL for when stdin or stdout is not a terminal (pipes, scripts, CI).

use std::io::Write;

use anyhow::Result;
use tokio::io::AsyncBufReadExt;
use tokio::sync::{mpsc, watch};

use crate::agent::{Command, Event, Outcome};
use crate::commands::{self, Slash, HELP};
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
        // Show anything the agent reported while idle (e.g. repaired tool calls).
        while let Ok(ev) = events.try_recv() {
            printer.print(ev);
        }
        print!("\n{} ", cyan("❯"));
        let _ = std::io::stdout().flush();

        let Some(line) = lines.next_line().await? else {
            println!();
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        if let Some(cmd) = commands::parse(&line) {
            match cmd {
                Slash::Quit => {
                    println!();
                    break;
                }
                Slash::Help => println!("{HELP}"),
                Slash::Tools => {
                    for spec in tools::specs() {
                        println!(
                            "  {} {}",
                            bold(&spec.function.name),
                            dim(&spec.function.description)
                        );
                    }
                }
                Slash::Session => println!("  {}", info.session_path.display()),
                Slash::Clear => {
                    commands.send(Command::Clear).await?;
                    println!("{}", dim("  cleared conversation (session log kept)"));
                }
                Slash::Unknown(name) => println!("{}", dim(&format!("  unknown command /{name}"))),
            }
            continue;
        }

        // Plain mode has no Esc; the sender just has to outlive the turn.
        let (_cancel, cancel_rx) = watch::channel(false);
        commands
            .send(Command::Prompt {
                text: line,
                cancel: cancel_rx,
            })
            .await?;
        while let Some(ev) = events.recv().await {
            let done = matches!(ev, Event::TurnEnd { .. });
            printer.print(ev);
            if done {
                break;
            }
        }
    }
    Ok(())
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
