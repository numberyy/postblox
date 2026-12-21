//! Tests of the whole program without a terminal and without a daemon: keys
//! go in, requests and pictures come out.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::app::{App, Call, Errand};
use super::pictures::Pictures;
use super::theme::ThemeName;
use super::view;
use crate::db::folders::FolderCounts;
use crate::db::search::SearchHit;
use crate::db::senders::Sender;
use crate::ipc::{Event, Topic};
use crate::mail::links::Link;
use crate::mail::unsubscribe::Unsubscribe;
use crate::mail::ReplyKind;
use crate::models::{
    Account, AccountId, Action, Approval, ApprovalState, Attachment, AttachmentDisposition,
    AttachmentId, AuditEntry, AuthKind, Draft, DraftId, Effect, Folder, FolderId, FolderRole,
    Message, MessageId, MessageSummary, SendState, SenderState, SyncStatus, ThreadId,
    TransportSecurity,
};
use crate::ops::{AttachmentView, Change, DraftView, FolderView, MessageView, Op, Preview};

pub(super) fn account(email: &str) -> Account {
    Account {
        id: AccountId::new(),
        email: email.into(),
        display_name: None,
        auth_kind: AuthKind::Password,
        imap_host: "imap.example.com".into(),
        imap_port: 993,
        imap_security: TransportSecurity::Tls,
        smtp_host: "smtp.example.com".into(),
        smtp_port: 465,
        smtp_security: TransportSecurity::Tls,
        tls_fingerprint: None,
        username: None,
        server_saves_sent: false,
        secret_ref: None,
        last_synced_at: None,
        sync_status: SyncStatus::Idle,
        sync_error: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// The program with one account, three folders, and a pretended daemon.
struct Lab {
    app: App,
    account: Account,
    folders: Vec<FolderView>,
    hits: Vec<SearchHit>,
    /// What the daemon gives with a message of `hits`, besides its head.
    contents: HashMap<MessageId, Contents>,
    approvals: Vec<Approval>,
    senders: Vec<Sender>,
    drafts: Vec<DraftView>,
    activity: Vec<AuditEntry>,
    /// Requests that were not answered.
    calls: Vec<Call>,
}

impl Lab {
    /// `subjects` from new to old, one minute apart.
    fn new(subjects: &[&str]) -> Self {
        let account = account("me@example.com");
        let folders: Vec<FolderView> = [
            ("INBOX", FolderRole::Inbox),
            ("Archive", FolderRole::Archive),
            ("Trash", FolderRole::Trash),
            ("Drafts", FolderRole::Drafts),
        ]
        .map(|(name, role)| FolderView {
            folder: Folder {
                id: FolderId::new(),
                account_id: account.id,
                name: name.into(),
                delimiter: "/".into(),
                role,
                uid_validity: None,
                uid_next: None,
                highest_modseq: None,
                selectable: true,
                created_at: Utc::now(),
            },
            counts: FolderCounts {
                total: 0,
                unread: 0,
            },
        })
        .into();
        let inbox = folders[0].folder.id;
        let hits = subjects
            .iter()
            .enumerate()
            .map(|(index, subject)| hit(account.id, inbox, subject, index as i64))
            .collect();
        let mut lab = Self {
            app: App::new(ThemeName::Dark, Instant::now()),
            account,
            folders,
            hits,
            contents: HashMap::new(),
            approvals: Vec::new(),
            senders: Vec::new(),
            drafts: Vec::new(),
            activity: Vec::new(),
            calls: Vec::new(),
        };
        lab.app.connected();
        lab.answer();
        lab
    }

    /// Answer all requests that only read. The others wait in `calls`.
    fn answer(&mut self) {
        while !self.app.calls.is_empty() {
            for call in std::mem::take(&mut self.app.calls) {
                match self.read(&call.op) {
                    Some(data) => self.app.on_answer(call.then, Ok(data)),
                    None => self.calls.push(call),
                }
            }
        }
        self.screen();
    }

    /// Answer the newest request that waits.
    fn reply(&mut self, answer: Result<Value, &str>) {
        let call = self.calls.pop().expect("a request waits");
        let answer = answer.map_err(str::to_string);
        self.app.on_answer(call.then, answer);
        self.answer();
    }

    /// Answer a save with a draft to this address.
    fn reply_draft(&mut self, to: &str) -> DraftView {
        let view = draft(self.account.id, to);
        self.reply(Ok(serde_json::to_value(&view).unwrap()));
        view
    }

    fn pop(&mut self) -> Option<Op> {
        self.calls.pop().map(|call| call.op)
    }

    /// Let the list load what changed.
    fn wait(&mut self) {
        self.app.now += Duration::from_secs(1);
        self.app.on_tick();
        self.answer();
    }

    fn read(&self, op: &Op) -> Option<Value> {
        fn json(data: impl Serialize) -> Option<Value> {
            Some(serde_json::to_value(data).unwrap())
        }
        match op {
            Op::AccountList {} => json([&self.account]),
            Op::FolderList {} => json(&self.folders),
            Op::ApprovalList { .. } => json(&self.approvals),
            Op::SenderList { .. } => json(&self.senders),
            Op::DraftList { .. } => json(&self.drafts),
            Op::RuleList {} => Some(json!([])),
            Op::AuditList { .. } => json(&self.activity),
            Op::MessageSearch { limit, offset, .. }
            | Op::ConversationList { limit, offset, .. } => {
                let page = self.hits.iter().skip(*offset as usize);
                json(page.take(*limit as usize).collect::<Vec<_>>())
            }
            Op::ThreadGet { id } => {
                let mut thread: Vec<MessageView> = self
                    .hits
                    .iter()
                    .filter(|hit| hit.message.thread_id == Some(*id))
                    .map(|hit| message_view(hit, self.contents.get(&hit.message.id)))
                    .collect();
                thread.reverse();
                json(thread)
            }
            Op::MessagePrepare { id, .. } => {
                let hit = self.hits.iter().find(|hit| hit.message.id == *id)?;
                Some(json!({
                    "to": [hit.message.from_addr],
                    "cc": [],
                    "subject": "Re: x",
                    "quote": "> old",
                    "in_reply_to": null,
                    "references": null,
                    "attachments": [],
                }))
            }
            _ => None,
        }
    }

    fn press(&mut self, keys: &str) {
        for c in keys.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    fn key(&mut self, key: impl Into<KeyEvent>) {
        self.app.now += Duration::from_millis(50);
        self.app.on_key(key.into());
        self.answer();
    }

    fn control(&mut self, c: char) {
        self.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn event(&mut self, topic: Topic, data: Value) {
        self.app.on_event(&Event { topic, data });
        self.wait();
    }

    fn screen(&mut self) -> String {
        self.screen_of(80, 24)
    }

    fn screen_of(&mut self, columns: u16, rows: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
        terminal
            .draw(|frame| view::draw(frame, &mut self.app))
            .unwrap();
        terminal.backend().to_string()
    }

    #[track_caller]
    fn sees(&mut self, text: &str) {
        let screen = self.screen();
        assert!(screen.contains(text), "{text:?} is not in\n{screen}");
    }

    /// Checks that a row shows `value` after `label` and spaces, so that the
    /// width of a column does not matter.
    #[track_caller]
    fn sees_row(&mut self, label: &str, value: &str) {
        let screen = self.screen();
        let is_row = |row: &str| {
            row.match_indices(label)
                .any(|(start, _)| row[start + label.len()..].trim_start().starts_with(value))
        };
        let has_row = screen.lines().any(is_row);
        assert!(
            has_row,
            "no row shows {label:?} then {value:?} in\n{screen}"
        );
    }

    #[track_caller]
    fn change(&mut self) -> Change {
        match self.pop() {
            Some(Op::Change(change)) => change,
            other => panic!("expected a change, found {other:?}"),
        }
    }
}

pub(super) fn hit(account: AccountId, folder: FolderId, subject: &str, age: i64) -> SearchHit {
    let time: DateTime<Utc> = "2026-01-31T12:00:00Z".parse().unwrap();
    SearchHit {
        message: MessageSummary {
            id: MessageId::new(),
            account_id: account,
            folder_id: folder,
            thread_id: Some(ThreadId::new()),
            uid: 1000 - age,
            message_id_header: None,
            in_reply_to: None,
            references_header: None,
            from_addr: format!("{}@example.com", subject.to_lowercase()),
            from_name: Some(format!("From {subject}")),
            to_addrs: ["me@example.com"].into(),
            cc_addrs: Vec::<String>::new().into(),
            bcc_addrs: Vec::<String>::new().into(),
            reply_to: None,
            subject: Some(subject.into()),
            snippet: Some(format!("snippet {subject}")),
            raw_size: 100,
            flags: vec!["\\Seen"].into(),
            internal_date: time - chrono::Duration::minutes(age),
            sent_at: None,
            created_at: time,
        },
        folder_name: "INBOX".into(),
        attachment_count: 0,
        is_new_sender: false,
        sender_warning: None,
    }
}

/// The files and the text of a message.
#[derive(Clone, Default)]
struct Contents {
    attachments: Vec<Attachment>,
    /// Else the text is short and names the subject.
    text: Option<String>,
    is_cut: bool,
}

fn message_view(hit: &SearchHit, contents: Option<&Contents>) -> MessageView {
    let subject = hit.message.subject.clone().unwrap_or_default();
    let contents = contents.cloned().unwrap_or_default();
    let text = contents
        .text
        .unwrap_or_else(|| format!("body {subject}\n> quoted"));
    MessageView {
        message: Message {
            head: hit.message.clone(),
            text_body: Some(text),
        },
        is_cut: contents.is_cut,
        attachments: contents.attachments,
        is_new_sender: hit.is_new_sender,
        sender_warning: hit.sender_warning.clone(),
    }
}

pub(super) fn approval(agent: &str, subject: &str) -> Approval {
    let preview = Preview::Send {
        from: "me@example.com".into(),
        to: vec!["ann@example.com".into()],
        cc: Vec::new(),
        bcc: vec!["hidden@example.com".into()],
        subject: subject.into(),
        text: "Hello Ann".into(),
        links: vec!["https://evil.example/".into()],
        attachments: vec![("plan.pdf".into(), 12_000)],
        warnings: vec!["a new address".into()],
    };
    let draft_id = DraftId::new();
    Approval {
        id: Uuid::new_v4(),
        agent: agent.into(),
        change: json!({"kind": "send", "draft_id": draft_id}),
        preview: serde_json::to_value(preview).unwrap(),
        draft_id: Some(draft_id),
        state: ApprovalState::Pending,
        result: None,
        created_at: Utc::now(),
        expires_at: Utc::now() + chrono::Duration::hours(1),
        decided_at: None,
    }
}

pub(super) fn draft(account: AccountId, to: &str) -> DraftView {
    DraftView {
        draft: Draft {
            id: DraftId::new(),
            account_id: account,
            in_reply_to_msg: None,
            to_addrs: [to].into(),
            cc_addrs: Vec::<String>::new().into(),
            bcc_addrs: Vec::<String>::new().into(),
            subject: Some("Plan".into()),
            text_body: Some("Hello".into()),
            in_reply_to: None,
            references_header: None,
            message_id_header: None,
            send_state: None,
            created_by: "agent:codex".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        },
        attachments: Vec::new(),
        warnings: vec!["you never wrote to this address".into()],
    }
}

#[test]
fn test_list_shows_mail_and_reader_opens_it() {
    let mut lab = Lab::new(&["One", "Two"]);
    lab.sees("From One");
    lab.sees_row("Two", "snippet Two");
    lab.press("j");
    lab.key(KeyCode::Enter);
    lab.sees("body Two");
    lab.sees("From Two <two@example.com>");
    lab.press("q");
    lab.sees("From One");
    assert!(lab.calls.is_empty(), "{:?}", lab.calls);
}

#[test]
fn test_opening_unread_mail_marks_it_as_read() {
    let mut lab = Lab::new(&["One"]);
    lab.hits[0].message.flags = Vec::<String>::new().into();
    lab.event(Topic::MailUpdated, Value::Null);
    lab.sees("●");
    lab.key(KeyCode::Enter);
    let id = lab.hits[0].message.id;
    assert_eq!(
        lab.change(),
        Change::Mark {
            ids: vec![id],
            read: Some(true),
            starred: None
        }
    );
    lab.press("q");
    assert!(!lab.screen().contains('●'));
}

#[test]
fn test_search_result_opens_the_found_message_and_replies_to_it() {
    let mut lab = Lab::new(&["One", "Two", "Three"]);
    let thread = lab.hits[0].message.thread_id;
    for hit in &mut lab.hits {
        hit.message.thread_id = thread;
    }
    lab.press("/two");
    lab.key(KeyCode::Enter);
    lab.sees("Search: two");
    lab.press("j");
    lab.key(KeyCode::Enter);
    lab.sees("body Two");
    lab.press("r");
    lab.sees("two@example.com");
    lab.control('s');
    let Some(Op::DraftCreate {
        reply: Some(reply), ..
    }) = lab.pop()
    else {
        panic!("expected a reply");
    };
    assert_eq!(reply.message_id, lab.hits[1].message.id);
    assert_eq!(reply.kind, ReplyKind::Reply);
}

#[test]
fn test_conversation_is_one_row_and_one_change() {
    let mut lab = Lab::new(&["One", "Other", "Two"]);
    lab.hits[2].message.thread_id = lab.hits[0].message.thread_id;
    lab.event(Topic::MailUpdated, Value::Null);
    assert!(!lab.screen().contains("From Two"));
    lab.press("e");
    let ids = vec![lab.hits[0].message.id, lab.hits[2].message.id];
    assert_eq!(lab.change(), Change::Archive { ids });
    let screen = lab.screen();
    assert!(screen.contains("From Other") && !screen.contains("From One"));
}

#[test]
fn test_undo_moves_mail_back_to_its_folder() {
    let mut lab = Lab::new(&["One"]);
    let message = lab.hits[0].message.clone();
    lab.press("d");
    lab.sees("There is no mail here.");
    lab.press("z");
    lab.sees("The last change is not done yet");
    lab.reply(Ok(json!({"status": "done"})));
    lab.sees("Moved to the trash: 1 message. Undo: z");
    lab.press("z");
    assert_eq!(
        lab.change(),
        Change::Move {
            ids: vec![message.id],
            folder: message.folder_id.to_string()
        }
    );
    lab.press("z");
    lab.sees("nothing to undo");
}

#[test]
fn test_refused_change_tells_why_and_shows_the_mail_again() {
    let mut lab = Lab::new(&["One"]);
    lab.press("e");
    let error = "there is no folder 'archive'";
    lab.reply(Err(error));
    lab.wait();
    lab.sees(error);
    lab.sees("From One");
}

#[test]
fn test_trash_in_the_trash_deletes_only_after_a_question() {
    let mut lab = Lab::new(&["One"]);
    lab.hits[0].message.folder_id = lab.folders[2].folder.id;
    lab.event(Topic::MailUpdated, Value::Null);
    lab.press("d");
    lab.sees("There is no undo.");
    lab.press("n");
    assert!(lab.calls.is_empty());
    lab.press("dy");
    let ids = vec![lab.hits[0].message.id];
    assert_eq!(lab.change(), Change::Purge { ids });
}

#[test]
fn test_list_loads_all_pages_and_keeps_the_cursor_on_its_row() {
    let subjects: Vec<String> = (0..450).map(|index| format!("S{index}")).collect();
    let subjects: Vec<&str> = subjects.iter().map(String::as_str).collect();
    let mut lab = Lab::new(&subjects);
    for _ in 0..9 {
        lab.key(KeyCode::End);
    }
    lab.sees("From S449");
    let new = hit(lab.account.id, lab.folders[0].folder.id, "New", -5);
    lab.hits.insert(0, new);
    lab.event(Topic::MailNew, json!({"thread_id": null}));
    lab.sees("From S449");
    lab.key(KeyCode::Home);
    lab.sees("From New");
}

#[test]
fn test_selected_rows_get_the_command_together() {
    let mut lab = Lab::new(&["One", "Two", "Three"]);
    lab.press("xx");
    lab.sees("2 selected");
    lab.press("s");
    let ids = vec![lab.hits[0].message.id, lab.hits[1].message.id];
    assert_eq!(
        lab.change(),
        Change::Mark {
            ids,
            read: None,
            starred: Some(true)
        }
    );
    lab.sees("★");
}

#[test]
fn test_go_to_finds_a_folder_by_letters() {
    let mut lab = Lab::new(&["One"]);
    lab.press("garch");
    lab.sees("Archive");
    lab.key(KeyCode::Enter);
    lab.sees(" Archive ");
    lab.key(KeyCode::Esc);
    lab.sees(" Inbox ");
}

#[test]
fn test_approval_shows_everything_before_yes() {
    let mut lab = Lab::new(&["One"]);
    lab.approvals = vec![approval("codex", "First")];
    lab.event(Topic::ApprovalRequested, Value::Null);
    assert_eq!(lab.app.errands, [Errand::Bell]);
    lab.sees("1 approval: A");
    lab.press("A");
    for text in [
        "codex",
        "ann@example.com",
        "hidden@example.com",
        "First",
        "plan.pdf (12 KB)",
        "https://evil.example/",
        "a new address",
        "Hello Ann",
    ] {
        lab.sees(text);
    }
    lab.app.now += Duration::from_secs(1);
    lab.press("y");
    let id = lab.approvals[0].id;
    let Some(Op::ApprovalDecide {
        id: decided,
        approve: true,
    }) = lab.pop()
    else {
        panic!("expected a decision");
    };
    assert_eq!(decided, id);
}

#[test]
fn test_second_press_does_not_approve_the_next_request() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First"), approval("codex", "Second")];
    lab.press("A");
    lab.app.now += Duration::from_secs(1);
    lab.press("yy");
    assert_eq!(lab.calls.len(), 1);
    lab.sees("This is another request");
    lab.app.now += Duration::from_secs(1);
    lab.press("y");
    assert_eq!(lab.calls.len(), 2);
}

#[test]
fn test_new_request_does_not_move_the_cursor_to_another_request() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First"), approval("codex", "Second")];
    lab.press("Aj");
    lab.sees_row("Subject", "Second");
    lab.approvals.insert(0, approval("codex", "Third"));
    lab.event(Topic::ApprovalRequested, Value::Null);
    lab.sees_row("Subject", "Second");
}

#[test]
fn test_cursor_leaves_a_decided_request_when_a_new_one_waits() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First")];
    lab.press("A");
    lab.approvals[0].state = ApprovalState::Done;
    lab.approvals.push(approval("codex", "Second"));
    lab.event(Topic::ApprovalRequested, Value::Null);
    lab.sees_row("Subject", "Second");
}

#[test]
fn test_rule_from_an_approval_can_be_changed_before_it_is_stored() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First")];
    lab.press("Aa");
    lab.sees("allow send to ann@example.com,hidden@example.com by codex");
    lab.key(KeyCode::Enter);
    let Some(Op::RuleCreate { rule }) = lab.pop() else {
        panic!("expected a rule");
    };
    let recipients = "ann@example.com,hidden@example.com";
    assert_eq!(rule.addresses.as_deref(), Some(recipients));
    assert_eq!(rule.agent.as_deref(), Some("codex"));
}

