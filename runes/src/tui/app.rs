//! TUI state and key handling. No terminal I/O here, so it is unit-testable.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use super::input::Editor;
use super::wrap::sanitize;
use crate::agent::{CommandInfo, Event, Outcome, UiReply, UiRequest};
use crate::commands::{self, Slash};
use crate::provider::{Msg, Role};

pub enum Entry {
    User(String),
    Assistant(String),
    Tool {
        id: String,
        label: String,
        state: ToolState,
    },
    Notice(String),
    Error(String),
    TurnEnd(String),
    /// A question from an extension.
    Question(String),
}

pub enum ToolState {
    Running,
    Ok(String),
    Failed(String),
}

/// What the event loop must do after a key press.
#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Submit(String),
    Cancel,
    Quit,
    Slash(Slash),
    /// Run an extension's `/command`.
    Run { name: String, args: String },
    /// Answer the extension question with this id.
    Answer { id: u64, reply: UiReply },
}

/// An extension question waiting for the user.
pub struct Pending {
    pub id: u64,
    pub from: String,
    pub request: UiRequest,
    /// Highlighted option of a `Select`.
    pub selected: usize,
}

pub struct Scroll {
    /// Stick to the bottom as new text arrives.
    pub follow: bool,
    /// First visible transcript line when not following.
    pub top: usize,
    /// Sizes from the last frame, needed to turn PgUp/PgDn into line counts.
    pub total: usize,
    pub height: usize,
}

pub struct App {
    pub entries: Vec<Entry>,
    pub editor: Editor,
    pub scroll: Scroll,
    /// When the running turn started; `None` while idle.
    pub busy: Option<Instant>,
    /// One-line hint shown in the footer until the next key press.
    pub flash: Option<String>,
    /// Extension questions, oldest first. The first one takes the keyboard.
    pub pending: VecDeque<Pending>,
    /// Extension `/commands`, from `Event::Commands`.
    pub commands: Vec<CommandInfo>,
}

