//! The list of conversations: what it shows, its pages, the selection, and
//! the changes that are on the way to the server. It makes requests and never
//! sends them.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::rows::Rows;
use crate::db::search::SearchHit;
use crate::models::{FolderId, MessageId, MessageSummary};
use crate::ops::{Change, Op};

/// Conversations, or results of a search, in one request.
pub(super) const PAGE: usize = 50;

/// Older mail is loaded when the cursor is this near to the end.
const ROWS_AHEAD: usize = 30;

/// Changes of mail that can be undone.
const MAX_UNDO: usize = 20;

pub(super) const SEEN: &str = "\\Seen";
pub(super) const FLAGGED: &str = "\\Flagged";

/// A request, and the number that comes back with its answer.
pub(super) type Request = (u64, Op);

/// Which mail the list shows.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Source {
    /// The inboxes of all accounts.
    Inbox,
    Folder {
        id: FolderId,
        title: String,
    },
    Search(String),
}

impl Source {
    pub(super) fn title(&self) -> String {
        match self {
            Self::Inbox => "Inbox".into(),
            Self::Folder { title, .. } => title.clone(),
            Self::Search(query) => format!("Search: {query}"),
        }
    }

    pub(super) fn is_search(&self) -> bool {
        matches!(self, Self::Search(_))
    }

    fn request(&self, offset: usize) -> Op {
        let (limit, offset) = (PAGE as i64, offset as i64);
        let folder_id = match self {
            Self::Inbox => None,
            Self::Folder { id, .. } => Some(*id),
            Self::Search(query) => {
                return Op::MessageSearch {
                    query: query.clone(),
                    limit,
                    offset,
                }
            }
        };
        Op::ConversationList {
            folder_id,
            limit,
            offset,
        }
    }

    /// The results of a search are rows of their own, also when they belong
    /// to one conversation.
    fn key(&self, message: &MessageSummary) -> Uuid {
        match message.thread_id {
            Some(id) if !self.is_search() => id.0,
            _ => message.id.0,
        }
    }
}

/// A row: messages of one conversation, newest first.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Conversation {
    pub(super) key: Uuid,
    pub(super) hits: Vec<SearchHit>,
}

impl Conversation {
    pub(super) fn newest(&self) -> &SearchHit {
        &self.hits[0]
    }

    pub(super) fn messages(&self) -> impl Iterator<Item = &MessageSummary> {
        self.hits.iter().map(|hit| &hit.message)
    }
}

pub(super) fn has_flag(message: &MessageSummary, flag: &str) -> bool {
    let mut flags = message.flags.as_slice().iter();
    flags.any(|known| known.eq_ignore_ascii_case(flag))
}

/// Show a new mark before the server has it.
pub(super) fn mark(message: &mut MessageSummary, change: &Change) {
    let Change::Mark { ids, read, starred } = change else {
        return;
    };
    if !ids.contains(&message.id) {
        return;
    }
    let mut flags = message.flags.to_vec();
    for (flag, on) in [(SEEN, read), (FLAGGED, starred)] {
        if let Some(on) = on {
            flags.retain(|known| !known.eq_ignore_ascii_case(flag));
            flags.extend(on.then(|| flag.into()));
        }
    }
    message.flags = flags.into();
}

/// The changes that bring messages back to their folders.
pub(super) fn moves_back(messages: &[MessageSummary]) -> Vec<Change> {
    let mut by_folder: Vec<(FolderId, Vec<MessageId>)> = Vec::new();
    for message in messages {
        let folder = message.folder_id;
        match by_folder.iter_mut().find(|(known, _)| *known == folder) {
            Some((_, ids)) => ids.push(message.id),
            None => by_folder.push((folder, vec![message.id])),
        }
    }
    let change = |(folder, ids): (FolderId, _)| Change::Move {
        ids,
        folder: folder.to_string(),
    };
    by_folder.into_iter().map(change).collect()
}

/// Whether the rows are what the daemon has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    New,
    Loaded,
    Failed,
}

