//! Makes one local folder equal to the folder on the server.
//!
//! The local state is the set of UIDs that are stored. Each pass compares it
//! with the UIDs on the server and downloads what is missing, newest first.
//! An interrupted download needs no bookkeeping: the next pass finds the same
//! messages missing.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::Utc;
use serde_json::{json, Value};
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::SyncError;
use crate::attachments;
use crate::db;
use crate::imap::{FetchedMessage, FolderState, ImapSession, ListedMessage};
use crate::ipc::{Hub, Topic};
use crate::mail::imposter::Known;
use crate::mail::parser::{self, ParsedEmail};
use crate::models::{
    AddressList, Folder, FolderId, FolderRole, MessageFlags, MessageId, SenderState, ThreadId,
};

/// One download step ends at this size, so that commands do not wait long and
/// little work is lost with the connection.
const STEP_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const STEP_MESSAGES: usize = 100;

/// Most rows that one transaction changes and that one event names, so that
/// other work on the database does not wait long.
pub(super) const CHUNK: usize = 500;

/// What changed in a folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FolderReport {
    /// Messages that were downloaded.
    pub added: u64,
    /// Messages that are gone from the server.
    pub removed: u64,
    /// Messages whose flags changed.
    pub updated: u64,
    /// Messages that the server listed but did not deliver. They are tried
    /// again in the next pass.
    pub failed: u64,
}

impl FolderReport {
    /// Whether the local copy is not the same as before.
    pub(super) fn has_changes(&self) -> bool {
        self.added + self.updated + self.removed > 0
    }
}

impl std::ops::AddAssign for FolderReport {
    fn add_assign(&mut self, other: Self) {
        self.added += other.added;
        self.removed += other.removed;
        self.updated += other.updated;
        self.failed += other.failed;
    }
}

/// A pass over one folder.
pub(super) struct FolderPass {
    /// The folder as the last pass left it.
    folder: Folder,
    server: FolderState,
    missing: Vec<ListedMessage>,
    /// The lowest UID of an arrival that the server did not deliver.
    undelivered: Option<i64>,
    report: FolderReport,
}

