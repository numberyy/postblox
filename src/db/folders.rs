//! CRUD for the `folders` table.
//!
//! One row per IMAP mailbox node belonging to an account. Tracks the
//! server's hierarchy delimiter, the inferred [`FolderRole`], and the
//! server state (`uid_validity`, `uid_next`, `highest_modseq`) that the
//! sync layer compares to find out whether anything changed.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::db::DbError;
use crate::models::{AccountId, Folder, FolderId, FolderRole};

/// A folder to store.
#[derive(Debug, Clone)]
pub struct NewFolder {
    /// Account this folder belongs to.
    pub account_id: AccountId,
    /// Server-reported folder name (e.g. `"INBOX"`).
    pub name: String,
    /// IMAP hierarchy delimiter reported by the server.
    pub delimiter: String,
    /// Inferred semantic role for the folder.
    pub role: FolderRole,
    /// Whether the folder can be `SELECT`ed (versus a container-only node).
    pub selectable: bool,
}

macro_rules! cols {
    () => {
        "\
    id, account_id, name, delimiter, role, uid_validity, uid_next, highest_modseq, \
    selectable, created_at"
    };
}

/// Insert a folder, or update the one with this name.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails, for example for an
/// unknown account.
pub async fn upsert(pool: &SqlitePool, new: &NewFolder) -> Result<FolderId, DbError> {
    let q = "INSERT INTO folders (id, account_id, name, delimiter, role, selectable) \
             VALUES (?,?,?,?,?,?) \
             ON CONFLICT (account_id, name) DO UPDATE SET delimiter = excluded.delimiter, \
             role = excluded.role, selectable = excluded.selectable RETURNING id";
    Ok(sqlx::query_scalar(q)
        .bind(FolderId::new())
        .bind(new.account_id)
        .bind(&new.name)
        .bind(&new.delimiter)
        .bind(new.role)
        .bind(new.selectable)
        .fetch_one(pool)
        .await?)
}

/// Number of messages in a folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct FolderCounts {
    /// All messages.
    pub total: i64,
    /// Messages without the `\\Seen` flag.
    pub unread: i64,
}

/// Count the messages of a folder.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn counts(pool: &SqlitePool, id: FolderId) -> Result<FolderCounts, DbError> {
    Ok(sqlx::query_as(
        "SELECT (SELECT count(*) FROM messages WHERE folder_id = ?1) AS total, \
         (SELECT count(*) FROM messages \
          WHERE folder_id = ?1 AND instr(flags, '\\\\Seen\"') = 0) AS unread",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// List folders for an account, alphabetically by name.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list_by_account(
    pool: &SqlitePool,
    account_id: AccountId,
) -> Result<Vec<Folder>, DbError> {
    let q = concat!(
        "SELECT ",
        cols!(),
        " FROM folders WHERE account_id = ? ORDER BY name"
    );
    Ok(sqlx::query_as(q).bind(account_id).fetch_all(pool).await?)
}

/// Look up a folder by id; `Ok(None)` if missing.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails. A missing
/// row is reported as `Ok(None)`, not an error.
pub async fn get(pool: &SqlitePool, id: FolderId) -> Result<Option<Folder>, DbError> {
    let q = concat!("SELECT ", cols!(), " FROM folders WHERE id = ?");
    Ok(sqlx::query_as(q).bind(id).fetch_optional(pool).await?)
}

/// Remember which numbering the stored UIDs belong to. The folder counts as
/// not completely downloaded until [`finish_sync`].
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn begin_sync(pool: &SqlitePool, id: FolderId, uid_validity: u32) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE folders SET uid_validity = ?, uid_next = NULL, highest_modseq = NULL \
         WHERE id = ?",
    )
    .bind(uid_validity)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Store the server state that the local copy is now equal to.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn finish_sync(
    pool: &SqlitePool,
    id: FolderId,
    uid_next: i64,
    highest_modseq: Option<i64>,
) -> Result<(), DbError> {
    sqlx::query("UPDATE folders SET uid_next = ?, highest_modseq = ? WHERE id = ?")
        .bind(uid_next)
        .bind(highest_modseq)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete a folder and its messages.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn delete(pool: &SqlitePool, id: FolderId) -> Result<(), DbError> {
    sqlx::query("DELETE FROM folders WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// A folder for tests of other modules.
#[cfg(test)]
pub(crate) async fn test_folder(
    pool: &SqlitePool,
    account_id: AccountId,
    name: &str,
    role: FolderRole,
) -> FolderId {
    let new = NewFolder {
        account_id,
        name: name.into(),
        delimiter: "/".into(),
        role,
        selectable: true,
    };
    upsert(pool, &new).await.unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{test_account, test_pool};

    #[tokio::test]
    async fn test_upsert_updates_the_folder_with_the_same_name() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let first = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
        let changed = NewFolder {
            account_id: account,
            name: "INBOX".into(),
            delimiter: ".".into(),
            role: FolderRole::Custom,
            selectable: false,
        };
        assert_eq!(upsert(&pool, &changed).await.unwrap(), first);
        let second = get(&pool, first).await.unwrap().unwrap();
        assert_eq!(second.delimiter, ".");
        assert_eq!(second.role, FolderRole::Custom);
        assert!(!second.selectable);
    }

    #[tokio::test]
    async fn test_list_by_account_lists_only_that_account() {
        let pool = test_pool().await;
        let (a, b) = (test_account(&pool).await, test_account(&pool).await);
        for (account, name) in [(a, "Sent"), (a, "INBOX"), (b, "INBOX")] {
            test_folder(&pool, account, name, FolderRole::Custom).await;
        }
        let names = |folders: Vec<Folder>| folders.into_iter().map(|f| f.name).collect::<Vec<_>>();
        let listed = list_by_account(&pool, a).await.unwrap();
        assert_eq!(names(listed), ["INBOX", "Sent"]);

        crate::db::accounts::delete(&pool, a).await.unwrap();
        assert!(list_by_account(&pool, a).await.unwrap().is_empty());
        assert_eq!(list_by_account(&pool, b).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_counts_unread_messages_with_the_index() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let folder = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
        assert_eq!(
            counts(&pool, folder).await.unwrap(),
            FolderCounts::default()
        );
        for (uid, flags) in [
            (1, vec![]),
            (2, vec!["\\Seen"]),
            (3, vec!["\\Flagged", "x"]),
        ] {
            let mut message = crate::db::messages::test_message(account, folder, uid);
            message.flags = crate::models::MessageFlags::from(flags);
            crate::db::messages::create(&pool, &message).await.unwrap();
        }
        let found = counts(&pool, folder).await.unwrap();
        assert_eq!((found.total, found.unread), (3, 2));

        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT count(*) FROM messages \
             WHERE folder_id = x'00' AND instr(flags, '\\\\Seen\"') = 0",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(plan[0].3.contains("idx_messages_unread"), "{plan:?}");
    }

    #[tokio::test]
    async fn test_begin_sync_then_finish_sync_stores_the_server_state() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let folder = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;

        begin_sync(&pool, folder, 42).await.unwrap();
        finish_sync(&pool, folder, 100, Some(7)).await.unwrap();
        let got = get(&pool, folder).await.unwrap().unwrap();
        assert_eq!(
            (got.uid_validity, got.uid_next, got.highest_modseq),
            (Some(42), Some(100), Some(7))
        );

        begin_sync(&pool, folder, 43).await.unwrap();
        let got = get(&pool, folder).await.unwrap().unwrap();
        assert_eq!(
            (got.uid_validity, got.uid_next, got.highest_modseq),
            (Some(43), None, None)
        );
    }
}
