//! SQL for agents: one `SELECT` about mail, with limits on time and size.

use std::time::{Duration, Instant};

use futures::TryStreamExt;
use serde_json::{json, Map, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, Column, Row, SqliteConnection, SqlitePool, TypeInfo, ValueRef};

/// Why a query gave no rows.
#[derive(Debug, thiserror::Error)]
pub enum SqlError {
    /// The query is not allowed, or its result is too large.
    #[error("{0}")]
    Rejected(String),
    /// SQLite could not run it.
    #[error("sqlite error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

/// Rows when the caller does not name a limit.
pub const DEFAULT_ROWS: usize = 200;

const MAX_ROWS: usize = 1000;
const MAX_SQL_BYTES: usize = 16 * 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(2);

/// Steps of SQLite between two looks at the clock.
const STEPS: i32 = 10_000;

/// What a query can read. The other tables hold files of the person, and the
/// requests and rules of all agents.
const TABLES: &str = r#"["accounts", "attachments", "drafts", "folders", "messages",
    "messages_fts", "senders", "threads"]"#;

/// Run one `SELECT`. Returns at most `limit` rows, each as an object.
///
/// # Errors
///
/// Returns [`SqlError::Rejected`] for something other than one `SELECT` of
/// the tables in [`schema`] and for a result over the limits, and
/// [`SqlError::Sqlx`] when SQLite refuses the query.
pub async fn query(
    pool: &SqlitePool,
    sql: &str,
    limit: usize,
) -> Result<Vec<Map<String, Value>>, SqlError> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(rejected(format!(
            "the query is longer than {MAX_SQL_BYTES} bytes"
        )));
    }
    let sql = sql.trim();
    let sql = sql.strip_suffix(';').unwrap_or(sql);
    // Inside the brackets below, SQLite takes nothing but one `SELECT`. The
    // last bracket has its own line, because the query can end in a comment.
    if sql.contains(';') {
        return Err(rejected("write one SELECT, without ';' in it"));
    }
    let limit = limit.clamp(1, MAX_ROWS);
    let sql = format!("SELECT * FROM (\n{sql}\n) LIMIT {limit}");

    let mut connection = pool.acquire().await?;
    let end = Instant::now() + TIME_LIMIT;
    connection
        .lock_handle()
        .await?
        .set_progress_handler(STEPS, move || Instant::now() < end);
    let result = read(&mut connection, sql).await;
    match result {
        Err(SqlError::Sqlx(_)) if Instant::now() >= end => Err(rejected(format!(
            "the query took longer than {} seconds",
            TIME_LIMIT.as_secs()
        ))),
        result => result,
    }
}

async fn read(
    connection: &mut SqliteConnection,
    sql: String,
) -> Result<Vec<Map<String, Value>>, SqlError> {
    check_tables(connection, &sql).await?;
    let mut rows = sqlx::query(AssertSqlSafe(sql)).fetch(connection);
    let mut objects = Vec::new();
    let mut size = 0;
    while let Some(row) = rows.try_next().await? {
        let object = object(&row)?;
        size += json!(object).to_string().len();
        if size > MAX_ANSWER_BYTES {
            return Err(rejected(format!(
                "the answer is larger than {MAX_ANSWER_BYTES} bytes; ask for less"
            )));
        }
        objects.push(object);
    }
    Ok(objects)
}