#[test]
fn test_go_to_puts_names_that_start_with_the_text_first() {
    let mut lab = Lab::new(&["One"]);
    lab.press("gd");
    lab.sees("Drafts on the server");
    lab.sees("New senders");
    lab.key(KeyCode::Enter);
    lab.sees("There are no drafts.");
}

#[test]
fn test_new_senders_are_accepted_at_once_and_blocked_after_a_question() {
    let mut lab = Lab::new(&[]);
    lab.senders = ["a@example.com", "b@example.com"]
        .map(|address| Sender {
            address: address.into(),
            subject: Some(format!("Hello from {address}")),
            state: SenderState::New,
            warning: None,
            since: Utc::now(),
        })
        .into();
    lab.event(Topic::MailNew, Value::Null);
    lab.sees("2 new senders");
    lab.press("gsenders");
    lab.key(KeyCode::Enter);
    lab.sees("Hello from a@example.com");
    lab.press("y");
    lab.press("n");
    lab.sees("Block b@example.com?");
    lab.press("y");
    let decisions: Vec<(String, SenderState)> = std::mem::take(&mut lab.calls)
        .into_iter()
        .map(|call| match call.op {
            Op::SenderDecide { address, state } => (address, state),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        decisions,
        [
            ("a@example.com".into(), SenderState::Accepted),
            ("b@example.com".into(), SenderState::Blocked)
        ]
    );
}

#[test]
fn test_message_is_sent_only_after_the_question() {
    let mut lab = Lab::new(&[]);
    lab.press("cann@example.com");
    lab.key(KeyCode::Enter);
    lab.sees_row("To", "ann@example.com");
    lab.control('x');
    let view = lab.reply_draft("ann@example.com");
    for text in [
        "Send to ann@example.com?",
        "! you never wrote to this address",
        "Subject: Plan",
        "y yes, n no",
    ] {
        lab.sees(text);
    }
    assert!(lab.calls.is_empty());
    lab.wait();
    lab.press("y");
    assert_eq!(
        lab.change(),
        Change::Send {
            draft_id: view.draft.id,
            resend: false,
            seen: Some(view.draft.updated_at),
        }
    );
}

#[test]
fn test_question_that_appears_while_the_person_types_is_not_answered() {
    let mut lab = Lab::new(&[]);
    lab.press("cann@example.com");
    lab.control('x');
    lab.reply_draft("ann@example.com");
    lab.press("y");
    assert!(lab.calls.is_empty(), "nobody read the question yet");
    lab.sees("Send to ann@example.com?");
    lab.wait();
    lab.control('y');
    lab.sees("Only y means yes");
    lab.press("y");
    assert!(lab.calls.is_empty());
    lab.sees("ann@example.comy");

    lab.control('x');
    lab.control('p');
    lab.reply_draft("ann@example.com");
    lab.sees("Type a part of the name");
    lab.sees("Saved in Drafts");
}

#[test]
fn test_question_shows_the_warnings_and_the_keys_for_many_recipients() {
    let mut lab = Lab::new(&[]);
    lab.press("c");
    lab.control('x');
    let mut view = draft(lab.account.id, "");
    let addresses: Vec<String> = (0..90).map(|n| format!("person{n}@example.com")).collect();
    view.warnings = vec![
        format!("first message to {}", addresses.join(", ")),
        "the text mentions an attachment, but there is none".into(),
    ];
    view.draft.to_addrs = addresses.into();
    lab.reply(Ok(serde_json::to_value(&view).unwrap()));
    for text in [
        "! first message to person0@example.com",
        "mentions an attachment",
        "Send to 90 addresses: person0@example.com",
        "person4@example.com and 85",
        "y yes, n no",
    ] {
        lab.sees(text);
    }
}

#[test]
fn test_recipient_that_is_not_an_address_is_stored_but_not_sent() {
    let mut lab = Lab::new(&[]);
    lab.press("cann");
    lab.control('x');
    lab.sees("To has text that is not an address");
    assert!(lab.calls.is_empty());
    lab.key(KeyCode::Esc);
    lab.reply_draft("ann");
    lab.sees("Saved in Drafts");
    lab.sees("There is no mail here.");
}

#[test]
fn test_text_that_comes_during_a_save_is_stored_before_closing() {
    let mut lab = Lab::new(&[]);
    lab.press("c");
    lab.control('s');
    lab.app.on_paste("late@example.com");
    lab.key(KeyCode::Esc);
    lab.sees("Saving ...");
    lab.control('d');
    lab.sees("being saved");
    let view = lab.reply_draft("");
    let Some(Op::DraftUpdate { id, content }) = lab.calls.last().map(|call| &call.op) else {
        panic!("expected a second save");
    };
    assert_eq!(*id, view.draft.id);
    assert_eq!(content.to.as_deref().unwrap(), ["late@example.com"]);
    lab.sees("late@example.com");
    lab.reply_draft("late@example.com");
    lab.sees("There is no mail here.");
}

#[test]
fn test_draft_with_an_unknown_result_is_sent_again_after_a_question() {
    let mut lab = Lab::new(&[]);
    let mut view = draft(lab.account.id, "ann@example.com");
    view.draft.send_state = Some(SendState::Unknown);
    lab.drafts = vec![view.clone()];
    lab.press("gdrafts");
    lab.key(KeyCode::Enter);
    lab.sees("[unknown]");
    lab.key(KeyCode::Enter);
    lab.reply(Ok(serde_json::to_value(&view).unwrap()));
    lab.press("x");
    lab.sees("does not change");
    lab.control('x');
    lab.sees("! the result of the last sending is not known");
    lab.wait();
    lab.press("y");
    let change = lab.change();
    assert!(matches!(change, Change::Send { resend: true, .. }));

    view.draft.send_state = Some(SendState::Sent);
    lab.key(KeyCode::Enter);
    lab.reply(Ok(serde_json::to_value(&view).unwrap()));
    lab.control('x');
    lab.sees("This message was sent");
    lab.key(KeyCode::Esc);
    assert!(lab.calls.is_empty());
}

#[test]
fn test_failed_send_names_the_drafts_and_quitting_before_it_asks() {
    let mut lab = Lab::new(&[]);
    lab.press("cann@example.com");
    lab.control('x');
    lab.reply_draft("ann@example.com");
    lab.wait();
    lab.press("yq");
    lab.sees("A message is being sent. Quit?");
    lab.press("n");
    assert!(!lab.app.has_quit);
    lab.reply(Err("the server refused the recipient"));
    lab.sees("the server refused the recipient. The message is in Drafts");
    lab.press("q");
    assert!(lab.app.has_quit);
}

#[test]
fn test_message_can_be_stopped_and_opens_again() {
    let mut lab = Lab::new(&["one"]);
    lab.press("e");
    lab.reply(Ok(json!({"status": "done"})));
    let view = draft(lab.account.id, "ann@example.com");
    let hold = json!({
        "draft_id": view.draft.id, "title": "send to ann@example.com: Plan", "milliseconds": 10_000,
    });
    lab.event(Topic::SendHeld, hold.clone());
    lab.sees("z stops it, 9 s: send to ann@example.com: Plan");
    lab.press("z");
    assert!(
        matches!(lab.calls.last().unwrap().op, Op::SendStop { draft_id } if draft_id == view.draft.id)
    );
    lab.reply(Ok(Value::Null));
    assert!(matches!(lab.calls.last().unwrap().op, Op::DraftGet { id } if id == view.draft.id));
    lab.reply(Ok(serde_json::to_value(&view).unwrap()));
    lab.sees("It was not sent. Here is the draft");
    lab.sees_row("To", "ann@example.com");

    lab.event(Topic::SendHeld, hold);
    lab.sees("ctrl-z stops it");
    lab.control('z');
    lab.reply(Ok(Value::Null));
    lab.sees("It was not sent. It is in Drafts");
    lab.control('z');
    assert!(
        lab.calls.is_empty(),
        "the archived mail is not for this key"
    );
    lab.sees("No message waits any more");
}

#[test]
fn test_message_that_went_out_is_not_offered_for_a_stop() {
    let mut lab = Lab::new(&["one"]);
    lab.press("e");
    lab.reply(Ok(json!({"status": "done"})));
    let hold = json!({"draft_id": DraftId::new(), "title": "send to x: y", "milliseconds": 1500});
    lab.event(Topic::SendHeld, hold);
    lab.sees("z stops it, 1 s");
    lab.app.now += Duration::from_secs(1);
    assert!(lab.app.on_tick(), "the line must go away");
    assert!(!lab.screen().contains("stops it"));
    lab.press("z");
    assert!(matches!(lab.change(), Change::Move { .. }));
}

#[test]
fn test_failed_save_keeps_the_text() {
    let mut lab = Lab::new(&[]);
    lab.press("c");
    lab.key(KeyCode::BackTab);
    lab.press("precious");
    lab.key(KeyCode::Esc);
    lab.reply(Err("the daemon stopped"));
    lab.sees("precious");
    lab.sees("the daemon stopped");
    lab.app.is_connected = false;
    lab.sees("connecting to the daemon");
    lab.press("!");
    lab.sees("precious!");
}

#[test]
fn test_empty_message_closes_without_a_draft() {
    let mut lab = Lab::new(&[]);
    lab.press("c");
    lab.key(KeyCode::Esc);
    assert!(lab.calls.is_empty());
    lab.sees("There is no mail here.");
}

#[test]
fn test_screen_has_no_control_characters_and_fits_every_size() {
    let mut lab = Lab::new(&["One"]);
    lab.approvals = vec![approval("codex", "First")];
    for keys in [
        "", "\n", "r", "\x1b", "q", "A", "?", "\x1b", ":", "\x1b", "g",
    ] {
        for key in keys.chars() {
            match key {
                '\n' => lab.key(KeyCode::Enter),
                '\x1b' => lab.key(KeyCode::Esc),
                key => lab.key(KeyCode::Char(key)),
            }
        }
        for (columns, rows) in [(1, 1), (20, 5), (40, 10), (80, 24), (200, 60)] {
            let screen = lab.screen_of(columns, rows);
            assert!(!screen.chars().any(|c| c.is_control() && c != '\n'));
        }
    }
}

#[test]
fn test_broken_account_is_visible_and_mail_stays() {
    let mut lab = Lab::new(&["One"]);
    lab.account.sync_status = SyncStatus::Error;
    lab.account.sync_error = Some("wrong password".into());
    lab.event(Topic::SyncState, Value::Null);
    lab.sees("me@example.com: wrong password");
    lab.sees("From One");
}

/// Three messages of one conversation; a search finds each of them.
fn one_thread() -> Lab {
    let mut lab = Lab::new(&["One", "Two", "Three"]);
    let thread = lab.hits[0].message.thread_id;
    for hit in &mut lab.hits {
        hit.message.thread_id = thread;
    }
    lab
}

#[test]
fn test_command_in_a_found_conversation_changes_the_marked_message() {
    let mut lab = one_thread();
    lab.press("/x");
    lab.key(KeyCode::Enter);
    lab.press("jx");
    lab.sees("1 selected");
    lab.press("kx");
    lab.key(KeyCode::Enter);
    lab.press("Kd");
    let ids = vec![lab.hits[2].message.id];
    assert_eq!(lab.change(), Change::Trash { ids });
}

#[test]
fn test_move_to_moves_the_mail_that_was_current_when_the_picker_opened() {
    let mut lab = Lab::new(&["One", "Two"]);
    let one = lab.hits[0].message.id;
    lab.press("m");
    lab.hits.remove(0);
    lab.event(Topic::MailUpdated, Value::Null);
    lab.press("archive");
    lab.key(KeyCode::Enter);
    let change = lab.change();
    assert!(matches!(change, Change::Move { ids, .. } if ids == [one]));
}

#[test]
fn test_next_conversation_is_shown_when_the_open_one_left_the_list() {
    let mut lab = Lab::new(&["One", "Two", "Three"]);
    lab.press("/is:unread");
    lab.key(KeyCode::Enter);
    lab.key(KeyCode::Enter);
    lab.sees("body One");
    lab.hits.remove(0);
    lab.event(Topic::MailUpdated, Value::Null);
    lab.press("n");
    lab.sees("body Two");
    lab.press("n");
    lab.sees("body Three");
    lab.press("n");
    lab.sees("There is no other conversation");
    lab.press("p");
    lab.sees("body Two");
}

#[test]
fn test_late_answer_does_not_replace_what_the_person_does_now() {
    let mut lab = Lab::new(&["One"]);
    lab.app.on_key(KeyEvent::from(KeyCode::Char('f')));
    let late = lab.app.calls.pop().unwrap();
    lab.press("cann@example.com");
    let answer = lab.read(&late.op).unwrap();
    lab.app.on_answer(late.then, Ok(answer));
    lab.sees_row("To", "ann@example.com");
    lab.key(KeyCode::Esc);
    lab.reply_draft("ann@example.com");

    lab.app.on_key(KeyEvent::from(KeyCode::Enter));
    let late = lab.app.calls.pop().unwrap();
    lab.press("A");
    let answer = lab.read(&late.op).unwrap();
    lab.app.on_answer(late.then, Ok(answer));
    lab.press("q");
    lab.sees("From One");
}

#[test]
fn test_q_leaves_a_search_and_quits_only_in_the_inbox() {
    let mut lab = Lab::new(&["One"]);
    lab.press("/x");
    lab.key(KeyCode::Enter);
    lab.press("xq");
    lab.sees("Search: x");
    lab.press("q");
    lab.sees(" Inbox ");
    assert!(!lab.app.has_quit);
    lab.press("q");
    assert!(lab.app.has_quit);
}

#[test]
fn test_request_behind_something_else_is_not_approved() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First"), approval("codex", "Second")];
    lab.press("Ac");
    lab.approvals.remove(0);
    lab.event(Topic::ApprovalDecided, Value::Null);
    lab.wait();
    lab.key(KeyCode::Esc);
    lab.press("y");
    assert!(lab.calls.is_empty());
    lab.sees("This is another request");

    lab.screen_of(10, 3);
    lab.app.now += Duration::from_secs(1);
    lab.app.on_key(KeyEvent::from(KeyCode::Char('y')));
    assert!(lab.app.calls.is_empty());
}