impl FolderPass {
    /// Select the folder, apply removals and flag changes, and find out what
    /// is missing. Returns `None` when nothing changed since the last pass.
    pub(super) async fn begin(
        pool: &SqlitePool,
        hub: &Hub,
        session: &mut dyn ImapSession,
        id: FolderId,
    ) -> Result<Option<Self>, SyncError> {
        let mut folder = db::folders::get(pool, id)
            .await?
            .ok_or_else(|| SyncError::NotFound("the folder is gone".into()))?;
        let server = session.select(&folder.name).await?;

        if folder.uid_validity != Some(server.uid_validity.into()) {
            let stored = db::messages::stored_uids(pool, id).await?;
            let ids: Vec<MessageId> = stored.iter().map(|message| message.id).collect();
            remove(pool, &ids).await?;
            db::folders::begin_sync(pool, id, server.uid_validity).await?;
            folder.uid_next = None;
            folder.highest_modseq = None;
        } else if is_unchanged(&folder, &server)
            && db::messages::count_in_folder(pool, id).await? == i64::from(server.exists)
        {
            return Ok(None);
        }

        let changed_since = server
            .highest_modseq
            .and(folder.highest_modseq)
            .and_then(|modseq| u64::try_from(modseq).ok());
        let listed = match server.exists {
            0 => Vec::new(),
            _ => session.list(changed_since).await?,
        };
        // A change during the listing can name a message a second time.
        let mut listed: BTreeMap<u32, ListedMessage> = listed
            .into_iter()
            .map(|message| (message.uid, message))
            .collect();

        let by_uid = |rows: Vec<db::messages::StoredUid>| {
            let rows = rows.into_iter();
            let rows = rows.map(|message| (message.uid, (message.id, message.flags)));
            rows.collect::<HashMap<_, _>>()
        };
        let is_complete = changed_since.is_none();
        // A listing of changes names few of the stored messages.
        let mut stored = by_uid(match is_complete {
            true => db::messages::stored_uids(pool, id).await?,
            false => {
                let uids: Vec<u32> = listed.keys().copied().collect();
                db::messages::with_uids(pool, id, &uids).await?
            }
        });
        let added = listed
            .keys()
            .filter(|uid| !stored.contains_key(uid))
            .count();
        let gone: Vec<MessageId> = if is_complete
            || db::messages::count_in_folder(pool, id).await? + added as i64
                != i64::from(server.exists)
        {
            let present: HashSet<u32> = match is_complete {
                true => listed.keys().copied().collect(),
                false => {
                    stored = by_uid(db::messages::stored_uids(pool, id).await?);
                    session.uids().await?.into_iter().collect()
                }
            };
            for uid in &present {
                if !stored.contains_key(uid) {
                    listed.entry(*uid).or_insert_with(|| ListedMessage {
                        uid: *uid,
                        flags: MessageFlags::default(),
                        size: None,
                    });
                }
            }
            let is_gone = |uid: &u32| !present.contains(uid);
            let gone = stored.iter().filter(|(uid, _)| is_gone(uid));
            gone.map(|(_, (id, _))| *id).collect()
        } else {
            Vec::new()
        };

        let mut missing = Vec::new();
        let mut reflagged = Vec::new();
        for message in listed.into_values() {
            match stored.get(&message.uid) {
                None => missing.push(message),
                Some((id, flags)) if !same_flags(flags, &message.flags) => {
                    reflagged.push((*id, message.flags));
                }
                Some(_) => {}
            }
        }

        let report = FolderReport {
            removed: gone.len() as u64,
            updated: reflagged.len() as u64,
            ..FolderReport::default()
        };
        let announce = |removed: &[MessageId], flags: Vec<Value>| {
            hub.publish(
                Topic::MailUpdated,
                json!({
                    "account_id": folder.account_id,
                    "folder_id": id,
                    "removed": removed,
                    "flags": flags,
                }),
            );
        };
        for ids in gone.chunks(CHUNK) {
            remove(pool, ids).await?;
            announce(ids, Vec::new());
        }
        for messages in reflagged.chunks(CHUNK) {
            let mut tx = db::write(pool).await?;
            for (id, flags) in messages {
                db::messages::set_flags(&mut *tx, *id, flags).await?;
            }
            tx.commit().await?;
            let flags = messages
                .iter()
                .map(|(id, flags)| json!({"id": id, "flags": flags}));
            announce(&[], flags.collect());
        }
        Ok(Some(Self {
            folder,
            server,
            missing,
            undelivered: None,
            report,
        }))
    }

    /// Select the folder again, after a command selected another one.
    pub(super) async fn select(&self, session: &mut dyn ImapSession) -> Result<(), SyncError> {
        let state = session.select(&self.folder.name).await?;
        if state.uid_validity != self.server.uid_validity {
            return Err(SyncError::FolderRebuilt(self.folder.name.clone()));
        }
        Ok(())
    }

    /// Download the next messages of the selected folder. Returns `false`
    /// when nothing is left.
    pub(super) async fn step(
        &mut self,
        pool: &SqlitePool,
        hub: &Hub,
        session: &mut dyn ImapSession,
    ) -> Result<bool, SyncError> {
        let mut wanted = HashSet::new();
        let mut bytes = 0;
        while let Some(next) = self.missing.last() {
            let size = next.size.map_or(STEP_BYTES, u64::from);
            if !wanted.is_empty() && (bytes + size > STEP_BYTES || wanted.len() == STEP_MESSAGES) {
                break;
            }
            bytes += size;
            wanted.insert(next.uid);
            self.missing.pop();
        }
        if wanted.is_empty() {
            return Ok(false);
        }

        let mut fetched = download(session, &wanted).await?;
        fetched.retain(|message| wanted.remove(&message.uid));
        self.report.failed += wanted.len() as u64;
        let lost = wanted
            .into_iter()
            .filter(|uid| is_arrival(&self.folder, *uid));
        self.undelivered = lost.map(i64::from).chain(self.undelivered).min();

        let stored = store(pool, &self.folder, &fetched).await?;
        self.report.added += stored.len() as u64;
        for message in stored.iter().filter(|message| message.is_news) {
            hub.publish(
                Topic::MailNew,
                json!({
                    "account_id": self.folder.account_id,
                    "folder_id": self.folder.id,
                    "thread_id": message.thread,
                    "message_id": message.id,
                }),
            );
        }
        hub.publish(
            Topic::AccountSynced,
            json!({
                "account_id": self.folder.account_id,
                "folder_id": self.folder.id,
                "added": stored.len(),
                "remaining": self.missing.len(),
            }),
        );
        Ok(!self.missing.is_empty())
    }

