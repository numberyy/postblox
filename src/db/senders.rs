//! The `senders` table: the screener. It knows every address that wrote or
//! that the person wrote to.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteExecutor, SqlitePool};

use crate::db::DbError;
use crate::models::{FolderId, MessageId, SenderState};

/// An address with the decision about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Sender {
    /// Address in the spelling of its first message.
    pub address: String,
    /// Subject of the first message.
    pub subject: Option<String>,
    /// The decision.
    pub state: SenderState,
    /// Why this can be somebody else than it seems, for a new address.
    pub warning: Option<String>,
    /// Time of the first message or of the decision.
    pub since: DateTime<Utc>,
}

/// Remember an address that wrote. The state of a known address stays.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails.
pub async fn note(
    executor: impl SqliteExecutor<'_>,
    address: &str,
    subject: Option<&str>,
    state: SenderState,
) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO senders (address, subject, state) VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(address)
    .bind(subject)
    .bind(state)
    .execute(executor)
    .await?;
    Ok(())
}

/// The person wrote to this address or from it, so it is not new any more.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn accept_new(executor: impl SqliteExecutor<'_>, address: &str) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO senders (address, state) VALUES (?, 'accepted') \
         ON CONFLICT DO UPDATE SET state = 'accepted' WHERE state = 'new'",
    )
    .bind(address)
    .execute(executor)
    .await?;
    Ok(())
}

/// Store a decision of the person.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn decide(pool: &SqlitePool, address: &str, state: SenderState) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO senders (address, state) VALUES (?, ?) \
         ON CONFLICT DO UPDATE SET state = excluded.state, since = excluded.since",
    )
    .bind(address)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remember why a new address can be somebody else than it seems.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn warn(
    executor: impl SqliteExecutor<'_>,
    address: &str,
    warning: &str,
) -> Result<(), DbError> {
    sqlx::query("UPDATE senders SET warning = ? WHERE address = ?")
        .bind(warning)
        .bind(address)
        .execute(executor)
        .await?;
    Ok(())
}

/// Every accepted address with each name that it used.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn known_names(
    executor: impl SqliteExecutor<'_>,
) -> Result<Vec<(String, Option<String>)>, DbError> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT s.address, m.from_name FROM senders s \
         LEFT JOIN messages m ON m.from_addr = s.address COLLATE NOCASE \
         WHERE s.state = 'accepted'",
    )
    .fetch_all(executor)
    .await?)
}

macro_rules! cols {
    () => {
        "address, subject, state, CASE state WHEN 'new' THEN warning END AS warning, since"
    };
}

/// What is known about an address, or `None` for an address that never
/// wrote.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn get(
    executor: impl SqliteExecutor<'_>,
    address: &str,
) -> Result<Option<Sender>, DbError> {
    let q = concat!("SELECT ", cols!(), " FROM senders WHERE address = ?");
    Ok(sqlx::query_as(q)
        .bind(address)
        .fetch_optional(executor)
        .await?)
}

/// List the addresses in a state, newest first.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn list(pool: &SqlitePool, state: SenderState) -> Result<Vec<Sender>, DbError> {
    let q = concat!(
        "SELECT ",
        cols!(),
        " FROM senders WHERE state = ? ORDER BY since DESC, address LIMIT 500"
    );
    Ok(sqlx::query_as(q).bind(state).fetch_all(pool).await?)
}

/// Messages of blocked senders in a folder.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query fails.
pub async fn blocked_messages(
    pool: &SqlitePool,
    folder: FolderId,
) -> Result<Vec<MessageId>, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT m.id FROM messages m JOIN senders s ON s.address = m.from_addr \
         WHERE m.folder_id = ? AND s.state = 'blocked' LIMIT 500",
    )
    .bind(folder)
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::folders::test_folder;
    use crate::db::messages::{self, test_message};
    use crate::db::{test_account, test_pool};
    use crate::models::FolderRole;

    async fn state(pool: &SqlitePool, address: &str) -> Option<SenderState> {
        get(pool, address).await.unwrap().map(|sender| sender.state)
    }

    #[tokio::test]
    async fn test_note_keeps_a_decision_and_ignores_case() {
        let pool = test_pool().await;
        assert_eq!(state(&pool, "a@x").await, None);
        note(&pool, "a@x", Some("Hi"), SenderState::New)
            .await
            .unwrap();
        assert_eq!(state(&pool, "A@X").await, Some(SenderState::New));
        decide(&pool, "A@x", SenderState::Blocked).await.unwrap();
        note(&pool, "a@x", None, SenderState::New).await.unwrap();
        accept_new(&pool, "a@x").await.unwrap();
        let blocked = list(&pool, SenderState::Blocked).await.unwrap();
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].address, "a@x");
        assert_eq!(blocked[0].subject.as_deref(), Some("Hi"));
    }

    #[tokio::test]
    async fn test_accept_new_knows_people_i_wrote_to() {
        let pool = test_pool().await;
        note(&pool, "a@x", None, SenderState::New).await.unwrap();
        for address in ["a@x", "b@x"] {
            accept_new(&pool, address).await.unwrap();
            let found = state(&pool, address).await;
            assert_eq!(found, Some(SenderState::Accepted));
        }
        assert!(list(&pool, SenderState::New).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_warning_ends_with_a_decision() {
        let pool = test_pool().await;
        note(&pool, "a@x", None, SenderState::New).await.unwrap();
        warn(&pool, "A@x", "look").await.unwrap();
        let warning = || async { get(&pool, "a@x").await.unwrap().unwrap().warning };
        assert_eq!(warning().await.as_deref(), Some("look"));
        accept_new(&pool, "a@x").await.unwrap();
        assert_eq!(warning().await, None);
    }

    #[tokio::test]
    async fn test_known_names_has_each_name_of_accepted_addresses_once() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let inbox = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
        for (uid, address, name) in [
            (1, "ann@x", Some("Ann")),
            (2, "ANN@x", Some("Ann")),
            (3, "ann@x", Some("Ann Lee")),
            (4, "new@x", Some("New")),
        ] {
            let mut message = test_message(account, inbox, uid);
            message.from_addr = address.into();
            message.from_name = name.map(str::to_string);
            messages::create(&pool, &message).await.unwrap();
        }
        for address in ["ann@x", "bo@x"] {
            accept_new(&pool, address).await.unwrap();
        }
        note(&pool, "new@x", None, SenderState::New).await.unwrap();
        let mut known = known_names(&pool).await.unwrap();
        known.sort();
        let known: Vec<_> = known
            .iter()
            .map(|(address, name)| (address.as_str(), name.as_deref()))
            .collect();
        let ann = [("ann@x", Some("Ann")), ("ann@x", Some("Ann Lee"))];
        assert_eq!(known, [ann[0], ann[1], ("bo@x", None)]);
    }

    #[tokio::test]
    async fn test_blocked_messages_lists_only_the_folder() {
        let pool = test_pool().await;
        let account = test_account(&pool).await;
        let inbox = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
        let spam = test_folder(&pool, account, "Spam", FolderRole::Spam).await;
        let first = test_message(account, inbox, 1);
        let first = messages::create(&pool, &first).await.unwrap();
        messages::create(&pool, &test_message(account, spam, 1))
            .await
            .unwrap();
        assert!(blocked_messages(&pool, inbox).await.unwrap().is_empty());
        decide(&pool, "ALICE@example.com", SenderState::Blocked)
            .await
            .unwrap();
        assert_eq!(blocked_messages(&pool, inbox).await.unwrap(), [first]);
    }
}
