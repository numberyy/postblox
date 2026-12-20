//! The `audit_log` table: who changed what, and when.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{SqliteExecutor, SqlitePool};
use uuid::Uuid;

use crate::db::DbError;
use crate::models::AuditEntry;

/// An entry to store.
#[derive(Debug, Clone)]
pub struct NewAuditEntry {
    /// `user`, or `agent:<name>`.
    pub actor: String,
    /// What happened, such as `message.send`.
    pub action: String,
    /// Id of what was changed.
    pub target: Option<String>,
    /// Text for the person in `what`, and more about the action.
    pub details: Value,
}

/// Store an entry.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails.
pub async fn record(executor: impl SqliteExecutor<'_>, new: &NewAuditEntry) -> Result<(), DbError> {
    sqlx::query("INSERT INTO audit_log (id, actor, action, target, details) VALUES (?,?,?,?,?)")
        .bind(Uuid::new_v4())
        .bind(&new.actor)
        .bind(&new.action)
        .bind(&new.target)
        .bind(&new.details)
        .execute(executor)
        .await?;
    Ok(())
}

/// List entries, newest first.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list_recent(pool: &SqlitePool, limit: i64) -> Result<Vec<AuditEntry>, DbError> {
    Ok(sqlx::query_as(
        "SELECT id, actor, action, target, details, created_at FROM audit_log \
         ORDER BY created_at DESC, rowid DESC LIMIT ?",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?)
}

/// Count the messages that agents sent since `since` without an approval.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn count_agent_sends(pool: &SqlitePool, since: DateTime<Utc>) -> Result<i64, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM audit_log \
         WHERE action = 'message.send' AND actor LIKE 'agent:%' AND created_at >= ?",
    )
    .bind(since)
    .fetch_one(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;
    use serde_json::json;

    fn entry(actor: &str, action: &str) -> NewAuditEntry {
        NewAuditEntry {
            actor: actor.into(),
            action: action.into(),
            target: Some("msg-123".into()),
            details: json!({"folder":"INBOX"}),
        }
    }

    #[tokio::test]
    async fn test_list_recent_is_newest_first_and_bounded() {
        let pool = test_pool().await;
        for i in 0..501 {
            let action = format!("a{i}");
            record(&pool, &entry("user", &action)).await.unwrap();
        }
        let page = list_recent(&pool, 1_000).await.unwrap();
        assert_eq!(page.len(), 500);
        assert_eq!(page[0].action, "a500");
        assert_eq!(page[0].target.as_deref(), Some("msg-123"));
        assert_eq!(page[499].action, "a1");
        assert_eq!(list_recent(&pool, -1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_count_agent_sends_ignores_other_entries() {
        let pool = test_pool().await;
        for (actor, action) in [
            ("agent:a", "message.send"),
            ("agent:b", "message.send"),
            ("agent:a", "message.trash"),
            ("user", "message.send"),
        ] {
            record(&pool, &entry(actor, action)).await.unwrap();
        }
        let hour = chrono::Duration::hours(1);
        let count = |since| count_agent_sends(&pool, since);
        assert_eq!(count(Utc::now() - hour).await.unwrap(), 2);
        assert_eq!(count(Utc::now() + hour).await.unwrap(), 0);
    }
}