#[test]
fn test_long_request_is_approved_only_after_its_last_line() {
    let mut lab = Lab::new(&[]);
    let mut long = approval("codex", "First");
    long.preview["text"] = json!("line\n".repeat(60) + "the end");
    lab.approvals = vec![long];
    lab.press("A");
    lab.wait();
    lab.press("y");
    lab.sees("Read the request to its end first");
    assert!(lab.calls.is_empty());
    for _ in 0..9 {
        lab.press(" ");
    }
    lab.sees("the end");
    lab.press("y");
    assert_eq!(lab.calls.len(), 1);
}

#[test]
fn test_ended_request_does_not_stay_in_the_list_of_waiting_ones() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First")];
    lab.event(Topic::ApprovalRequested, Value::Null);
    lab.sees("1 approval: A");
    lab.approvals[0].state = ApprovalState::Cancelled;
    lab.event(Topic::DraftUpdated, Value::Null);
    assert!(!lab.screen().contains("1 approval"));

    let mut short = approval("codex", "Second");
    short.expires_at = Utc::now();
    lab.approvals = vec![short];
    lab.event(Topic::ApprovalRequested, Value::Null);
    lab.approvals[0].state = ApprovalState::Expired;
    lab.wait();
    assert!(!lab.screen().contains("1 approval"));
}

