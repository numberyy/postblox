//! The `accounts` table: servers, kind of sign-in, and state of the sync.
//! Passwords are in the [`SecretStore`](crate::secrets::SecretStore).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::db::DbError;
use crate::models::{Account, AccountId, AuthKind, SyncStatus, TransportSecurity};

/// Input record for [`create`]: every column needed to insert a new
/// row into the `accounts` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewAccount {
    /// Primary email address used as the account's login identity.
    pub email: String,
    /// Optional display name (e.g. `"Alice Example"`).
    pub display_name: Option<String>,
    /// Authentication mechanism used for IMAP and SMTP.
    pub auth_kind: AuthKind,
    /// IMAP server hostname.
    pub imap_host: String,
    /// IMAP server port.
    pub imap_port: i64,
    /// How the IMAP connection is protected.
    pub imap_security: TransportSecurity,
    /// SMTP submission server hostname.
    pub smtp_host: String,
    /// SMTP submission server port.
    pub smtp_port: i64,
    /// How the SMTP connection is protected.
    pub smtp_security: TransportSecurity,
    /// SHA-256 fingerprint of the only certificate to accept, if any.
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
    /// Login name, when it is not the email address.
    #[serde(default)]
    pub username: Option<String>,
    /// Whether the provider files sent mail by itself.
    #[serde(default)]
    pub server_saves_sent: bool,
}

macro_rules! cols {
    () => {
        "\
    id, email, display_name, auth_kind, imap_host, imap_port, imap_security, \
    smtp_host, smtp_port, smtp_security, tls_fingerprint, username, server_saves_sent, \
    secret_ref, last_synced_at, sync_status, sync_error, created_at, updated_at"
    };
}

/// Insert a new account row and return the persisted record.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the insert fails — most commonly a
/// `UNIQUE` violation on `email`, but also any other SQLite constraint
/// or IO error from the pool.
pub async fn create(pool: &SqlitePool, new: &NewAccount) -> Result<Account, DbError> {
    let id = AccountId::new();
    let q = concat!(
        "INSERT INTO accounts \
         (id, email, display_name, auth_kind, imap_host, imap_port, imap_security, \
          smtp_host, smtp_port, smtp_security, tls_fingerprint, username, \
          server_saves_sent) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING ",
        cols!()
    );
    Ok(sqlx::query_as(q)
        .bind(id)
        .bind(&new.email)
        .bind(&new.display_name)
        .bind(new.auth_kind)
        .bind(&new.imap_host)
        .bind(new.imap_port)
        .bind(new.imap_security)
        .bind(&new.smtp_host)
        .bind(new.smtp_port)
        .bind(new.smtp_security)
        .bind(&new.tls_fingerprint)
        .bind(&new.username)
        .bind(new.server_saves_sent)
        .fetch_one(pool)
        .await?)
}

/// List all accounts, oldest first.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn list(pool: &SqlitePool) -> Result<Vec<Account>, DbError> {
    let q = concat!("SELECT ", cols!(), " FROM accounts ORDER BY rowid");
    Ok(sqlx::query_as(q).fetch_all(pool).await?)
}

/// Look up an account by id; `Ok(None)` if not present.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails. A missing
/// row is reported as `Ok(None)`, not an error.
pub async fn get(pool: &SqlitePool, id: AccountId) -> Result<Option<Account>, DbError> {
    let q = concat!("SELECT ", cols!(), " FROM accounts WHERE id = ?");
    Ok(sqlx::query_as(q).bind(id).fetch_optional(pool).await?)
}

