//! Text on a grid of cells: wrapping, cutting, and a small editor.

use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Columns that a text needs. A tab counts as one.
pub(super) fn width(text: &str) -> usize {
    text.graphemes(true).map(cell_width).sum()
}

fn cell_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        1
    } else {
        grapheme.width()
    }
}

/// `text` in exactly `columns` columns: cut with `…`, or filled with spaces.
pub(super) fn fit(text: &str, columns: usize) -> String {
    let mut out = cut(text, columns);
    let used = width(&out);
    out.extend(std::iter::repeat_n(' ', columns.saturating_sub(used)));
    out
}

/// `text` in at most `columns` columns, on one line.
pub(super) fn cut(text: &str, columns: usize) -> String {
    let text = text.replace(['\n', '\t'], " ");
    if width(&text) <= columns {
        return text;
    }
    let mut out = String::new();
    let mut used = 1;
    for grapheme in text.graphemes(true) {
        used += cell_width(grapheme);
        if used > columns {
            break;
        }
        out.push_str(grapheme);
    }
    if columns > 0 {
        out.push('…');
    }
    out
}

/// The byte ranges of the rows that `text` needs. Rows break after spaces; a
/// word that is too long breaks anywhere. Spaces can hang over the edge.
pub(super) fn wrap(text: &str, columns: usize) -> Vec<Range<usize>> {
    let columns = columns.max(2);
    let mut rows = Vec::new();
    let mut line_start = 0;
    for line in text.split('\n') {
        let mut start = line_start;
        let mut word = line_start;
        let mut used = 0;
        for (index, grapheme) in line.grapheme_indices(true) {
            let at = line_start + index;
            if grapheme == " " || grapheme == "\t" {
                used += 1;
                word = at + 1;
                continue;
            }
            let size = cell_width(grapheme);
            if used + size > columns {
                let end = if word > start { word } else { at };
                rows.push(start..end);
                start = end;
                word = end;
                used = width(&text[start..at]);
            }
            used += size;
        }
        rows.push(start..line_start + line.len());
        line_start += line.len() + 1;
    }
    rows
}

/// A text with a cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Editor {
    text: String,
    /// Byte position, always between two graphemes.
    cursor: usize,
    /// Column to return to while the cursor moves up and down.
    column: Option<usize>,
    has_lines: bool,
}

impl Editor {
    /// One line, with the cursor at the end.
    pub(super) fn line(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            cursor: text.len(),
            text,
            ..Self::default()
        }
    }

    /// Many lines, with the cursor at the start.
    pub(super) fn lines(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            has_lines: true,
            ..Self::default()
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn insert(&mut self, text: &str) {
        let text = crate::mail::text::clean(text);
        let text = if self.has_lines {
            text
        } else {
            text.replace('\n', " ")
        };
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.column = None;
    }

    /// Row and column of the cursor in `rows`, which [`wrap`] made.
    pub(super) fn position(&self, rows: &[Range<usize>]) -> (usize, usize) {
        let row = rows
            .iter()
            .rposition(|row| row.start <= self.cursor)
            .unwrap_or(0);
        (row, width(&self.text[rows[row].start..self.cursor]))
    }

    /// Use a key. `columns` is the width of the field. Returns whether the
    /// key means something here.
    pub(super) fn key(&mut self, key: KeyEvent, columns: usize) -> bool {
        let is_word = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('w') if is_word => self.remove(self.word_before()),
            KeyCode::Char('u') if is_word => self.remove(self.line_start()),
            KeyCode::Char(_) if is_word => return false,
            KeyCode::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Enter if self.has_lines => self.insert("\n"),
            KeyCode::Backspace if is_word => self.remove(self.word_before()),
            KeyCode::Backspace => self.remove(self.before()),
            KeyCode::Delete => self.remove(self.after()),
            KeyCode::Left if is_word => self.go(self.word_before()),
            KeyCode::Right if is_word => self.go(self.word_after()),
            KeyCode::Left => self.go(self.before()),
            KeyCode::Right => self.go(self.after()),
            KeyCode::Home => self.go(self.line_start()),
            KeyCode::End => self.go(self.line_end()),
            KeyCode::Up if self.has_lines => self.go_rows(-1, columns),
            KeyCode::Down if self.has_lines => self.go_rows(1, columns),
            KeyCode::PageUp if self.has_lines => self.go_rows(-10, columns),
            KeyCode::PageDown if self.has_lines => self.go_rows(10, columns),
            _ => return false,
        }
        true
    }

    fn go(&mut self, to: usize) {
        self.cursor = to;
        self.column = None;
    }

    fn go_rows(&mut self, by: isize, columns: usize) {
        let rows = wrap(&self.text, columns);
        let (row, column) = self.position(&rows);
        let column = *self.column.get_or_insert(column);
        let row = row.saturating_add_signed(by).min(rows.len() - 1);
        let range = rows[row].clone();
        let mut used = 0;
        let mut last = range.start;
        for (index, grapheme) in self.text[range.clone()].grapheme_indices(true) {
            last = range.start + index;
            if used >= column {
                self.cursor = last;
                return;
            }
            used += cell_width(grapheme);
        }
        // The end of a wrapped row is the start of the next one.
        let continues = rows
            .get(row + 1)
            .is_some_and(|next| next.start == range.end);
        self.cursor = if continues { last } else { range.end };
    }

    /// Remove the text between the cursor and `to`.
    fn remove(&mut self, to: usize) {
        let range = self.cursor.min(to)..self.cursor.max(to);
        self.cursor = range.start;
        self.text.replace_range(range, "");
        self.column = None;
    }

    fn before(&self) -> usize {
        let grapheme = self.text[..self.cursor].graphemes(true).next_back();
        self.cursor - grapheme.map_or(0, str::len)
    }

    fn after(&self) -> usize {
        let grapheme = self.text[self.cursor..].graphemes(true).next();
        self.cursor + grapheme.map_or(0, str::len)
    }

    fn word_before(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before
            .char_indices()
            .rfind(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8())
    }

    fn word_after(&self) -> usize {
        let rest = &self.text[self.cursor..];
        let word = rest.len() - rest.trim_start().len();
        rest[word..]
            .find(char::is_whitespace)
            .map_or(self.text.len(), |end| self.cursor + word + end)
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at)
    }
}