#[test]
fn test_failed_decision_shows_the_true_state() {
    let mut lab = Lab::new(&[]);
    lab.approvals = vec![approval("codex", "First")];
    lab.press("An");
    lab.sees("denied");
    lab.approvals[0].state = ApprovalState::Cancelled;
    lab.reply(Err("the request does not wait any more"));
    lab.wait();
    lab.sees("cancelled");
}

#[test]
fn test_rule_allows_what_the_request_needs() {
    let mut lab = Lab::new(&[]);
    let mut spam = approval("codex", "");
    spam.preview = serde_json::to_value(Preview::Messages {
        what: "move to Spam".into(),
        action: Action::Delete,
        messages: vec![("ann@example.com".into(), "Plan".into())],
    })
    .unwrap();
    let mut send = approval("codex", "");
    send.preview["cc"] = json!(["bob@example.com"]);
    lab.approvals = vec![spam, send];
    lab.press("Aa");
    lab.sees("allow delete by codex");
    lab.key(KeyCode::Enter);
    lab.reply(Ok(Value::Null));
    lab.sees("It is for later requests");
    lab.press("ja");
    lab.sees("allow send to ann@example.com,bob@example.com,hidden@example.com by");
    lab.key(KeyCode::Enter);
    let Some(Op::RuleCreate { rule }) = lab.pop() else {
        panic!("expected a rule");
    };
    let addresses = "ann@example.com,bob@example.com,hidden@example.com";
    assert_eq!(rule.addresses.as_deref(), Some(addresses));
    assert_eq!(rule.agent.as_deref(), Some("codex"));
    assert_eq!((rule.action, rule.effect), (Action::Send, Effect::Allow));
}