/// Delete an account by id. Returns `true` if a row was removed.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the delete fails (FK or IO). A missing
/// row is reported as `Ok(false)`, not an error.
pub async fn delete(pool: &SqlitePool, id: AccountId) -> Result<bool, DbError> {
    let res = sqlx::query("DELETE FROM accounts WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Store where the secret of an account is.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails.
pub async fn set_secret_ref(
    pool: &SqlitePool,
    id: AccountId,
    secret_ref: &str,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE accounts SET secret_ref = ?, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(secret_ref)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Update the per-account sync status, optional last error message,
/// and optional `last_synced_at` (preserves the existing value when
/// the parameter is `None`).
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the update fails. A missing id is a
/// silent no-op (rows_affected = 0), not an error.
pub async fn update_sync(
    pool: &SqlitePool,
    id: AccountId,
    status: SyncStatus,
    error: Option<&str>,
    last_synced_at: Option<DateTime<Utc>>,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE accounts SET sync_status = ?, sync_error = ?, \
         last_synced_at = COALESCE(?, last_synced_at), \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
    )
    .bind(status)
    .bind(error)
    .bind(last_synced_at)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(email: &str) -> NewAccount {
        NewAccount {
            email: email.into(),
            display_name: Some("Me".into()),
            auth_kind: AuthKind::Password,
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            imap_security: TransportSecurity::Tls,
            smtp_host: "smtp.example.com".into(),
            smtp_port: 465,
            smtp_security: TransportSecurity::Tls,
            tls_fingerprint: None,
            username: None,
            server_saves_sent: false,
        }
    }

    #[tokio::test]
    async fn test_create_get_round_trip() {
        let pool = crate::db::test_pool().await;
        let acc = create(&pool, &sample("a@x.com")).await.unwrap();
        assert_eq!(acc.email, "a@x.com");
        assert_eq!(acc.auth_kind, AuthKind::Password);
        assert_eq!(acc.imap_port, 993);
        assert!(acc.secret_ref.is_none());
        assert_eq!(acc.sync_status, SyncStatus::Idle);

        let got = get(&pool, acc.id).await.unwrap().unwrap();
        assert_eq!(got, acc);
    }

    #[tokio::test]
    async fn test_unique_email_enforced() {
        let pool = crate::db::test_pool().await;
        create(&pool, &sample("dup@x.com")).await.unwrap();
        let err = create(&pool, &sample("dup@x.com")).await.unwrap_err();
        assert!(err.to_string().to_lowercase().contains("unique"));
    }

    #[tokio::test]
    async fn test_list_orders_by_created_at() {
        let pool = crate::db::test_pool().await;
        let a = create(&pool, &sample("first@x.com")).await.unwrap();
        // strftime resolution is ms so a tiny pause keeps determinism
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let b = create(&pool, &sample("second@x.com")).await.unwrap();
        let listed = list(&pool).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, a.id);
        assert_eq!(listed[1].id, b.id);
    }

    #[tokio::test]
    async fn test_delete_returns_true_then_false() {
        let pool = crate::db::test_pool().await;
        let acc = create(&pool, &sample("d@x.com")).await.unwrap();
        assert!(delete(&pool, acc.id).await.unwrap());
        assert!(!delete(&pool, acc.id).await.unwrap());
        assert!(get(&pool, acc.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_set_secret_ref_updates_field() {
        let pool = crate::db::test_pool().await;
        let acc = create(&pool, &sample("s@x.com")).await.unwrap();
        set_secret_ref(&pool, acc.id, "kr/postblox/account/s@x.com/imap")
            .await
            .unwrap();
        let got = get(&pool, acc.id).await.unwrap().unwrap();
        assert_eq!(
            got.secret_ref.as_deref(),
            Some("kr/postblox/account/s@x.com/imap")
        );
    }

    #[tokio::test]
    async fn test_update_sync_writes_status_and_error() {
        let pool = crate::db::test_pool().await;
        let acc = create(&pool, &sample("u@x.com")).await.unwrap();
        let when = Utc::now();
        update_sync(&pool, acc.id, SyncStatus::Syncing, None, Some(when))
            .await
            .unwrap();
        let got = get(&pool, acc.id).await.unwrap().unwrap();
        assert_eq!(got.sync_status, SyncStatus::Syncing);
        assert!(got.last_synced_at.is_some());
        assert!(got.sync_error.is_none());

        update_sync(&pool, acc.id, SyncStatus::Error, Some("oops"), None)
            .await
            .unwrap();
        let got = get(&pool, acc.id).await.unwrap().unwrap();
        assert_eq!(got.sync_status, SyncStatus::Error);
        assert_eq!(got.sync_error.as_deref(), Some("oops"));
        // last_synced_at preserved from previous write
        assert!(got.last_synced_at.is_some());
    }

    #[tokio::test]
    async fn test_update_sync_unknown_id_noop() {
        let pool = crate::db::test_pool().await;
        update_sync(&pool, AccountId::new(), SyncStatus::Idle, None, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_get_unknown_returns_none() {
        let pool = crate::db::test_pool().await;
        assert!(get(&pool, AccountId::new()).await.unwrap().is_none());
    }
}
