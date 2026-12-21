//! SQLite access layer. One module per entity; each module owns its
//! SQL and returns domain types from `crate::models`.

use std::path::Path;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Sqlite, SqlitePool, Transaction};

pub mod accounts;
pub mod approvals;
pub mod attachments;
pub mod audit;
pub mod draft_attachments;
pub mod drafts;
pub mod folders;
pub mod messages;
pub mod rules;
pub mod search;
pub mod senders;
pub mod sql_query;
pub mod threads;

/// Error type returned by every function in the `db::*` modules.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// Underlying SQLite or SQLx error.
    #[error("sqlite error: {0}")]
    Sqlx(#[from] sqlx::Error),
    /// Migration apply failed (e.g. schema mismatch on an existing file).
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

/// The bytes of the database file that SQLite maps into memory: 256 MiB.
const MMAP_SIZE: i64 = 256 * 1024 * 1024;

/// Most ids that one query binds, far below the limit of SQLite for
/// variables.
pub(crate) const MAX_IDS_PER_QUERY: usize = 500;

/// Open the database at `path`, creating it if missing, and run pending
/// migrations. Enables WAL + foreign keys.
///
/// # Errors
///
/// Returns:
/// - [`DbError::Sqlx`] if the file can not be opened.
/// - [`DbError::Migrate`] if applying the bundled migrations fails
///   (typically a schema mismatch on an existing file).
pub async fn connect(path: &Path) -> Result<SqlitePool, DbError> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(5))
        // A search reads more pages than the page cache holds. Mapped pages
        // come from the cache of the system without a copy, for all
        // connections.
        .pragma("mmap_size", MMAP_SIZE.to_string());

    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .connect_with(opts)
        .await?;

    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Start a transaction that writes. It takes the write lock at once and waits
/// for it. A plain `BEGIN` takes the lock at the first write, and SQLite then
/// refuses without a wait when another connection wrote after the first read.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if there is no connection or no lock in time.
pub async fn write(pool: &SqlitePool) -> Result<Transaction<'static, Sqlite>, DbError> {
    Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
}

/// Open a read-only SQLite pool against an existing file. Used by the
/// agent-facing SQL surface; the daemon writes through the rwc pool
/// returned by [`connect`] and queries from this one.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the file is missing or can not be read.
pub async fn connect_readonly(path: &Path) -> Result<SqlitePool, DbError> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .connect_with(opts)
        .await?;
    Ok(pool)
}