#[test]
fn test_message_about_a_request_names_the_key_only_where_it_works() {
    let mut lab = Lab::new(&[]);
    for (keys, text) in [("", "approval. Look: A"), ("c", "for your approval ")] {
        lab.press(keys);
        lab.event(Topic::ApprovalRequested, Value::Null);
        lab.sees(text);
    }
}

#[test]
fn test_long_sender_name_does_not_hide_the_address() {
    let mut lab = Lab::new(&["One"]);
    let name = "Ann Lee <ann@mybank.example> via the secure mail service of My Bank";
    lab.hits[0].message.from_name = Some(name.into());
    lab.key(KeyCode::Enter);
    lab.sees("<one@example.com>");
}

#[test]
fn test_marked_message_has_its_mark_on_each_line() {
    let mut lab = one_thread();
    lab.key(KeyCode::Enter);
    lab.sees("▌body One");
    lab.press("K");
    let screen = lab.screen();
    assert!(screen.contains("▌body Two") && screen.contains(" body One"));
    let mut alone = Lab::new(&["One"]);
    alone.key(KeyCode::Enter);
    assert!(!alone.screen().contains('▌'));
}

/// Numbered lines of words, each longer than one row, with `name` in front.
fn long_text(name: &str, bytes: usize) -> String {
    let mut text = String::new();
    for line in 0.. {
        if text.len() >= bytes {
            break;
        }
        text += &format!("{name} line {line} {}\n", "word ".repeat(30));
    }
    text
}