/// Ask SQLite which tables it opens for a query. A search for names in the
/// text would also refuse names inside strings.
async fn check_tables(connection: &mut SqliteConnection, sql: &str) -> Result<(), SqlError> {
    let opened: Vec<i64> = sqlx::query(AssertSqlSafe(format!("EXPLAIN {sql}")))
        .try_map(|row: SqliteRow| {
            let opens = matches!(row.try_get("opcode")?, "OpenRead" | "ReopenIdx");
            Ok((opens, row.try_get("p2")?))
        })
        .fetch_all(&mut *connection)
        .await?
        .into_iter()
        .filter_map(|(opens, page)| opens.then_some(page))
        .collect();
    let secret: Option<String> = sqlx::query_scalar(
        "SELECT tbl_name FROM sqlite_master \
         WHERE rootpage IN (SELECT value FROM json_each(?)) \
         AND tbl_name NOT IN (SELECT value FROM json_each(?)) LIMIT 1",
    )
    .bind(json!(opened).to_string())
    .bind(TABLES)
    .fetch_optional(connection)
    .await?;
    match secret {
        Some(table) => Err(rejected(format!("the table {table} is not for agents"))),
        None => Ok(()),
    }
}

/// The tables that a query can read, as `CREATE` statements.
///
/// # Errors
///
/// Returns [`SqlError::Sqlx`] if the database can not be read.
pub async fn schema(pool: &SqlitePool) -> Result<Vec<Map<String, Value>>, SqlError> {
    let rows = sqlx::query(
        "SELECT name, sql FROM sqlite_master \
         WHERE type = 'table' AND name IN (SELECT value FROM json_each(?)) ORDER BY name",
    )
    .bind(TABLES)
    .fetch_all(pool)
    .await?;
    rows.iter().map(object).collect()
}

fn object(row: &SqliteRow) -> Result<Map<String, Value>, SqlError> {
    let mut object = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        object.insert(column.name().into(), value(row, index, column.name())?);
    }
    Ok(object)
}

fn value(row: &SqliteRow, index: usize, name: &str) -> Result<Value, SqlError> {
    let raw = row.try_get_raw(index)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    Ok(match raw.type_info().name() {
        "INTEGER" => json!(row.try_get_unchecked::<i64, _>(index)?),
        "REAL" => json!(row.try_get_unchecked::<f64, _>(index)?),
        "BLOB" => {
            let bytes: &[u8] = row.try_get_unchecked(index)?;
            match uuid::Uuid::from_slice(bytes) {
                Ok(id) => json!(id),
                Err(_) => json!(format!("({} bytes)", bytes.len())),
            }
        }
        _ => match row.try_get_unchecked::<&str, _>(index)? {
            text if text.len() <= MAX_VALUE_BYTES => json!(text),
            text => {
                return Err(rejected(format!(
                    "'{name}' has {} bytes, the limit is {MAX_VALUE_BYTES}; use substr()",
                    text.len()
                )))
            }
        },
    })
}

