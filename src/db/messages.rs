//! The `messages` table: one row for each message in each folder.

use chrono::{DateTime, Utc};
use sqlx::{QueryBuilder, Sqlite, SqliteExecutor, SqlitePool, Transaction};

use crate::db::{DbError, MAX_IDS_PER_QUERY};
use crate::models::{
    AccountId, AddressList, Folder, FolderId, Message, MessageFlags, MessageId, MessageSummary,
    ThreadId,
};

/// A message to insert.
#[derive(Debug, Clone)]
pub struct NewMessage {
    /// Id of the message. Sync makes it before the insert, to name the
    /// directory of the files of the message.
    pub id: MessageId,
    /// Account of the message.
    pub account_id: AccountId,
    /// Folder of the message.
    pub folder_id: FolderId,
    /// Conversation of the message.
    pub thread_id: Option<ThreadId>,
    /// UID inside the folder.
    pub uid: i64,
    /// `Message-ID` header.
    pub message_id_header: Option<String>,
    /// `In-Reply-To` header.
    pub in_reply_to: Option<String>,
    /// `References` header.
    pub references_header: Option<String>,
    /// Address of the sender.
    pub from_addr: String,
    /// Name of the sender.
    pub from_name: Option<String>,
    /// `To` addresses.
    pub to_addrs: AddressList,
    /// `Cc` addresses.
    pub cc_addrs: AddressList,
    /// `Bcc` addresses, on sent copies.
    pub bcc_addrs: AddressList,
    /// `Reply-To` address.
    pub reply_to: Option<String>,
    /// Subject line.
    pub subject: Option<String>,
    /// First words of the body.
    pub snippet: Option<String>,
    /// Text of the message.
    pub text_body: Option<String>,
    /// HTML of the message.
    pub html_body: Option<String>,
    /// Size of the whole message in bytes.
    pub raw_size: i64,
    /// IMAP flags.
    pub flags: MessageFlags,
    /// Arrival time.
    pub internal_date: DateTime<Utc>,
    /// `Date` header.
    pub sent_at: Option<DateTime<Utc>>,
}

/// Columns of a [`MessageSummary`], with a table prefix or `""`.
macro_rules! message_summary_cols {
    (@ $prefix:literal $first:ident $(, $rest:ident)*) => {
        concat!($prefix, stringify!($first) $(, ", ", $prefix, stringify!($rest))*)
    };
    ($prefix:literal) => {
        message_summary_cols!(@ $prefix id, account_id, folder_id, thread_id, uid,
            message_id_header, in_reply_to, references_header, from_addr, from_name, to_addrs,
            cc_addrs, bcc_addrs, reply_to, subject, snippet, raw_size, flags, internal_date,
            sent_at, created_at)
    };
}
pub(crate) use message_summary_cols;

macro_rules! message_cols {
    () => {
        concat!(message_summary_cols!("m."), ", m.text_body")
    };
}

/// Keeps one copy of each message that is in several folders: the one that a
/// person looks for first. Trash is better than the folder with all mail,
/// which can list deleted mail for some time. Two messages of one folder are
/// never the same one, whatever their `Message-ID` says. Needs the tables
/// `messages m` and `folders f`.
macro_rules! is_best_copy {
    (@rank $folder:literal) => {
        concat!(
            "CASE ", $folder, ".role WHEN 'inbox' THEN 0 WHEN 'sent' THEN 1 WHEN 'custom' THEN 2 \
             WHEN 'archive' THEN 3 WHEN 'all' THEN 5 ELSE 4 END"
        )
    };
    () => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM messages o JOIN folders fo ON fo.id = o.folder_id \
             WHERE o.account_id = m.account_id AND o.message_id_header = m.message_id_header \
             AND o.folder_id <> m.folder_id AND (",
            is_best_copy!(@rank "fo"),
            ", fo.id) < (",
            is_best_copy!(@rank "f"),
            ", f.id))"
        )
    };
}
pub(crate) use is_best_copy;