/// One open message with this text.
fn reading(text: &str, is_cut: bool) -> Lab {
    let mut lab = Lab::new(&["Long"]);
    let contents = Contents {
        text: Some(text.into()),
        is_cut,
        ..Contents::default()
    };
    lab.contents.insert(lab.hits[0].message.id, contents);
    lab.key(KeyCode::Enter);
    lab
}

/// The first screen of a message with this text, in this size.
fn first_screen(text: &str, columns: u16, rows: u16) -> String {
    let mut lab = Lab::new(&["Long"]);
    let contents = Contents {
        text: Some(text.into()),
        ..Contents::default()
    };
    lab.contents.insert(lab.hits[0].message.id, contents);
    lab.app.on_key(KeyEvent::from(KeyCode::Enter));
    for call in std::mem::take(&mut lab.app.calls) {
        let data = lab.read(&call.op).expect("an answer");
        lab.app.on_answer(call.then, Ok(data));
    }
    lab.screen_of(columns, rows)
}

#[test]
fn test_reader_text_rows_follow_the_width_and_leave_out_the_last_spaces() {
    let mut lab = reading("one two three  \n", false);
    let reader = lab.app.reader.as_mut().unwrap();
    let mut rows_of = |columns| {
        let (text, rows) = reader.text_rows(0, columns);
        let rows = rows.iter().map(|row| text[row.clone()].to_string());
        rows.collect::<Vec<_>>()
    };
    assert_eq!(rows_of(5), ["one ", "two ", "three"]);
    assert_eq!(rows_of(9), ["one two ", "three"]);
    assert_eq!(rows_of(5), ["one ", "two ", "three"]);
}

#[test]
fn test_reader_after_a_change_of_width_shows_the_rows_of_the_new_width() {
    let text = long_text("Long", 20_000);
    let mut lab = reading(&text, false);
    assert_eq!(lab.screen_of(40, 24), first_screen(&text, 40, 24));
    assert_eq!(lab.screen_of(80, 24), first_screen(&text, 80, 24));
    assert_eq!(lab.screen_of(200, 60), first_screen(&text, 200, 60));
}

/// The open conversation of [`one_thread`], with a long text in each message.
fn long_thread() -> Lab {
    let mut lab = one_thread();
    for hit in &lab.hits {
        let name = hit.message.subject.as_deref().unwrap();
        let contents = Contents {
            text: Some(long_text(name, 2_000)),
            ..Contents::default()
        };
        lab.contents.insert(hit.message.id, contents);
    }
    lab.key(KeyCode::Enter);
    lab
}

#[test]
fn test_reader_message_that_closes_and_opens_again_shows_the_same_rows() {
    let mut lab = long_thread();
    lab.sees("One line 0 word");
    lab.key(KeyCode::Enter);
    let closed = lab.screen();
    assert!(!closed.contains("One line 0") && closed.contains("snippet One"));
    lab.key(KeyCode::Enter);
    lab.press("G");
    let mut never_closed = long_thread();
    never_closed.press("G");
    assert_eq!(lab.screen(), never_closed.screen());
    lab.press("K");
    lab.sees("▌Two line 0 word");
    lab.press("J");
    lab.sees("▌One line 0 word");
}

#[test]
fn test_reader_end_of_a_cut_text_shows_its_last_rows_and_the_note() {
    let text = long_text("Long", 20_000);
    let last = text.lines().last().unwrap().split(" word").next().unwrap();
    let mut lab = reading(&text, true);
    lab.sees("Long line 0 word");
    lab.press("G");
    lab.sees(last);
    lab.sees("(The rest of this very long message is not shown.)");
    lab.press("k");
    lab.sees(last);
    assert!(!lab.screen().contains("Long line 0 word"));
}

/// Wrapping 2 MB of text takes long, so the reader must not do it for each
/// key. Run it with `cargo test --lib -- --ignored --nocapture
/// test_reader_with_2_mb`.
#[test]
#[ignore = "a time to compare by hand, not a check"]
fn test_reader_with_2_mb_of_text_prints_the_time_of_100_keys() {
    let mut lab = reading(&long_text("Long", 2 * 1024 * 1024), false);
    let started = Instant::now();
    for _ in 0..100 {
        lab.press("j");
    }
    eprintln!("100 keys with 2 MB of text: {:?}", started.elapsed());
    assert!(!lab.screen().contains("Long line 0 "));
}

#[test]
fn test_picker_stays_open_without_a_match_and_ctrl_c_closes_it() {
    let mut lab = Lab::new(&["One"]);
    lab.press("gzzz");
    lab.key(KeyCode::Enter);
    lab.sees("Nothing has this name");
    lab.control('u');
    lab.key(KeyCode::Down);
    lab.app.on_paste("arch");
    lab.key(KeyCode::Enter);
    lab.sees(" Archive ");
    lab.press("g");
    lab.control('c');
    assert!(!lab.screen().contains("Type a part of the name"));
    assert!(!lab.app.has_quit);
}

#[test]
fn test_list_that_did_not_load_is_not_shown_as_empty() {
    let mut lab = Lab::new(&["One"]);
    lab.press("/x");
    lab.app.on_key(KeyEvent::from(KeyCode::Enter));
    let call = lab.app.calls.pop().unwrap();
    lab.sees("Loading ...");
    lab.app.on_answer(call.then, Err("the disk is full".into()));
    lab.sees("The list did not load");
    lab.sees("the disk is full");
}

#[test]
fn test_missing_account_is_reported_only_after_the_daemon_said_so() {
    for (accounts, text) in [
        (vec![account("me@example.com")], "There is no mail here."),
        (vec![], view::NO_ACCOUNT),
    ] {
        let mut lab = Lab::new(&[]);
        lab.app = App::new(ThemeName::Dark, Instant::now());
        lab.press("c");
        lab.sees("The accounts are not loaded yet");
        lab.app.connected();
        let calls = std::mem::take(&mut lab.app.calls);
        let (late, first): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .partition(|call| matches!(call.op, Op::AccountList {}));
        assert_eq!(late.len(), 1);
        for call in first {
            let data = lab.read(&call.op).unwrap();
            lab.app.on_answer(call.then, Ok(data));
        }
        lab.sees("Loading ...");
        for call in late {
            lab.app.on_answer(call.then, Ok(json!(accounts)));
        }
        lab.sees(text);
    }
}

#[test]
fn test_message_is_written_from_the_account_of_the_open_mail() {
    let mut lab = Lab::new(&["One"]);
    let other = account("other@example.com");
    lab.app.accounts.as_mut().unwrap().push(other.clone());
    lab.hits[0].message.account_id = other.id;
    lab.key(KeyCode::Enter);
    lab.press("c");
    lab.sees_row("From", "other@example.com");
}

/// One open message with these files.
fn with_files(names: &[&str]) -> Lab {
    let mut lab = Lab::new(&["One"]);
    let message_id = lab.hits[0].message.id;
    let attachments = names.iter().map(|name| Attachment {
        id: AttachmentId::new(),
        message_id,
        filename: (*name).into(),
        content_type: "text/plain".into(),
        content_id: None,
        size_bytes: 5,
        disposition: AttachmentDisposition::Attachment,
        storage_path: format!("/x/{name}"),
        created_at: Utc::now(),
    });
    let contents = Contents {
        attachments: attachments.collect(),
        ..Contents::default()
    };
    lab.contents.insert(message_id, contents);
    lab.key(KeyCode::Enter);
    lab
}

