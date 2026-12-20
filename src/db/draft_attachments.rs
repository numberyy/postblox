//! The `draft_attachments` table: files of a draft, with their content, so
//! that the draft does not depend on the file that it was made from.

use sqlx::{QueryBuilder, Sqlite, SqliteExecutor, Transaction};
use uuid::Uuid;

use crate::db::DbError;
use crate::models::{DraftAttachment, DraftId};

/// Largest total size of the files of one draft.
pub const MAX_DRAFT_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

macro_rules! cols {
    () => {
        "id, draft_id, filename, content_type, size_bytes, source_path, created_at"
    };
}

/// A file to add to a draft.
#[derive(Debug, Clone, PartialEq)]
pub struct NewDraftAttachment {
    /// Name that the recipient sees.
    pub filename: String,
    /// MIME type.
    pub content_type: String,
    /// Content.
    pub content: Vec<u8>,
    /// The file on this computer, if it is one.
    pub source_path: Option<String>,
}

/// Add a file to a draft.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails, for example for an
/// unknown draft.
pub async fn create(
    executor: impl SqliteExecutor<'_>,
    draft_id: DraftId,
    new: &NewDraftAttachment,
) -> Result<DraftAttachment, DbError> {
    let q = concat!(
        "INSERT INTO draft_attachments \
         (id, draft_id, filename, content_type, size_bytes, content, source_path) \
         VALUES (?,?,?,?,?,?,?) RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(Uuid::new_v4())
        .bind(draft_id)
        .bind(&new.filename)
        .bind(&new.content_type)
        .bind(new.content.len() as i64)
        .bind(&new.content)
        .bind(&new.source_path)
        .fetch_one(executor)
        .await?)
}

/// List the files of a draft without their content, oldest first.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list_for_draft(
    executor: impl SqliteExecutor<'_>,
    draft_id: DraftId,
) -> Result<Vec<DraftAttachment>, DbError> {
    let q = concat!(
        "SELECT ",
        cols!(),
        " FROM draft_attachments WHERE draft_id = ? ORDER BY rowid"
    );
    Ok(sqlx::query_as(q).bind(draft_id).fetch_all(executor).await?)
}

/// Load the content of a file.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails or the file is gone.
pub async fn content(executor: impl SqliteExecutor<'_>, id: Uuid) -> Result<Vec<u8>, DbError> {
    Ok(
        sqlx::query_scalar("SELECT content FROM draft_attachments WHERE id = ?")
            .bind(id)
            .fetch_one(executor)
            .await?,
    )
}

/// Delete the files of a draft, except those in `keep`.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn retain(
    tx: &mut Transaction<'_, Sqlite>,
    draft_id: DraftId,
    keep: &[Uuid],
) -> Result<(), DbError> {
    let mut query: QueryBuilder<Sqlite> =
        QueryBuilder::new("DELETE FROM draft_attachments WHERE draft_id = ");
    query.push_bind(draft_id);
    query.push(" AND id NOT IN (");
    let mut ids = query.separated(",");
    for id in keep {
        ids.push_bind(*id);
    }
    query.push(")");
    query.build().execute(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::drafts::test_draft;
    use crate::db::{test_account, test_pool};

    fn file(name: &str) -> NewDraftAttachment {
        NewDraftAttachment {
            filename: name.into(),
            content_type: "text/plain".into(),
            content: name.as_bytes().to_vec(),
            source_path: None,
        }
    }

    #[tokio::test]
    async fn test_retain_keeps_only_the_named_files() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let draft = test_draft(&pool, account).await.id;
        let first = create(&pool, draft, &file("a.txt")).await.unwrap();
        create(&pool, draft, &file("b.txt")).await.unwrap();
        assert_eq!(first.size_bytes, 5);
        assert_eq!(content(&pool, first.id).await.unwrap(), b"a.txt");

        let mut tx = pool.begin().await.unwrap();
        retain(&mut tx, draft, &[first.id]).await.unwrap();
        assert_eq!(list_for_draft(&mut *tx, draft).await.unwrap(), [first]);
        retain(&mut tx, draft, &[]).await.unwrap();
        assert!(list_for_draft(&mut *tx, draft).await.unwrap().is_empty());
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn test_content_of_an_unknown_file_is_an_error() {
        let pool = test_pool().await;
        assert!(content(&pool, Uuid::new_v4()).await.is_err());
    }
}