#[derive(Debug)]
pub(super) struct MailList {
    pub(super) source: Source,
    pub(super) rows: Rows<Conversation>,
    pub(super) state: State,
    /// The daemon has newer rows.
    pub(super) is_stale: bool,
    selected: HashSet<Uuid>,
    has_more: bool,
    loading: Option<Loading>,
    /// Changes that the server did not confirm yet. A page that was read
    /// before them must not bring the old state back.
    running: Vec<(u64, Change)>,
    undo: Vec<(u64, Vec<Change>)>,
    last_number: u64,
}

/// Pages that are not complete yet.
#[derive(Debug)]
struct Loading {
    number: u64,
    hits: Vec<SearchHit>,
    offset: usize,
    wanted: usize,
}

impl MailList {
    pub(super) fn new() -> Self {
        Self {
            source: Source::Inbox,
            rows: Rows::default(),
            state: State::New,
            is_stale: false,
            selected: HashSet::new(),
            has_more: false,
            loading: None,
            running: Vec::new(),
            undo: Vec::new(),
            last_number: 0,
        }
    }

    fn next_number(&mut self) -> u64 {
        self.last_number += 1;
        self.last_number
    }

    // ------------------------------------------------------------------
    // Loading
    // ------------------------------------------------------------------

    /// Show other mail.
    pub(super) fn show(&mut self, source: Source) -> Request {
        if self.source != source {
            self.rows = Rows::default();
            self.selected.clear();
            self.state = State::New;
            self.source = source;
        }
        self.load()
    }

    pub(super) fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    /// Load the rows again. What was loading is dropped.
    pub(super) fn load(&mut self) -> Request {
        self.is_stale = false;
        // New mail moves the row of the cursor down.
        let wanted = self.rows.items.len().max(self.rows.cursor + ROWS_AHEAD);
        self.start(Vec::new(), 0, wanted)
    }

    /// Load older mail before the cursor reaches the end.
    pub(super) fn load_more(&mut self) -> Option<Request> {
        let known = self.rows.items.len();
        let is_near_end = self.rows.cursor + ROWS_AHEAD > known;
        if !self.has_more || !is_near_end || self.is_loading() {
            return None;
        }
        let hits = self.rows.items.iter().flat_map(|row| &row.hits);
        Some(self.start(hits.cloned().collect(), known, known + PAGE))
    }

    fn start(&mut self, hits: Vec<SearchHit>, offset: usize, wanted: usize) -> Request {
        let number = self.next_number();
        self.loading = Some(Loading {
            number,
            hits,
            offset,
            wanted,
        });
        (number, self.source.request(offset))
    }

    /// Take a page. Returns the request for the next one, if it is needed.
    pub(super) fn add_page(&mut self, number: u64, page: Vec<SearchHit>) -> Option<Request> {
        let mut loading = self.loading.take_if(|loading| loading.number == number)?;
        let keys = page.iter().map(|hit| self.source.key(&hit.message));
        let received = keys.collect::<HashSet<Uuid>>().len();
        // New mail moves the pages, so that a row can come two times.
        let known: HashSet<MessageId> = loading.hits.iter().map(|hit| hit.message.id).collect();
        let new = page.into_iter().filter(|h| !known.contains(&h.message.id));
        loading.hits.extend(new);
        loading.offset += received;
        let has_more = received >= PAGE;
        if has_more && loading.offset < loading.wanted {
            let request = (number, self.source.request(loading.offset));
            self.loading = Some(loading);
            return Some(request);
        }
        self.has_more = has_more;
        self.state = State::Loaded;
        self.set_rows(loading.hits);
        None
    }

    /// A page did not come.
    pub(super) fn fail(&mut self, number: u64) {
        if self.loading.take_if(|l| l.number == number).is_some() {
            self.state = State::Failed;
        }
    }

    fn set_rows(&mut self, hits: Vec<SearchHit>) {
        let mut rows: Vec<Conversation> = Vec::new();
        let mut known: HashMap<Uuid, usize> = HashMap::new();
        for hit in hits {
            let key = self.source.key(&hit.message);
            let index = *known.entry(key).or_insert(rows.len());
            if index == rows.len() {
                let hits = Vec::new();
                rows.push(Conversation { key, hits });
            }
            rows[index].hits.push(hit);
        }
        self.rows.replace(rows, |row| row.key);
        for (_, change) in &self.running {
            apply(change, &mut self.rows);
        }
        self.forget_gone();
    }