/// Insert a message. Returns its id.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails, for example when the
/// folder already has this UID.
pub async fn create(
    executor: impl SqliteExecutor<'_>,
    new: &NewMessage,
) -> Result<MessageId, DbError> {
    sqlx::query(
        "INSERT INTO messages \
         (id, account_id, folder_id, thread_id, uid, message_id_header, in_reply_to, \
          references_header, from_addr, from_name, to_addrs, cc_addrs, bcc_addrs, reply_to, \
          subject, snippet, text_body, html_body, raw_size, flags, internal_date, sent_at) \
          VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(new.id)
    .bind(new.account_id)
    .bind(new.folder_id)
    .bind(new.thread_id)
    .bind(new.uid)
    .bind(&new.message_id_header)
    .bind(&new.in_reply_to)
    .bind(&new.references_header)
    .bind(&new.from_addr)
    .bind(&new.from_name)
    .bind(&new.to_addrs)
    .bind(&new.cc_addrs)
    .bind(&new.bcc_addrs)
    .bind(&new.reply_to)
    .bind(&new.subject)
    .bind(&new.snippet)
    .bind(&new.text_body)
    .bind(&new.html_body)
    .bind(new.raw_size)
    .bind(&new.flags)
    .bind(new.internal_date)
    .bind(new.sent_at)
    .execute(executor)
    .await?;
    Ok(new.id)
}

/// Look up a message.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn get(pool: &SqlitePool, id: MessageId) -> Result<Option<Message>, DbError> {
    let q = concat!(
        "SELECT ",
        message_cols!(),
        " FROM messages m WHERE m.id = ?"
    );
    Ok(sqlx::query_as(q).bind(id).fetch_optional(pool).await?)
}

/// The HTML of a message, if it has one.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn html(pool: &SqlitePool, id: MessageId) -> Result<Option<String>, DbError> {
    let html = sqlx::query_scalar("SELECT html_body FROM messages WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(html.flatten())
}

/// The messages of `ids` that exist, in no particular order.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn summaries(
    pool: &SqlitePool,
    ids: &[MessageId],
) -> Result<Vec<MessageSummary>, DbError> {
    let mut query = QueryBuilder::new(concat!(
        "SELECT ",
        message_summary_cols!(""),
        " FROM messages WHERE id IN ("
    ));
    let mut list = query.separated(",");
    for id in ids {
        list.push_bind(id);
    }
    query.push(")");
    Ok(query.build_query_as().fetch_all(pool).await?)
}

/// The ids of all messages of an account.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn ids_of_account(
    pool: &SqlitePool,
    account_id: AccountId,
) -> Result<Vec<MessageId>, DbError> {
    Ok(
        sqlx::query_scalar("SELECT id FROM messages WHERE account_id = ?")
            .bind(account_id)
            .fetch_all(pool)
            .await?,
    )
}

/// List a conversation with bodies, oldest first. A message that is in more
/// than one folder is listed once.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list_by_thread(
    pool: &SqlitePool,
    thread_id: ThreadId,
) -> Result<Vec<Message>, DbError> {
    let q = concat!(
        "SELECT ",
        message_cols!(),
        " FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.thread_id = ? AND ",
        is_best_copy!(),
        " ORDER BY m.internal_date, m.uid"
    );
    Ok(sqlx::query_as(q).bind(thread_id).fetch_all(pool).await?)
}

/// Replace the flags of a message.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn set_flags(
    executor: impl SqliteExecutor<'_>,
    id: MessageId,
    flags: &MessageFlags,
) -> Result<(), DbError> {
    sqlx::query("UPDATE messages SET flags = ? WHERE id = ?")
        .bind(flags)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(())
}

/// What sync knows about a stored message.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct StoredUid {
    /// Message id.
    pub id: MessageId,
    /// UID inside the folder.
    pub uid: u32,
    /// Flags of the local copy.
    pub flags: MessageFlags,
}

/// List the UIDs and flags of every message in a folder.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn stored_uids(
    pool: &SqlitePool,
    folder_id: FolderId,
) -> Result<Vec<StoredUid>, DbError> {
    Ok(
        sqlx::query_as("SELECT id, uid, flags FROM messages WHERE folder_id = ?")
            .bind(folder_id)
            .fetch_all(pool)
            .await?,
    )
}

/// Count the messages in a folder.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn count_in_folder(pool: &SqlitePool, folder_id: FolderId) -> Result<i64, DbError> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE folder_id = ?")
            .bind(folder_id)
            .fetch_one(pool)
            .await?,
    )
}

/// Put a message at the place that the server moved it to.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails, for example when the
/// folder already has this UID.
pub async fn relocate(
    executor: impl SqliteExecutor<'_>,
    id: MessageId,
    folder_id: FolderId,
    uid: u32,
) -> Result<(), DbError> {
    sqlx::query("UPDATE messages SET folder_id = ?, uid = ? WHERE id = ?")
        .bind(folder_id)
        .bind(uid)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(())
}

/// What sync knows about the messages of a folder that have one of these
/// UIDs, in no particular order.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn with_uids(
    pool: &SqlitePool,
    folder_id: FolderId,
    uids: &[u32],
) -> Result<Vec<StoredUid>, DbError> {
    let mut found = Vec::new();
    for chunk in uids.chunks(MAX_IDS_PER_QUERY) {
        let mut query = QueryBuilder::new("SELECT id, uid, flags FROM messages WHERE folder_id = ");
        query.push_bind(folder_id).push(" AND uid IN (");
        let mut list = query.separated(",");
        for uid in chunk {
            list.push_bind(uid);
        }
        query.push(")");
        found.extend(query.build_query_as().fetch_all(pool).await?);
    }
    Ok(found)
}

