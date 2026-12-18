//! Drawing. Reads `App`, writes nothing back except scroll sizes.

use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use super::app::{App, Entry, Pending, Question, ToolState};
use super::wrap::{clip, width, wrap, wrap_cursor};

const MAX_INPUT_ROWS: usize = 8;
const PROMPT: &str = "❯ ";

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let selecting = matches!(
        app.pending.front().map(|q| &q.request),
        Some(Question::Select { .. })
    );
    let input_width = (area.width as usize).saturating_sub(width(PROMPT)).max(1);
    let (input_lines, (cur_row, cur_col)) =
        wrap_cursor(app.editor.text(), app.editor.cursor(), input_width);
    let bottom_height = if selecting {
        let q = app.pending.front().unwrap();
        let max_rows = (area.height as usize).saturating_sub(5).clamp(1, 10);
        let visible = q.filtered_options().len().clamp(1, max_rows);
        (visible + 2) as u16
    } else {
        input_lines.len().clamp(1, MAX_INPUT_ROWS) as u16 + 1
    };

    let [header, body, bottom, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(bottom_height),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, header, app);
    draw_transcript(frame, body, app);

    if selecting {
        draw_select(frame, bottom, app.pending.front().unwrap());
    } else {
        let rows = (bottom_height as usize).saturating_sub(1).max(1);
        // Input box: a rule on top, then the text. Scroll it so the cursor stays visible.
        let block = Block::new().borders(Borders::TOP).border_style(dim());
        let inner = block.inner(bottom);
        frame.render_widget(block, bottom);
        let first = cur_row.saturating_sub(rows - 1);
        let lines: Vec<Line> = input_lines
            .iter()
            .enumerate()
            .skip(first)
            .take(rows)
            .map(|(i, l)| {
                let lead = if i == 0 { PROMPT } else { "  " };
                Line::from(vec![
                    Span::styled(lead, Style::new().fg(Color::Cyan)),
                    Span::raw(l.clone()),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
        frame.set_cursor_position(Position::new(
            inner.x + (width(PROMPT) + cur_col) as u16,
            inner.y + (cur_row - first) as u16,
        ));
    }

    draw_footer(frame, footer, app);
}

fn draw_select(frame: &mut Frame, area: Rect, q: &Pending) {
    let Question::Select { title, options } = &q.request else {
        return;
    };
    let matches = q.filtered_options();
    let block = Block::new()
        .borders(Borders::TOP)
        .border_style(Style::new().fg(Color::Yellow));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let cols = inner.width as usize;
    let visible = (inner.height as usize).saturating_sub(1).max(1);
    let header_prefix = format!("{title} ({}/{}) · filter: ", matches.len(), options.len());
    let header = clip(&format!("{header_prefix}{}", q.filter), cols);
    let mut lines = vec![Line::styled(
        header.clone(),
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    )];

    if matches.is_empty() {
        lines.push(Line::styled(clip("  (no matching options)", cols), dim()));
    } else {
        let start = q
            .selected
            .saturating_sub(visible / 2)
            .min(matches.len().saturating_sub(visible));
        let numbered = options.len() <= 9 && q.filter.is_empty();
        for (i, opt) in matches.iter().enumerate().skip(start).take(visible) {
            let lead = if i == q.selected {
                PROMPT.to_string()
            } else if numbered {
                format!("{}. ", i + 1)
            } else {
                "  ".to_string()
            };
            let text = clip(&format!("{lead}{opt}"), cols);
            let style = if i == q.selected {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::styled(text, style));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
    let cur_x = width(&header).min(cols.saturating_sub(1)) as u16;
    frame.set_cursor_position(Position::new(inner.x + cur_x, inner.y));
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let left = match &app.hello {
        Some(h) => format!(
            " runes · {} · {} · {}",
            h.model,
            short_path(&h.cwd),
            h.session_id
        ),
        None => " runes · starting…".to_string(),
    };
    let (right, style) = match app.busy {
        Some(start) => (
            format!("● working {:.1}s ", start.elapsed().as_secs_f64()),
            Style::new().fg(Color::Yellow),
        ),
        None => ("idle ".to_string(), dim()),
    };
    let room = (area.width as usize).saturating_sub(width(&right));
    let left = clip(&left, room);
    let pad = room.saturating_sub(width(&left));
    let line = Line::from(vec![
        Span::styled(left, Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, style),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// A path with the home directory shortened to `~`.
fn short_path(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

fn draw_transcript(frame: &mut Frame, area: Rect, app: &mut App) {
    let lines = transcript_lines(&app.entries, area.width as usize);
    let height = area.height as usize;
    let bottom = lines.len().saturating_sub(height);

    let s = &mut app.scroll;
    s.total = lines.len();
    s.height = height;
    if s.follow || s.top >= bottom {
        s.follow = true;
        s.top = bottom;
    }

    let visible: Vec<Line> = lines.into_iter().skip(s.top).take(height).collect();
    frame.render_widget(Paragraph::new(visible), area);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    if let Some(q) = app.pending.front() {
        let hint = match &q.request {
            Question::Confirm { .. } => format!(" {} asks · y yes · n or Esc no", q.from),
            Question::Select { options, .. } => {
                if options.len() <= 9 && q.filter.is_empty() {
                    " ↑↓ choose · Enter pick · 1-9 pick · type to filter · Esc cancel".to_string()
                } else {
                    " ↑↓/PgUp/PgDn choose · type to filter · Backspace edit · Enter pick · Esc cancel"
                        .to_string()
                }
            }
        };
        let text = clip(&hint, area.width as usize);
        let style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
        frame.render_widget(Paragraph::new(Span::styled(text, style)), area);
        return;
    }
    if let Some(flash) = &app.flash {
        let text = clip(&format!(" {flash}"), area.width as usize);
        let style = Style::new().fg(Color::Yellow);
        frame.render_widget(Paragraph::new(Span::styled(text, style)), area);
        return;
    }
    let text = if !app.scroll.follow {
        " scrolled up · PgDn to return to the bottom"
    } else if app.busy.is_some() {
        " Esc stop · PgUp/PgDn scroll · type ahead, send when done"
    } else {
        " Enter send · Alt+Enter newline · ↑↓ history · PgUp/PgDn scroll · /help · Ctrl+D quit"
    };
    let text = clip(text, area.width as usize);
    frame.render_widget(Paragraph::new(Span::styled(text, dim())), area);
}

/// Turn the transcript into wrapped, styled lines for a given width.
pub fn transcript_lines(entries: &[Entry], cols: usize) -> Vec<Line<'static>> {
    let cols = cols.max(4);
    let mut out: Vec<Line<'static>> = Vec::new();

    for (i, entry) in entries.iter().enumerate() {
        match entry {
            Entry::User(text) => {
                if i > 0 {
                    out.push(Line::default());
                }
                let bold = Style::new().add_modifier(Modifier::BOLD);
                for (j, l) in wrap(text.trim_end(), cols - 2).into_iter().enumerate() {
                    let lead = if j == 0 { PROMPT } else { "  " };
                    out.push(Line::from(vec![
                        Span::styled(
                            lead,
                            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(l, bold),
                    ]));
                }
            }
            Entry::Assistant(text) => {
                for l in wrap(text.trim_end(), cols) {
                    out.push(Line::from(l));
                }
            }
            Entry::Tool { label, state, .. } => {
                let (mark, color, summary) = match state {
                    ToolState::Running => ("⚙", Color::Yellow, ""),
                    ToolState::Ok(s) => ("✓", Color::Green, s.as_str()),
                    ToolState::Failed(s) => ("✗", Color::Red, s.as_str()),
                };
                let head = format!("  {mark} {label}");
                let head = clip(&head, cols);
                let room = cols.saturating_sub(width(&head) + 3);
                let mut spans = vec![Span::styled(head, Style::new().fg(color))];
                if !summary.is_empty() && room > 8 {
                    spans.push(Span::styled(format!(" · {}", clip(summary, room)), dim()));
                }
                out.push(Line::from(spans));
            }
            Entry::LoginUrl(text) => {
                // No indentation or inserted spaces inside the link when selecting across rows.
                for l in wrap(text, cols) {
                    out.push(Line::styled(l, Style::new().fg(Color::Cyan)));
                }
            }
            Entry::Notice(text) => {
                for l in wrap(text, cols - 2) {
                    out.push(Line::styled(format!("  {l}"), dim()));
                }
            }
            Entry::Error(text) => {
                for l in wrap(&format!("error: {text}"), cols) {
                    out.push(Line::styled(l, Style::new().fg(Color::Red)));
                }
            }
            Entry::TurnEnd(text) => out.push(Line::styled(format!("  · {text}"), dim())),
            Entry::Question(text) => {
                let style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
                for (j, l) in wrap(text, cols - 2).into_iter().enumerate() {
                    let lead = if j == 0 { "? " } else { "  " };
                    out.push(Line::styled(format!("{lead}{l}"), style));
                }
            }
        }
    }
    out
}