/// In-memory pool for tests. Migrations applied. Single connection so the
/// schema is shared across awaits.
#[cfg(test)]
pub(crate) async fn test_pool() -> SqlitePool {
    let opts = SqliteConnectOptions::new()
        .in_memory(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .expect("BUG: test_pool: connect in-memory sqlite");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("BUG: test_pool: run migrations");
    pool
}

/// Counts the commands that this thread sends to the threads of SQLite
/// connections while it lives: statements, `BEGIN`, `COMMIT` and the checks
/// of the pool. Each one is a round trip. Only for tests on a runtime with
/// one thread, where every task of the test runs on this thread.
#[cfg(test)]
pub(crate) struct Statements {
    count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    _span: tracing::span::EnteredSpan,
    _subscriber: tracing::subscriber::DefaultGuard,
}

#[cfg(test)]
impl Statements {
    pub(crate) fn count() -> Self {
        use tracing_subscriber::layer::SubscriberExt;

        let count = std::sync::Arc::default();
        let layer = StatementLayer {
            count: std::sync::Arc::clone(&count),
            thread: std::thread::current().id(),
        };
        let subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        Self {
            count,
            _span: tracing::info_span!("statements").entered(),
            _subscriber: subscriber,
        }
    }

    pub(crate) fn get(&self) -> u64 {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
struct StatementLayer {
    count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    thread: std::thread::ThreadId,
}

#[cfg(test)]
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for StatementLayer {
    fn on_enter(&self, _: &tracing::span::Id, _: tracing_subscriber::layer::Context<'_, S>) {
        // The thread of a connection enters the span of the caller for each
        // command. Nothing else enters it on another thread.
        if std::thread::current().id() != self.thread {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// An account for tests that need a row to refer to.
#[cfg(test)]
pub(crate) async fn test_account(pool: &SqlitePool) -> crate::models::AccountId {
    use crate::models::{AuthKind, TransportSecurity};

    accounts::create(
        pool,
        &accounts::NewAccount {
            email: format!("{}@example.com", uuid::Uuid::new_v4()),
            display_name: None,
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
        },
    )
    .await
    .expect("BUG: test_account: insert")
    .id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_write_waits_for_another_writer_after_a_read() {
        let directory = tempfile::tempdir().unwrap();
        let pool = connect(&directory.path().join("x.db")).await.unwrap();
        let change = || async {
            let mut tx = write(&pool).await?;
            sqlx::query("SELECT count(*) FROM senders")
                .fetch_one(&mut *tx)
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            sqlx::query("INSERT OR REPLACE INTO senders (address, state) VALUES ('a', 'new')")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok::<(), DbError>(())
        };
        let many = futures::future::join_all((0..8).map(|_| change())).await;
        assert!(many.iter().all(Result::is_ok), "{many:?}");
    }

    #[tokio::test]
    async fn test_connect_new_file_maps_256_mib() {
        let directory = tempfile::tempdir().unwrap();
        let pool = connect(&directory.path().join("x.db")).await.unwrap();
        let size: i64 = sqlx::query_scalar("PRAGMA mmap_size")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(size, MMAP_SIZE);
    }

    #[tokio::test]
    async fn test_connect_creates_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("postblox.db");
        let pool = connect(&path).await.unwrap();

        let tables: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
        let names: Vec<_> = tables.iter().map(|r| r.0.as_str()).collect();

        for expected in [
            "accounts",
            "approvals",
            "attachments",
            "audit_log",
            "draft_attachments",
            "drafts",
            "folders",
            "messages",
            "messages_fts",
            "rules",
            "senders",
            "thread_links",
            "threads",
        ] {
            assert!(names.contains(&expected), "missing table {expected}");
        }
    }

    /// A database of version 0.1 with one row of each kind.
    const OLD_ROWS: &str = r#"
        INSERT INTO accounts (id, email, auth_kind, imap_host, imap_port, smtp_host, smtp_port,
            imap_use_tls, smtp_use_tls, smtp_starttls, secret_ref)
        VALUES (x'01', 'a@x', '*************', 'imap.gmail.com', 993, 's', 587, 1, 0, 1, 'k'),
               (x'02', 'b@x', 'password', 'mail.x', 143, 's', 465, 0, 1, 0, NULL);
        INSERT INTO folders (id, account_id, name, delimiter, role, last_seen_uid, uid_validity, uid_next)
        VALUES (x'11', x'01', 'INBOX', '/', 'inbox', 9, 1, 10),
               (x'12', x'01', 'Stars', '/', 'starred', NULL, NULL, NULL);
        INSERT INTO threads (id, account_id, subject)
        VALUES (x'21', x'01', 'Plan'), (x'22', x'01', 'Gone');
        INSERT INTO messages (id, account_id, folder_id, thread_id, uid, message_id_header,
            in_reply_to, from_addr, subject, text_body, internal_date)
        VALUES (x'31', x'01', x'11', x'21', 1, 'm1@x', 'm0@x', 'c@x', 'Plan', 'zebra', '2026-01-01T00:00:00Z'),
               (x'0190a1b2c3d47e5f8a9b0c1d2e3f4a5b', x'01', x'11', x'22', 2, 'm2@x', NULL, 'd@x',
                'Gone', 'yak', '2026-01-01T00:00:00Z');
        INSERT INTO attachments (id, message_id, filename, content_type, size_bytes, disposition, storage_path)
        VALUES (x'41', x'31', 'f', 'text/plain', 1, 'attachment', '/f');
        INSERT INTO audit_log (id, actor, action, target)
        VALUES (x'51', 'user', 'message.archive', '0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b');
        INSERT INTO drafts (id, account_id, html_body, remote_folder_id) VALUES (x'61', x'01', '<p>hi', x'11');
        INSERT INTO draft_attachments (id, draft_id, filename, content_type, size_bytes, content)
        VALUES (x'71', x'61', 'f', 'text/plain', 1, x'00');
        INSERT INTO mcp_gates (id, tool, arg_pattern, action)
        VALUES (x'81', 'postblox_message_send', NULL, 'deny'), (x'82', 'postblox_message_send', '{"to":"*"}', 'auto_allow');
        INSERT INTO mcp_approvals (id, tool, summary) VALUES (x'91', 'send', 's');
    "#;

    #[tokio::test]
    async fn test_migrations_keep_the_rows_of_an_old_database() {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let all = sqlx::migrate!("./migrations");
        let mut old = sqlx::migrate!("./migrations");
        old.migrations.to_mut().truncate(3);
        old.run(&pool).await.unwrap();
        sqlx::raw_sql(OLD_ROWS).execute(&pool).await.unwrap();

        all.run(&pool).await.unwrap();

        for (what, query, expected) in [
            (
                "security",
                "SELECT group_concat(auth_kind || ' ' || imap_security || ' ' || smtp_security \
                 || ' ' || server_saves_sent, '; ' ORDER BY id) FROM accounts",
                "oauth2_google tls starttls 1; password starttls tls 0",
            ),
            (
                "message that was archived only here",
                "SELECT group_concat(subject) FROM messages",
                "Plan",
            ),
            (
                "senders, with the one of the message that is gone",
                "SELECT group_concat(address || ' ' || state, '; ' ORDER BY address) FROM senders",
                "c@x accepted; d@x accepted",
            ),
            (
                "folders",
                "SELECT group_concat(role || ' ' || ifnull(uid_next, '-'), '; ' ORDER BY name) \
                 FROM folders",
                "inbox -; custom -",
            ),
            (
                "conversations",
                "SELECT group_concat(subject) FROM threads",
                "Plan",
            ),
            (
                "attachments",
                "SELECT CAST(count(*) AS TEXT) FROM attachments",
                "1",
            ),
            (
                "links of the conversations",
                "SELECT group_concat(message_id_header, ' ' ORDER BY message_id_header) \
                 FROM thread_links",
                "m0@x m1@x",
            ),
            (
                "draft",
                "SELECT text_body || ' ' || created_by || ' ' || \
                 (SELECT count(*) FROM draft_attachments) FROM drafts",
                "<p>hi user 1",
            ),
            (
                "rules",
                "SELECT group_concat(action || ' ' || effect) FROM rules",
                "send deny",
            ),
            (
                "search index",
                "SELECT group_concat(subject) FROM messages_fts WHERE messages_fts MATCH 'zebra OR yak'",
                "Plan",
            ),
        ] {
            let found: Option<String> = sqlx::query_scalar(query).fetch_one(&pool).await.unwrap();
            assert_eq!(found.as_deref(), Some(expected), "{what}");
        }
        let broken = sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool);
        assert!(broken.await.unwrap().is_empty());
        let integrity =
            "INSERT INTO messages_fts(messages_fts, rank) VALUES ('integrity-check', 1)";
        sqlx::query(integrity).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    async fn test_statements_count_each_round_trip_of_this_thread() {
        let pool = test_pool().await;
        let statements = Statements::count();
        let mut tx = write(&pool).await.unwrap();
        let begun = statements.get();
        for _ in 0..3 {
            sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
        }
        assert_eq!(statements.get() - begun, 3);
        tx.commit().await.unwrap();
        assert_eq!(statements.get() - begun, 4);

        let before = statements.get();
        let task = tokio::spawn(async move {
            sqlx::query("SELECT 1").execute(&pool).await.unwrap();
        });
        task.await.unwrap();
        assert!(statements.get() > before, "a task of the test counts too");
    }

    #[tokio::test]
    async fn test_in_memory_test_pool_works() {
        let pool = test_pool().await;
        let count: (i64,) = sqlx::query_as("SELECT count(*) FROM accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }
}