fn rejected(reason: impl Into<String>) -> SqlError {
    SqlError::Rejected(reason.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{test_account, test_pool};

    async fn reason(sql: &str) -> String {
        let pool = test_pool().await;
        query(&pool, sql, 10).await.unwrap_err().to_string()
    }

    #[tokio::test]
    async fn test_query_takes_every_form_of_select() {
        let pool = test_pool().await;
        test_account(&pool).await;
        for sql in [
            "SELECT count(*) AS n FROM accounts",
            " select count(*) as n from accounts ; ",
            "WITH t AS (SELECT id FROM accounts) SELECT count(*) AS n FROM t -- all",
            "SELECT count(*) AS n FROM accounts WHERE email NOT LIKE '%update rules%'",
            "SELECT 1 AS n FROM accounts LEFT JOIN messages ON account_id = accounts.id \
             LEFT JOIN messages_fts ON messages_fts.rowid = messages.rowid",
            "VALUES (1)",
        ] {
            let rows = query(&pool, sql, 10).await.unwrap();
            assert_eq!(rows[0].values().next(), Some(&json!(1)), "{sql}");
        }
    }

    #[tokio::test]
    async fn test_query_takes_nothing_but_one_select() {
        for sql in [
            "",
            "DELETE FROM messages",
            "UPDATE messages SET subject = 'x' RETURNING id",
            "PRAGMA database_list",
            "ATTACH DATABASE '/tmp/x.db' AS x",
            "SELECT 1); DELETE FROM messages; SELECT * FROM (SELECT 1",
            "SELECT 1) UNION SELECT * FROM (DELETE FROM messages",
        ] {
            reason(sql).await;
        }
        assert!(reason("SELECT 1; SELECT 2").await.contains("one SELECT"));
        let long = format!("SELECT 1{}", " ".repeat(MAX_SQL_BYTES));
        assert!(reason(&long).await.contains("longer than"));
    }

    #[tokio::test]
    async fn test_query_refuses_tables_that_are_not_for_agents() {
        for (table, sql) in [
            ("draft_attachments", "SELECT content FROM draft_attachments"),
            ("draft_attachments", "SELECT 1 FROM \"DRAFT_attachments\""),
            (
                "draft_attachments",
                "SELECT 1 FROM main . 'draft_attachments'",
            ),
            (
                "draft_attachments",
                "SELECT count(*) FROM [draft_attachments]",
            ),
            (
                "approvals",
                "SELECT 1 WHERE EXISTS (SELECT id FROM approvals)",
            ),
            ("rules", "SELECT * FROM accounts, rules"),
            ("audit_log", "SELECT max(created_at) FROM audit_log"),
        ] {
            let reason = reason(sql).await;
            assert_eq!(reason, format!("the table {table} is not for agents"));
        }
    }

    #[tokio::test]
    async fn test_query_without_an_end_is_stopped_and_the_next_one_runs() {
        let pool = test_pool().await;
        let endless = "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n) \
                       SELECT count(*) FROM n";
        let error = query(&pool, endless, 1).await.unwrap_err();
        assert!(error.to_string().contains("took longer"), "{error}");
        let rows = query(&pool, "SELECT 1 AS n", 1).await.unwrap();
        assert_eq!(rows[0]["n"], 1);
        sqlx::query("SELECT count(*) FROM messages")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_query_limits_rows_values_and_the_answer() {
        let pool = test_pool().await;
        let numbers = "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n \
                       WHERE x < 3000)";
        let rows = |limit| {
            let sql = format!("{numbers} SELECT x FROM n -- comment");
            let pool = pool.clone();
            async move { query(&pool, &sql, limit).await.unwrap().len() }
        };
        assert_eq!(rows(0).await, 1);
        assert_eq!(rows(10).await, 10);
        assert_eq!(rows(5000).await, MAX_ROWS);
        let large = format!("SELECT hex(zeroblob({})) AS x", MAX_VALUE_BYTES / 2 + 1);
        assert!(reason(&large).await.contains("substr"));
        let many = format!("{numbers} SELECT hex(zeroblob(1000)) AS x FROM n");
        let error = query(&pool, &many, MAX_ROWS).await.unwrap_err();
        assert!(error.to_string().contains("ask for less"), "{error}");
    }

    #[tokio::test]
    async fn test_query_shows_every_type_of_value() {
        let pool = test_pool().await;
        let id = uuid::Uuid::new_v4();
        let sql = format!(
            "SELECT 'é' AS text, X'0001' AS bytes, X'{}' AS id, 42 AS number, 1.5 AS real, \
             NULL AS empty",
            id.simple()
        );
        let rows = query(&pool, &sql, 10).await.unwrap();
        let expected = json!([{"text": "é", "bytes": "(2 bytes)", "id": id, "number": 42,
            "real": 1.5, "empty": null}]);
        assert_eq!(json!(rows), expected);
    }

    #[tokio::test]
    async fn test_schema_describes_exactly_the_tables_for_agents() {
        let pool = test_pool().await;
        let rows = schema(&pool).await.unwrap();
        let names: Vec<&str> = rows.iter().filter_map(|row| row["name"].as_str()).collect();
        let tables: Vec<String> = serde_json::from_str(TABLES).unwrap();
        assert_eq!(names, tables);
        assert!(rows.iter().all(|row| row["sql"].is_string()));
    }
}
