//! The `approvals` table: requests of agents that wait for a person.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{SqliteExecutor, SqlitePool};
use uuid::Uuid;

use crate::db::DbError;
use crate::models::{Approval, ApprovalState, DraftId};

/// A request to store.
#[derive(Debug, Clone, PartialEq)]
pub struct NewApproval<'a> {
    /// Name of the agent.
    pub agent: &'a str,
    /// What the daemon runs after the approval.
    pub change: &'a Value,
    /// What the person sees.
    pub preview: &'a Value,
    /// Draft to send, if it is a send.
    pub draft_id: Option<DraftId>,
    /// Time when the request ends.
    pub expires_at: DateTime<Utc>,
}

macro_rules! cols {
    () => {
        "id, agent, change, preview, draft_id, state, result, created_at, expires_at, decided_at"
    };
}

/// Store a request.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails.
pub async fn create(pool: &SqlitePool, new: &NewApproval<'_>) -> Result<Approval, DbError> {
    let q = concat!(
        "INSERT INTO approvals (id, agent, change, preview, draft_id, expires_at) \
         VALUES (?,?,?,?,?,?) RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(Uuid::new_v4())
        .bind(new.agent)
        .bind(new.change)
        .bind(new.preview)
        .bind(new.draft_id)
        .bind(new.expires_at)
        .fetch_one(pool)
        .await?)
}

/// End the pending requests whose time is over.
async fn expire(pool: &SqlitePool) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE approvals SET state = 'expired' WHERE state = 'pending' AND expires_at <= ?",
    )
    .bind(Utc::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// Look up a request.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn get(pool: &SqlitePool, id: Uuid) -> Result<Option<Approval>, DbError> {
    expire(pool).await?;
    let q = concat!("SELECT ", cols!(), " FROM approvals WHERE id = ?");
    Ok(sqlx::query_as(q).bind(id).fetch_optional(pool).await?)
}

/// List requests, oldest first. With `None`, the waiting requests and the
/// newest others, `limit` together.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list(
    pool: &SqlitePool,
    state: Option<ApprovalState>,
    limit: i64,
) -> Result<Vec<Approval>, DbError> {
    expire(pool).await?;
    let q = concat!(
        "SELECT * FROM (SELECT ",
        cols!(),
        " FROM approvals WHERE (?1 IS NULL OR state = ?1) \
         ORDER BY state = 'pending' DESC, created_at DESC LIMIT ?2) \
         ORDER BY created_at, id"
    );
    Ok(sqlx::query_as(q)
        .bind(state)
        .bind(limit.clamp(1, 500))
        .fetch_all(pool)
        .await?)
}

/// Move a pending request to `Running` or `Denied`. Returns `None` when it
/// is not pending any more, so only one decision counts.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn decide(
    executor: impl SqliteExecutor<'_>,
    id: Uuid,
    state: ApprovalState,
) -> Result<Option<Approval>, DbError> {
    let q = concat!(
        "UPDATE approvals SET state = ?, decided_at = ? \
         WHERE id = ? AND state = 'pending' AND expires_at > ? RETURNING ",
        cols!()
    );
    let now = Utc::now();
    Ok(sqlx::query_as(q)
        .bind(state)
        .bind(now)
        .bind(id)
        .bind(now)
        .fetch_optional(executor)
        .await?)
}

/// Store how an approved change ended.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn finish(
    pool: &SqlitePool,
    id: Uuid,
    state: ApprovalState,
    result: &Value,
) -> Result<(), DbError> {
    sqlx::query("UPDATE approvals SET state = ?, result = ? WHERE id = ?")
        .bind(state)
        .bind(result)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Requests that were running when the daemon stopped did not report a
/// result.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn fail_interrupted(pool: &SqlitePool) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE approvals SET state = 'failed', \
         result = '{\"code\":\"interrupted\",\"message\":\"the daemon stopped before the end, so this may be done or not\"}' \
         WHERE state = 'running'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::drafts::{self, test_draft, DraftContent};
    use crate::db::{draft_attachments, test_account, test_pool};
    use serde_json::json;

    async fn request(pool: &SqlitePool, draft_id: Option<DraftId>, minutes: i64) -> Uuid {
        create(
            pool,
            &NewApproval {
                agent: "test",
                change: &json!({"kind": "send"}),
                preview: &json!({"subject": "Hi"}),
                draft_id,
                expires_at: Utc::now() + chrono::Duration::minutes(minutes),
            },
        )
        .await
        .unwrap()
        .id
    }

    async fn state(pool: &SqlitePool, id: Uuid) -> ApprovalState {
        get(pool, id).await.unwrap().unwrap().state
    }

    #[tokio::test]
    async fn test_decide_counts_only_once() {
        let pool = test_pool().await;
        let id = request(&pool, None, 5).await;
        let first = decide(&pool, id, ApprovalState::Running).await.unwrap();
        assert_eq!(first.unwrap().state, ApprovalState::Running);
        let second = decide(&pool, id, ApprovalState::Denied).await.unwrap();
        assert!(second.is_none());

        finish(&pool, id, ApprovalState::Done, &json!({"ok": true}))
            .await
            .unwrap();
        let done = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(done.state, ApprovalState::Done);
        assert_eq!(done.result, Some(json!({"ok": true})));
    }

    #[tokio::test]
    async fn test_expired_request_can_not_be_approved() {
        let pool = test_pool().await;
        let id = request(&pool, None, -1).await;
        assert!(decide(&pool, id, ApprovalState::Running)
            .await
            .unwrap()
            .is_none());
        assert_eq!(state(&pool, id).await, ApprovalState::Expired);
        let pending = list(&pool, Some(ApprovalState::Pending), 10).await.unwrap();
        assert!(pending.is_empty());
        assert_eq!(list(&pool, None, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_any_change_of_the_draft_cancels_the_request() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let draft = test_draft(&pool, account).await.id;

        let id = request(&pool, Some(draft), 5).await;
        drafts::update(&pool, draft, &DraftContent::default(), "user")
            .await
            .unwrap();
        assert_eq!(state(&pool, id).await, ApprovalState::Cancelled);

        let id = request(&pool, Some(draft), 5).await;
        let file = draft_attachments::NewDraftAttachment {
            filename: "a".into(),
            content_type: "text/plain".into(),
            content: vec![1],
            source_path: None,
        };
        draft_attachments::create(&pool, draft, &file)
            .await
            .unwrap();
        assert_eq!(state(&pool, id).await, ApprovalState::Cancelled);

        let id = request(&pool, Some(draft), 5).await;
        drafts::delete(&pool, draft).await.unwrap();
        assert_eq!(state(&pool, id).await, ApprovalState::Cancelled);
    }

    #[tokio::test]
    async fn test_claiming_the_draft_keeps_the_request() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let draft = test_draft(&pool, account).await.id;
        let id = request(&pool, Some(draft), 5).await;
        drafts::claim_for_sending(&pool, draft, false)
            .await
            .unwrap();
        assert_eq!(state(&pool, id).await, ApprovalState::Pending);
    }

    #[tokio::test]
    async fn test_fail_interrupted_ends_running_requests() {
        let pool = test_pool().await;
        let id = request(&pool, None, 5).await;
        decide(&pool, id, ApprovalState::Running).await.unwrap();
        fail_interrupted(&pool).await.unwrap();
        assert_eq!(state(&pool, id).await, ApprovalState::Failed);
    }
}