    /// Remember the server state, so the next pass can be skipped when
    /// nothing changed. Messages that the server did not deliver are tried
    /// again, and those that are new stay new.
    pub(super) async fn finish(self, pool: &SqlitePool) -> Result<FolderReport, SyncError> {
        let is_complete = self.report.failed == 0;
        if !is_complete {
            tracing::warn!(
                folder = %self.folder.name,
                failed = self.report.failed,
                "the server did not deliver some messages"
            );
        }
        let uid_next = i64::from(self.server.uid_next.unwrap_or(0));
        let modseq = self.server.highest_modseq.filter(|_| is_complete);
        db::folders::finish_sync(
            pool,
            self.folder.id,
            self.undelivered.map_or(uid_next, |uid| uid.min(uid_next)),
            modseq.and_then(|modseq| i64::try_from(modseq).ok()),
        )
        .await?;
        Ok(self.report)
    }
}

/// Get messages from the server. One message that the server can not read must
/// not hold back the others, so after a refusal each one is asked for alone.
async fn download(
    session: &mut dyn ImapSession,
    uids: &HashSet<u32>,
) -> Result<Vec<FetchedMessage>, SyncError> {
    let uids: Vec<u32> = uids.iter().copied().collect();
    match session.fetch(&uids).await {
        Err(error) if error.keeps_connection() => {}
        result => return Ok(result?),
    }
    let mut fetched = Vec::new();
    for uid in uids {
        match session.fetch(&[uid]).await {
            Err(error) if error.keeps_connection() => {
                tracing::debug!(uid, %error, "the server refused a message");
            }
            result => fetched.extend(result?),
        }
    }
    Ok(fetched)
}

/// Whether a message came after the last pass. Everything in a folder that
/// was never compared is old.
fn is_arrival(folder: &Folder, uid: u32) -> bool {
    folder.uid_next.is_some_and(|next| i64::from(uid) >= next)
}

/// Without a modification number, a flag change is invisible from here, so
/// the folder must be listed again.
fn is_unchanged(folder: &Folder, server: &FolderState) -> bool {
    let modseq = server
        .highest_modseq
        .and_then(|modseq| i64::try_from(modseq).ok());
    modseq.is_some()
        && modseq == folder.highest_modseq
        && folder.uid_next == server.uid_next.map(i64::from)
}

fn same_flags(a: &MessageFlags, b: &MessageFlags) -> bool {
    let sorted = |flags: &MessageFlags| {
        let mut flags = flags.to_vec();
        flags.sort_unstable();
        flags
    };
    sorted(a) == sorted(b)
}

/// Delete local messages with their attachments and empty threads.
pub(super) async fn remove(pool: &SqlitePool, ids: &[MessageId]) -> Result<(), SyncError> {
    if ids.is_empty() {
        return Ok(());
    }
    let root = attachments::attachment_root(pool).await?;
    for ids in ids.chunks(CHUNK) {
        let mut tx = db::write(pool).await?;
        let threads = db::messages::delete(&mut tx, ids).await?;
        db::threads::refresh(&mut tx, &threads).await?;
        tx.commit().await?;
        attachments::remove_for_messages(&root, ids).await;
    }
    Ok(())
}

struct StoredMessage {
    id: MessageId,
    thread: ThreadId,
    /// A person wants to hear of it.
    is_news: bool,
}

