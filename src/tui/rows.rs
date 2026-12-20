//! A list with a cursor.

use std::ops::Range;

use super::commands::Command;

#[derive(Debug)]
pub(super) struct Rows<T> {
    pub(super) items: Vec<T>,
    pub(super) cursor: usize,
}

impl<T> Default for Rows<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            cursor: 0,
        }
    }
}

impl<T> Rows<T> {
    pub(super) fn current(&self) -> Option<&T> {
        self.items.get(self.cursor)
    }

    /// Show new rows. The cursor stays on its row, also when that row moved.
    pub(super) fn replace<K: PartialEq>(&mut self, items: Vec<T>, key: impl Fn(&T) -> K) {
        let old = self.current().map(&key);
        self.items = items;
        let found = old.and_then(|old| self.items.iter().position(|item| key(item) == old));
        self.go_to(found.unwrap_or(self.cursor));
    }

    /// Remove rows. The cursor goes to the row after a removed one.
    pub(super) fn retain(&mut self, is_kept: impl Fn(&T) -> bool) {
        let before = self.items.iter().take(self.cursor);
        self.cursor = before.filter(|item| is_kept(item)).count();
        self.items.retain(is_kept);
        self.go_to(self.cursor);
    }

    /// Put the cursor on a row, or on the last one if there are fewer.
    pub(super) fn go_to(&mut self, index: usize) {
        self.cursor = index.min(self.items.len().saturating_sub(1));
    }

    pub(super) fn step(&mut self, command: Command, height: usize) {
        self.go_to(moved(self.cursor, command, height));
    }

    /// The part of the list that fits into `height` rows, with the cursor
    /// near the middle.
    pub(super) fn window(&self, height: usize) -> Range<usize> {
        let last_start = self.items.len().saturating_sub(height);
        let start = self.cursor.saturating_sub(height / 2).min(last_start);
        start..(start + height).min(self.items.len())
    }
}

/// Where a command leads from a row. The caller knows the end of the list.
pub(super) fn moved(at: usize, command: Command, height: usize) -> usize {
    let page = height.saturating_sub(1).max(1);
    match command {
        Command::Down => at.saturating_add(1),
        Command::Up => at.saturating_sub(1),
        Command::PageDown => at.saturating_add(page),
        Command::PageUp => at.saturating_sub(page),
        Command::First => 0,
        Command::Last => usize::MAX,
        _ => at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(items: &[u32], cursor: usize) -> Rows<u32> {
        Rows {
            items: items.to_vec(),
            cursor,
        }
    }

    #[test]
    fn test_replace_keeps_the_cursor_on_its_row() {
        let mut rows = rows(&[1, 2, 3], 1);
        rows.replace(vec![9, 8, 2], |n| *n);
        assert_eq!(rows.cursor, 2);
        rows.replace(vec![9, 8], |n| *n);
        assert_eq!(rows.current(), Some(&8));
        rows.replace(Vec::new(), |n| *n);
        assert_eq!(rows.current(), None);
        rows.replace(vec![5], |n| *n);
        assert_eq!(rows.current(), Some(&5));
    }

    #[test]
    fn test_retain_moves_the_cursor_to_the_next_row() {
        for (cursor, is_kept, current) in [
            (2, (|n| *n != 1) as fn(&u32) -> bool, Some(&3)),
            (2, |n| *n != 3, Some(&4)),
            (3, |n| *n != 4, Some(&3)),
            (1, |_| false, None),
        ] {
            let mut rows = rows(&[1, 2, 3, 4], cursor);
            rows.retain(is_kept);
            assert_eq!(rows.current(), current);
        }
    }

    #[test]
    fn test_step_and_window_stay_inside_the_list() {
        let mut rows = rows(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], 0);
        for (command, cursor, window) in [
            (Command::Up, 0, 0..4),
            (Command::PageDown, 3, 1..5),
            (Command::Last, 9, 6..10),
            (Command::Down, 9, 6..10),
            (Command::PageUp, 6, 4..8),
            (Command::First, 0, 0..4),
        ] {
            rows.step(command, 4);
            assert_eq!((rows.cursor, rows.window(4)), (cursor, window));
        }
        assert_eq!(rows.window(0), 0..0);
        assert_eq!(rows.window(99), 0..10);
    }
}