/// Answer the request for a file of a message.
fn reply_file(lab: &mut Lab, text: Option<&str>) {
    let Some(Op::AttachmentGet { id }) = lab.calls.last().map(|call| call.op.clone()) else {
        panic!("no file is wanted");
    };
    let mut files = lab
        .contents
        .values()
        .flat_map(|contents| &contents.attachments);
    let view = AttachmentView {
        attachment: files.find(|file| file.id == id).unwrap().clone(),
        text: text.map(str::to_string),
        is_cut: true,
    };
    lab.reply(Ok(serde_json::to_value(view).unwrap()));
}

#[test]
fn test_head_of_a_message_names_its_files_and_the_key_for_links() {
    let mut lab = with_files(&["a.txt"]);
    lab.sees_row("Files", "a.txt (5 B)  see it: o");
    lab.sees_row("Links", "open: l");
    let names: Vec<String> = (1..=7).map(|number| format!("{number}.txt")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut lab = with_files(&names);
    lab.sees("5.txt (5 B)");
    lab.sees("and 2 more  see them: o  save all: S");
    assert!(!lab.screen().contains("6.txt"));
}

#[test]
fn test_files_of_a_message_are_seen_one_after_the_other() {
    let mut lab = with_files(&["a.txt", "b.txt"]);
    lab.press("o");
    lab.sees("b.txt");
    lab.key(KeyCode::Enter);
    reply_file(&mut lab, Some("first text"));
    lab.sees_row("1 of 2", "a.txt");
    lab.press("p");
    lab.sees("There is no other file");
    lab.press("n");
    reply_file(&mut lab, Some("second text"));
    lab.sees_row("2 of 2", "b.txt");
    lab.sees("second text");
    lab.press("n");
    assert!(lab.calls.is_empty());
    lab.press("p");
    reply_file(&mut lab, Some("first text"));
    lab.sees("first text");
}

#[test]
fn test_picture_is_shown_when_it_is_read_and_hidden_behind_a_question() {
    let mut lab = with_files(&["a.png", "b.png"]);
    let picture = || {
        let points = image::RgbImage::from_fn(100, 100, |_, y| image::Rgb([200 - y as u8; 3]));
        Pictures::half_blocks().prepare(points, None)
    };
    lab.press("o");
    lab.key(KeyCode::Enter);
    reply_file(&mut lab, None);
    lab.sees("Loading ...");
    let path = PathBuf::from("/x/a.png");
    assert_eq!(lab.app.errands, [Errand::ReadPicture(path.clone())]);
    assert!(!lab.app.on_tick());
    lab.app.show_picture(&path, Ok(Some(picture())));
    lab.sees("▀");
    assert!(lab.app.on_tick());
    lab.press("o");
    lab.sees("Open a.png with another program?");
    assert!(!lab.screen().contains('▀'));
    lab.press("n");
    lab.sees("▀");

    lab.press("n");
    reply_file(&mut lab, None);
    // The answer for the file before comes too late.
    lab.app.show_picture(&path, Ok(Some(picture())));
    lab.sees("Loading ...");
    let path = PathBuf::from("/x/b.png");
    lab.app.show_picture(&path, Ok(None));
    lab.sees("This file is not text and not a picture.");
    lab.app.show_picture(&path, Err("it is too large".into()));
    lab.sees("There is no picture to show: it is too large.");
}

#[test]
fn test_all_files_are_saved_into_one_folder() {
    let mut lab = with_files(&["a.txt", "b.txt"]);
    lab.press("S");
    lab.sees("Save all files of the message");
    lab.control('u');
    lab.press("/tmp/new");
    lab.key(KeyCode::Enter);
    match &lab.calls[0].op {
        Op::AttachmentExportAll {
            message_id,
            directory,
        } => {
            assert_eq!(*message_id, lab.hits[0].message.id);
            assert_eq!(directory, Path::new("/tmp/new"));
        }
        other => panic!("expected a copy, found {other:?}"),
    }
    lab.reply(Ok(json!(["/tmp/new/a.txt", "/tmp/new/b.txt"])));
    lab.sees("Saved 2 files in /tmp/new");
}

fn link(text: &str, url: &str, named_host: Option<&str>) -> Link {
    Link {
        text: text.into(),
        url: url.into(),
        named_host: named_host.map(str::to_string),
    }
}

/// One open message whose links were asked for.
fn with_links(links: &[Link]) -> Lab {
    let mut lab = with_files(&[]);
    lab.press("l");
    lab.reply(Ok(serde_json::to_value(links).unwrap()));
    lab
}

#[test]
fn test_link_opens_only_after_its_address_was_shown() {
    let evil = "https://evil.example/login";
    let mut lab = with_links(&[
        link("paypal.com", evil, Some("paypal.com")),
        link("", "https://a.example/x", None),
    ]);
    lab.sees("https://a.example/x");
    lab.sees("evil.example");
    lab.key(KeyCode::Enter);
    lab.sees("Open evil.example in the browser?");
    lab.sees(evil);
    lab.sees("The words of the link name another site: paypal.com");
    assert!(lab.app.errands.is_empty());
    lab.press("y");
    assert_eq!(lab.app.errands, [Errand::Open(evil.into())]);
}

#[test]
fn test_mail_link_starts_a_message_and_no_link_says_so() {
    let mut lab = with_links(&[link("Help", "mailto:help@a.example?subject=x", None)]);
    lab.sees_row("To", "help@a.example");
    let mut lab = with_files(&[]);
    lab.press("l");
    let id = lab.hits[0].message.id;
    let asked = lab.calls.last().map(|call| &call.op);
    assert!(matches!(asked, Some(Op::MessageLinks { id: asked }) if *asked == id));
    assert!(!lab.screen().contains("This message has no links"));
    lab.reply(Ok(json!([])));
    lab.sees("This message has no links");
    assert!(lab.app.overlay.is_none());
    assert!(lab.calls.is_empty());
}

#[test]
fn test_false_sender_is_marked_in_the_list_the_message_and_the_senders() {
    let mut lab = Lab::new(&["Invoice"]);
    let text = "paypa1.com looks like paypal.com, which you know";
    let hit = &mut lab.hits[0];
    hit.message.from_addr = "service@paypa1.com".into();
    hit.is_new_sender = true;
    hit.sender_warning = Some(text.into());
    lab.senders = vec![Sender {
        address: "service@paypa1.com".into(),
        subject: Some("Invoice".into()),
        state: SenderState::New,
        warning: Some(text.into()),
        since: Utc::now(),
    }];
    lab.event(Topic::MailNew, Value::Null);
    lab.sees("[check] Invoice");
    lab.key(KeyCode::Enter);
    lab.sees("! This can be a false sender: paypa1.com looks like paypal.com");
    lab.press("gnew");
    lab.key(KeyCode::Enter);
    lab.sees("service@paypa1.com");
    lab.sees("! paypa1.com looks like paypal.com");
}

fn unsubscribe(way: Unsubscribe, warnings: &[&str]) -> Preview {
    Preview::Unsubscribe {
        from: "news@shop.example".into(),
        subject: "Sale".into(),
        way,
        warnings: warnings.iter().map(ToString::to_string).collect(),
    }
}

#[test]
fn test_unsubscribe_says_what_it_does_before_it_starts() {
    let url = "https://shop.example/u?x=1";
    let request = Unsubscribe::Request { url: url.into() };
    let message = Unsubscribe::Mail {
        to: "out@shop.example".into(),
        subject: "stop".into(),
        text: "id=7\n".into(),
    };
    for (way, text) in [
        (
            request,
            "It sends one request to https://shop.example/u?x=1",
        ),
        (message, "It sends a message to out@shop.example: stop id=7"),
    ] {
        let mut lab = with_files(&[]);
        let id = lab.hits[0].message.id;
        lab.press("U");
        let preview = unsubscribe(way, &["this sender is new"]);
        lab.reply(Ok(serde_json::to_value(preview).unwrap()));
        lab.sees("! this sender is new");
        lab.sees("Unsubscribe from news@shop.example?");
        lab.sees(text);
        assert!(lab.calls.is_empty());
        lab.wait();
        lab.press("y");
        let asked = &lab.calls.last().unwrap().op;
        assert!(matches!(asked, Op::Change(Change::Unsubscribe { id: asked }) if *asked == id));
        lab.reply(Ok(json!({"status": "done"})));
        lab.sees("You asked the list to stop");
    }
    let mut lab = with_files(&[]);
    lab.press("U");
    let page = unsubscribe(Unsubscribe::Page { url: url.into() }, &[]);
    lab.reply(Ok(serde_json::to_value(page).unwrap()));
    lab.sees("has only a web page for this. Open it in the browser?");
    lab.sees(url);
    lab.wait();
    lab.press("y");
    assert_eq!(lab.app.errands, [Errand::Open(url.into())]);
}

#[test]
fn test_request_to_unsubscribe_shows_the_target_and_gets_no_rule() {
    let mut lab = Lab::new(&[]);
    let mut request = approval("codex", "");
    let way = Unsubscribe::Request {
        url: "https://shop.example/u".into(),
    };
    request.preview = serde_json::to_value(unsubscribe(way, &["look"])).unwrap();
    lab.approvals = vec![request];
    lab.press("A");
    for text in [
        "unsubscribe from news@shop.example",
        "https://shop.example/u",
        "Sale",
        "look",
    ] {
        lab.sees(text);
    }
    lab.press("a");
    lab.sees("Each unsubscribe needs your approval");
    assert!(lab.calls.is_empty());
}

#[test]
fn test_mail_with_a_person_is_hidden_after_the_rule_was_shown() {
    for (from, to) in [
        ("ann@example.com", "me@example.com"),
        ("ME@example.com", "ann@example.com"),
    ] {
        let mut lab = Lab::new(&["One"]);
        let head = &mut lab.hits[0].message;
        head.from_addr = from.into();
        head.to_addrs = vec![to.to_string()].into();
        lab.key(KeyCode::Enter);
        lab.press("h");
        lab.sees("deny read with ann@example.com");
        lab.key(KeyCode::Enter);
        let Some(Op::RuleCreate { rule }) = lab.pop() else {
            panic!("expected a rule");
        };
        assert_eq!(rule.addresses.as_deref(), Some("ann@example.com"));
        assert_eq!((rule.action, rule.effect), (Action::Read, Effect::Deny));
    }
}

#[test]
fn test_dropped_files_are_attached_and_one_can_be_removed() {
    let directory = tempfile::tempdir().unwrap();
    let names = ["a.txt", "b c.txt"];
    for name in names {
        std::fs::write(directory.path().join(name), "x").unwrap();
    }
    let root = directory.path().display();
    let mut lab = Lab::new(&[]);
    lab.press("c");
    lab.app.on_paste(&format!("{root}/a.txt '{root}/b c.txt'"));
    lab.sees("Attached: a.txt, b c.txt. Remove: ctrl-r");
    lab.sees_row("Files", "2: a.txt, b c.txt");
    lab.app.on_paste("ann@example.com");
    lab.sees_row("To", "ann@example.com");
    lab.control('r');
    lab.sees("Remove a file");
    lab.key(KeyCode::Enter);
    // The end of the row: no other file follows.
    lab.sees_row("Files", "b c.txt  ");
    // The last file goes without a question, and then there is none.
    lab.control('r');
    lab.control('r');
    lab.sees("This message has no files");

    lab.control('a');
    lab.app.on_paste(&format!("{root}/b\\ c.txt"));
    lab.key(KeyCode::Enter);
    lab.sees_row("Files", "b c.txt  ");
    lab.sees_row("To", "ann@example.com");
}

#[test]
fn test_file_is_saved_elsewhere_after_a_failure_and_its_end_is_visible() {
    let mut lab = with_files(&["plan.txt"]);
    lab.press("o");
    reply_file(&mut lab, Some(&"line\n".repeat(60)));
    lab.press("G");
    lab.sees("This is the first part of the file.");
    lab.press("s");
    lab.key(KeyCode::Enter);
    assert!(!lab.screen().contains("Path of the new file"));
    lab.reply(Err("the file exists"));
    lab.sees("the file exists");
    lab.sees("plan.txt");
    lab.sees("Path of the new file");
}

#[test]
fn test_open_activity_page_shows_new_changes() {
    let entry = |what: &str| AuditEntry {
        id: Uuid::new_v4(),
        actor: "agent:codex".into(),
        action: "message.change".into(),
        target: None,
        details: json!({"what": what}),
        created_at: Utc::now(),
    };
    let mut lab = Lab::new(&[]);
    lab.activity = vec![entry("move to the archive: Plan")];
    lab.press("gactivity");
    lab.key(KeyCode::Enter);
    lab.sees("move to the archive: Plan");
    lab.activity.insert(0, entry("mark as unread: Plan"));
    lab.event(Topic::MailUpdated, Value::Null);
    lab.sees("mark as unread: Plan");
}

#[test]
fn test_tick_draws_only_when_a_message_ends() {
    let mut lab = Lab::new(&[]);
    assert!(!lab.app.on_tick());
    lab.app.say("Hello");
    lab.app.now += Duration::from_secs(7);
    assert!(lab.app.on_tick());
    assert!(!lab.app.on_tick());
}

#[tokio::test]
async fn test_open_message_that_can_not_be_saved_is_not_dropped_in_silence() {
    let mut program = super::Program::new(ThemeName::Dark, None);
    assert!(program.save_open_message().await.is_ok());
    program.app.accounts = Some(vec![account("me@example.com")]);
    for key in ['c', 'a'] {
        program.app.on_key(KeyEvent::from(KeyCode::Char(key)));
    }
    let result = program.save_open_message().await;
    assert!(matches!(result, Err(super::TuiError::Unsaved)));
}

#[tokio::test]
async fn test_take_ready_takes_waiting_events_and_answers_for_one_drawing() {
    let mut app = App::new(ThemeName::Dark, Instant::now());
    let (sender, mut events) = tokio::sync::mpsc::channel(300);
    let mut answers = tokio::task::JoinSet::new();
    assert_eq!(
        super::take_ready(&mut app, Some(&mut events), &mut answers),
        0
    );
    for _ in 0..300 {
        let event = Event {
            topic: Topic::MailNew,
            data: Value::Null,
        };
        sender.try_send(event).unwrap();
    }
    for _ in 0..10 {
        answers.spawn(async { (super::app::Then::Nothing, Ok(Value::Null)) });
    }
    // The answers are done when this task runs again.
    tokio::task::yield_now().await;
    let mut passes = Vec::new();
    loop {
        match super::take_ready(&mut app, Some(&mut events), &mut answers) {
            0 => break,
            taken => passes.push(taken),
        }
    }
    eprintln!("310 waiting events and answers, taken in these passes: {passes:?}");
    assert_eq!(passes, [super::MAX_READY, 310 - super::MAX_READY]);
    assert!(app.mail.is_stale);
    assert!(answers.is_empty() && events.is_empty());
    assert_eq!(super::take_ready(&mut app, None, &mut answers), 0);
}