/// Store downloaded messages in one transaction. Their files are written
/// before it, so that other work on the database does not wait for them.
async fn store(
    pool: &SqlitePool,
    folder: &Folder,
    fetched: &[FetchedMessage],
) -> Result<Vec<StoredMessage>, SyncError> {
    let read = |message: &FetchedMessage| {
        parser::parse(&message.raw).unwrap_or_else(|error| {
            tracing::warn!(folder = %folder.name, uid = message.uid, %error, "unreadable message");
            ParsedEmail {
                subject: Some("(unreadable message)".into()),
                ..ParsedEmail::default()
            }
        })
    };
    // Other work on the database must not wait for the parser.
    let parsed: Vec<ParsedEmail> = fetched.iter().map(read).collect();
    let root = attachments::attachment_root(pool).await?;

    let mut with_files = Vec::new();
    let result = async {
        let mut emails = Vec::with_capacity(parsed.len());
        for mut email in parsed {
            let id = MessageId::new();
            let files = std::mem::take(&mut email.attachments);
            let rows = match files.is_empty() {
                true => Vec::new(),
                false => {
                    with_files.push(id);
                    attachments::save(&root, id, &files).await?
                }
            };
            emails.push((id, email, rows));
        }

        let mut tx = db::write(pool).await?;
        let mut stored = Vec::with_capacity(fetched.len());
        let mut known = None;
        for (message, (id, email, files)) in fetched.iter().zip(emails) {
            let thread = db::threads::assign(
                &mut tx,
                folder.account_id,
                &email.related_ids(),
                email.subject.as_deref(),
            )
            .await?;
            if let Some(message_id) = &email.message_id {
                db::drafts::delete_if_sent(&mut tx, folder.account_id, message_id).await?;
            }
            let is_arrival = is_arrival(folder, message.uid);
            let is_blocked =
                note_people(&mut tx, folder.role, &email, is_arrival, &mut known).await?;
            let is_news = is_arrival && !is_blocked && is_news(&mut tx, folder, &email).await?;
            let row = new_message(folder, id, thread, message, email);
            db::messages::create(&mut *tx, &row).await?;
            for file in &files {
                db::attachments::create(&mut *tx, file).await?;
            }
            stored.push(StoredMessage {
                id,
                thread,
                is_news,
            });
        }
        let mut threads: Vec<ThreadId> = stored.iter().map(|message| message.thread).collect();
        threads.sort_unstable();
        threads.dedup();
        db::threads::refresh(&mut tx, &threads).await?;
        tx.commit().await?;
        Ok::<_, SyncError>(stored)
    }
    .await;

    if result.is_err() {
        attachments::remove_for_messages(&root, &with_files).await;
    }
    result
}

/// Whether a message that just came is new to the person. A label or a move
/// also makes a message appear in a folder.
async fn is_news(
    tx: &mut Transaction<'_, Sqlite>,
    folder: &Folder,
    email: &ParsedEmail,
) -> Result<bool, SyncError> {
    if !matches!(folder.role, FolderRole::Inbox | FolderRole::Custom) {
        return Ok(false);
    }
    let Some(message_id) = &email.message_id else {
        return Ok(true);
    };
    Ok(!db::messages::is_in_another_folder(&mut **tx, folder, message_id).await?)
}

/// Tell the screener who wrote, or who the person wrote to. Everybody who
/// wrote before the first pass over a folder is a known sender. Returns
/// whether the sender is blocked. `known` is loaded for the first new sender.
async fn note_people(
    tx: &mut Transaction<'_, Sqlite>,
    role: FolderRole,
    email: &ParsedEmail,
    is_arrival: bool,
    known: &mut Option<Known>,
) -> Result<bool, SyncError> {
    match role {
        FolderRole::Sent => {
            // The person can write from more than one address.
            let mine = std::iter::once(&email.from);
            for address in mine.chain(&email.to).chain(&email.cc).chain(&email.bcc) {
                db::senders::accept_new(&mut **tx, address).await?;
            }
            return Ok(false);
        }
        FolderRole::Drafts | FolderRole::Spam | FolderRole::Trash => return Ok(false),
        _ if email.from.is_empty() => return Ok(false),
        _ => {}
    }
    let state = if is_arrival {
        SenderState::New
    } else {
        SenderState::Accepted
    };
    db::senders::note(&mut **tx, &email.from, email.subject.as_deref(), state).await?;
    let sender = db::senders::get(&mut **tx, &email.from).await?;
    let state = sender.map(|sender| sender.state);
    if is_arrival && state == Some(SenderState::New) {
        let known = match known {
            Some(known) => known,
            None => {
                let people = db::senders::known_names(&mut **tx).await?;
                let people = people.iter();
                known.insert(Known::new(
                    people.map(|(address, name)| (address.as_str(), name.as_deref())),
                ))
            }
        };
        if let Some(doubt) = known.doubt(email.from_name.as_deref(), &email.from) {
            db::senders::warn(&mut **tx, &email.from, &doubt).await?;
        }
    }
    Ok(state == Some(SenderState::Blocked))
}

