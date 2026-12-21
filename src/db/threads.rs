//! The `threads` table and the Message-IDs that tie messages together.
//!
//! `thread_links` maps every Message-ID that a thread contains or refers
//! to. A message joins the thread that any of its own IDs points to, and it
//! joins two threads into one when its IDs point to both. The result does
//! not depend on the order in which messages arrive.

use std::collections::HashMap;

use sqlx::{QueryBuilder, Sqlite, SqliteExecutor, Transaction};

use crate::db::DbError;
use crate::models::{AccountId, ThreadId};

/// Start an empty thread.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails, for example for an
/// unknown account.
pub async fn create(
    executor: impl SqliteExecutor<'_>,
    account_id: AccountId,
    subject: Option<&str>,
) -> Result<ThreadId, DbError> {
    let id = ThreadId::new();
    sqlx::query("INSERT INTO threads (id, account_id, subject) VALUES (?,?,?)")
        .bind(id)
        .bind(account_id)
        .bind(subject)
        .execute(executor)
        .await?;
    Ok(id)
}

/// Find the thread for a message with these Message-IDs, or start one with
/// `subject`.
///
/// `message_ids` is the ID of the message and every ID that it refers to.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if a query fails.
pub async fn assign(
    tx: &mut Transaction<'_, Sqlite>,
    account_id: AccountId,
    message_ids: &[&str],
    subject: Option<&str>,
) -> Result<ThreadId, DbError> {
    let mut links: HashMap<String, ThreadId> = HashMap::new();
    for chunk in message_ids.chunks(MAX_IDS_PER_QUERY) {
        let mut query = QueryBuilder::new(
            "SELECT message_id_header, thread_id FROM thread_links WHERE account_id = ",
        );
        query
            .push_bind(account_id)
            .push(" AND message_id_header IN (");
        let mut list = query.separated(",");
        for message_id in chunk {
            list.push_bind(*message_id);
        }
        query.push(")");
        let rows: Vec<(String, ThreadId)> = query.build_query_as().fetch_all(&mut **tx).await?;
        links.extend(rows);
    }
    // The rows come in any order; the order of the IDs decides which thread
    // stays when two are joined.
    let mut found: Vec<ThreadId> = Vec::new();
    for thread in message_ids.iter().filter_map(|id| links.get(*id)) {
        if !found.contains(thread) {
            found.push(*thread);
        }
    }

    let thread = match found.split_first() {
        Some((first, others)) => {
            for other in others {
                merge(tx, *other, *first).await?;
            }
            *first
        }
        None => create(&mut **tx, account_id, subject).await?,
    };

    for chunk in message_ids.chunks(MAX_IDS_PER_QUERY) {
        let mut insert = QueryBuilder::new(
            "INSERT OR IGNORE INTO thread_links (account_id, message_id_header, thread_id) ",
        );
        insert.push_values(chunk, |mut row, message_id| {
            row.push_bind(account_id)
                .push_bind(*message_id)
                .push_bind(thread);
        });
        insert.build().execute(&mut **tx).await?;
    }
    Ok(thread)
}

