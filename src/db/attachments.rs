//! The `attachments` table: one row for each file that
//! [`crate::attachments`] stored. The row goes away with its message.

use sqlx::{SqliteExecutor, SqlitePool};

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
    /// Path of the file, relative to the directory of attachments.
    pub storage_path: String,
}

/// Insert a row.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails, for example because the
/// message does not exist.
pub async fn create(executor: impl SqliteExecutor<'_>, new: &NewAttachment) -> Result<(), DbError> {
    let q = "INSERT INTO attachments (id, message_id, filename, content_type, content_id, \
             size_bytes, disposition, storage_path) VALUES (?,?,?,?,?,?,?,?)";
    sqlx::query(q)
        .bind(AttachmentId::new())
        .bind(new.message_id)
        .bind(&new.filename)
        .bind(&new.content_type)
        .bind(&new.content_id)
        .bind(new.size_bytes)
        .bind(new.disposition)
        .bind(&new.storage_path)
        .execute(executor)
        .await?;
    Ok(())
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
        " FROM attachments WHERE message_id = ? ORDER BY rowid"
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
    use crate::db::messages::test_message_id;
    use crate::db::test_pool;

    #[tokio::test]
    async fn test_create_and_list() {
        let pool = test_pool().await;
        let mid = test_message_id(&pool).await;
        create(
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
        assert_eq!(list[0].storage_path, "abc/report.pdf");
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
        let mid = test_message_id(&pool).await;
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
