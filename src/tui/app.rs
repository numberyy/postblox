//! The state of the mail program, and what keys, answers and events do to
//! it. Nothing here waits: a request goes to [`App::calls`], and its answer
//! comes back to [`App::on_answer`].

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::commands::{self, Command, Place};
use super::composer::{AfterSave, Composer};
use super::mail_list::{has_flag, mark, moves_back, Conversation, MailList, Request, Source};
use super::mail_list::{FLAGGED, SEEN};
use super::paths;
use super::pictures::Picture;
use super::rows::{moved, Rows};
use super::rules;
use super::text::{messages, some_of, wrap, Editor};
use super::theme::ThemeName;
use crate::db::senders::Sender;
use crate::ipc::{Event, Topic};
use crate::mail::links::Link;
use crate::mail::unsubscribe::Unsubscribe;
use crate::mail::ReplyKind;
use crate::models::{
    Account, AccountId, Approval, ApprovalState, Attachment, AuditEntry, DraftId, FolderId,
    FolderRole, MessageId, MessageSummary, Rule, SendState, SenderState, SyncStatus,
};
use crate::ops::{
    AttachmentView, Change, DraftView, FolderView, MessageView, Op, Prepared, Preview, ReplySource,
};

/// How long a message stays in the bottom line.
const NOTICE_TIME: Duration = Duration::from_secs(6);

/// A question that did not come from the last key must be visible for this
/// time before a key can say yes to it.
const LOOK_TIME: Duration = Duration::from_millis(400);

/// Time between two refreshes while a lot of mail arrives.
const REFRESH_TIME: Duration = Duration::from_millis(700);

/// Recipients and files that a question names.
const NAMES_IN_QUESTION: usize = 5;

/// Characters of an address that a question shows.
const ADDRESS_IN_QUESTION: usize = 600;

/// A request for the daemon.
#[derive(Debug)]
pub(super) struct Call {
    pub(super) op: Op,
    pub(super) then: Then,
}

/// What to do with the answer of a [`Call`].
#[derive(Debug)]
pub(super) enum Then {
    Show(Part),
    Page(u64),
    /// Show what the person opened, if they did not go on since that visit.
    Open {
        visit: u64,
        what: Opened,
    },
    Saved,
    Sent,
    Unsubscribed,
    /// The person stopped this message.
    Stopped(DraftId),
    /// Mail changed on the server.
    Changed {
        number: u64,
        text: Option<String>,
    },
    /// The file is saved, or the question for its place opens again.
    Exported(Prompt),
    /// Tell the person, and load what the request changed.
    Say {
        text: String,
        part: Part,
    },
    /// Only a failure is interesting.
    Nothing,
}

/// Something that fills the page.
#[derive(Debug)]
pub(super) enum Opened {
    Conversation {
        row: Conversation,
        focus: Option<MessageId>,
    },
    Answer {
        account: AccountId,
        source: ReplySource,
    },
    Draft,
    File,
    Links,
    /// How to leave the mailing list of this message.
    List(MessageId),
}

/// Data that is loaded as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Part {
    Accounts,
    Folders,
    Approvals,
    Senders,
    Drafts,
    Rules,
    Activity,
}

/// An open conversation.
#[derive(Debug)]
pub(super) struct Reader {
    /// The row of the list.
    row: Conversation,
    pub(super) messages: Vec<MessageView>,
    pub(super) is_open: Vec<bool>,
    /// The message that a reply answers.
    pub(super) focus: usize,
    /// Scroll to the focus at the next drawing.
    pub(super) must_show_focus: bool,
    pub(super) scroll: usize,
    /// The width of the rows in `text_rows`.
    columns: usize,
    /// The rows of the text of each message, made when it is first shown.
    text_rows: Vec<Option<Vec<Range<usize>>>>,
}

impl Reader {
    fn new(row: Conversation, messages: Vec<MessageView>, focus: Option<MessageId>) -> Self {
        let last = messages.len().saturating_sub(1);
        let wanted = focus.and_then(|id| messages.iter().position(|m| m.message.head.id == id));
        let is_open = messages
            .iter()
            .enumerate()
            .map(|(index, view)| {
                index == last || Some(index) == wanted || !has_flag(&view.message.head, SEEN)
            })
            .collect();
        Self {
            row,
            text_rows: vec![None; messages.len()],
            messages,
            is_open,
            focus: wanted.unwrap_or(last),
            must_show_focus: true,
            scroll: 0,
            columns: 0,
        }
    }

    /// The text of a message and its rows in `columns`. The rows stay until
    /// the width changes: a text can have 2 MB, and the reader is drawn after
    /// each key.
    pub(super) fn text_rows(&mut self, index: usize, columns: usize) -> (&str, &[Range<usize>]) {
        if columns != self.columns {
            self.columns = columns;
            self.text_rows.fill(None);
        }
        let text = self.messages[index].message.text_body.as_deref();
        let text = text.unwrap_or_default().trim_end();
        let rows = self.text_rows[index].get_or_insert_with(|| wrap(text, columns));
        (text, rows)
    }

    fn step(&mut self, is_next: bool) {
        self.focus = match is_next {
            true => (self.focus + 1).min(self.messages.len() - 1),
            false => self.focus.saturating_sub(1),
        };
        self.is_open[self.focus] = true;
        self.must_show_focus = true;
    }

    fn focused(&self) -> &MessageSummary {
        &self.messages[self.focus].message.head
    }
}

/// What the page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Mail,
    Approvals,
    Senders,
    Drafts,
    Rules,
    Activity,
}

/// The request of an agent that is on the screen.
#[derive(Debug)]
struct Look {
    id: Uuid,
    since: Instant,
    has_seen_end: bool,
}

/// Something in front of the page.
#[derive(Debug)]
pub(super) enum Overlay {
    Help {
        scroll: usize,
    },
    Picker(Picker),
    Prompt(Prompt),
    Confirm {
        text: Vec<String>,
        yes: Confirmed,
        /// A key that was pressed before the person could read the question
        /// is not an answer.
        from: Instant,
    },
}

/// What happens after the person says yes.
#[derive(Debug, Clone)]
pub(super) enum Confirmed {
    Send(Change),
    Purge(Vec<MessageId>),
    Unsubscribe(MessageId),
    DeleteDraft(Option<DraftId>),
    DeleteRule(Uuid),
    BlockSender(String),
    /// Open a file or an address with another program.
    OpenOutside(OsString),
    Quit,
}

/// A list to choose from by typing a part of the name.
#[derive(Debug)]
pub(super) struct Picker {
    pub(super) title: &'static str,
    pub(super) filter: Editor,
    items: Vec<Item>,
    pub(super) cursor: usize,
}

#[derive(Debug, Clone)]
pub(super) struct Item {
    pub(super) text: String,
    pub(super) detail: String,
    choice: Choice,
}

#[derive(Debug, Clone)]
enum Choice {
    Mail(Source),
    Page(Page),
    Run(Command),
    Move {
        targets: Arc<[MessageSummary]>,
        folder: FolderId,
        name: String,
    },
    File(Attachment),
    Link(Link),
    /// Remove this file from the message that the person writes.
    RemoveFile(usize),
    Sender(AccountId),
}

