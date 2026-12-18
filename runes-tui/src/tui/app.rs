//! TUI state and key handling. No terminal I/O here, so it is unit-testable.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use super::input::Editor;
use super::wrap::sanitize;
use runes_protocol::ui::{CommandInfo, Event, Hello, Outcome, Running, ToolState as WireState};
use runes_protocol::{Msg, Role};

use crate::commands::{self, Slash};

pub enum Entry {
    User(String),
    Assistant(String),
    Tool {
        id: String,
        label: String,
        state: ToolState,
    },
    Notice(String),
    /// Visible only while the login request is pending.
    LoginUrl(String),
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
    /// Run a `/command` advertised by the engine.
    Run {
        name: String,
        args: String,
    },
    /// Answer the extension question with this id.
    Answer {
        id: u64,
        reply: Answer,
    },
}

/// What an extension asks the user, from `ui/confirm` or `ui/select`.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    Confirm { text: String },
    Select { title: String, options: Vec<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Confirm(bool),
    Select(Option<String>),
}

/// An extension question waiting for the user.
pub struct Pending {
    pub id: u64,
    pub from: String,
    pub request: Question,
    /// Highlighted option of a `Select` (index into `filtered_options()`).
    pub selected: usize,
    /// Case-insensitive substring filter for `Select`.
    pub filter: String,
}

impl Pending {
    /// Matching options for a `Select`, in their original order.
    pub fn filtered_options(&self) -> Vec<&str> {
        let Question::Select { options, .. } = &self.request else {
            return Vec::new();
        };
        if self.filter.is_empty() {
            return options.iter().map(String::as_str).collect();
        }
        let needle = self.filter.to_ascii_lowercase();
        options
            .iter()
            .map(String::as_str)
            .filter(|o| o.to_ascii_lowercase().contains(&needle))
            .collect()
    }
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
    /// Who we're talking to; `None` until `hello` arrives.
    pub hello: Option<Hello>,
    /// Extension `/commands`, from `hello`.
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
            hello: None,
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