const SNIPPET_CHARS: usize = 200;

fn new_message(
    folder: &Folder,
    id: MessageId,
    thread_id: ThreadId,
    fetched: &FetchedMessage,
    parsed: ParsedEmail,
) -> db::messages::NewMessage {
    let snippet = parsed.text_body.as_deref().map(snippet);
    db::messages::NewMessage {
        id,
        account_id: folder.account_id,
        folder_id: folder.id,
        thread_id: Some(thread_id),
        uid: i64::from(fetched.uid),
        message_id_header: parsed.message_id,
        in_reply_to: parsed.in_reply_to,
        references_header: (!parsed.references.is_empty()).then(|| parsed.references.join(" ")),
        from_addr: parsed.from,
        from_name: parsed.from_name,
        to_addrs: AddressList::from(parsed.to),
        cc_addrs: AddressList::from(parsed.cc),
        bcc_addrs: AddressList::from(parsed.bcc),
        reply_to: parsed.reply_to,
        subject: parsed.subject,
        snippet,
        text_body: parsed.text_body,
        html_body: parsed.html_body,
        raw_size: fetched.raw.len() as i64,
        flags: fetched.flags.clone(),
        internal_date: fetched
            .internal_date
            .or(parsed.date)
            .unwrap_or_else(Utc::now),
        sent_at: parsed.date,
    }
}

/// The first words of a body on one line.
fn snippet(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() >= SNIPPET_CHARS {
            break;
        }
    }
    out.chars().take(SNIPPET_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snippet_joins_lines_and_stops_at_the_limit() {
        assert_eq!(snippet("  Hello\r\n\n\tworld  "), "Hello world");
        assert_eq!(snippet(""), "");
        let long = "é".repeat(500);
        assert_eq!(snippet(&long).chars().count(), SNIPPET_CHARS);
    }

    #[tokio::test]
    async fn test_store_that_fails_leaves_no_files() {
        let directory = tempfile::tempdir().unwrap();
        let pool = db::connect(&directory.path().join("x.db")).await.unwrap();
        let account = db::test_account(&pool).await;
        let id = db::folders::test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
        let folder = db::folders::get(&pool, id).await.unwrap().unwrap();
        // A message of a folder that is gone can not be inserted.
        db::folders::delete(&pool, id).await.unwrap();
        let raw = "Message-ID: <f@x>\r\nFrom: a@example.com\r\nMIME-Version: 1.0\r\n\
                   Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\ntext\r\n\
                   --b\r\nContent-Disposition: attachment; filename=\"a.csv\"\r\n\r\n\
                   1,2\r\n--b--\r\n";
        let fetched = FetchedMessage {
            uid: 1,
            flags: MessageFlags::default(),
            internal_date: None,
            raw: raw.into(),
        };

        assert!(store(&pool, &folder, &[fetched]).await.is_err());

        let root = attachments::attachment_root(&pool).await.unwrap();
        let left = std::fs::read_dir(&root).map_or(0, |files| files.count());
        assert_eq!(left, 0, "{}", root.display());
    }

    #[test]
    fn test_same_flags_ignores_the_order() {
        let a = MessageFlags::from(vec!["\\Seen", "work"]);
        let b = MessageFlags::from(vec!["work", "\\Seen"]);
        assert!(same_flags(&a, &b));
        assert!(!same_flags(&a, &MessageFlags::default()));
    }
}