impl Picker {
    fn new(title: &'static str, items: Vec<Item>) -> Self {
        Self {
            title,
            filter: Editor::default(),
            items,
            cursor: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    /// The items whose name has the typed letters in this order. Names that
    /// start with them come first, then names with such a word, then names
    /// that have them without a gap.
    pub(super) fn shown(&self) -> Vec<&Item> {
        let wanted = self.filter.text().to_lowercase();
        let word = format!(" {wanted}");
        let mut shown: Vec<(u8, &Item)> = Vec::new();
        for item in &self.items {
            let text = item.text.to_lowercase();
            let mut letters = text.chars();
            let has_all = wanted
                .chars()
                .filter(|c| !c.is_whitespace())
                .all(|c| letters.any(|letter| letter == c));
            if has_all {
                let rank = match () {
                    () if text.starts_with(&wanted) => 0,
                    () if text.contains(&word) => 1,
                    () if text.contains(&wanted) => 2,
                    () => 3,
                };
                shown.push((rank, item));
            }
        }
        shown.sort_by_key(|(rank, _)| *rank);
        shown.into_iter().map(|(_, item)| item).collect()
    }
}

/// One line that the person types.
#[derive(Debug, Clone)]
pub(super) struct Prompt {
    pub(super) title: &'static str,
    pub(super) help: &'static str,
    pub(super) editor: Editor,
    purpose: Purpose,
}

#[derive(Debug, Clone)]
enum Purpose {
    Search,
    Rule,
    Attach,
    SaveFile(Attachment),
    SaveFiles(MessageId),
}

impl Purpose {
    fn is_path(&self) -> bool {
        match self {
            Self::Attach | Self::SaveFile(_) | Self::SaveFiles(_) => true,
            Self::Search | Self::Rule => false,
        }
    }
}

/// A file of a message.
#[derive(Debug)]
pub(super) struct FileView {
    pub(super) view: AttachmentView,
    pub(super) look: FileLook,
    pub(super) scroll: usize,
}

/// What the page of a file shows.
#[derive(Debug)]
pub(super) enum FileLook {
    /// Nobody knows yet whether it is a picture.
    Loading,
    Text(String),
    Picture(Box<Picture>),
    /// Why there is nothing to see.
    Nothing(String),
}

/// A message in the bottom line.
#[derive(Debug)]
pub(super) struct Notice {
    pub(super) text: String,
    pub(super) is_error: bool,
    until: Instant,
}

/// A message that the person can still stop.
#[derive(Debug, Deserialize)]
struct HeldMessage {
    draft_id: DraftId,
    title: String,
    milliseconds: u64,
}

/// Something that only the loop around the terminal can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Errand {
    /// Make a sound.
    Bell,
    /// Edit the text of the composer in another program.
    Editor,
    /// Open a file or an address with the program of the system.
    Open(OsString),
    /// Read the picture in this file for [`App::show_picture`].
    ReadPicture(PathBuf),
}

/// The mail program.
#[derive(Debug)]
pub(super) struct App {
    pub(super) theme: ThemeName,
    /// `None` until the daemon has answered.
    pub(super) accounts: Option<Vec<Account>>,
    pub(super) folders: Vec<FolderView>,
    pub(super) mail: MailList,
    pub(super) reader: Option<Reader>,
    pub(super) page: Page,
    pub(super) approvals: Rows<Approval>,
    pub(super) senders: Rows<Sender>,
    pub(super) drafts: Rows<DraftView>,
    pub(super) rules: Rows<Rule>,
    pub(super) activity: Rows<AuditEntry>,
    /// Scroll of the request below the list of requests.
    pub(super) approval_scroll: usize,
    pub(super) file: Option<FileView>,
    pub(super) composer: Option<Composer>,
    pub(super) overlay: Option<Overlay>,
    pub(super) notice: Option<Notice>,
    pub(super) is_connected: bool,
    pub(super) has_quit: bool,
    /// Rows of the part that scrolls, and columns of a text field. The
    /// drawing sets them.
    pub(super) height: usize,
    pub(super) columns: usize,
    pub(super) calls: Vec<Call>,
    pub(super) errands: Vec<Errand>,
    /// Time of the current key, answer or tick.
    pub(super) now: Instant,
    look: Option<Look>,
    stale: BTreeSet<Part>,
    refreshed: Option<Instant>,
    visit: u64,
    /// Messages on their way to the mail server.
    sending: usize,
    /// Messages that go out at these times, the newest one last.
    held: Vec<(Instant, HeldMessage)>,
}

impl App {
    pub(super) fn new(theme: ThemeName, now: Instant) -> Self {
        Self {
            theme,
            accounts: None,
            folders: Vec::new(),
            mail: MailList::new(),
            reader: None,
            page: Page::Mail,
            approvals: Rows::default(),
            senders: Rows::default(),
            drafts: Rows::default(),
            rules: Rows::default(),
            activity: Rows::default(),
            approval_scroll: 0,
            file: None,
            composer: None,
            overlay: None,
            notice: None,
            is_connected: false,
            has_quit: false,
            height: 20,
            columns: 80,
            calls: Vec::new(),
            errands: Vec::new(),
            now,
            look: None,
            stale: BTreeSet::new(),
            refreshed: None,
            visit: 0,
            sending: 0,
            held: Vec::new(),
        }
    }

    /// The message that the next undo stops: seconds until it goes out, and
    /// what it is.
    pub(super) fn held(&self) -> Option<(u64, &str)> {
        let (end, message) = self.held.last()?;
        let left = end.saturating_duration_since(self.now);
        Some((left.as_millis().div_ceil(1000) as u64, &message.title))
    }

    /// Where the keys go, apart from an overlay.
    pub(super) fn place(&self) -> Place {
        match self.page {
            _ if self.composer.is_some() => Place::Composer,
            _ if self.file.is_some() => Place::File,
            Page::Mail if self.reader.is_some() => Place::Reader,
            Page::Mail if self.mail.source != Source::Inbox => Place::Conversations,
            page => page.place(),
        }
    }

    pub(super) fn email(&self, id: AccountId) -> &str {
        email(self.accounts(), id)
    }

    pub(super) fn accounts(&self) -> &[Account] {
        self.accounts.as_deref().unwrap_or_default()
    }

    /// The daemon said that there is no account.
    pub(super) fn has_no_account(&self) -> bool {
        self.accounts.as_ref().is_some_and(Vec::is_empty)
    }

    /// The requests of agents that the person did not decide.
    pub(super) fn waiting(&self) -> impl Iterator<Item = &Approval> {
        let approvals = self.approvals.items.iter();
        approvals.filter(|approval| is_waiting(approval))
    }

    pub(super) fn waiting_approvals(&self) -> usize {
        self.waiting().count()
    }

    fn call(&mut self, op: Op, then: Then) {
        self.calls.push(Call { op, then });
    }

