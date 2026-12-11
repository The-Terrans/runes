//! The prompt editor: a multi-line text buffer with a cursor and history.
//! `cursor` is always a byte offset on a char boundary.

#[derive(Default)]
pub struct Editor {
    text: String,
    cursor: usize,
    history: Vec<String>,
    /// Index into `history` while browsing it with ↑/↓.
    browsing: Option<usize>,
    /// What was typed before browsing started, restored by ↓ past the newest entry.
    draft: String,
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn insert(&mut self, s: &str) {
        let s = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    pub fn backspace(&mut self) {
        if let Some(prev) = self.prev_boundary() {
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.text.replace_range(self.cursor..next, "");
        }
    }

    pub fn left(&mut self) {
        if let Some(prev) = self.prev_boundary() {
            self.cursor = prev;
        }
    }

    pub fn right(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
    }

    /// Start of the current line.
    pub fn home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    /// End of the current line.
    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    /// Delete the word before the cursor (Ctrl+W).
    pub fn delete_word(&mut self) {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches([' ', '\n']);
        let start = trimmed.rfind([' ', '\n']).map(|i| i + 1).unwrap_or(0);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.browsing = None;
    }

    /// Take the text for sending, remember it in history, and reset.
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.browsing = None;
        self.draft.clear();
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        text
    }

    /// ↑: move up a line, or to the previous history entry when on the first line.
    pub fn up(&mut self) {
        let start = self.line_start(self.cursor);
        if start == 0 {
            self.history_prev();
            return;
        }
        let col = self.text[start..self.cursor].chars().count();
        let prev_start = self.line_start(start - 1);
        self.cursor = self.offset_in_line(prev_start, col);
    }

    /// ↓: move down a line, or to the next history entry when on the last line.
    pub fn down(&mut self) {
        let end = self.line_end(self.cursor);
        if end == self.text.len() {
            self.history_next();
            return;
        }
        let col = self.text[self.line_start(self.cursor)..self.cursor]
            .chars()
            .count();
        self.cursor = self.offset_in_line(end + 1, col);
    }

    fn history_prev(&mut self) {
        let pos = match self.browsing {
            None if self.history.is_empty() => return,
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => return,
            Some(p) => p - 1,
        };
        self.browsing = Some(pos);
        self.set(self.history[pos].clone());
    }

    fn history_next(&mut self) {
        let Some(pos) = self.browsing else { return };
        if pos + 1 < self.history.len() {
            self.browsing = Some(pos + 1);
            self.set(self.history[pos + 1].clone());
        } else {
            self.browsing = None;
            let draft = std::mem::take(&mut self.draft);
            self.set(draft);
        }
    }

    fn set(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
    }

    fn prev_boundary(&self) -> Option<usize> {
        self.text[..self.cursor]
            .char_indices()
            .last()
            .map(|(i, _)| i)
    }

    fn next_boundary(&self) -> Option<usize> {
        self.text[self.cursor..]
            .chars()
            .next()
            .map(|c| self.cursor + c.len_utf8())
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }

    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map(|i| at + i)
            .unwrap_or(self.text.len())
    }

    /// Byte offset of column `col` (in chars) on the line starting at `start`, clamped to its end.
    fn offset_in_line(&self, start: usize, col: usize) -> usize {
        let end = self.line_end(start);
        self.text[start..end]
            .char_indices()
            .nth(col)
            .map(|(i, _)| start + i)
            .unwrap_or(end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> Editor {
        let mut e = Editor::default();
        e.insert(s);
        e
    }

    #[test]
    fn edits_multibyte_text_safely() {
        let mut e = typed("héllo");
        e.left();
        e.left();
        e.left();
        e.backspace(); // removes é
        assert_eq!(e.text(), "hllo");
        e.delete();
        assert_eq!(e.text(), "hlo");
    }

    #[test]
    fn paste_normalizes_line_endings() {
        assert_eq!(typed("a\r\nb\rc").text(), "a\nb\nc");
    }

    #[test]
    fn up_and_down_move_between_lines_keeping_the_column() {
        let mut e = typed("abcdef\nxy\nlonger");
        e.up(); // from end of "longer" (col 6) to end of "xy"
        assert_eq!(&e.text()[..e.cursor()], "abcdef\nxy");
        e.up(); // col 2 on "abcdef"
        assert_eq!(&e.text()[..e.cursor()], "ab");
        e.down();
        assert_eq!(&e.text()[..e.cursor()], "abcdef\nxy");
    }

    #[test]
    fn history_recalls_and_restores_the_draft() {
        let mut e = Editor::default();
        e.insert("first");
        e.take();
        e.insert("second");
        e.take();
        e.insert("draft");

        e.up();
        assert_eq!(e.text(), "second");
        e.up();
        assert_eq!(e.text(), "first");
        e.up(); // already oldest
        assert_eq!(e.text(), "first");
        e.down();
        e.down();
        assert_eq!(e.text(), "draft");
    }

    #[test]
    fn take_skips_blank_and_repeated_entries() {
        let mut e = Editor::default();
        for s in ["same", "same", "   "] {
            e.insert(s);
            e.take();
        }
        e.up();
        assert_eq!(e.text(), "same");
        e.up();
        assert_eq!(e.text(), "same"); // only one entry
    }

    #[test]
    fn delete_word_stops_at_spaces() {
        let mut e = typed("cargo test  ");
        e.delete_word();
        assert_eq!(e.text(), "cargo ");
        e.delete_word();
        assert_eq!(e.text(), "");
    }
}
