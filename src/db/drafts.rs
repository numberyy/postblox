//! The `drafts` table: messages that are not sent yet.
//!
//! A draft keeps one `Message-ID` for life. [`Draft::send_state`] is the
//! claim that stops a second send: only [`claim_for_sending`] sets it, and
//! a claimed draft can not be changed.

use sqlx::{Sqlite, SqliteExecutor, SqlitePool, Transaction};

use crate::db::DbError;
use crate::models::{AccountId, AddressList, Draft, DraftId, MessageId, SendState};

/// Content of a draft.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DraftContent {
    /// `To` addresses.
    pub to_addrs: AddressList,
    /// `Cc` addresses.
    pub cc_addrs: AddressList,
    /// `Bcc` addresses.
    pub bcc_addrs: AddressList,
    /// Subject line.
    pub subject: Option<String>,
    /// Text of the message.
    pub text_body: Option<String>,
}

/// Message that a new draft answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplyTo {
    /// Local id of that message.
    pub message: Option<MessageId>,
    /// `In-Reply-To` header.
    pub in_reply_to: Option<String>,
    /// `References` header.
    pub references: Option<String>,
}

macro_rules! cols {
    () => {
        cols!("text_body")
    };
    ($text:literal) => {
        concat!(
            "id, account_id, in_reply_to_msg, to_addrs, cc_addrs, bcc_addrs, subject, ",
            $text,
            ", in_reply_to, references_header, message_id_header, send_state, \
             created_by, created_at, updated_at"
        )
    };
}

/// Insert a draft.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails, for example for an
/// unknown account.
pub async fn create(
    executor: impl SqliteExecutor<'_>,
    account_id: AccountId,
    reply_to: &ReplyTo,
    content: &DraftContent,
    message_id: &str,
    created_by: &str,
) -> Result<Draft, DbError> {
    let q = concat!(
        "INSERT INTO drafts \
         (id, account_id, in_reply_to_msg, in_reply_to, references_header, to_addrs, \
          cc_addrs, bcc_addrs, subject, text_body, message_id_header, created_by) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?) RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(DraftId::new())
        .bind(account_id)
        .bind(reply_to.message)
        .bind(&reply_to.in_reply_to)
        .bind(&reply_to.references)
        .bind(&content.to_addrs)
        .bind(&content.cc_addrs)
        .bind(&content.bcc_addrs)
        .bind(&content.subject)
        .bind(&content.text_body)
        .bind(message_id)
        .bind(created_by)
        .fetch_one(executor)
        .await?)
}

/// Replace the content of a draft and name who wrote it. Returns `None` when
/// the draft is gone or is being sent.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn update(
    executor: impl SqliteExecutor<'_>,
    id: DraftId,
    content: &DraftContent,
    created_by: &str,
) -> Result<Option<Draft>, DbError> {
    let q = concat!(
        "UPDATE drafts SET to_addrs=?, cc_addrs=?, bcc_addrs=?, subject=?, text_body=?, \
         created_by=?, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') \
         WHERE id=? AND send_state IS NULL RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(&content.to_addrs)
        .bind(&content.cc_addrs)
        .bind(&content.bcc_addrs)
        .bind(&content.subject)
        .bind(&content.text_body)
        .bind(created_by)
        .bind(id)
        .fetch_optional(executor)
        .await?)
}

/// Claim a draft for sending. Returns `None` when it is gone or already
/// claimed. `resend` also claims a draft whose last result is unknown.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn claim_for_sending(
    executor: impl SqliteExecutor<'_>,
    id: DraftId,
    resend: bool,
) -> Result<Option<Draft>, DbError> {
    let q = concat!(
        "UPDATE drafts SET send_state = 'sending' \
         WHERE id = ? AND (send_state IS NULL OR (? AND send_state = 'unknown')) RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(id)
        .bind(resend)
        .fetch_optional(executor)
        .await?)
}

/// Record the result of a send: `None` when the message was not sent.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn set_send_state(
    pool: &SqlitePool,
    id: DraftId,
    state: Option<SendState>,
) -> Result<(), DbError> {
    sqlx::query("UPDATE drafts SET send_state = ? WHERE id = ?")
        .bind(state)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The person stopped the send of a draft. It gets the state from before and
/// belongs to the person, whoever wrote it.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn give_back(
    pool: &SqlitePool,
    id: DraftId,
    state: Option<SendState>,
) -> Result<(), DbError> {
    sqlx::query("UPDATE drafts SET send_state = ?, created_by = 'user' WHERE id = ?")
        .bind(state)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drafts that were being sent when the daemon stopped have an unknown
/// result.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn release_interrupted(pool: &SqlitePool) -> Result<(), DbError> {
    sqlx::query("UPDATE drafts SET send_state = 'unknown' WHERE send_state = 'sending'")
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete the draft with this `Message-ID` if its result was unknown or if it
/// was the only copy: its message is on the server.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn delete_if_sent(
    tx: &mut Transaction<'_, Sqlite>,
    account_id: AccountId,
    message_id: &str,
) -> Result<bool, DbError> {
    let result = sqlx::query(
        "DELETE FROM drafts \
         WHERE account_id = ? AND message_id_header = ? AND send_state IN ('unknown', 'sent')",
    )
    .bind(account_id)
    .bind(message_id)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Look up a draft.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn get(executor: impl SqliteExecutor<'_>, id: DraftId) -> Result<Option<Draft>, DbError> {
    let q = concat!("SELECT ", cols!(), " FROM drafts WHERE id = ?");
    Ok(sqlx::query_as(q).bind(id).fetch_optional(executor).await?)
}

/// List the drafts of an account, last changed first. Each has only the
/// start of its text.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list_by_account(
    pool: &SqlitePool,
    account_id: AccountId,
) -> Result<Vec<Draft>, DbError> {
    let q = concat!(
        "SELECT ",
        cols!("substr(text_body, 1, 1000) AS text_body"),
        " FROM drafts WHERE account_id = ? ORDER BY updated_at DESC, rowid DESC LIMIT 1000"
    );
    Ok(sqlx::query_as(q).bind(account_id).fetch_all(pool).await?)
}