    pub(super) fn say(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            is_error: false,
            until: self.now + NOTICE_TIME,
        });
    }

    pub(super) fn complain(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            is_error: true,
            until: self.now + NOTICE_TIME * 2,
        });
    }

    // ------------------------------------------------------------------
    // Loading
    // ------------------------------------------------------------------

    /// The daemon is there: load everything.
    pub(super) fn connected(&mut self) {
        self.is_connected = true;
        self.reload_all();
        self.refresh();
    }

    pub(super) fn reload_all(&mut self) {
        self.mail.is_stale = true;
        self.stale.extend([
            Part::Accounts,
            Part::Folders,
            Part::Approvals,
            Part::Senders,
            Part::Drafts,
            Part::Rules,
            Part::Activity,
        ]);
    }

    /// Called several times in a second. Returns whether the screen changed.
    pub(super) fn on_tick(&mut self) -> bool {
        let is_over = self.notice.as_ref().is_some_and(|n| n.until < self.now);
        if is_over {
            self.notice = None;
        }
        if self
            .waiting()
            .any(|request| request.expires_at <= Utc::now())
        {
            self.stale.insert(Part::Approvals);
        }
        let is_early = |last| self.now.duration_since(last) < REFRESH_TIME;
        if self.is_connected && !self.refreshed.is_some_and(is_early) {
            self.refresh();
        }
        let has_countdown = !self.held.is_empty();
        self.held.retain(|(end, _)| *end > self.now);
        // Kitty before version 0.51 shows a new picture only at the next change.
        let has_picture =
            matches!(&self.file, Some(file) if matches!(file.look, FileLook::Picture(_)));
        is_over || has_picture || has_countdown
    }

    /// Load what changed.
    fn refresh(&mut self) {
        self.refreshed = Some(self.now);
        for part in std::mem::take(&mut self.stale) {
            self.load(part);
        }
        if self.mail.is_stale && !self.mail.is_loading() {
            let request = self.mail.load();
            self.load_page(request);
        }
    }

    fn load(&mut self, part: Part) {
        let op = match part {
            Part::Accounts => Op::AccountList {},
            Part::Folders => Op::FolderList {},
            Part::Approvals => Op::ApprovalList { state: None },
            Part::Senders => Op::SenderList {
                state: SenderState::New,
            },
            Part::Drafts => Op::DraftList { account: None },
            Part::Rules => Op::RuleList {},
            Part::Activity => Op::AuditList { limit: 200 },
        };
        self.call(op, Then::Show(part));
    }

    fn load_page(&mut self, (number, op): Request) {
        self.call(op, Then::Page(number));
    }

    fn load_more(&mut self) {
        if let Some(request) = self.mail.load_more() {
            self.load_page(request);
        }
    }

    fn show_source(&mut self, source: Source) {
        self.show(Page::Mail);
        let request = self.mail.show(source);
        self.load_page(request);
    }

    fn show(&mut self, page: Page) {
        self.leave();
        self.page = page;
        self.reader = None;
        self.file = None;
        match page {
            Page::Mail => {}
            Page::Approvals => self.load(Part::Approvals),
            Page::Senders => self.load(Part::Senders),
            Page::Drafts => self.load(Part::Drafts),
            Page::Rules => self.load(Part::Rules),
            Page::Activity => self.load(Part::Activity),
        }
    }

    /// The person goes on. What they asked for before must not open now.
    fn leave(&mut self) {
        self.visit += 1;
    }

    fn open_later(&mut self, op: Op, what: Opened) {
        self.leave();
        let visit = self.visit;
        self.call(op, Then::Open { visit, what });
    }

    // ------------------------------------------------------------------
    // Answers and events
    // ------------------------------------------------------------------

    pub(super) fn on_answer(&mut self, then: Then, answer: Result<Value, String>) {
        let result = match answer {
            Ok(data) => self.accept(then, data).map_err(|error| error.to_string()),
            Err(error) => Err(self.fail(then, error)),
        };
        if let Err(error) = result {
            self.complain(error);
        }
    }

    fn accept(&mut self, then: Then, data: Value) -> Result<(), serde_json::Error> {
        match then {
            Then::Show(part) => self.show_part(part, data)?,
            Then::Page(number) => {
                let next = self.mail.add_page(number, read(data)?);
                if let Some(request) = next {
                    self.load_page(request);
                }
            }
            Then::Open { visit, what } if visit == self.visit => self.show_opened(what, data)?,
            Then::Open { .. } | Then::Nothing => {}
            Then::Saved => self.draft_saved(&read(data)?),
            Then::Sent => {
                self.sending -= 1;
                match data["warning"].as_str() {
                    Some(warning) => self.complain(warning),
                    None if data["status"] == "done" => self.say("Sent"),
                    None => {}
                }
            }
            Then::Unsubscribed if data["status"] == "done" => {
                self.say("You asked the list to stop. It can take some days");
            }
            Then::Unsubscribed => {}
            Then::Stopped(id) if self.composer.is_none() => {
                self.say("It was not sent. Here is the draft");
                self.open_later(Op::DraftGet { id }, Opened::Draft);
            }
            Then::Stopped(_) => self.say("It was not sent. It is in Drafts"),
            Then::Changed { number, text } => {
                let has_undo = self.mail.end_change(number, true);
                if let Some(text) = text {
                    let undo = if has_undo { ". Undo: z" } else { "" };
                    self.say(format!("{text}{undo}"));
                }
            }
            Then::Exported(prompt) => {
                let place = prompt.editor.text();
                self.say(match data.as_array() {
                    Some(files) => format!("Saved {} files in {place}", files.len()),
                    None => format!("Saved: {place}"),
                });
            }
            Then::Say { text, part } => {
                self.stale.insert(part);
                self.say(text);
            }
        }
        Ok(())
    }

    /// Put back what was shown before the request. Returns the text for the
    /// person.
    fn fail(&mut self, then: Then, error: String) -> String {
        match then {
            Then::Page(number) => self.mail.fail(number),
            Then::Saved => {
                if let Some(composer) = &mut self.composer {
                    composer.save_failed();
                }
            }
            Then::Sent => {
                self.sending -= 1;
                self.stale.insert(Part::Drafts);
                return format!("{error}. The message is in Drafts");
            }
            Then::Changed { number, .. } => {
                self.mail.end_change(number, false);
            }
            Then::Exported(prompt) if self.overlay.is_none() => {
                self.overlay = Some(Overlay::Prompt(prompt));
            }
            Then::Say { part, .. } => {
                self.stale.insert(part);
            }
            Then::Show(_)
            | Then::Open { .. }
            | Then::Exported(_)
            | Then::Stopped(_)
            | Then::Unsubscribed
            | Then::Nothing => {}
        }
        error
    }

    fn show_part(&mut self, part: Part, data: Value) -> Result<(), serde_json::Error> {
        match part {
            Part::Accounts => self.accounts = Some(read(data)?),
            Part::Folders => self.folders = read(data)?,
            Part::Approvals => {
                // Waiting requests first, in the order in which they came.
                let all: Vec<Approval> = read(data)?;
                let (mut rows, done): (Vec<_>, Vec<_>) = all.into_iter().partition(is_waiting);
                rows.extend(done.into_iter().rev());
                let has_waiting = rows.first().is_some_and(is_waiting);
                self.approvals.replace(rows, |approval| approval.id);
                if has_waiting && !self.approvals.current().is_some_and(is_waiting) {
                    self.approvals.go_to(0);
                }
            }
            Part::Senders => {
                let key = |sender: &Sender| sender.address.clone();
                self.senders.replace(read(data)?, key);
            }
            Part::Drafts => self.drafts.replace(read(data)?, |d: &DraftView| d.draft.id),
            Part::Rules => self.rules.replace(read(data)?, |rule| rule.id),
            Part::Activity => self.activity.replace(read(data)?, |entry| entry.id),
        }
        Ok(())
    }

    fn show_opened(&mut self, what: Opened, data: Value) -> Result<(), serde_json::Error> {
        match what {
            Opened::Conversation { row, focus } => {
                let messages = match data.is_array() {
                    true => read(data)?,
                    false => vec![read(data)?],
                };
                self.read(row, messages, focus);
            }
            Opened::Answer { account, source } => {
                let Prepared {
                    prefill,
                    attachments,
                } = read(data)?;
                let composer = Composer::answer(account, source, prefill, attachments);
                self.composer = Some(composer);
            }
            Opened::Draft => {
                let composer = Composer::edit(read(data)?);
                if let Some((_, reason)) = composer.locked() {
                    self.say(reason);
                }
                self.composer = Some(composer);
            }
            Opened::File => {
                let mut view: AttachmentView = read(data)?;
                self.file = Some(FileView {
                    look: match view.text.take() {
                        Some(text) => FileLook::Text(text),
                        None => FileLook::Loading,
                    },
                    view,
                    scroll: 0,
                });
                self.read_picture();
            }
            Opened::Links => self.pick_link(read(data)?),
            Opened::List(id) => self.ask_unsubscribe(id, read(data)?),
        }
        Ok(())
    }

    pub(super) fn on_event(&mut self, event: &Event) {
        match event.topic {
            Topic::MailNew => {
                self.mail.is_stale = true;
                self.stale.extend([Part::Folders, Part::Senders]);
                let thread = event.data["thread_id"].as_str();
                let is_open = self.reader.as_ref().is_some_and(|reader| {
                    let open = reader.focused().thread_id.map(|id| id.to_string());
                    open.is_some() && open.as_deref() == thread
                });
                if is_open {
                    self.say("A new message arrived in this conversation");
                }
            }
            Topic::MailUpdated => {
                self.mail.is_stale = true;
                self.stale.insert(Part::Folders);
            }
            Topic::AccountSynced => {
                self.mail.is_stale = true;
                let parts = [Part::Accounts, Part::Folders, Part::Senders];
                self.stale.extend(parts);
            }
            Topic::SyncState => {
                self.stale.insert(Part::Accounts);
            }
            Topic::DraftUpdated => {
                // A change of a draft ends the request to send it.
                self.stale.extend([Part::Drafts, Part::Approvals]);
            }
            Topic::ApprovalRequested => {
                self.stale.insert(Part::Approvals);
                self.errands.push(Errand::Bell);
                match (self.place(), &self.overlay) {
                    (Place::Approvals, None) => {}
                    (Place::Composer, _) | (_, Some(_)) => {
                        self.say("An agent asks for your approval");
                    }
                    _ => self.say("An agent asks for your approval. Look: A"),
                }
            }
            Topic::ApprovalDecided => {
                self.stale.extend([Part::Approvals, Part::Drafts]);
            }
            Topic::SendHeld => {
                if let Ok(message) = HeldMessage::deserialize(&event.data) {
                    let end = self.now + Duration::from_millis(message.milliseconds);
                    self.held.push((end, message));
                }
            }
            Topic::Lagged => self.reload_all(),
        }
        if self.page == Page::Activity {
            self.stale.insert(Part::Activity);
        }
    }

    // ------------------------------------------------------------------
    // Keys
    // ------------------------------------------------------------------

    pub(super) fn on_key(&mut self, key: KeyEvent) {
        if let Some(overlay) = self.overlay.take() {
            self.overlay_key(overlay, key);
        } else if let Some(command) = commands::find(self.place(), key) {
            self.run(command);
        } else if self.composer.is_some() {
            let columns = self.columns;
            if let Some(composer) = self.editable() {
                composer.key(key, columns);
            }
        }
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        let files = paths::pasted_files(text);
        match &mut self.overlay {
            Some(Overlay::Prompt(prompt)) => match files.as_slice() {
                [file] if prompt.purpose.is_path() => {
                    prompt.editor = Editor::line(file.to_string_lossy());
                }
                _ => prompt.editor.insert(text),
            },
            Some(Overlay::Picker(picker)) => {
                picker.filter.insert(text);
                picker.cursor = 0;
            }
            Some(_) => {}
            None => {
                let Some(composer) = self.editable() else {
                    return;
                };
                if files.is_empty() {
                    return composer.paste(text);
                }
                let before = composer.files.len();
                files.into_iter().for_each(|file| composer.attach(file));
                let names = composer.files[before..].iter().map(|f| f.name.clone());
                let names: Vec<String> = names.collect();
                let names = some_of(&names, NAMES_IN_QUESTION);
                self.say(format!("Attached: {names}. Remove: ctrl-r"));
            }
        }
    }

    /// The composer, if there is one and its message can change.
    fn editable(&mut self) -> Option<&mut Composer> {
        let locked = self.composer.as_ref()?.locked();
        if let Some((_, reason)) = locked {
            self.say(reason);
            return None;
        }
        self.composer.as_mut()
    }

    fn overlay_key(&mut self, mut overlay: Overlay, key: KeyEvent) {
        let is_interrupt =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || is_interrupt {
            return;
        }
        let is_done = match &mut overlay {
            Overlay::Help { scroll } => match commands::find(Place::Activity, key) {
                Some(Command::Help | Command::Back) => true,
                Some(command) => {
                    *scroll = moved(*scroll, command, self.height);
                    false
                }
                None => false,
            },
            Overlay::Picker(picker) => self.picker_key(picker, key),
            Overlay::Prompt(prompt) => match key.code {
                KeyCode::Enter => match self.answered(prompt) {
                    Ok(()) => true,
                    Err(error) => {
                        self.complain(error);
                        false
                    }
                },
                KeyCode::Tab if prompt.purpose.is_path() => {
                    prompt.editor = Editor::line(paths::complete(prompt.editor.text()));
                    false
                }
                _ => {
                    prompt.editor.key(key, self.columns);
                    false
                }
            },
            Overlay::Confirm { yes, from, .. } => match key.code {
                KeyCode::Char('y') if key.modifiers.is_empty() => {
                    let is_read = self.now >= *from;
                    if is_read {
                        self.confirmed(yes.clone());
                    }
                    is_read
                }
                KeyCode::Char('n' | 'q') => true,
                _ => {
                    self.say("Nothing was done. Only y means yes");
                    true
                }
            },
        };
        if !is_done {
            self.overlay = Some(overlay);
        }
    }

    /// Returns whether the picker has done its work.
    fn picker_key(&mut self, picker: &mut Picker, key: KeyEvent) -> bool {
        let shown = picker.shown();
        match key.code {
            KeyCode::Enter => {
                let Some(choice) = shown.get(picker.cursor).map(|item| item.choice.clone()) else {
                    self.say("Nothing has this name");
                    return false;
                };
                self.choose(choice);
                return true;
            }
            KeyCode::Down | KeyCode::Tab => {
                picker.cursor = (picker.cursor + 1).min(shown.len().saturating_sub(1));
            }
            KeyCode::Up | KeyCode::BackTab => picker.cursor = picker.cursor.saturating_sub(1),
            _ => {
                if picker.filter.key(key, self.columns) {
                    picker.cursor = 0;
                }
            }
        }
        false
    }

    fn run(&mut self, command: Command) {
        match command {
            Command::Down
            | Command::Up
            | Command::PageDown
            | Command::PageUp
            | Command::First
            | Command::Last => self.move_by(command),
            Command::Open => self.open(),
            Command::Back => self.back(),
            Command::Quit if self.sending > 0 => self.ask(
                vec![
                    "A message is being sent. Quit?".into(),
                    "The daemon sends it in any case, but you do not see the result here.".into(),
                ],
                Confirmed::Quit,
            ),
            Command::Quit => self.has_quit = true,
            Command::Help => self.overlay = Some(Overlay::Help { scroll: 0 }),
            Command::Commands => self.pick_command(),
            Command::Goto => self.pick_place(),
            Command::Search => self.ask_search(),
            Command::ShowApprovals => self.show(Page::Approvals),
            Command::Compose => self.compose(),
            Command::Reply => self.answer_mail(ReplyKind::Reply),
            Command::ReplyAll => self.answer_mail(ReplyKind::ReplyAll),
            Command::Forward => self.answer_mail(ReplyKind::Forward),
            Command::Archive => {
                let targets = self.targets();
                self.move_mail(&targets, "Archived", |ids| Change::Archive { ids });
            }
            Command::Trash => self.trash(),
            Command::MoveTo => self.pick_folder(),
            Command::Spam => {
                let targets = self.targets();
                self.move_mail(&targets, "Moved to spam", |ids| Change::Move {
                    ids,
                    folder: "spam".into(),
                });
            }
            Command::ToggleRead => self.toggle_read(),
            Command::ToggleStar => self.toggle_star(),
            Command::Select => {
                self.mail.select();
                self.load_more();
            }
            Command::Undo => self.undo(),
            Command::NextConversation => self.open_beside(true),
            Command::PreviousConversation => self.open_beside(false),
            Command::NextMessage | Command::PreviousMessage => {
                if let Some(reader) = &mut self.reader {
                    reader.step(command == Command::NextMessage);
                }
            }
            Command::Files => self.pick_file(),
            Command::NextFile => self.open_file_beside(true),
            Command::PreviousFile => self.open_file_beside(false),
            Command::SaveAllFiles => self.ask_save_all(),
            Command::Links => self.load_links(),
            Command::Unsubscribe => self.load_list(),
            Command::HideFromAgents => self.hide_from_agents(),
            Command::Approve => self.decide(true),
            Command::Deny => self.decide(false),
            Command::RuleForApproval => self.rule_for_approval(),
            Command::AcceptSender => self.accept_sender(),
            Command::BlockSender => self.block_sender(),
            Command::DeleteDraft => self.delete_draft(),
            Command::AddRule => self.ask_rule(String::new()),
            Command::DeleteRule => self.delete_rule(),
            Command::SaveFile => self.ask_save(),
            Command::OpenFile => self.open_file(),
            Command::Sync => {
                self.mail.is_stale = true;
                let then = Then::Say {
                    text: "Up to date".into(),
                    part: Part::Accounts,
                };
                self.call(Op::AccountSync { account: None }, then);
                self.say("Getting new mail ...");
            }
            Command::Theme => {
                self.theme = self.theme.next();
                self.say(format!("Colors: {}", self.theme));
            }
            Command::SendDraft => self.save(AfterSave::Send),
            Command::SaveDraft => self.save(AfterSave::Stay),
            Command::CloseDraft => self.save(AfterSave::Close),
            Command::DiscardDraft => self.discard_draft(),
            Command::NextField => {
                if let Some(composer) = &mut self.composer {
                    composer.next_field(1);
                }
            }
            Command::PreviousField => {
                if let Some(composer) = &mut self.composer {
                    composer.previous_field();
                }
            }
            Command::AttachFile => {
                if self.editable().is_some() {
                    self.overlay = Some(Overlay::Prompt(Prompt {
                        title: "Attach a file",
                        help: "Path of the file. Tab completes it.",
                        editor: Editor::line("~/"),
                        purpose: Purpose::Attach,
                    }));
                }
            }
            Command::RemoveFile => self.remove_file(),
            Command::ChangeSender => self.pick_sender(),
            Command::ExternalEditor => {
                if self.editable().is_some() {
                    self.errands.push(Errand::Editor);
                }
            }
        }
    }

    fn move_by(&mut self, command: Command) {
        let height = self.height;
        if let Some(file) = &mut self.file {
            file.scroll = moved(file.scroll, command, height);
            return;
        }
        match self.page {
            Page::Mail => match &mut self.reader {
                Some(reader) => reader.scroll = moved(reader.scroll, command, height),
                None => {
                    self.mail.rows.step(command, height);
                    self.load_more();
                }
            },
            Page::Approvals => match command {
                Command::PageDown | Command::PageUp => {
                    self.approval_scroll = moved(self.approval_scroll, command, height);
                }
                _ => self.approvals.step(command, height),
            },
            Page::Senders => self.senders.step(command, height),
            Page::Drafts => self.drafts.step(command, height),
            Page::Rules => self.rules.step(command, height),
            Page::Activity => self.activity.step(command, height),
        }
    }

    fn back(&mut self) {
        self.leave();
        if self.file.take().is_some() || self.reader.take().is_some() {
            return;
        }
        if self.page != Page::Mail {
            self.page = Page::Mail;
        } else if self.mail.selected() > 0 {
            self.mail.clear_selection();
        } else if self.mail.source != Source::Inbox {
            self.show_source(Source::Inbox);
        }
    }

    fn open(&mut self) {
        match self.page {
            Page::Mail => match &mut self.reader {
                Some(reader) => {
                    let is_open = &mut reader.is_open[reader.focus];
                    *is_open = !*is_open;
                }
                None => self.open_conversation(),
            },
            Page::Drafts => {
                if let Some(view) = self.drafts.current() {
                    let id = view.draft.id;
                    self.open_later(Op::DraftGet { id }, Opened::Draft);
                }
            }
            Page::Senders => {
                if let Some(sender) = self.senders.current() {
                    let query = format!("in:anywhere from:{}", sender.address);
                    self.show_source(Source::Search(query));
                }
            }
            Page::Approvals | Page::Rules | Page::Activity => {}
        }
    }

    // ------------------------------------------------------------------
    // Reading
    // ------------------------------------------------------------------

    fn open_beside(&mut self, is_next: bool) {
        let Some(reader) = &self.reader else { return };
        if self.mail.go_beside(reader.row.key, is_next) {
            self.open_conversation();
        } else {
            self.say("There is no other conversation");
        }
    }

    /// Open the conversation under the cursor.
    fn open_conversation(&mut self) {
        self.load_more();
        let Some(row) = self.mail.rows.current().cloned() else {
            return;
        };
        let newest = &row.newest().message;
        let op = match newest.thread_id {
            Some(id) => Op::ThreadGet { id },
            None => Op::MessageGet { id: newest.id },
        };
        // A search found this message, not the conversation around it.
        let focus = self.mail.source.is_search().then_some(newest.id);
        self.open_later(op, Opened::Conversation { row, focus });
    }

    fn read(&mut self, row: Conversation, messages: Vec<MessageView>, focus: Option<MessageId>) {
        if messages.is_empty() {
            self.complain("The conversation does not exist any more");
            self.mail.is_stale = true;
            return;
        }
        let heads = messages.iter().map(|view| &view.message.head);
        let unread = heads.filter(|message| !has_flag(message, SEEN));
        let ids: Vec<MessageId> = unread.map(|message| message.id).collect();
        self.reader = Some(Reader::new(row, messages, focus));
        if !ids.is_empty() {
            let change = Change::Mark {
                ids,
                read: Some(true),
                starred: None,
            };
            self.change(change, Vec::new(), None);
        }
    }

    /// The files of the message that the person reads.
    fn files(&self) -> &[Attachment] {
        let reader = self.reader.as_ref();
        reader.map_or(&[], |reader| &reader.messages[reader.focus].attachments)
    }

    /// Which of the files is open, and how many there are.
    pub(super) fn file_place(&self) -> Option<(usize, usize)> {
        let open = self.file.as_ref()?.view.attachment.id;
        let files = self.files();
        let index = files.iter().position(|file| file.id == open)?;
        Some((index, files.len()))
    }

    fn open_file_beside(&mut self, is_next: bool) {
        let beside = self.file_place().and_then(|(index, _)| {
            let index = match is_next {
                true => index + 1,
                false => index.checked_sub(1)?,
            };
            Some(self.files().get(index)?.id)
        });
        match beside {
            Some(id) => self.open_later(Op::AttachmentGet { id }, Opened::File),
            None => self.say("There is no other file"),
        }
    }

    /// Ask for the picture of the open file, also again when the terminal
    /// lost it.
    pub(super) fn read_picture(&mut self) {
        let Some(file) = &self.file else { return };
        if matches!(file.look, FileLook::Loading | FileLook::Picture(_)) {
            let path = file.view.attachment.storage_path.clone().into();
            self.errands.push(Errand::ReadPicture(path));
        }
    }

    /// The file at `path` is read. It is `None` when it is not a picture.
    pub(super) fn show_picture(&mut self, path: &Path, picture: Result<Option<Picture>, String>) {
        let Some(file) = &mut self.file else { return };
        if Path::new(&file.view.attachment.storage_path) == path {
            file.look = match picture {
                Ok(Some(picture)) => FileLook::Picture(picture.into()),
                Ok(None) => FileLook::Nothing("This file is not text and not a picture.".into()),
                Err(error) => FileLook::Nothing(format!("There is no picture to show: {error}.")),
            };
        }
    }

    fn load_links(&mut self) {
        let Some(reader) = &self.reader else { return };
        let id = reader.messages[reader.focus].message.head.id;
        self.open_later(Op::MessageLinks { id }, Opened::Links);
    }

    fn load_list(&mut self) {
        let Some(reader) = &self.reader else { return };
        let id = reader.messages[reader.focus].message.head.id;
        self.open_later(Op::MessageList { id }, Opened::List(id));
    }

    fn ask_unsubscribe(&mut self, id: MessageId, preview: Preview) {
        let Preview::Unsubscribe {
            from,
            way,
            warnings,
            ..
        } = preview
        else {
            return;
        };
        let (question, confirmed) = match &way {
            Unsubscribe::Page { url } => (
                format!("{from} has only a web page for this. Open it in the browser?"),
                Confirmed::OpenOutside(url.into()),
            ),
            _ => (
                format!("Unsubscribe from {from}?"),
                Confirmed::Unsubscribe(id),
            ),
        };
        let mut text: Vec<String> = warnings.iter().map(|text| format!("! {text}")).collect();
        text.push(question);
        text.push(super::text::cut(
            &super::view::way(&way),
            ADDRESS_IN_QUESTION,
        ));
        self.ask(text, confirmed);
    }

    fn pick_link(&mut self, links: Vec<Link>) {
        let mut items: Vec<Item> = links
            .into_iter()
            .map(|link| Item {
                text: match link.text.as_str() {
                    "" => link.url.clone(),
                    text => text.into(),
                },
                detail: super::text::cut(link.target(), 34),
                choice: Choice::Link(link),
            })
            .collect();
        match items.len() {
            0 => self.say("This message has no links"),
            1 => self.choose(items.remove(0).choice),
            _ => self.overlay = Some(Overlay::Picker(Picker::new("Links", items))),
        }
    }

    /// A mail address is for this program, a web address for the browser.
    fn open_link(&mut self, link: &Link) {
        if let Some(address) = link.mail_address() {
            self.compose();
            if let Some(composer) = &mut self.composer {
                composer.paste(address);
            }
            return;
        }
        let mut text = vec![
            format!("Open {} in the browser?", link.target()),
            super::text::cut(&link.url, ADDRESS_IN_QUESTION),
        ];
        if let Some(named) = &link.named_host {
            text.push(format!(
                "! The words of the link name another site: {named}"
            ));
        }
        self.ask(text, Confirmed::OpenOutside(link.url.clone().into()));
    }

    fn pick_file(&mut self) {
        let items: Vec<Item> = self
            .files()
            .iter()
            .map(|file| Item {
                text: file.filename.clone(),
                detail: super::view::size(file.size_bytes),
                choice: Choice::File(file.clone()),
            })
            .collect();
        match items.as_slice() {
            [] => self.say("This message has no files"),
            [item] => self.choose(item.choice.clone()),
            _ => self.overlay = Some(Overlay::Picker(Picker::new("Files", items))),
        }
    }

    fn ask_save(&mut self) {
        let Some(file) = &self.file else { return };
        let attachment = file.view.attachment.clone();
        let path = downloads().join(&attachment.filename);
        self.overlay = Some(Overlay::Prompt(Prompt {
            title: "Save the file",
            help: "Path of the new file.",
            editor: Editor::line(path.to_string_lossy()),
            purpose: Purpose::SaveFile(attachment),
        }));
    }

    fn ask_save_all(&mut self) {
        let Some(reader) = &self.reader else { return };
        let view = &reader.messages[reader.focus];
        let id = view.message.head.id;
        self.overlay = match view.attachments.len() {
            0 => return self.say("This message has no files"),
            _ => Some(Overlay::Prompt(Prompt {
                title: "Save all files of the message",
                help: "Folder for the files. Nothing in it is replaced.",
                editor: Editor::line(downloads().to_string_lossy()),
                purpose: Purpose::SaveFiles(id),
            })),
        };
    }

    fn open_file(&mut self) {
        if let Some(file) = &self.file {
            let attachment = &file.view.attachment;
            let text = vec![
                format!("Open {} with another program?", attachment.filename),
                "Open only files that you expect from this sender.".into(),
            ];
            let path = attachment.storage_path.clone().into();
            self.ask(text, Confirmed::OpenOutside(path));
        }
    }

    // ------------------------------------------------------------------
    // Changing mail
    // ------------------------------------------------------------------

    /// The messages that a command changes: the open conversation, else the
    /// rows that the list names. A search found one message of the open
    /// conversation, so there it is the marked one.
    fn targets(&self) -> Vec<MessageSummary> {
        match &self.reader {
            Some(reader) if self.mail.source.is_search() => vec![reader.focused().clone()],
            Some(reader) => reader.row.messages().cloned().collect(),
            None => self.mail.targets(),
        }
    }

    /// `undo` reverses the change, and `text` tells the person that it is
    /// done.
    fn change(&mut self, change: Change, undo: Vec<Change>, text: Option<String>) {
        if let Some(reader) = &mut self.reader {
            for view in &mut reader.messages {
                mark(&mut view.message.head, &change);
            }
        }
        let (number, op) = self.mail.change(change, undo);
        self.call(op, Then::Changed { number, text });
    }

    fn move_mail(
        &mut self,
        targets: &[MessageSummary],
        done: &str,
        change: impl FnOnce(Vec<MessageId>) -> Change,
    ) {
        if targets.is_empty() {
            return;
        }
        let ids: Vec<MessageId> = targets.iter().map(|message| message.id).collect();
        let text = format!("{done}: {}", messages(ids.len()));
        self.change(change(ids), moves_back(targets), Some(text));
        self.back_to_list();
    }

    fn back_to_list(&mut self) {
        self.leave();
        self.reader = None;
        self.file = None;
    }

    fn trash(&mut self) {
        let is_trash = |message: &MessageSummary| {
            self.folders.iter().any(|view| {
                view.folder.id == message.folder_id && view.folder.role == FolderRole::Trash
            })
        };
        let targets = self.targets();
        if targets.is_empty() || !targets.iter().all(is_trash) {
            return self.move_mail(&targets, "Moved to the trash", |ids| Change::Trash { ids });
        }
        let count = messages(targets.len());
        self.ask(
            vec![format!("Delete {count} for good? There is no undo.")],
            Confirmed::Purge(targets.iter().map(|message| message.id).collect()),
        );
    }

    /// Change a flag of the targets: on, if one of them does not have it.
    /// `done` is what the person reads when it is off and when it is on.
    fn toggle(
        &mut self,
        flag: &str,
        done: [&str; 2],
        change: impl Fn(Vec<MessageId>, bool) -> Change,
    ) {
        let targets = self.targets();
        let on = !targets.iter().all(|message| has_flag(message, flag));
        let changed = targets.iter().filter(|m| has_flag(m, flag) != on);
        let ids: Vec<MessageId> = changed.map(|message| message.id).collect();
        self.mail.clear_selection();
        if !ids.is_empty() {
            let undo = vec![change(ids.clone(), !on)];
            let text = done[usize::from(on)];
            self.change(change(ids, on), undo, Some(text.into()));
        }
    }

    fn toggle_read(&mut self) {
        let mark = |ids, on| Change::Mark {
            ids,
            read: Some(on),
            starred: None,
        };
        self.toggle(SEEN, ["Marked as unread", "Marked as read"], mark);
        // An open conversation is read, so this makes it unread and leaves.
        self.back_to_list();
    }

    fn toggle_star(&mut self) {
        let mark = |ids, on| Change::Mark {
            ids,
            read: None,
            starred: Some(on),
        };
        self.toggle(FLAGGED, ["Star removed", "Star added"], mark);
    }

    /// Stop the newest message that did not go out yet, else undo the last
    /// change of mail.
    fn undo(&mut self) {
        if let Some((_, HeldMessage { draft_id, .. })) = self.held.pop() {
            return self.call(Op::SendStop { draft_id }, Then::Stopped(draft_id));
        }
        if self.composer.is_some() {
            return self.say("No message waits any more");
        }
        match self.mail.undo() {
            Ok(changes) => {
                for change in changes {
                    self.change(change, Vec::new(), Some("Undone".into()));
                }
            }
            Err(reason) => self.say(reason),
        }
    }

    // ------------------------------------------------------------------
    // Writing
    // ------------------------------------------------------------------

    /// Write from the account whose mail is open.
    fn compose(&mut self) {
        let of_folder = |id: FolderId| {
            let mut folders = self.folders.iter();
            let view = folders.find(|view| view.folder.id == id)?;
            Some(view.folder.account_id)
        };
        let account = match (&self.reader, &self.mail.source) {
            (Some(reader), _) => Some(reader.focused().account_id),
            (None, Source::Folder { id, .. }) => of_folder(*id),
            (None, Source::Inbox | Source::Search(_)) => None,
        };
        let account = account.or_else(|| Some(self.accounts().first()?.id));
        self.leave();
        match account {
            Some(account) => self.composer = Some(Composer::new(account)),
            None if self.has_no_account() => self.complain(super::view::NO_ACCOUNT),
            None => self.complain("The accounts are not loaded yet"),
        }
    }

    fn answer_mail(&mut self, kind: ReplyKind) {
        let message = match &self.reader {
            Some(reader) => Some(reader.focused()),
            None => self.mail.rows.current().map(|row| &row.newest().message),
        };
        let Some(message) = message else { return };
        let (id, account) = (message.id, message.account_id);
        let source = ReplySource {
            message_id: id,
            kind,
            include_original: true,
        };
        let what = Opened::Answer { account, source };
        self.open_later(Op::MessagePrepare { id, kind }, what);
    }

    fn remove_file(&mut self) {
        let Some(composer) = self.editable() else {
            return;
        };
        let files = composer.files.iter().enumerate();
        let items: Vec<Item> = files
            .map(|(index, file)| Item {
                text: file.name.clone(),
                detail: file.size.map(super::view::size).unwrap_or_default(),
                choice: Choice::RemoveFile(index),
            })
            .collect();
        match items.as_slice() {
            [] => self.say("This message has no files"),
            [item] => self.choose(item.choice.clone()),
            _ => self.overlay = Some(Overlay::Picker(Picker::new("Remove a file", items))),
        }
    }

    pub(super) fn save(&mut self, after: AfterSave) {
        let Some(composer) = &mut self.composer else {
            return;
        };
        if after == AfterSave::Send {
            if let Some((view, reason)) = composer.locked() {
                if view.draft.send_state == Some(SendState::Unknown) {
                    let view = view.clone();
                    return self.ask_send(&view);
                }
                return self.complain(reason);
            }
            if let Err(error) = composer.check_recipients() {
                return self.complain(error);
            }
        }
        if composer.is_saving() {
            composer.then(after);
            return self.say("Saving ...");
        }
        let is_stored = composer.draft.is_some();
        match after {
            AfterSave::Close if !composer.is_changed() => self.close_composer(),
            AfterSave::Stay if is_stored && !composer.is_changed() => self.say("Saved in Drafts"),
            _ => {
                let op = composer.save(after);
                self.call(op, Then::Saved);
            }
        }
    }

    fn close_composer(&mut self) {
        self.leave();
        self.composer = None;
    }

    fn draft_saved(&mut self, view: &DraftView) {
        let Some(composer) = &mut self.composer else {
            return;
        };
        match composer.saved(view) {
            AfterSave::Stay => self.say("Saved in Drafts"),
            after if composer.is_changed() => self.save(after),
            AfterSave::Close => {
                self.close_composer();
                self.say("Saved in Drafts");
            }
            AfterSave::Send => self.ask_send(view),
        }
    }

    fn ask_send(&mut self, view: &DraftView) {
        let draft = &view.draft;
        let recipients: Vec<String> = draft.recipients().cloned().collect();
        if recipients.is_empty() {
            return self.complain("The message has no recipient");
        }
        if self.overlay.is_some() {
            return self.say("Saved in Drafts. Send it: ctrl-x");
        }
        let resend = draft.send_state == Some(SendState::Unknown);
        let mut text = Vec::new();
        if resend {
            text.push("! the result of the last sending is not known; look in Sent first".into());
        }
        let warnings = view.warnings.iter();
        text.extend(warnings.map(|warning| format!("! {}", super::text::cut(warning, 120))));
        let to = some_of(&recipients, NAMES_IN_QUESTION);
        text.push(match recipients.len() {
            1 => format!("Send to {to}?"),
            number => format!("Send to {number} addresses: {to}?"),
        });
        text.push(format!("From: {}", self.email(draft.account_id)));
        let subject = draft.subject.as_deref().unwrap_or_default();
        text.push(format!("Subject: {}", super::text::cut(subject, 120)));
        let files = view.attachments.iter().map(|file| file.filename.clone());
        let files: Vec<String> = files.collect();
        if !files.is_empty() {
            text.push(format!("Files: {}", some_of(&files, NAMES_IN_QUESTION)));
        }
        self.overlay = Some(Overlay::Confirm {
            text,
            yes: Confirmed::Send(Change::Send {
                draft_id: draft.id,
                resend,
                seen: Some(draft.updated_at),
            }),
            from: self.now + LOOK_TIME,
        });
    }

    fn discard_draft(&mut self) {
        let Some(composer) = &self.composer else {
            return;
        };
        if composer.is_saving() {
            return self.say("The draft is being saved. Try again in a moment");
        }
        let draft = composer.draft;
        self.ask(
            vec!["Delete this draft?".into()],
            Confirmed::DeleteDraft(draft),
        );
    }

    fn delete_draft(&mut self) {
        if let Some(view) = self.drafts.current() {
            let subject = view.draft.subject.as_deref().unwrap_or_default();
            let text = vec![format!("Delete the draft \"{subject}\"?")];
            let id = view.draft.id;
            self.ask(text, Confirmed::DeleteDraft(Some(id)));
        }
    }

    // ------------------------------------------------------------------
    // Agents and senders
    // ------------------------------------------------------------------

    /// The drawing shows this request.
    pub(super) fn look_at(&mut self, id: Uuid) -> &mut usize {
        if self.look.as_ref().is_none_or(|look| look.id != id) {
            self.approval_scroll = 0;
            self.look = Some(Look {
                id,
                since: self.now,
                has_seen_end: false,
            });
        }
        &mut self.approval_scroll
    }

    /// The last line of the request is on the screen.
    pub(super) fn see_end(&mut self) {
        if let Some(look) = &mut self.look {
            look.has_seen_end = true;
        }
    }

    /// No request is on the screen.
    pub(super) fn look_away(&mut self) {
        self.look = None;
    }

    fn decide(&mut self, approve: bool) {
        let Some(approval) = self.approvals.current() else {
            return;
        };
        if !is_waiting(approval) {
            return self.say("This request does not wait any more");
        }
        let id = approval.id;
        if approve {
            let look = self.look.as_ref().filter(|look| look.id == id);
            let is_new = |look: &Look| self.now.duration_since(look.since) < LOOK_TIME;
            if look.is_none_or(is_new) {
                return self.say("This is another request. Look at it, then press y");
            }
            if look.is_some_and(|look| !look.has_seen_end) {
                return self.say("Read the request to its end first: space");
            }
        }
        let then = Then::Say {
            text: if approve { "Approved" } else { "Denied" }.into(),
            part: Part::Approvals,
        };
        self.call(Op::ApprovalDecide { id, approve }, then);
        if let Some(approval) = self.approvals.items.get_mut(self.approvals.cursor) {
            approval.state = match approve {
                true => ApprovalState::Running,
                false => ApprovalState::Denied,
            };
        }
        if let Some(next) = self.approvals.items.iter().position(is_waiting) {
            self.approvals.go_to(next);
        }
    }

    fn rule_for_approval(&mut self) {
        let Some(approval) = self.approvals.current() else {
            return;
        };
        let what = match Preview::deserialize(&approval.preview) {
            Ok(Preview::Send { to, cc, bcc, .. }) => {
                format!("send to {}", [to, cc, bcc].concat().join(","))
            }
            Ok(Preview::Messages { action, .. }) => action.to_string(),
            Ok(Preview::Unsubscribe { .. }) => {
                return self.say("Each unsubscribe needs your approval. No rule allows it");
            }
            Err(error) => return self.complain(error.to_string()),
        };
        self.ask_rule(format!("allow {what} by {}", approval.agent));
    }

    fn hide_from_agents(&mut self) {
        let Some(reader) = &self.reader else { return };
        let head = &reader.messages[reader.focus].message.head;
        let is_other = |address: &&String| {
            let mut accounts = self.accounts().iter();
            !accounts.any(|account| account.email.eq_ignore_ascii_case(address))
        };
        let mut people = std::iter::once(&head.from_addr).chain(head.to_addrs.as_slice());
        match people.find(is_other) {
            Some(address) => self.ask_rule(format!("deny read with {address}")),
            None => self.say("This message names only you"),
        }
    }

    fn ask_rule(&mut self, text: String) {
        self.overlay = Some(Overlay::Prompt(Prompt {
            title: "New rule for agents",
            help: rules::SYNTAX,
            editor: Editor::line(text),
            purpose: Purpose::Rule,
        }));
    }

    fn delete_rule(&mut self) {
        if let Some(rule) = self.rules.current() {
            let text = rules::describe(rule, self.accounts());
            let id = rule.id;
            self.ask(
                vec![format!("Delete the rule \"{text}\"?")],
                Confirmed::DeleteRule(id),
            );
        }
    }

    fn accept_sender(&mut self) {
        if let Some(sender) = self.senders.current() {
            let address = sender.address.clone();
            self.decide_sender(address, SenderState::Accepted, "Accepted");
        }
    }

    fn block_sender(&mut self) {
        if let Some(sender) = self.senders.current() {
            let address = sender.address.clone();
            self.ask(
                vec![format!(
                    "Block {address}? Their mail goes to spam, also later."
                )],
                Confirmed::BlockSender(address),
            );
        }
    }

    fn decide_sender(&mut self, address: String, state: SenderState, done: &str) {
        self.senders.retain(|known| known.address != address);
        let then = Then::Say {
            text: format!("{done}: {address}"),
            part: Part::Senders,
        };
        self.call(Op::SenderDecide { address, state }, then);
        self.mail.is_stale = true;
    }

    // ------------------------------------------------------------------
    // Questions
    // ------------------------------------------------------------------

    /// Ask about what the person just wanted to do.
    fn ask(&mut self, text: Vec<String>, yes: Confirmed) {
        let from = self.now;
        self.overlay = Some(Overlay::Confirm { text, yes, from });
    }

    fn pick_command(&mut self) {
        let place = self.place();
        let items = commands::at(place)
            .filter(|entry| entry.command != Command::Commands)
            .map(|entry| Item {
                text: entry.text.into(),
                detail: entry.keys[0].into(),
                choice: Choice::Run(entry.command),
            });
        let picker = Picker::new("Commands", items.collect());
        self.overlay = Some(Overlay::Picker(picker));
    }

    fn pick_place(&mut self) {
        let mut items = vec![Item {
            text: match self.accounts().len() {
                0 | 1 => "Inbox".into(),
                _ => "Inbox of all accounts".into(),
            },
            detail: String::new(),
            choice: Choice::Mail(Source::Inbox),
        }];
        for (page, number) in [
            (Page::Approvals, self.waiting_approvals()),
            (Page::Senders, self.senders.items.len()),
            (Page::Drafts, self.drafts.items.len()),
            (Page::Rules, self.rules.items.len()),
            (Page::Activity, 0),
        ] {
            items.push(Item {
                text: page.place().title().into(),
                detail: match number {
                    0 => String::new(),
                    number => number.to_string(),
                },
                choice: Choice::Page(page),
            });
        }
        for view in &self.folders {
            let folder = &view.folder;
            if !folder.selectable
                || (self.accounts().len() == 1 && folder.role == FolderRole::Inbox)
            {
                continue;
            }
            let name = match folder.role {
                FolderRole::Drafts => format!("{} on the server", folder.name),
                _ => folder.name.clone(),
            };
            let title = match self.accounts().len() {
                0 | 1 => name,
                _ => format!("{name}  {}", self.email(folder.account_id)),
            };
            items.push(Item {
                text: title.clone(),
                detail: match view.counts.unread {
                    0 => String::new(),
                    unread => format!("{unread} unread"),
                },
                choice: Choice::Mail(Source::Folder {
                    id: folder.id,
                    title,
                }),
            });
        }
        self.overlay = Some(Overlay::Picker(Picker::new("Go to", items)));
    }

    fn pick_folder(&mut self) {
        let targets: Arc<[MessageSummary]> = self.targets().into();
        let Some(first) = targets.first() else { return };
        if targets.iter().any(|m| m.account_id != first.account_id) {
            self.complain("Select mail of one account");
            return;
        }
        let folders = self.folders.iter().map(|view| &view.folder);
        let items = folders
            .filter(|folder| folder.account_id == first.account_id)
            .filter(|folder| folder.selectable && folder.id != first.folder_id)
            .map(|folder| Item {
                text: folder.name.clone(),
                detail: String::new(),
                choice: Choice::Move {
                    targets: targets.clone(),
                    folder: folder.id,
                    name: folder.name.clone(),
                },
            });
        let picker = Picker::new("Move to", items.collect());
        self.overlay = Some(Overlay::Picker(picker));
    }

    fn pick_sender(&mut self) {
        let Some(composer) = &self.composer else {
            return;
        };
        if composer.draft.is_some() || composer.is_saving() {
            self.complain("The draft is already stored in this account");
            return;
        }
        let items = self.accounts().iter().map(|account| Item {
            text: account.email.clone(),
            detail: String::new(),
            choice: Choice::Sender(account.id),
        });
        let picker = Picker::new("Send from", items.collect());
        self.overlay = Some(Overlay::Picker(picker));
    }

    fn choose(&mut self, choice: Choice) {
        match choice {
            Choice::Mail(source) => self.show_source(source),
            Choice::Page(page) => self.show(page),
            // An answer can have opened another page behind the picker.
            Choice::Run(command) => {
                if commands::at(self.place()).any(|entry| entry.command == command) {
                    self.run(command);
                }
            }
            Choice::Move {
                targets,
                folder,
                name,
            } => {
                let done = format!("Moved to {name}");
                self.move_mail(&targets, &done, |ids| Change::Move {
                    ids,
                    folder: folder.to_string(),
                });
            }
            Choice::File(file) => {
                self.open_later(Op::AttachmentGet { id: file.id }, Opened::File);
            }
            Choice::Link(link) => self.open_link(&link),
            Choice::RemoveFile(index) => {
                if let Some(composer) = &mut self.composer {
                    composer.files.remove(index);
                }
            }
            Choice::Sender(account) => {
                if let Some(composer) = &mut self.composer {
                    composer.account = account;
                }
            }
        }
    }

    fn ask_search(&mut self) {
        let query = match &self.mail.source {
            Source::Search(query) => query.clone(),
            Source::Inbox | Source::Folder { .. } => String::new(),
        };
        self.overlay = Some(Overlay::Prompt(Prompt {
            title: "Search",
            help: "words, \"a phrase\", -without, from: to: subject: in: is:unread is:starred has:attachment after:2026-01-31 before:7d",
            editor: Editor::line(query),
            purpose: Purpose::Search,
        }));
    }

    fn answered(&mut self, prompt: &Prompt) -> Result<(), String> {
        let text = prompt.editor.text().trim();
        match &prompt.purpose {
            Purpose::Search if text.is_empty() => self.show_source(Source::Inbox),
            Purpose::Search => {
                crate::db::search::Query::parse(text)?;
                self.show_source(Source::Search(text.into()));
            }
            Purpose::Rule => {
                let rule = rules::parse(text, self.accounts())?;
                let waits = match self.page == Page::Approvals && self.waiting_approvals() > 0 {
                    true => ". It is for later requests; this one still waits",
                    false => "",
                };
                let then = Then::Say {
                    text: format!("New rule: {text}{waits}"),
                    part: Part::Rules,
                };
                self.call(Op::RuleCreate { rule }, then);
            }
            Purpose::Attach => {
                let path = paths::full(text);
                if !path.is_file() {
                    return Err(format!("{} is not a file", path.display()));
                }
                if let Some(composer) = self.editable() {
                    composer.attach(path);
                }
            }
            Purpose::SaveFile(file) => {
                let op = Op::AttachmentExport {
                    id: file.id,
                    destination: paths::full(text),
                };
                self.call(op, Then::Exported(prompt.clone()));
            }
            Purpose::SaveFiles(message_id) => {
                let op = Op::AttachmentExportAll {
                    message_id: *message_id,
                    directory: paths::full(text),
                };
                self.call(op, Then::Exported(prompt.clone()));
            }
        }
        Ok(())
    }

    fn confirmed(&mut self, confirmed: Confirmed) {
        match confirmed {
            Confirmed::Send(change) => {
                self.close_composer();
                self.sending += 1;
                self.say("Sending ...");
                self.call(Op::Change(change), Then::Sent);
            }
            Confirmed::Purge(ids) => {
                let text = format!("Deleted: {}", messages(ids.len()));
                self.change(Change::Purge { ids }, Vec::new(), Some(text));
                self.back_to_list();
            }
            Confirmed::Unsubscribe(id) => {
                self.say("Asking the list to stop ...");
                self.call(Op::Change(Change::Unsubscribe { id }), Then::Unsubscribed);
            }
            Confirmed::DeleteDraft(id) => {
                self.close_composer();
                if let Some(id) = id {
                    self.drafts.retain(|view| view.draft.id != id);
                    let then = Then::Say {
                        text: "The draft is deleted".into(),
                        part: Part::Drafts,
                    };
                    self.call(Op::DraftDelete { id }, then);
                }
            }
            Confirmed::DeleteRule(id) => {
                let then = Then::Say {
                    text: "The rule is deleted".into(),
                    part: Part::Rules,
                };
                self.call(Op::RuleDelete { id }, then);
            }
            Confirmed::BlockSender(address) => {
                self.decide_sender(address, SenderState::Blocked, "Blocked");
            }
            Confirmed::OpenOutside(what) => self.errands.push(Errand::Open(what)),
            Confirmed::Quit => self.has_quit = true,
        }
    }

    /// Accounts that do not work, for the top line.
    pub(super) fn broken_accounts(&self) -> impl Iterator<Item = &Account> {
        self.accounts()
            .iter()
            .filter(|account| account.sync_status == SyncStatus::Error)
    }
}

impl Page {
    fn place(self) -> Place {
        match self {
            Self::Mail => Place::Inbox,
            Self::Approvals => Place::Approvals,
            Self::Senders => Place::Senders,
            Self::Drafts => Place::Drafts,
            Self::Rules => Place::Rules,
            Self::Activity => Place::Activity,
        }
    }
}

pub(super) fn email(accounts: &[Account], id: AccountId) -> &str {
    let account = accounts.iter().find(|account| account.id == id);
    account.map_or("?", |account| &account.email)
}

fn downloads() -> PathBuf {
    let directory = dirs::download_dir().or_else(dirs::home_dir);
    directory.unwrap_or_default()
}

fn read<T: DeserializeOwned>(data: Value) -> Result<T, serde_json::Error> {
    serde_json::from_value(data)
}

fn is_waiting(approval: &Approval) -> bool {
    approval.state == ApprovalState::Pending
}