/// Other folders that have a copy of one of these messages. A server with
/// labels shows one message in many folders.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn folders_with_copies(
    pool: &SqlitePool,
    ids: &[MessageId],
) -> Result<Vec<FolderId>, DbError> {
    let mut query = QueryBuilder::new(
        "SELECT DISTINCT o.folder_id FROM messages m JOIN messages o \
         ON o.account_id = m.account_id AND o.message_id_header = m.message_id_header \
         AND o.folder_id <> m.folder_id WHERE m.id IN (",
    );
    let mut list = query.separated(",");
    for id in ids {
        list.push_bind(id);
    }
    query.push(")");
    Ok(query.build_query_scalar().fetch_all(pool).await?)
}

/// Whether another folder where new mail arrives has this message.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn is_in_another_folder(
    executor: impl SqliteExecutor<'_>,
    folder: &Folder,
    message_id_header: &str,
) -> Result<bool, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM messages m JOIN folders f ON f.id = m.folder_id \
         WHERE m.account_id = ? AND m.message_id_header = ? AND m.folder_id <> ? \
         AND f.role IN ('inbox', 'custom'))",
    )
    .bind(folder.account_id)
    .bind(message_id_header)
    .bind(folder.id)
    .fetch_one(executor)
    .await?)
}

/// Delete messages. Returns the conversations that they were part of.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn delete(
    tx: &mut Transaction<'_, Sqlite>,
    ids: &[MessageId],
) -> Result<Vec<ThreadId>, DbError> {
    let mut threads = Vec::new();
    for id in ids {
        let thread: Option<Option<ThreadId>> =
            sqlx::query_scalar("DELETE FROM messages WHERE id = ? RETURNING thread_id")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?;
        threads.extend(thread.flatten());
    }
    threads.sort_unstable();
    threads.dedup();
    Ok(threads)
}

/// A message with plain content, for tests of other modules.
#[cfg(test)]
pub(crate) fn test_message(account_id: AccountId, folder_id: FolderId, uid: i64) -> NewMessage {
    NewMessage {
        id: MessageId::new(),
        account_id,
        folder_id,
        thread_id: None,
        uid,
        message_id_header: Some(format!("{uid}@{folder_id}")),
        in_reply_to: None,
        references_header: None,
        from_addr: "alice@example.com".into(),
        from_name: Some("Alice Smith".into()),
        to_addrs: AddressList::from(["bob@example.com"]),
        cc_addrs: AddressList::default(),
        bcc_addrs: AddressList::default(),
        reply_to: None,
        subject: Some(format!("Subject {uid}")),
        snippet: Some("Hello".into()),
        text_body: Some("Hello".into()),
        html_body: None,
        raw_size: 100,
        flags: MessageFlags::default(),
        internal_date: Utc::now(),
        sent_at: None,
    }
}