/// The first names of a list and the number of the others.
pub(super) fn some_of(names: &[String], most: usize) -> String {
    match names.len().saturating_sub(most) {
        0 => names.join(", "),
        others => format!("{} and {others} more", names[..most].join(", ")),
    }
}

/// "1 message", "2 messages".
pub(super) fn messages(count: usize) -> String {
    match count {
        1 => "1 message".into(),
        count => format!("{count} messages"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, columns: usize) -> Vec<&str> {
        wrap(text, columns)
            .into_iter()
            .map(|row| &text[row])
            .collect()
    }

    fn press(editor: &mut Editor, code: KeyCode) {
        assert!(editor.key(KeyEvent::from(code), 5));
    }

    #[test]
    fn test_wrap_breaks_after_spaces_and_inside_long_words() {
        assert_eq!(rows("", 5), [""]);
        assert_eq!(rows("one two", 5), ["one ", "two"]);
        assert_eq!(rows("abcdefgh", 5), ["abcde", "fgh"]);
        assert_eq!(rows("ab cdefghijk", 5), ["ab ", "cdefg", "hijk"]);
        assert_eq!(rows("a\n\nb\n", 5), ["a", "", "b", ""]);
        assert_eq!(rows("abcde   f", 5), ["abcde   ", "f"]);
    }

    #[test]
    fn test_wrap_counts_wide_characters_as_two_columns() {
        assert_eq!(rows("日本語です", 5), ["日本", "語で", "す"]);
        assert_eq!(rows("👩‍👩‍👧👩‍👩‍👧👩‍👩‍👧", 5), ["👩‍👩‍👧👩‍👩‍👧", "👩‍👩‍👧"]);
    }

    #[test]
    fn test_fit_always_has_the_wanted_width() {
        for text in ["", "abc", "abcdefgh", "日本語です", "a\tb\nc"] {
            for columns in 0..9 {
                assert_eq!(width(&fit(text, columns)), columns, "{text:?} {columns}");
            }
        }
        assert_eq!(fit("abcdefgh", 4), "abc…");
    }

    #[test]
    fn test_some_of_counts_the_names_that_are_left_out() {
        let names = ["a", "b", "c"].map(str::to_string);
        assert_eq!(some_of(&[], 2), "");
        assert_eq!(some_of(&names, 3), "a, b, c");
        assert_eq!(some_of(&names, 2), "a, b and 1 more");
    }

    #[test]
    fn test_editor_inserts_and_removes_whole_graphemes() {
        let mut editor = Editor::line("né👩‍👩‍👧");
        press(&mut editor, KeyCode::Backspace);
        assert_eq!(editor.text(), "né");
        press(&mut editor, KeyCode::Left);
        press(&mut editor, KeyCode::Delete);
        editor.insert("\x1b[31mo\nx");
        assert_eq!(editor.text(), "n[31mo x");
        press(&mut editor, KeyCode::Home);
        press(&mut editor, KeyCode::Backspace);
        assert_eq!(editor.text(), "n[31mo x");
    }

    #[test]
    fn test_editor_moves_by_screen_rows_and_keeps_the_column() {
        let mut editor = Editor::lines("one two three\nx\nlast");
        for _ in 0..3 {
            press(&mut editor, KeyCode::Right);
        }
        let mut rows = Vec::new();
        for _ in 0..5 {
            press(&mut editor, KeyCode::Down);
            rows.push(editor.position(&wrap(editor.text(), 5)));
        }
        assert_eq!(rows, [(1, 3), (2, 3), (3, 1), (4, 3), (4, 3)]);
        press(&mut editor, KeyCode::Up);
        press(&mut editor, KeyCode::Up);
        assert_eq!(editor.position(&wrap(editor.text(), 5)), (2, 3));
    }

    #[test]
    fn test_editor_words() {
        let mut editor = Editor::line("send it now ");
        let control = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        editor.key(control('w'), 80);
        assert_eq!(editor.text(), "send it ");
        editor.key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 80);
        editor.insert("[");
        editor.key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL), 80);
        editor.insert("]");
        assert_eq!(editor.text(), "send [it] ");
        editor.key(control('u'), 80);
        assert_eq!(editor.text(), " ");
        assert!(!editor.key(control('x'), 80));
    }
}