    /// Only what is in the list can be selected.
    fn forget_gone(&mut self) {
        let keys: HashSet<Uuid> = self.rows.items.iter().map(|row| row.key).collect();
        self.selected.retain(|key| keys.contains(key));
    }

    // ------------------------------------------------------------------
    // Cursor and selection
    // ------------------------------------------------------------------

    /// Go to the row after or before an open conversation, which may have
    /// left the list. Returns whether there is one.
    pub(super) fn go_beside(&mut self, open: Uuid, is_next: bool) -> bool {
        let at = self.rows.items.iter().position(|row| row.key == open);
        let target = match (at, is_next) {
            (Some(at), true) => Some(at + 1),
            (None, true) => Some(self.rows.cursor),
            (at, false) => at.unwrap_or(self.rows.cursor).checked_sub(1),
        };
        let target = target.filter(|index| *index < self.rows.items.len());
        if let Some(index) = target {
            self.rows.cursor = index;
        }
        target.is_some()
    }

    pub(super) fn is_selected(&self, row: &Conversation) -> bool {
        self.selected.contains(&row.key)
    }

    pub(super) fn selected(&self) -> usize {
        self.selected.len()
    }

    pub(super) fn clear_selection(&mut self) {
        self.selected.clear();
    }

    /// Select the row under the cursor, or end that, and go to the next row.
    pub(super) fn select(&mut self) {
        if let Some(key) = self.rows.current().map(|row| row.key) {
            if !self.selected.remove(&key) {
                self.selected.insert(key);
            }
            self.rows.go_to(self.rows.cursor + 1);
        }
    }

    /// The messages that a command changes: the selected rows, else the one
    /// under the cursor.
    pub(super) fn targets(&self) -> Vec<MessageSummary> {
        let rows: Vec<&Conversation> = match self.selected.is_empty() {
            true => self.rows.current().into_iter().collect(),
            false => {
                let rows = self.rows.items.iter();
                rows.filter(|row| self.is_selected(row)).collect()
            }
        };
        let messages = rows.into_iter().flat_map(Conversation::messages);
        messages.cloned().collect()
    }

    // ------------------------------------------------------------------
    // Changes
    // ------------------------------------------------------------------

    /// Change mail. The rows change now; if the server refuses, the next
    /// loading brings them back. `undo` is what reverses the change.
    pub(super) fn change(&mut self, change: Change, undo: Vec<Change>) -> Request {
        let number = self.next_number();
        apply(&change, &mut self.rows);
        self.forget_gone();
        if !undo.is_empty() {
            self.undo.push((number, undo));
            let extra = self.undo.len().saturating_sub(MAX_UNDO);
            self.undo.drain(..extra);
        }
        self.running.push((number, change.clone()));
        (number, Op::Change(change))
    }

    /// The server answered. Returns whether the change can be undone.
    pub(super) fn end_change(&mut self, number: u64, is_done: bool) -> bool {
        self.running.retain(|(known, _)| *known != number);
        if !is_done {
            self.undo.retain(|(known, _)| *known != number);
        }
        // What is loading may have been read before the change.
        self.loading = None;
        self.is_stale = true;
        self.undo.iter().any(|(known, _)| *known == number)
    }

    /// What reverses the last change.
    pub(super) fn undo(&mut self) -> Result<Vec<Change>, &'static str> {
        let last = self.undo.last().map(|(number, _)| *number);
        if self.running.iter().any(|(number, _)| Some(*number) == last) {
            return Err("The last change is not done yet. Try again in a moment");
        }
        let (_, changes) = self.undo.pop().ok_or("There is nothing to undo")?;
        Ok(changes)
    }
}