impl App {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            editor: Editor::default(),
            scroll: Scroll {
                follow: true,
                top: 0,
                total: 0,
                height: 0,
            },
            busy: None,
            flash: None,
            pending: VecDeque::new(),
            commands: Vec::new(),
        }
    }

    /// Rebuild the visible transcript from a resumed session.
    pub fn load_history(&mut self, msgs: &[Msg]) {
        for m in msgs {
            let content = m.content.as_deref().map(sanitize).unwrap_or_default();
            match m.role {
                Role::System => {}
                Role::User => self.entries.push(Entry::User(content)),
                Role::Assistant => {
                    if !content.trim().is_empty() {
                        self.entries.push(Entry::Assistant(content));
                    }
                    for call in m.tool_calls.iter().flatten() {
                        self.entries.push(Entry::Tool {
                            id: call.id.clone(),
                            label: tool_label(&call.function.name, &call.function.arguments),
                            state: ToolState::Ok(String::new()),
                        });
                    }
                }
                Role::Tool => {
                    if let Some(id) = &m.tool_call_id {
                        let failed = content.starts_with("Error:")
                            || content.starts_with("Cancelled")
                            || content.starts_with("Not run");
                        let summary = first_line(&content);
                        self.set_tool(
                            id,
                            if failed {
                                ToolState::Failed(summary)
                            } else {
                                ToolState::Ok(summary)
                            },
                        );
                    }
                }
            }
        }
        let prompts = msgs.iter().filter(|m| m.role == Role::User).count();
        if prompts > 0 {
            self.entries.push(Entry::Notice(format!(
                "resumed session · {prompts} earlier prompt(s)"
            )));
        }
    }

    /// Apply one agent event to the transcript.
    pub fn apply(&mut self, ev: Event) {
        match ev {
            // A `/command` can start a turn; a typed prompt already marked us busy.
            Event::TurnStart { .. } => {
                self.busy.get_or_insert_with(Instant::now);
            }
            Event::Commands(list) => self.commands = list,
            Event::UiRequest { id, from, request } => {
                self.entries.push(Entry::Question(question_text(&from, &request)));
                self.pending.push_back(Pending {
                    id,
                    from,
                    request,
                    selected: 0,
                });
                self.scroll.follow = true;
            }
            Event::Notify { from, level, text } => {
                let line = sanitize(&format!("{from}: {text}"));
                self.entries.push(if level == "error" {
                    Entry::Error(line)
                } else {
                    Entry::Notice(line)
                });
            }
            Event::Text(t) => {
                let t = sanitize(&t);
                match self.entries.last_mut() {
                    Some(Entry::Assistant(text)) => text.push_str(&t),
                    _ => self.entries.push(Entry::Assistant(t)),
                }
            }
            Event::ToolStart { id, name, args } => self.entries.push(Entry::Tool {
                id,
                label: tool_label(&name, &args),
                state: ToolState::Running,
            }),
            Event::ToolEnd { id, ok, summary } => {
                let summary = sanitize(&summary);
                self.set_tool(
                    &id,
                    if ok {
                        ToolState::Ok(summary)
                    } else {
                        ToolState::Failed(summary)
                    },
                );
            }
            Event::Notice(n) => self.entries.push(Entry::Notice(sanitize(&n))),
            Event::Error(e) => self.entries.push(Entry::Error(sanitize(&e))),
            Event::TurnEnd { elapsed, outcome } => {
                self.busy = None;
                self.flash = None; // e.g. "stopping…" is done
                self.entries.push(Entry::TurnEnd(turn_summary(elapsed, outcome)));
            }
        }
    }

    /// The agent task is gone; never leave the UI stuck on "working".
    pub fn agent_gone(&mut self) {
        if self.busy.take().is_some() {
            self.entries
                .push(Entry::Error("the agent stopped unexpectedly".into()));
        }
    }

    /// The engine answered a `/command`. If no turn follows, we're idle again.
    pub fn command_done(&mut self, result: Result<crate::agent::RunReply, String>) {
        match result {
            Err(e) => {
                self.entries.push(Entry::Error(sanitize(&e)));
                self.busy = None;
            }
            Ok(r) => {
                if let Some(text) = r.text {
                    self.entries.push(Entry::Notice(sanitize(&text)));
                }
                if !r.turn {
                    self.busy = None;
                }
            }
        }
    }

    pub fn start_turn(&mut self, text: String) {
        self.entries.push(Entry::User(text));
        self.busy = Some(Instant::now());
        self.scroll.follow = true;
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        self.flash = None;
        if let Some(action) = self.question_key(key) {
            return action;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let busy = self.busy.is_some();

        match key.code {
            KeyCode::Char('c') if ctrl => {
                if busy {
                    return Action::Cancel;
                }
                if self.editor.is_empty() {
                    return Action::Quit;
                }
                self.editor.clear();
            }
            KeyCode::Char('d') if ctrl => {
                if self.editor.is_empty() {
                    return Action::Quit;
                }
                self.editor.delete();
            }
            KeyCode::Esc if busy => return Action::Cancel,
            KeyCode::Enter if alt || shift => self.editor.insert("\n"),
            KeyCode::Char('j') if ctrl => self.editor.insert("\n"),
            KeyCode::Enter => return self.submit(),
            KeyCode::Char('a') if ctrl => self.editor.home(),
            KeyCode::Char('e') if ctrl => self.editor.end(),
            KeyCode::Char('u') if ctrl => self.editor.clear(),
            KeyCode::Char('w') if ctrl => self.editor.delete_word(),
            KeyCode::Char(c) if !ctrl && !alt => {
                let mut buf = [0u8; 4];
                self.editor.insert(c.encode_utf8(&mut buf));
            }
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Up => self.editor.up(),
            KeyCode::Down => self.editor.down(),
            KeyCode::PageUp => self.page_up(),
            KeyCode::PageDown => self.page_down(),
            _ => {}
        }
        Action::None
    }

    pub fn paste(&mut self, text: &str) {
        self.flash = None;
        self.editor.insert(text);
    }

    fn submit(&mut self) -> Action {
        if self.editor.text().trim().is_empty() {
            return Action::None;
        }
        if let Some(cmd) = commands::parse(self.editor.text()) {
            if let Slash::Unknown(name) = &cmd {
                if self.commands.iter().any(|c| &c.name == name) {
                    if self.busy.is_some() {
                        self.flash = Some("still working · Esc to stop, or wait".into());
                        return Action::None;
                    }
                    let line = self.editor.take();
                    return Action::Run {
                        name: name.clone(),
                        args: commands::args(&line).to_string(),
                    };
                }
            }
            if cmd == Slash::Clear && self.busy.is_some() {
                self.flash = Some("can't /clear while working · Esc to stop first".into());
                return Action::None;
            }
            self.editor.take();
            return Action::Slash(cmd);
        }
        if self.busy.is_some() {
            self.flash = Some("still working · Esc to stop, or wait".into());
            return Action::None;
        }
        Action::Submit(self.editor.take().trim().to_string())
    }

    /// Keys while an extension question is open. `None` lets the key through:
    /// Ctrl+C and Ctrl+D keep working; everything else answers or is ignored.
    fn question_key(&mut self, key: KeyEvent) -> Option<Action> {
        let q = self.pending.front_mut()?;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        let reply = match &q.request {
            UiRequest::Confirm { .. } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => UiReply::Confirm(true),
                KeyCode::Char('n' | 'N') | KeyCode::Esc => UiReply::Confirm(false),
                _ => return Some(Action::None),
            },
            UiRequest::Select { options, .. } => match key.code {
                KeyCode::Up => {
                    q.selected = q.selected.saturating_sub(1);
                    return Some(Action::None);
                }
                KeyCode::Down => {
                    q.selected = (q.selected + 1).min(options.len().saturating_sub(1));
                    return Some(Action::None);
                }
                KeyCode::Enter => UiReply::Select(options.get(q.selected).cloned()),
                KeyCode::Char(c @ '1'..='9') => {
                    let i = c as usize - '1' as usize;
                    match options.get(i) {
                        Some(o) => UiReply::Select(Some(o.clone())),
                        None => return Some(Action::None),
                    }
                }
                KeyCode::Esc => UiReply::Select(None),
                _ => return Some(Action::None),
            },
        };
        let q = self.pending.pop_front()?;
        let said = match &reply {
            UiReply::Confirm(true) => "yes".to_string(),
            UiReply::Confirm(false) => "no".to_string(),
            UiReply::Select(Some(c)) => c.clone(),
            UiReply::Select(None) => "nothing".to_string(),
        };
        self.entries
            .push(Entry::Notice(sanitize(&format!("you answered {}: {said}", q.from))));
        Some(Action::Answer { id: q.id, reply })
    }

    fn page(&self) -> usize {
        self.scroll.height.saturating_sub(2).max(1)
    }

    fn bottom(&self) -> usize {
        self.scroll.total.saturating_sub(self.scroll.height)
    }

    fn page_up(&mut self) {
        if self.scroll.follow {
            self.scroll.top = self.bottom();
            self.scroll.follow = false;
        }
        self.scroll.top = self.scroll.top.saturating_sub(self.page());
    }

    fn page_down(&mut self) {
        if self.scroll.follow {
            return;
        }
        self.scroll.top += self.page();
        if self.scroll.top >= self.bottom() {
            self.scroll.follow = true;
        }
    }

    fn set_tool(&mut self, id: &str, new: ToolState) {
        for e in self.entries.iter_mut().rev() {
            if let Entry::Tool { id: tid, state, .. } = e {
                if tid == id {
                    *state = new;
                    return;
                }
            }
        }
    }
}