async fn merge(
    tx: &mut Transaction<'_, Sqlite>,
    from: ThreadId,
    into: ThreadId,
) -> Result<(), DbError> {
    for statement in [
        "UPDATE messages SET thread_id = ? WHERE thread_id = ?",
        "UPDATE thread_links SET thread_id = ? WHERE thread_id = ?",
    ] {
        sqlx::query(statement)
            .bind(into)
            .bind(from)
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("DELETE FROM threads WHERE id = ?")
        .bind(from)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Update count and date of these threads from their messages, and delete
/// the threads that have none.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if a query fails.
pub async fn refresh(tx: &mut Transaction<'_, Sqlite>, ids: &[ThreadId]) -> Result<(), DbError> {
    for chunk in ids.chunks(MAX_IDS_PER_QUERY) {
        let mut update: QueryBuilder<Sqlite> = QueryBuilder::new(
            "UPDATE threads SET \
             message_count = (SELECT count(*) FROM messages WHERE thread_id = threads.id), \
             last_message_at = \
             (SELECT max(internal_date) FROM messages WHERE thread_id = threads.id) \
             WHERE id IN ",
        );
        push_ids(&mut update, chunk);
        update.build().execute(&mut **tx).await?;

        let mut delete: QueryBuilder<Sqlite> =
            QueryBuilder::new("DELETE FROM threads WHERE message_count = 0 AND id IN ");
        push_ids(&mut delete, chunk);
        delete.build().execute(&mut **tx).await?;
    }
    Ok(())
}

const MAX_IDS_PER_QUERY: usize = 500;

fn push_ids(query: &mut QueryBuilder<Sqlite>, ids: &[ThreadId]) {
    query.push("(");
    let mut list = query.separated(",");
    for id in ids {
        list.push_bind(*id);
    }
    query.push(")");
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    use crate::db::{test_account, test_pool, Statements};

    async fn count(pool: &SqlitePool) -> i64 {
        let count = sqlx::query_scalar("SELECT count(*) FROM threads");
        count.fetch_one(pool).await.unwrap()
    }

    async fn assign_one(pool: &SqlitePool, account: AccountId, ids: &[&str]) -> ThreadId {
        let mut tx = pool.begin().await.unwrap();
        let thread = assign(&mut tx, account, ids, Some("subject"))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        thread
    }

    #[tokio::test]
    async fn test_assign_reply_joins_the_thread_of_its_parent() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let parent = assign_one(&pool, account, &["<1@x>"]).await;
        assert_eq!(
            assign_one(&pool, account, &["<2@x>", "<1@x>"]).await,
            parent
        );
        assert_ne!(assign_one(&pool, account, &["<3@x>"]).await, parent);
    }

    #[tokio::test]
    async fn test_assign_parent_that_arrives_after_its_reply_joins_the_reply() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let reply = assign_one(&pool, account, &["<2@x>", "<1@x>"]).await;
        assert_eq!(assign_one(&pool, account, &["<1@x>"]).await, reply);
    }

    #[tokio::test]
    async fn test_assign_message_that_refers_to_two_threads_merges_them() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let first = assign_one(&pool, account, &["<1@x>"]).await;
        let second = assign_one(&pool, account, &["<2@x>"]).await;
        assert_ne!(first, second);

        let joined = assign_one(&pool, account, &["<3@x>", "<1@x>", "<2@x>"]).await;

        assert_eq!(joined, first);
        assert_eq!(assign_one(&pool, account, &["<2@x>"]).await, first);
        assert_eq!(count(&pool).await, 1);
    }

    #[tokio::test]
    async fn test_assign_first_thread_in_the_order_of_the_ids_wins() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let first = assign_one(&pool, account, &["<1@x>"]).await;
        let second = assign_one(&pool, account, &["<2@x>"]).await;

        let joined = assign_one(&pool, account, &["<3@x>", "<2@x>", "<1@x>"]).await;

        assert_eq!(joined, second);
        assert_eq!(assign_one(&pool, account, &["<1@x>"]).await, second);
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn test_assign_many_ids_takes_one_query_and_one_insert() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let ids: Vec<String> = (0..100).map(|n| format!("<{n}@x>")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let thread = assign_one(&pool, account, &ids[..50]).await;

        let mut tx = pool.begin().await.unwrap();
        let statements = Statements::count();
        let found = assign(&mut tx, account, &ids, None).await.unwrap();
        assert_eq!(statements.get(), 2);
        drop(statements);
        tx.commit().await.unwrap();

        assert_eq!(found, thread);
        assert_eq!(assign_one(&pool, account, &[ids[99]]).await, thread);
    }

    #[tokio::test]
    async fn test_assign_more_ids_than_one_query_holds_finds_the_last_one() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let ids: Vec<String> = (0..1200).map(|n| format!("<{n}@x>")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let thread = assign_one(&pool, account, &ids).await;
        assert_eq!(assign_one(&pool, account, &[ids[1199]]).await, thread);
        let other = assign_one(&pool, account, &["<new@x>"]).await;
        assert_eq!(
            assign_one(&pool, account, &["<new@x>", ids[1199]]).await,
            other
        );
        assert_eq!(count(&pool).await, 1);
    }

    #[tokio::test]
    async fn test_assign_without_ids_starts_a_thread_each_time() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let first = assign_one(&pool, account, &[]).await;
        assert_ne!(assign_one(&pool, account, &[]).await, first);
    }

    #[tokio::test]
    async fn test_assign_same_id_in_two_accounts_stays_apart() {
        let pool = test_pool().await;
        let first = test_account(&pool).await;
        let second = test_account(&pool).await;
        let thread = assign_one(&pool, first, &["<1@x>"]).await;
        assert_ne!(assign_one(&pool, second, &["<1@x>"]).await, thread);
    }

    #[tokio::test]
    async fn test_refresh_deletes_threads_without_messages() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let thread = assign_one(&pool, account, &["<1@x>"]).await;
        let mut tx = pool.begin().await.unwrap();
        refresh(&mut tx, &[thread]).await.unwrap();
        refresh(&mut tx, &[]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(count(&pool).await, 0);
    }
}