    /// Apply one event from runes to the transcript.
    pub fn apply(&mut self, ev: Event) {
        match ev {
            Event::Hello(h) => {
                self.commands = h.commands.clone();
                self.hello = Some(h);
            }
            Event::Snapshot(snap) => {
                self.load_history(&snap.messages);
                if let Some(r) = snap.running {
                    self.show_running(r);
                }
            }
            // A `/command` can start a turn; a typed prompt already marked us busy.
            Event::TurnStart { .. } => {
                self.busy.get_or_insert_with(Instant::now);
            }
            Event::Text { text } => {
                let t = sanitize(&text);
                match self.entries.last_mut() {
                    Some(Entry::Assistant(text)) => text.push_str(&t),
                    _ => self.entries.push(Entry::Assistant(t)),
                }
            }
            Event::ToolStart { id, name, args } => self.entries.push(Entry::Tool {
                id,
                label: tool_label(&name, &args.to_string()),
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
            Event::Notice { text } => self.entries.push(Entry::Notice(sanitize(&text))),
            Event::Error { text } => self.entries.push(Entry::Error(sanitize(&text))),
            Event::ModelChanged { model } => {
                if let Some(h) = self.hello.as_mut() {
                    h.model = sanitize(&model);
                }
            }
            Event::TurnEnd {
                outcome,
                elapsed_ms,
            } => {
                self.busy = None;
                self.flash = None; // e.g. "stopping…" is done
                let elapsed = Duration::from_millis(elapsed_ms);
                self.entries
                    .push(Entry::TurnEnd(turn_summary(elapsed, outcome)));
            }
        }
    }

    /// A turn that was already running when we connected.
    fn show_running(&mut self, r: Running) {
        let age = Duration::from_millis(now_ms().saturating_sub(r.started_ts));
        self.busy = Some(Instant::now().checked_sub(age).unwrap_or_else(Instant::now));
        self.entries.push(Entry::User(sanitize(&r.prompt)));
        if !r.text.is_empty() {
            self.entries.push(Entry::Assistant(sanitize(&r.text)));
        }
        for t in r.tools {
            let summary = sanitize(&t.summary);
            self.entries.push(Entry::Tool {
                id: t.id,
                label: tool_label(&t.name, &t.args.to_string()),
                state: match t.state {
                    WireState::Running => ToolState::Running,
                    WireState::Ok => ToolState::Ok(summary),
                    WireState::Failed => ToolState::Failed(summary),
                },
            });
        }
    }

    /// `ui/confirm` or `ui/select` from an extension. Answer with `Action::Answer`.
    pub fn question(&mut self, id: u64, from: String, request: Question) {
        self.entries
            .push(Entry::Question(question_text(&from, &request)));
        self.pending.push_back(Pending {
            id,
            from,
            request,
            selected: 0,
            filter: String::new(),
        });
        self.scroll.follow = true;
    }

    pub fn login_url(&mut self, provider: &str, url: &str) {
        self.entries.push(Entry::LoginUrl(sanitize(&format!(
            "Sign in to {provider} · open this link in your browser · Esc cancels\n{url}"
        ))));
        self.scroll.follow = true;
    }

    pub(super) fn clear_login(&mut self) {
        self.entries.retain(|e| !matches!(e, Entry::LoginUrl(_)));
        self.pending.retain(|q| q.from != "runes");
    }

    /// `ui/notify` from an extension.
    pub fn notify(&mut self, from: &str, level: &str, text: &str) {
        let line = sanitize(&format!("{from}: {text}"));
        self.entries.push(if level == "error" {
            Entry::Error(line)
        } else {
            Entry::Notice(line)
        });
    }

    /// The connection to runes is gone; never leave the UI stuck on "working".
    pub fn disconnected(&mut self) {
        self.clear_login();
        self.busy = None;
        self.entries.push(Entry::Error("runes stopped".into()));
    }

    /// A request was refused, e.g. a prompt while runes was busy.
    pub fn refused(&mut self, why: &str) {
        self.busy = None;
        self.entries.push(Entry::Error(sanitize(why)));
    }

    /// runes answered a `/command`. If a turn follows, its `turn_start` marks us busy again.
    pub fn command_done(&mut self, result: Result<Option<String>, String>) {
        self.pending.retain(|q| q.from != "runes");
        self.flash = None;
        self.busy = None;
        match result {
            Err(e) => self.entries.push(Entry::Error(sanitize(&e))),
            Ok(Some(text)) => self.entries.push(Entry::Notice(sanitize(&text))),
            Ok(None) => {}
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
        if let Some(q) = self.pending.front_mut() {
            if matches!(q.request, Question::Select { .. }) {
                q.filter.extend(text.chars().filter(|c| !c.is_control()));
                q.selected = 0;
                return;
            }
        }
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
            if matches!(cmd, Slash::Compact(_)) && self.busy.is_some() {
                self.flash = Some("can't /compact while working · Esc to stop first".into());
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
            Question::Confirm { .. } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => Answer::Confirm(true),
                KeyCode::Char('n' | 'N') | KeyCode::Esc => Answer::Confirm(false),
                _ => return Some(Action::None),
            },
            Question::Select { .. } => {
                let total = match &q.request {
                    Question::Select { options, .. } => options.len(),
                    _ => 0,
                };
                match key.code {
                    KeyCode::Up => {
                        q.selected = q.selected.saturating_sub(1);
                        return Some(Action::None);
                    }
                    KeyCode::Down => {
                        let count = q.filtered_options().len();
                        q.selected = (q.selected + 1).min(count.saturating_sub(1));
                        return Some(Action::None);
                    }
                    KeyCode::PageUp => {
                        q.selected = q.selected.saturating_sub(8);
                        return Some(Action::None);
                    }
                    KeyCode::PageDown => {
                        let count = q.filtered_options().len();
                        q.selected = (q.selected + 8).min(count.saturating_sub(1));
                        return Some(Action::None);
                    }
                    KeyCode::Enter => {
                        let picked = q
                            .filtered_options()
                            .get(q.selected)
                            .map(|s| (*s).to_string());
                        match picked {
                            Some(choice) => Answer::Select(Some(choice)),
                            None => return Some(Action::None),
                        }
                    }
                    KeyCode::Char(c @ '1'..='9') if q.filter.is_empty() && total <= 9 => {
                        let i = c as usize - '1' as usize;
                        match q.filtered_options().get(i) {
                            Some(o) => Answer::Select(Some((*o).to_string())),
                            None => return Some(Action::None),
                        }
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                        q.filter.push(c);
                        q.selected = 0;
                        return Some(Action::None);
                    }
                    KeyCode::Backspace => {
                        q.filter.pop();
                        q.selected = 0;
                        return Some(Action::None);
                    }
                    KeyCode::Esc => Answer::Select(None),
                    _ => return Some(Action::None),
                }
            }
        };
        let q = self.pending.pop_front()?;
        let said = match &reply {
            Answer::Confirm(true) => "yes".to_string(),
            Answer::Confirm(false) => "no".to_string(),
            Answer::Select(Some(c)) => c.clone(),
            Answer::Select(None) => "nothing".to_string(),
        };
        self.entries.push(Entry::Notice(sanitize(&format!(
            "you answered {}: {said}",
            q.from
        ))));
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

fn question_text(from: &str, request: &Question) -> String {
    let text = match request {
        Question::Confirm { text } => format!("{from} asks: {text}"),
        Question::Select { title, options } => {
            if options.len() > 9 {
                format!("{from} asks: {title} ({} options)", options.len())
            } else {
                let mut s = format!("{from} asks: {title}");
                for (i, o) in options.iter().enumerate() {
                    s.push_str(&format!("\n  {}. {o}", i + 1));
                }
                s
            }
        }
    };
    sanitize(&text)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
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
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Action::Submit("fix it".into())
        );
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
            outcome: Outcome::Cancelled,
            elapsed_ms: 0,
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
    fn compact_carries_its_focus_and_waits_while_busy() {
        let mut app = App::new();
        type_str(&mut app, "/compact keep the plan");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Action::Slash(Slash::Compact("keep the plan".into()))
        );
        app.start_turn("go".into());
        type_str(&mut app, "/compact");
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        assert!(app.flash.as_deref().unwrap().starts_with("can't /compact"));
        assert_eq!(app.editor.text(), "/compact", "kept for later");
    }

    #[test]
    fn text_deltas_join_and_tools_update_in_place() {
        let mut app = App::new();
        app.start_turn("go".into());
        app.apply(Event::Text { text: "Hel".into() });
        app.apply(Event::Text { text: "lo".into() });
        app.apply(Event::ToolStart {
            id: "c1".into(),
            name: "bash".into(),
            args: serde_json::json!({"command": "cargo test\n--quiet"}),
        });
        app.apply(Event::ToolEnd {
            id: "c1".into(),
            ok: true,
            summary: "ok".into(),
        });
        app.apply(Event::TurnEnd {
            outcome: Outcome::Cancelled,
            elapsed_ms: 1500,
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
    fn a_snapshot_mid_turn_shows_the_running_turn_and_its_timer() {
        use runes_protocol::ui::{RunningTool, Snapshot};
        let mut app = App::new();
        app.apply(Event::Snapshot(Snapshot {
            messages: vec![Msg::user("earlier")],
            running: Some(Running {
                prompt: "now".into(),
                started_ts: now_ms() - 5_000,
                text: "half a rep".into(),
                tools: vec![RunningTool {
                    id: "c1".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "make"}),
                    state: WireState::Running,
                    summary: String::new(),
                }],
            }),
        }));
        assert!(matches!(&app.entries[0], Entry::User(t) if t == "earlier"));
        assert!(matches!(&app.entries[2], Entry::User(t) if t == "now"));
        assert!(matches!(&app.entries[3], Entry::Assistant(t) if t == "half a rep"));
        assert!(
            matches!(&app.entries[4], Entry::Tool { label, state: ToolState::Running, .. } if label == "bash make")
        );
        let shown = app.busy.unwrap().elapsed();
        assert!(
            shown >= Duration::from_millis(4_900) && shown < Duration::from_secs(7),
            "{shown:?}"
        );
    }

    #[test]
    fn a_command_reply_ends_busy_and_its_turn_start_resumes_it() {
        let mut app = App::new();
        app.start_turn("/deploy".into());
        app.command_done(Ok(Some("deploying".into())));
        assert!(app.busy.is_none());
        assert!(matches!(app.entries.last(), Some(Entry::Notice(t)) if t == "deploying"));
        app.apply(Event::TurnStart {
            prompt: "Deploy it".into(),
        });
        assert!(app.busy.is_some());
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
        let call = runes_protocol::ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: runes_protocol::Function {
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            },
            extra: None,
        };
        app.load_history(&[
            Msg::system("sys"),
            Msg::user("hi"),
            Msg::assistant(String::new(), vec![call]),
            Msg::tool("c1", "Error: missing"),
        ]);
        assert!(matches!(&app.entries[0], Entry::User(t) if t == "hi"));
        assert!(matches!(
            &app.entries[1],
            Entry::Tool { label, state: ToolState::Failed(s), .. } if label == "read a.rs" && s == "Error: missing"
        ));
        assert!(matches!(&app.entries[2], Entry::Notice(_)));
    }

    #[test]
    fn model_changed_updates_hello_model() {
        let mut app = App::new();
        app.apply(Event::Hello(Hello {
            session_id: "s1".into(),
            session_path: "/tmp/s1.jsonl".into(),
            model: "openai/gpt-4o-mini".into(),
            cwd: "/tmp".into(),
            protocol: 1,
            commands: vec![],
            tools: vec![],
        }));
        app.apply(Event::ModelChanged {
            model: "openrouter/openrouter/free".into(),
        });
        assert_eq!(
            app.hello.as_ref().unwrap().model,
            "openrouter/openrouter/free"
        );
    }

    #[test]
    fn large_select_filters_as_you_type_and_does_not_dump_all_options() {
        let mut app = App::new();
        let options: Vec<String> = (0..15)
            .map(|i| format!("openrouter/vendor/model-{i}"))
            .chain(std::iter::once("openrouter/openai/gpt-oss-120b".into()))
            .collect();
        app.question(
            7,
            "runes".into(),
            Question::Select {
                title: "Select model".into(),
                options,
            },
        );
        // Transcript only gets a compact summary line, not all 16 options.
        assert!(matches!(
            app.entries.last(),
            Some(Entry::Question(t)) if t == "runes asks: Select model (16 options)"
        ));
        // Digits filter instead of picking index when > 9 options.
        type_str(&mut app, "120b");
        assert_eq!(
            app.pending.front().unwrap().filtered_options(),
            vec!["openrouter/openai/gpt-oss-120b"]
        );
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Action::Answer {
                id: 7,
                reply: Answer::Select(Some("openrouter/openai/gpt-oss-120b".into())),
            }
        );
    }

    #[test]
    fn select_ignores_enter_when_filter_matches_nothing_and_backspace_recovers() {
        let mut app = App::new();
        app.question(
            3,
            "runes".into(),
            Question::Select {
                title: "Select model".into(),
                options: vec!["openrouter/a".into(), "openrouter/b".into()],
            },
        );
        type_str(&mut app, "zzz");
        assert_eq!(press(&mut app, KeyCode::Enter), Action::None);
        for _ in 0..3 {
            press(&mut app, KeyCode::Backspace);
        }
        assert_eq!(
            press(&mut app, KeyCode::Char('2')),
            Action::Answer {
                id: 3,
                reply: Answer::Select(Some("openrouter/b".into())),
            }
        );
    }
}