/// Show a change before the server made it.
fn apply(change: &Change, rows: &mut Rows<Conversation>) {
    let leaving = match change {
        Change::Mark { .. } => {
            let hits = rows.items.iter_mut().flat_map(|row| &mut row.hits);
            return hits.for_each(|hit| mark(&mut hit.message, change));
        }
        Change::Archive { ids }
        | Change::Move { ids, .. }
        | Change::Trash { ids }
        | Change::Purge { ids } => ids,
        Change::Send { .. } | Change::Unsubscribe { .. } => return,
    };
    for row in &mut rows.items {
        row.hits.retain(|hit| !leaving.contains(&hit.message.id));
    }
    rows.retain(|row| !row.hits.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AccountId, ThreadId};
    use crate::tui::tests::hit;

    /// Messages from new to old; the number is their conversation.
    fn hits(conversations: &[u128]) -> Vec<SearchHit> {
        let (account, folder) = (AccountId::new(), FolderId::new());
        let hits = conversations.iter().enumerate().map(|(age, number)| {
            let mut hit = hit(account, folder, &format!("S{age}"), age as i64);
            hit.message.thread_id = Some(ThreadId(Uuid::from_u128(*number)));
            hit
        });
        hits.collect()
    }

    fn list(source: Source, hits: &[SearchHit]) -> MailList {
        let mut list = MailList::new();
        let (number, _) = list.show(source);
        assert!(list.add_page(number, hits.to_vec()).is_none());
        list
    }

    fn subjects(list: &MailList) -> Vec<Vec<&str>> {
        let rows = list.rows.items.iter();
        rows.map(|row| row.messages().flat_map(|m| m.subject.as_deref()).collect())
            .collect()
    }

    fn ids(hits: &[&SearchHit]) -> Vec<MessageId> {
        hits.iter().map(|hit| hit.message.id).collect()
    }

    fn offset((_, op): &Request) -> i64 {
        match op {
            Op::ConversationList { offset, .. } | Op::MessageSearch { offset, .. } => *offset,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn test_conversation_is_one_row_but_search_results_stay_alone() {
        let hits = hits(&[1, 2, 1]);
        let list_of = |source| list(source, &hits);
        let inbox = list_of(Source::Inbox);
        assert_eq!(subjects(&inbox), [vec!["S0", "S2"], vec!["S1"]]);
        assert_eq!(inbox.targets().len(), 2);

        let mut search = list_of(Source::Search("x".into()));
        assert_eq!(subjects(&search), [["S0"], ["S1"], ["S2"]]);
        search.select();
        assert_eq!(search.selected(), 1);
        assert_eq!(search.targets()[0].id, hits[0].message.id);
        assert_eq!(search.targets().len(), 1);
    }

    #[test]
    fn test_cursor_stays_on_a_search_result_of_the_same_conversation() {
        let hits = hits(&[1, 1]);
        let mut list = list(Source::Search("x".into()), &hits);
        list.rows.cursor = 1;
        let (number, _) = list.load();
        list.add_page(number, hits.clone());
        assert_eq!(list.rows.cursor, 1);
    }

    #[test]
    fn test_pages_count_conversations_and_end() {
        let numbers: Vec<u128> = (0..PAGE as u128).flat_map(|n| [n, n]).collect();
        let first = hits(&numbers);
        let mut list = list(Source::Inbox, &first);
        assert_eq!(list.rows.items.len(), PAGE);
        assert!(list.load_more().is_none(), "the cursor is far from the end");
        list.rows.cursor = PAGE - 1;
        let more = list.load_more().unwrap();
        assert_eq!(offset(&more), PAGE as i64);
        assert!(list.load_more().is_none(), "one request at a time");

        // Much new mail moved the pages: this one has only known rows.
        let next = list.add_page(more.0, first.clone());
        assert!(next.is_none());
        let more = list.load_more().unwrap();
        assert!(list.add_page(more.0, hits(&[900])).is_none());
        assert_eq!(list.rows.items.len(), PAGE + 1);
        assert!(list.load_more().is_none(), "there is no more");

        let again = list.load();
        assert_eq!(offset(&again), 0);
        let next = list.add_page(again.0, first).unwrap();
        assert_eq!(offset(&next), PAGE as i64);
        assert!(list.add_page(next.0, Vec::new()).is_none());
        assert_eq!(list.rows.items.len(), PAGE);
    }

    #[test]
    fn test_page_of_another_list_is_ignored() {
        let mut list = list(Source::Inbox, &hits(&[1]));
        let (old, _) = list.load();
        let (new, _) = list.show(Source::Search("x".into()));
        assert!(list.rows.items.is_empty());
        list.add_page(old, hits(&[1]));
        list.fail(old);
        assert_eq!(list.state, State::New);
        list.fail(new);
        assert_eq!(list.state, State::Failed);
    }

    #[test]
    fn test_old_page_does_not_bring_moved_mail_back() {
        let all = hits(&[1, 2, 3]);
        let mut list = list(Source::Inbox, &all);
        let archive = |hit| Change::Archive { ids: ids(&[hit]) };
        let (first, _) = list.change(archive(&all[0]), Vec::new());
        let (second, _) = list.change(archive(&all[1]), Vec::new());
        assert!(!list.end_change(first, true));
        assert!(list.is_stale);
        let (number, _) = list.load();
        list.add_page(number, all[1..].to_vec());
        assert_eq!(subjects(&list), [["S2"]]);

        let (number, _) = list.load();
        list.end_change(second, false);
        list.add_page(number, all[2..].to_vec());
        assert_eq!(
            subjects(&list),
            [["S2"]],
            "this page is older than the answer"
        );
        let (number, _) = list.load();
        list.add_page(number, all[1..].to_vec());
        assert_eq!(subjects(&list), [["S1"], ["S2"]]);
    }

    #[test]
    fn test_undo_waits_for_the_last_change_and_forgets_a_refused_one() {
        let all = hits(&[1, 2]);
        let mut list = list(Source::Inbox, &all);
        let mut move_away = |hit: &SearchHit| {
            let undo = moves_back(std::slice::from_ref(&hit.message));
            let ids = ids(&[hit]);
            list.change(Change::Trash { ids }, undo).0
        };
        let (first, second) = (move_away(&all[0]), move_away(&all[1]));
        assert!(list.end_change(first, true));
        assert!(list.undo().unwrap_err().contains("not done yet"));
        assert!(!list.end_change(second, false));
        assert_eq!(
            list.undo().unwrap(),
            [Change::Move {
                ids: ids(&[&all[0]]),
                folder: all[0].message.folder_id.to_string()
            }]
        );
        assert!(list.undo().unwrap_err().contains("nothing"));
    }

    #[test]
    fn test_next_conversation_is_not_skipped_when_the_open_one_left() {
        let all = hits(&[1, 2, 3]);
        let mut list = list(Source::Inbox, &all);
        let open = list.rows.items[1].key;
        list.rows.cursor = 1;
        assert!(list.go_beside(open, true));
        assert_eq!(list.rows.cursor, 2);
        assert!(!list.go_beside(list.rows.items[2].key, true));

        list.rows.cursor = 1;
        let ids = ids(&[&all[1]]);
        list.change(Change::Archive { ids }, Vec::new());
        assert!(list.go_beside(open, true));
        assert_eq!(list.rows.current().unwrap().key, Uuid::from_u128(3));
        assert!(list.go_beside(open, false));
        assert_eq!(list.rows.current().unwrap().key, Uuid::from_u128(1));
        assert!(!list.go_beside(open, false));
    }

    #[test]
    fn test_mark_changes_one_flag_and_keeps_the_others() {
        let mut message = hits(&[1]).remove(0).message;
        message.flags = vec!["\\SEEN", "$Work"].into();
        let change = |ids| Change::Mark {
            ids,
            read: Some(false),
            starred: Some(true),
        };
        let before = message.clone();
        mark(&mut message, &change(vec![MessageId::new()]));
        assert_eq!(message, before);
        mark(&mut message, &change(vec![before.id]));
        assert_eq!(message.flags.as_slice(), ["$Work", FLAGGED]);
    }

    #[test]
    fn test_moves_back_makes_one_change_for_each_folder() {
        let (a, b) = (hits(&[1, 2]), hits(&[3]));
        let messages: Vec<MessageSummary> =
            [&a[0], &b[0], &a[1]].map(|hit| hit.message.clone()).into();
        let expected = [
            Change::Move {
                ids: ids(&[&a[0], &a[1]]),
                folder: a[0].message.folder_id.to_string(),
            },
            Change::Move {
                ids: ids(&[&b[0]]),
                folder: b[0].message.folder_id.to_string(),
            },
        ];
        assert_eq!(moves_back(&messages), expected);
        assert!(moves_back(&[]).is_empty());
    }
}
