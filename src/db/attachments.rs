//! CRUD for the `attachments` table.
//!
//! One row per MIME part that was persisted to the on-disk store by
//! [`crate::attachments`]. Stores the originating message id, MIME
//! metadata, [`AttachmentDisposition`] (inline vs. attachment), and
//! the absolute `storage_path` the daemon serves bytes from. FK
//! cascades on `message_id` keep orphan rows out of the table.

use sqlx::SqlitePool;

use crate::db::DbError;
use crate::models::{Attachment, AttachmentDisposition, AttachmentId, MessageId};

macro_rules! cols {
    () => {
        "id, message_id, filename, content_type, content_id, size_bytes, \
    disposition, storage_path, created_at"
    };
}

/// Input record for [`create`]: every column needed to insert a new
/// row into the `attachments` table.
#[derive(Debug, Clone)]
pub struct NewAttachment {
    /// Message this attachment belongs to.
    pub message_id: MessageId,
    /// Filename reported by the sender.
    pub filename: String,
    /// MIME `Content-Type` of the attachment.
    pub content_type: String,
    /// `Content-Id` for inline parts referenced by HTML bodies.
    pub content_id: Option<String>,
    /// Size of the payload on disk in bytes.
    pub size_bytes: i64,
    /// MIME `Content-Disposition` (inline vs attachment).
    pub disposition: AttachmentDisposition,
    /// Filesystem path where the payload is stored.
    pub storage_path: String,
}

/// Insert an attachment row and return the persisted record.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert or the follow-up `SELECT` fails
/// (FK violation when `message_id` is unknown, or any other SQLite error).
pub async fn create(pool: &SqlitePool, new: &NewAttachment) -> Result<Attachment, DbError> {
    let id = AttachmentId::new();
    sqlx::query(
        "INSERT INTO attachments (id, message_id, filename, content_type, content_id, \
         size_bytes, disposition, storage_path) VALUES (?,?,?,?,?,?,?,?)",
    )
    .bind(id)
    .bind(new.message_id)
    .bind(&new.filename)
    .bind(&new.content_type)
    .bind(&new.content_id)
    .bind(new.size_bytes)
    .bind(new.disposition)
    .bind(&new.storage_path)
    .execute(pool)
    .await?;
    Ok(sqlx::query_as::<_, Attachment>(concat!(
        "SELECT ",
        cols!(),
        " FROM attachments WHERE id = ?"
    ))
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// List every attachment row for a message, oldest first.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails. Unknown
/// `message_id` returns `Ok(Vec::new())`, not an error.
pub async fn list_for_message(
    pool: &SqlitePool,
    message_id: MessageId,
) -> Result<Vec<Attachment>, DbError> {
    Ok(sqlx::query_as::<_, Attachment>(concat!(
        "SELECT ",
        cols!(),
        " FROM attachments WHERE message_id = ? ORDER BY created_at"
    ))
    .bind(message_id)
    .fetch_all(pool)
    .await?)
}

/// Look up an attachment by id; `Ok(None)` if missing.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails. A missing
/// row is reported as `Ok(None)`, not an error.
pub async fn get(pool: &SqlitePool, id: AttachmentId) -> Result<Option<Attachment>, DbError> {
    Ok(sqlx::query_as::<_, Attachment>(concat!(
        "SELECT ",
        cols!(),
        " FROM attachments WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{accounts, folders, messages, test_pool};
    use crate::models::{AddressList, AuthKind, FolderRole, MessageFlags};
    use chrono::Utc;
    use uuid::Uuid;

    async fn message_id_for_test(pool: &SqlitePool) -> MessageId {
        let a = accounts::create(
            pool,
            &accounts::NewAccount {
                email: format!("u-{}@x.com", Uuid::new_v4()),
                display_name: None,
                auth_kind: AuthKind::Password,
                imap_host: "i.x".into(),
                imap_port: 993,
                imap_use_tls: true,
                smtp_host: "s.x".into(),
                smtp_port: 465,
                smtp_use_tls: true,
                smtp_starttls: false,
            },
        )
        .await
        .unwrap();
        let f = folders::upsert(
            pool,
            &folders::NewFolder {
                account_id: a.id,
                name: "INBOX".into(),
                delimiter: "/".into(),
                role: FolderRole::Inbox,
                selectable: true,
            },
        )
        .await
        .unwrap();
        let m = messages::create(
            pool,
            &messages::NewMessage {
                account_id: a.id,
                folder_id: f.id,
                thread_id: None,
                uid: 1,
                message_id_header: Some("<m@x>".into()),
                in_reply_to: None,
                references_header: None,
                from_addr: "alice@x".into(),
                to_addrs: AddressList::default(),
                cc_addrs: AddressList::default(),
                bcc_addrs: AddressList::default(),
                reply_to: None,
                subject: None,
                snippet: None,
                text_body: None,
                html_body: None,
                raw_size: 0,
                flags: MessageFlags::default(),
                internal_date: Utc::now(),
                sent_at: None,
            },
        )
        .await
        .unwrap();
        m.id
    }

    #[tokio::test]
    async fn test_create_and_list() {
        let pool = test_pool().await;
        let mid = message_id_for_test(&pool).await;
        let a = create(
            &pool,
            &NewAttachment {
                message_id: mid,
                filename: "report.pdf".into(),
                content_type: "application/pdf".into(),
                content_id: None,
                size_bytes: 1234,
                disposition: AttachmentDisposition::Attachment,
                storage_path: "abc/report.pdf".into(),
            },
        )
        .await
        .unwrap();
        let list = list_for_message(&pool, mid).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, a.id);
    }

    #[tokio::test]
    async fn test_list_for_unknown_message_is_empty() {
        let pool = test_pool().await;
        let list = list_for_message(&pool, MessageId::new()).await.unwrap();
        assert!(list.is_empty());
    }

    #[tokio::test]
    async fn test_message_cascade_deletes_attachments() {
        let pool = test_pool().await;
        let mid = message_id_for_test(&pool).await;
        create(
            &pool,
            &NewAttachment {
                message_id: mid,
                filename: "x.bin".into(),
                content_type: "application/octet-stream".into(),
                content_id: None,
                size_bytes: 1,
                disposition: AttachmentDisposition::Attachment,
                storage_path: "x".into(),
            },
        )
        .await
        .unwrap();
        sqlx::query("DELETE FROM messages WHERE id = ?")
            .bind(mid)
            .execute(&pool)
            .await
            .unwrap();
        let list = list_for_message(&pool, mid).await.unwrap();
        assert!(list.is_empty());
    }
}