/// A stored message, for tests of tables that point to messages.
#[cfg(test)]
pub(crate) async fn test_message_id(pool: &SqlitePool) -> MessageId {
    let account = crate::db::test_account(pool).await;
    let inbox = crate::models::FolderRole::Inbox;
    let folder = crate::db::folders::test_folder(pool, account, "INBOX", inbox).await;
    create(pool, &test_message(account, folder, 1))
        .await
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::folders::test_folder;
    use crate::db::{test_account, test_pool, threads};
    use crate::models::FolderRole;

    async fn setup() -> (SqlitePool, AccountId, FolderId) {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let folder = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
        (pool, account, folder)
    }

    #[tokio::test]
    async fn test_create_same_uid_twice_is_refused() {
        let (pool, account, folder) = setup().await;
        let message = test_message(account, folder, 1);
        let id = create(&pool, &message).await.unwrap();
        let stored = get(&pool, id).await.unwrap().unwrap();
        assert_eq!((stored.head.id, stored.head.uid), (id, 1));
        assert_eq!(stored.text_body, message.text_body);
        let again = NewMessage {
            id: MessageId::new(),
            ..message
        };
        assert!(create(&pool, &again).await.is_err());
        assert!(get(&pool, again.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_summaries_skips_unknown_and_repeated_ids() {
        let (pool, account, folder) = setup().await;
        let message = test_message(account, folder, 1);
        let id = create(&pool, &message).await.unwrap();
        let found = summaries(&pool, &[id, MessageId::new(), id]).await.unwrap();
        assert_eq!(found.len(), 1);
        assert!(summaries(&pool, &[]).await.unwrap().is_empty());
        assert_eq!(ids_of_account(&pool, account).await.unwrap(), [id]);
    }

    #[tokio::test]
    async fn test_list_by_thread_lists_the_copy_in_the_inbox() {
        let (pool, account, inbox) = setup().await;
        let all = test_folder(&pool, account, "All", FolderRole::All).await;
        let thread = threads::create(&pool, account, None).await.unwrap();
        let mut ids = Vec::new();
        for (folder, uid) in [(all, 1), (inbox, 2), (inbox, 3)] {
            let mut message = test_message(account, folder, uid);
            message.thread_id = Some(thread);
            message.message_id_header = Some("same@example.com".into());
            ids.push(create(&pool, &message).await.unwrap());
        }
        let listed = list_by_thread(&pool, thread).await.unwrap();
        let found: Vec<_> = listed.iter().map(|message| message.head.id).collect();
        assert_eq!(found, ids[1..], "both messages of the inbox");
        assert_eq!(listed[0].text_body.as_deref(), Some("Hello"));
    }

    #[tokio::test]
    async fn test_relocate_keeps_the_id_and_refuses_a_uid_that_is_taken() {
        let (pool, account, inbox) = setup().await;
        let archive = test_folder(&pool, account, "Archive", FolderRole::Archive).await;
        let moved = create(&pool, &test_message(account, inbox, 1))
            .await
            .unwrap();
        let stored = create(&pool, &test_message(account, archive, 1))
            .await
            .unwrap();
        let found = with_uids(&pool, archive, &[1, 2]).await.unwrap();
        assert_eq!(found.iter().map(|m| m.id).collect::<Vec<_>>(), [stored]);
        assert!(with_uids(&pool, archive, &[]).await.unwrap().is_empty());

        assert!(relocate(&pool, moved, archive, 1).await.is_err());
        relocate(&pool, moved, archive, 2).await.unwrap();
        let uids: Vec<_> = stored_uids(&pool, archive)
            .await
            .unwrap()
            .into_iter()
            .map(|message| (message.uid, message.id))
            .collect();
        assert_eq!(uids.len(), 2);
        assert!(uids.contains(&(1, stored)) && uids.contains(&(2, moved)));
        assert_eq!(count_in_folder(&pool, inbox).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_with_uids_more_than_one_query_holds_finds_each_one() {
        let (pool, account, folder) = setup().await;
        let total = 2 * MAX_IDS_PER_QUERY as i64 + 1;
        let mut tx = pool.begin().await.unwrap();
        for uid in 1..=total {
            create(&mut *tx, &test_message(account, folder, uid))
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();

        let wanted: Vec<u32> = (2..=total as u32 + 5).collect();
        let found = with_uids(&pool, folder, &wanted).await.unwrap();

        let mut uids: Vec<u32> = found.iter().map(|message| message.uid).collect();
        uids.sort_unstable();
        assert_eq!(uids, (2..=total as u32).collect::<Vec<_>>());
        assert!(found
            .iter()
            .all(|message| message.flags.to_vec().is_empty()));
    }

    #[tokio::test]
    async fn test_copies_in_other_folders_are_found_by_message_id() {
        let (pool, account, inbox) = setup().await;
        let all = test_folder(&pool, account, "All", FolderRole::All).await;
        let label = test_folder(&pool, account, "Work", FolderRole::Custom).await;
        let mut ids = Vec::new();
        for (folder, uid, header) in [
            (inbox, 1, Some("a@x")),
            (all, 1, Some("a@x")),
            (label, 1, None),
            (inbox, 2, None),
        ] {
            let mut message = test_message(account, folder, uid);
            message.message_id_header = header.map(Into::into);
            ids.push(create(&pool, &message).await.unwrap());
        }
        let copies = |id| folders_with_copies(&pool, std::slice::from_ref(id));
        assert_eq!(copies(&ids[0]).await.unwrap(), [all]);
        assert!(copies(&ids[3]).await.unwrap().is_empty());
        assert!(folders_with_copies(&pool, &[]).await.unwrap().is_empty());

        for (folder, expected) in [(all, true), (label, true), (inbox, false)] {
            let folder = crate::db::folders::get(&pool, folder)
                .await
                .unwrap()
                .unwrap();
            let found = is_in_another_folder(&pool, &folder, "a@x").await.unwrap();
            assert_eq!(found, expected, "{}", folder.name);
        }
    }

    #[tokio::test]
    async fn test_delete_returns_each_thread_once_and_ignores_unknown_ids() {
        let (pool, account, folder) = setup().await;
        let thread = threads::create(&pool, account, None).await.unwrap();
        let mut ids = vec![MessageId::new()];
        for uid in 1..=2 {
            let mut message = test_message(account, folder, uid);
            message.thread_id = Some(thread);
            ids.push(create(&pool, &message).await.unwrap());
        }
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(delete(&mut tx, &ids).await.unwrap(), [thread]);
        tx.commit().await.unwrap();
        assert_eq!(count_in_folder(&pool, folder).await.unwrap(), 0);
    }
}