/// A short human label for a tool call: `read src/main.rs`, `bash cargo test`.
pub fn tool_label(name: &str, args: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(args).ok();
    let field = |k: &str| {
        parsed
            .as_ref()
            .and_then(|v| v.get(k))
            .and_then(Value::as_str)
            .map(first_line)
    };
    let detail = match name {
        "read" | "write" | "edit" => field("path"),
        "bash" => field("command"),
        _ => None,
    }
    .unwrap_or_else(|| first_line(args));
    sanitize(&format!("{name} {detail}"))
}

fn first_line(s: &str) -> String {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn question_text(from: &str, request: &UiRequest) -> String {
    let text = match request {
        UiRequest::Confirm { text } => format!("{from} asks: {text}"),
        UiRequest::Select { title, options } => {
            let mut s = format!("{from} asks: {title}");
            for (i, o) in options.iter().enumerate() {
                s.push_str(&format!("\n  {}. {o}", i + 1));
            }
            s
        }
    };
    sanitize(&text)
}

fn turn_summary(elapsed: Duration, outcome: Outcome) -> String {
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    match outcome {
        Outcome::Done => secs,
        Outcome::Cancelled => format!("stopped after {secs}"),
        Outcome::StepLimit => format!("hit the step limit after {secs}"),
        Outcome::Failed => format!("failed after {secs}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(app: &mut App, c: char) -> Action {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    #[test]
    fn enter_submits_trimmed_text_and_clears_the_input() {
        let mut app = App::new();
        type_str(&mut app, " fix it ");
        assert_eq!(press(&mut app, KeyCode::Enter), Action::Submit("fix it".into()));
        assert!(app.editor.is_empty());
    }

    #[test]
    fn alt_enter_and_ctrl_j_insert_newlines() {
        let mut app = App::new();
        type_str(&mut app, "a");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        type_str(&mut app, "b");
        ctrl(&mut app, 'j');
        type_str(&mut app, "c");
        assert_eq!(app.editor.text(), "a\nb\nc");
    }

    #[test]
    fn esc_and_ctrl_c_cancel_only_while_busy() {
        let mut app = App::new();
        assert_eq!(press(&mut app, KeyCode::Esc), Action::None);
        app.start_turn("x".into());
        assert_eq!(press(&mut app, KeyCode::Esc), Action::Cancel);
        assert_eq!(ctrl(&mut app, 'c'), Action::Cancel);
    }

    #[test]
    fn turn_end_clears_the_stopping_hint() {
        let mut app = App::new();
        app.start_turn("x".into());
        app.flash = Some("stopping…".into());
        app.apply(Event::TurnEnd {
            elapsed: Duration::ZERO,
            outcome: Outcome::Cancelled,
        });
        assert!(app.flash.is_none());
    }

    #[test]
    fn enter_while_busy_keeps_the_text_and_explains() {
        let mut app = App::new();
        app.start_turn("x".into());
        type_str(&mut app, "next");
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(app.editor.text(), "next");
        assert!(app.flash.as_deref().unwrap().contains("Esc"));
    }

    #[test]
    fn ctrl_c_clears_input_then_quits() {
        let mut app = App::new();
        type_str(&mut app, "draft");
        assert_eq!(ctrl(&mut app, 'c'), Action::None);
        assert!(app.editor.is_empty());
        assert_eq!(ctrl(&mut app, 'c'), Action::Quit);
    }

    #[test]
    fn slash_commands_are_parsed() {
        let mut app = App::new();
        type_str(&mut app, "/tools");
        assert_eq!(press(&mut app, KeyCode::Enter), Action::Slash(Slash::Tools));
    }

    #[test]
    fn text_deltas_join_and_tools_update_in_place() {
        let mut app = App::new();
        app.start_turn("go".into());
        app.apply(Event::Text("Hel".into()));
        app.apply(Event::Text("lo".into()));
        app.apply(Event::ToolStart {
            id: "c1".into(),
            name: "bash".into(),
            args: r#"{"command":"cargo test\n--quiet"}"#.into(),
        });
        app.apply(Event::ToolEnd {
            id: "c1".into(),
            ok: true,
            summary: "ok".into(),
        });
        app.apply(Event::TurnEnd {
            elapsed: Duration::from_millis(1500),
            outcome: Outcome::Cancelled,
        });

        assert!(matches!(&app.entries[1], Entry::Assistant(t) if t == "Hello"));
        assert!(matches!(
            &app.entries[2],
            Entry::Tool { label, state: ToolState::Ok(s), .. } if label == "bash cargo test" && s == "ok"
        ));
        assert!(matches!(&app.entries[3], Entry::TurnEnd(s) if s == "stopped after 1.5s"));
        assert!(app.busy.is_none());
    }

    #[test]
    fn page_up_stops_following_and_page_down_resumes() {
        let mut app = App::new();
        app.scroll.total = 100;
        app.scroll.height = 20;
        press(&mut app, KeyCode::PageUp);
        assert!(!app.scroll.follow);
        assert_eq!(app.scroll.top, 80 - 18);
        press(&mut app, KeyCode::PageDown);
        assert!(app.scroll.follow);
    }

    #[test]
    fn resumed_history_shows_prompts_and_tool_results() {
        let mut app = App::new();
        let call = crate::provider::ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::provider::Function {
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            },
        };
        app.load_history(&[
            Msg::system("sys"),
            Msg::user("hi"),
            Msg {
                role: Role::Assistant,
                content: None,
                tool_calls: Some(vec![call]),
                tool_call_id: None,
            },
            Msg::tool("c1", "Error: missing"),
        ]);
        assert!(matches!(&app.entries[0], Entry::User(t) if t == "hi"));
        assert!(matches!(
            &app.entries[1],
            Entry::Tool { label, state: ToolState::Failed(s), .. } if label == "read a.rs" && s == "Error: missing"
        ));
        assert!(matches!(&app.entries[2], Entry::Notice(_)));
    }
}
