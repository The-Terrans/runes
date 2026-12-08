//! Line wrapping measured in terminal columns, not bytes or chars.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

fn char_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Make model or tool text safe to draw: tabs become spaces, ANSI color codes
/// and other control characters are dropped. Newlines are kept.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            // CSI sequence: ESC [ params... final byte in @..~
            '\x1b' if chars.peek() == Some(&'[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Word-wrap to `width` columns. Newlines start new lines; words longer than a
/// line are split. Leading spaces (indentation) are kept.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();

    for para in text.split('\n') {
        let mut line = String::new();
        let mut cur = 0;
        for (i, word) in para.split(' ').enumerate() {
            let w = self::width(word);
            let sep = usize::from(i > 0);
            if cur + sep + w <= width {
                if sep == 1 {
                    line.push(' ');
                }
                line.push_str(word);
                cur += sep + w;
                continue;
            }
            if cur > 0 {
                lines.push(std::mem::take(&mut line));
                cur = 0;
            }
            for c in word.chars() {
                let cw = char_width(c);
                if cur + cw > width && cur > 0 {
                    lines.push(std::mem::take(&mut line));
                    cur = 0;
                }
                line.push(c);
                cur += cw;
            }
        }
        lines.push(line);
    }
    lines
}

/// Hard-wrap the input box at exactly `width` columns and find where the
/// cursor (a byte offset into `text`) lands, as `(row, col)`.
pub fn wrap_cursor(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut lines = vec![String::new()];
    let (mut row, mut col) = (0, 0);
    let mut at = None;

    for (i, c) in text.char_indices() {
        if i == cursor {
            at = Some((row, col));
        }
        if c == '\n' {
            lines.push(String::new());
            row += 1;
            col = 0;
            continue;
        }
        let cw = char_width(c);
        if col + cw > width {
            lines.push(String::new());
            row += 1;
            col = 0;
        }
        lines[row].push(c);
        col += cw;
    }

    let (mut r, mut c) = at.unwrap_or((row, col));
    // A cursor sitting just past a full line belongs at the start of the next one.
    if c >= width {
        r += 1;
        c = 0;
        if lines.len() <= r {
            lines.push(String::new());
        }
    }
    (lines, (r, c))
}

/// Cut `s` to fit `width` columns, adding `…` if anything was dropped.
pub fn clip(s: &str, width: usize) -> String {
    if self::width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut cur = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if cur + cw + 1 > width {
            break;
        }
        out.push(c);
        cur += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_on_word_boundaries() {
        assert_eq!(wrap("the quick brown fox", 10), ["the quick", "brown fox"]);
    }

    #[test]
    fn keeps_newlines_and_blank_lines() {
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
    }

    #[test]
    fn splits_words_longer_than_the_line() {
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn keeps_indentation() {
        assert_eq!(wrap("  let x = 1;", 40), ["  let x = 1;"]);
    }

    #[test]
    fn counts_wide_characters_as_two_columns() {
        assert_eq!(wrap("日本語テキスト", 6), ["日本語", "テキス", "ト"]);
    }

    #[test]
    fn sanitize_drops_escape_sequences_and_expands_tabs() {
        assert_eq!(sanitize("\x1b[31mred\x1b[0m\tx\r\n"), "red    x\n");
    }

    #[test]
    fn cursor_at_end_of_a_full_line_moves_down() {
        let (lines, at) = wrap_cursor("abcd", 4, 4);
        assert_eq!(lines, ["abcd", ""]);
        assert_eq!(at, (1, 0));
    }

    #[test]
    fn cursor_follows_newlines_and_wraps() {
        let text = "ab\ncdefg";
        let (lines, at) = wrap_cursor(text, text.find('g').unwrap(), 3);
        assert_eq!(lines, ["ab", "cde", "fg"]);
        assert_eq!(at, (2, 1));
    }

    #[test]
    fn clip_adds_ellipsis() {
        assert_eq!(clip("hello world", 6), "hello…");
        assert_eq!(clip("hi", 6), "hi");
    }
}