/// Number of drafts that agents wrote.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn count_of_agents(pool: &SqlitePool) -> Result<i64, DbError> {
    let q = "SELECT count(*) FROM drafts WHERE created_by LIKE 'agent:%'";
    Ok(sqlx::query_scalar(q).fetch_one(pool).await?)
}

/// Delete a draft, unless it is being sent.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn delete(pool: &SqlitePool, id: DraftId) -> Result<bool, DbError> {
    let result = sqlx::query("DELETE FROM drafts WHERE id = ? AND send_state IS NOT 'sending'")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Delete a draft that was sent.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails.
pub async fn delete_sent(pool: &SqlitePool, id: DraftId) -> Result<(), DbError> {
    sqlx::query("DELETE FROM drafts WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn test_draft(pool: &SqlitePool, account_id: AccountId) -> Draft {
    let content = DraftContent {
        to_addrs: AddressList::from(["bob@example.com"]),
        subject: Some("Hi".into()),
        text_body: Some("Hello".into()),
        ..DraftContent::default()
    };
    let message_id = format!("{}@example.com", uuid::Uuid::new_v4());
    create(
        pool,
        account_id,
        &ReplyTo::default(),
        &content,
        &message_id,
        "user",
    )
    .await
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{test_account, test_pool};

    #[tokio::test]
    async fn test_update_replaces_the_content() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let draft = test_draft(&pool, account).await;
        let content = DraftContent {
            subject: Some("New".into()),
            ..DraftContent::default()
        };
        let updated = update(&pool, draft.id, &content, "user")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.subject.as_deref(), Some("New"));
        assert_eq!(updated.to_addrs, AddressList::default());
        assert_eq!(updated.message_id_header, draft.message_id_header);
        assert_eq!(get(&pool, draft.id).await.unwrap().unwrap(), updated);
        assert!(update(&pool, DraftId::new(), &content, "user")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_claim_for_sending_works_once_and_freezes_the_draft() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let id = test_draft(&pool, account).await.id;

        assert!(claim_for_sending(&pool, id, false).await.unwrap().is_some());
        assert!(claim_for_sending(&pool, id, true).await.unwrap().is_none());
        let change = update(&pool, id, &DraftContent::default(), "user")
            .await
            .unwrap();
        assert!(change.is_none());
        assert!(!delete(&pool, id).await.unwrap());

        set_send_state(&pool, id, None).await.unwrap();
        assert!(claim_for_sending(&pool, id, false).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_interrupted_send_needs_an_explicit_resend() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let id = test_draft(&pool, account).await.id;
        claim_for_sending(&pool, id, false).await.unwrap();

        release_interrupted(&pool).await.unwrap();

        assert!(claim_for_sending(&pool, id, false).await.unwrap().is_none());
        assert!(claim_for_sending(&pool, id, true).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_delete_if_sent_only_removes_an_unknown_result() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let draft = test_draft(&pool, account).await;
        let message_id = draft.message_id_header.unwrap();

        let mut tx = pool.begin().await.unwrap();
        assert!(!delete_if_sent(&mut tx, account, &message_id).await.unwrap());
        tx.commit().await.unwrap();

        set_send_state(&pool, draft.id, Some(SendState::Unknown))
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        assert!(delete_if_sent(&mut tx, account, &message_id).await.unwrap());
        tx.commit().await.unwrap();
        assert!(get(&pool, draft.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_list_by_account_last_changed_first() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let first = test_draft(&pool, account).await;
        let second = test_draft(&pool, account).await;
        // One old time for both: then the newer draft is first, and an update
        // gives a later time whatever the clock does.
        sqlx::query("UPDATE drafts SET updated_at = '2000-01-01T00:00:00.000Z'")
            .execute(&pool)
            .await
            .unwrap();
        let listed = || async {
            let drafts = list_by_account(&pool, account).await.unwrap();
            drafts.into_iter().map(|draft| draft.id).collect::<Vec<_>>()
        };
        assert_eq!(listed().await, [second.id, first.id]);
        update(&pool, first.id, &DraftContent::default(), "user")
            .await
            .unwrap();
        assert_eq!(listed().await, [first.id, second.id]);
    }
}
