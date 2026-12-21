//! Search and listing over all messages.
//!
//! People and agents use one query language: words, `"exact phrases"`, and
//! `from:`, `to:`, `subject:`, `in:`, `is:`, `has:`, `after:`, `before:`. A
//! `-` in front of a part removes what it finds.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::db::messages::{is_best_copy, message_summary_cols};
use crate::db::DbError;
use crate::models::{AccountId, AddressList, FolderId, FolderRole, MessageId, MessageSummary};

/// Most rows for one page of a client.
pub const MAX_LIMIT: i64 = 200;

/// Most rows that one query returns.
pub(crate) const MAX_HITS: i64 = 10_000;

/// Hits that a search compares with the rules of an agent before it checks
/// more of them.
pub(crate) const FIRST_CHECKED: i64 = 200;

/// Where to look.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Place {
    /// Every folder except trash and spam. A message that is in more than
    /// one folder is found once.
    #[default]
    Mail,
    /// Every folder.
    Anywhere,
    /// Folders with this role, or with this name.
    Named(String),
}

/// A parsed query. An empty one lists the newest mail.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    /// Expression for the full-text index, empty for none.
    text: String,
    /// Only these accounts, or every account.
    pub accounts: Option<Vec<AccountId>>,
    /// Where to look.
    pub place: Place,
    /// Not in a folder with one of these roles or names.
    outside: Vec<String>,
    /// Text that the index can not find.
    parts: Vec<Part>,
    /// Not older than this.
    after: Option<DateTime<Utc>>,
    /// Older than this.
    before: Option<DateTime<Utc>>,
    has_attachment: Option<bool>,
    unread: Option<bool>,
    starred: Option<bool>,
    new_sender: Option<bool>,
}

/// Text to look for inside fields.
#[derive(Debug, Clone, PartialEq)]
struct Part {
    fields: &'static [&'static str],
    text: String,
    is_wanted: bool,
}

const FROM: &[&str] = &["m.from_addr", "m.from_name"];
const TO: &[&str] = &["m.to_addrs", "m.cc_addrs"];
const SUBJECT: &[&str] = &["m.subject"];
/// The fields of the index.
const INDEXED: &[&str] = &[
    "m.subject",
    "m.from_name",
    "m.from_addr",
    "m.to_addrs",
    "m.text_body",
];

/// One result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct SearchHit {
    /// The message.
    #[sqlx(flatten)]
    #[serde(flatten)]
    pub message: MessageSummary,
    /// Name of its folder.
    pub folder_name: String,
    /// Number of attached files.
    pub attachment_count: i64,
    /// Whether the sender waits in the screener.
    pub is_new_sender: bool,
    /// As in [`Sender::warning`](crate::db::senders::Sender::warning).
    pub sender_warning: Option<String>,
}

/// The parts of a hit that the rules of agents look at.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub(crate) struct Outline {
    /// The message.
    pub id: MessageId,
    /// Account of the message.
    pub account_id: AccountId,
    /// Address of the sender.
    pub from_addr: String,
    /// `Reply-To` address.
    pub reply_to: Option<String>,
    /// `To` addresses.
    pub to_addrs: AddressList,
    /// `Cc` addresses.
    pub cc_addrs: AddressList,
    /// `Bcc` addresses.
    pub bcc_addrs: AddressList,
    /// Subject line.
    pub subject: Option<String>,
}

impl Query {
    /// Read a query as a person writes it.
    ///
    /// # Errors
    ///
    /// Returns a message for the person when the value of an operator is
    /// not valid.
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut query = Self::default();
        let mut wanted = Vec::new();
        let mut unwanted = Vec::new();
        for token in tokens(input) {
            let negated = token.negated;
            let mut part = |fields, text: &str| {
                query.parts.push(Part {
                    fields,
                    text: text.into(),
                    is_wanted: !negated,
                });
            };
            let mut find = |fields, column: &str, text: &str| {
                if text.chars().any(has_no_word_breaks) {
                    part(fields, text);
                } else if let Some(term) = fts_term(text, token.quoted) {
                    let list = if negated { &mut unwanted } else { &mut wanted };
                    list.push(format!("{column}{term}"));
                }
            };
            match (token.key.as_deref(), token.value.as_str()) {
                (Some("from"), value) => part(FROM, value),
                (Some("to"), value) => part(TO, value),
                (Some("subject"), value) => find(SUBJECT, "subject : ", value),
                (Some("in"), "anywhere") if !negated => query.place = Place::Anywhere,
                (Some("in"), "anywhere") => return Err("'-in:anywhere' finds nothing".into()),
                (Some("in"), value) if negated => query.outside.push(value.into()),
                (Some("in"), value) => query.place = Place::Named(value.into()),
                (Some("is"), "unread") => query.unread = Some(!negated),
                (Some("is"), "read") => query.unread = Some(negated),
                (Some("is"), "starred") => query.starred = Some(!negated),
                (Some("is"), "new") => query.new_sender = Some(!negated),
                (Some("is"), value) => {
                    return Err(format!(
                        "unknown 'is:{value}'; use unread, read, starred or new"
                    ))
                }
                (Some("has"), "attachment" | "attachments") => {
                    query.has_attachment = Some(!negated);
                }
                (Some("has"), value) => {
                    return Err(format!("unknown 'has:{value}'; use has:attachment"))
                }
                (Some("after"), value) => query.after = Some(date(value)?),
                (Some("before"), value) => query.before = Some(date(value)?),
                (Some(key), value) => find(INDEXED, "", &format!("{key}:{value}")),
                (None, value) => find(INDEXED, "", value),
            }
        }
        if wanted.is_empty() && !unwanted.is_empty() {
            return Err("add a word to search for; '-word' only removes results".into());
        }
        query.text = wanted.join(" AND ");
        for term in unwanted {
            query.text = format!("({}) NOT {term}", query.text);
        }
        Ok(query)
    }
}

struct Token {
    negated: bool,
    key: Option<String>,
    value: String,
    quoted: bool,
}

/// Split at spaces outside quotes. `key:` needs a word of letters before it.
fn tokens(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut rest = input.trim_start();
    while !rest.is_empty() {
        let negated = rest.starts_with('-');
        if negated {
            rest = &rest[1..];
        }
        let mut key = None;
        let word = rest.split(char::is_whitespace).next().unwrap_or_default();
        if let Some((name, _)) = word.split_once(':') {
            if !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                key = Some(name.to_ascii_lowercase());
                rest = &rest[name.len() + 1..];
            }
        }
        let (value, quoted, after) = match rest.strip_prefix('"') {
            Some(inner) => match inner.split_once('"') {
                Some((phrase, after)) => (phrase, true, after),
                None => (inner, true, ""),
            },
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                (&rest[..end], false, &rest[end..])
            }
        };
        rest = after.trim_start();
        if !value.is_empty() {
            tokens.push(Token {
                negated,
                key,
                value: value.into(),
                quoted,
            });
        }
    }
    tokens
}

/// A word also matches longer words that start with it; a phrase does not.
/// Text without a letter or digit has no index entry.
fn fts_term(text: &str, quoted: bool) -> Option<String> {
    if !text.chars().any(char::is_alphanumeric) {
        return None;
    }
    let escaped = text.replace('"', "\"\"");
    let ends_in_word = text.chars().next_back().is_some_and(char::is_alphanumeric);
    let prefix = if quoted || !ends_in_word || text.chars().count() < 3 {
        ""
    } else {
        "*"
    };
    Some(format!("\"{escaped}\"{prefix}"))
}

/// A day (`2026-01-31`), a time (RFC 3339), or an age (`7d`, `2w`, `3m`, `1y`).
fn date(text: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(day) = text.parse::<NaiveDate>() {
        let midnight = day.and_hms_opt(0, 0, 0).unwrap_or_default();
        return Ok(chrono::Local
            .from_local_datetime(&midnight)
            .earliest()
            .map_or_else(|| midnight.and_utc(), |time| time.with_timezone(&Utc)));
    }
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Ok(time.with_timezone(&Utc));
    }
    let days = |factor: i64| {
        let number: i64 = text.get(..text.len() - 1)?.parse().ok()?;
        let age = chrono::Duration::try_days(number.checked_mul(factor)?)?;
        Utc::now().checked_sub_signed(age)
    };
    let age = match text.as_bytes().last() {
        Some(b'd') => days(1),
        Some(b'w') => days(7),
        Some(b'm') => days(30),
        Some(b'y') => days(365),
        _ => None,
    };
    age.ok_or_else(|| format!("'{text}' is not a date; use 2026-01-31 or an age such as 7d"))
}

/// Whether this is a letter of a language that has no spaces between words.
/// The index takes a whole sentence of it as one word.
fn has_no_word_breaks(letter: char) -> bool {
    matches!(letter,
        '\u{0E00}'..='\u{0EFF}' // Thai, Lao
        | '\u{1000}'..='\u{109F}' // Burmese
        | '\u{1780}'..='\u{17FF}' // Khmer
        | '\u{3040}'..='\u{30FF}' // Japanese syllables
        | '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}')
    // Han
}

macro_rules! files {
    () => {
        "FROM attachments a WHERE a.message_id = m.id AND a.disposition = 'attachment')"
    };
}

macro_rules! is_new_sender {
    () => {
        "EXISTS (SELECT 1 FROM senders s WHERE s.address = m.from_addr AND s.state = 'new')"
    };
}

macro_rules! hit_cols {
    () => {
        concat!(
            message_summary_cols!("m."),
            ", f.name AS folder_name, (SELECT count(*) ",
            files!(),
            " AS attachment_count, ",
            is_new_sender!(),
            " AS is_new_sender, \
             (SELECT s.warning FROM senders s WHERE s.address = m.from_addr AND s.state = 'new') \
             AS sender_warning"
        )
    };
}

/// The messages of a page of conversations. The page reads only the index
/// idx_messages_folder_conversation (migration 0007), which has all the
/// columns that it uses. The plus sign turns off the index of folders, which
/// would read all mail of the folder instead of the mail of these
/// conversations.
const CONVERSATIONS: &str = concat!(
    "WITH places AS ( \
       SELECT id FROM folders WHERE id = ?1 OR (?1 IS NULL AND role = 'inbox')), \
     page AS ( \
       SELECT ifnull(thread_id, id) AS conversation, max(internal_date) AS newest \
       FROM messages WHERE folder_id IN places \
       GROUP BY conversation ORDER BY newest DESC, conversation LIMIT ?2 OFFSET ?3) \
     SELECT * FROM (SELECT ",
    hit_cols!(),
    ", row_number() OVER ( \
         PARTITION BY ifnull(m.thread_id, m.id) \
         ORDER BY m.internal_date DESC, m.uid DESC) AS position \
       FROM messages m JOIN folders f ON f.id = m.folder_id \
       WHERE +m.folder_id IN places \
       AND (m.thread_id IN (SELECT conversation FROM page) \
         OR m.id IN (SELECT conversation FROM page))) \
     WHERE position <= 100 ORDER BY internal_date DESC, uid DESC"
);

/// List the messages of the newest conversations in a folder, or in the
/// inboxes of all accounts, newest first. `limit` and `offset` count
/// conversations. Of a very long one, only the newest 100 messages are here.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn conversations(
    pool: &SqlitePool,
    folder: Option<FolderId>,
    limit: i64,
    offset: i64,
) -> Result<Vec<SearchHit>, DbError> {
    Ok(sqlx::query_as(CONVERSATIONS)
        .bind(folder)
        .bind(limit.clamp(1, MAX_LIMIT))
        .bind(offset.max(0))
        .fetch_all(pool)
        .await?)
}

/// Run a query, newest first. Returns at most 10,000 rows.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub async fn search(
    pool: &SqlitePool,
    query: &Query,
    limit: i64,
    offset: i64,
) -> Result<Vec<SearchHit>, DbError> {
    let mut sql = QueryBuilder::new(concat!("SELECT ", hit_cols!(), " FROM "));
    push_matches(&mut sql, query);
    sql.push(" LIMIT ").push_bind(limit.clamp(1, MAX_HITS));
    sql.push(" OFFSET ").push_bind(offset.max(0));
    Ok(sql.build_query_as().fetch_all(pool).await?)
}

/// The outlines of the newest hits of a query, as [`search`] orders them.
/// Returns at most 10,200 rows.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub(crate) async fn outlines(
    pool: &SqlitePool,
    query: &Query,
    limit: i64,
) -> Result<Vec<Outline>, DbError> {
    let mut sql = QueryBuilder::new(
        "SELECT m.id, m.account_id, m.from_addr, m.reply_to, m.to_addrs, m.cc_addrs, \
         m.bcc_addrs, m.subject FROM ",
    );
    push_matches(&mut sql, query);
    sql.push(" LIMIT ")
        .push_bind(limit.clamp(1, FIRST_CHECKED + MAX_HITS));
    Ok(sql.build_query_as().fetch_all(pool).await?)
}

/// The hits of these messages, in the order of `ids`. A message that does
/// not exist has none.
///
/// # Errors
///
/// Returns [`DbError::Sqlx`] if the query or row decode fails.
pub(crate) async fn hits(pool: &SqlitePool, ids: &[MessageId]) -> Result<Vec<SearchHit>, DbError> {
    let mut sql = QueryBuilder::new(concat!(
        "SELECT ",
        hit_cols!(),
        " FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id IN ("
    ));
    let mut list = sql.separated(",");
    for id in ids {
        list.push_bind(*id);
    }
    sql.push(")");
    let mut hits: Vec<SearchHit> = sql.build_query_as().fetch_all(pool).await?;
    hits.sort_by_key(|hit| ids.iter().position(|id| *id == hit.message.id));
    Ok(hits)
}

/// The tables, conditions and order of a query, newest first.
fn push_matches(sql: &mut QueryBuilder<Sqlite>, query: &Query) {
    if query.text.is_empty() {
        sql.push("messages m JOIN folders f ON f.id = m.folder_id WHERE 1");
    } else {
        sql.push(
            "messages_fts JOIN messages m ON m.rowid = messages_fts.rowid \
             JOIN folders f ON f.id = m.folder_id WHERE messages_fts MATCH ",
        );
        sql.push_bind(&query.text);
    }

    match query.accounts.as_deref() {
        None => {}
        Some([account]) => {
            sql.push(" AND m.account_id = ").push_bind(*account);
        }
        Some(accounts) => {
            // The plus sign turns off the index of accounts. SQLite would have
            // to read and sort all their mail, and the index of dates is ready.
            sql.push(" AND +m.account_id IN (");
            let mut ids = sql.separated(",");
            for account in accounts {
                ids.push_bind(*account);
            }
            sql.push(")");
        }
    }
    match &query.place {
        Place::Named(name) => {
            sql.push(" AND ");
            push_is_named(sql, "f", name);
        }
        Place::Anywhere => {}
        Place::Mail => {
            sql.push(concat!(
                " AND f.role NOT IN ('trash', 'spam') AND ",
                is_best_copy!()
            ));
        }
    }
    for name in &query.outside {
        sql.push(
            " AND NOT EXISTS (SELECT 1 FROM messages o JOIN folders fo ON fo.id = o.folder_id \
             WHERE o.account_id = m.account_id \
             AND (o.id = m.id OR o.message_id_header = m.message_id_header) AND ",
        );
        push_is_named(sql, "fo", name);
        sql.push(")");
    }
    for part in &query.parts {
        sql.push(if part.is_wanted {
            " AND ("
        } else {
            " AND NOT ("
        });
        let mut choices = sql.separated(" OR ");
        for field in part.fields {
            choices.push("ifnull(");
            choices.push_unseparated(field);
            choices.push_unseparated(", '') LIKE ");
            choices.push_bind_unseparated(contains(&part.text));
            choices.push_unseparated(" ESCAPE '\\'");
        }
        sql.push(")");
    }
    if let Some(after) = query.after {
        sql.push(" AND m.internal_date >= ").push_bind(after);
    }
    if let Some(before) = query.before {
        sql.push(" AND m.internal_date < ").push_bind(before);
    }
    if let Some(wanted) = query.has_attachment {
        sql.push(if wanted { " AND " } else { " AND NOT " });
        sql.push(concat!("EXISTS (SELECT 1 ", files!()));
    }
    if let Some(unread) = query.unread {
        sql.push(" AND instr(m.flags, '\\\\Seen\"') ");
        sql.push(if unread { "= 0" } else { "> 0" });
    }
    if let Some(starred) = query.starred {
        sql.push(" AND instr(m.flags, '\\\\Flagged\"') ");
        sql.push(if starred { "> 0" } else { "= 0" });
    }
    if let Some(wanted) = query.new_sender {
        sql.push(if wanted { " AND " } else { " AND NOT " });
        sql.push(is_new_sender!());
    }
    sql.push(" ORDER BY m.internal_date DESC, m.uid DESC");
}

/// Whether the folder has the role or the name that a person wrote.
fn push_is_named(sql: &mut QueryBuilder<Sqlite>, table: &str, name: &str) {
    let role = name.to_lowercase().parse::<FolderRole>().ok();
    sql.push(format_args!("({table}.role IS ")).push_bind(role);
    sql.push(format_args!(" OR {table}.name = "));
    sql.push_bind(name.to_string()).push(" COLLATE NOCASE)");
}

/// Pattern for `LIKE` that takes `%` and `_` literally.
fn contains(part: &str) -> String {
    let escaped = part
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::attachments::NewAttachment;
    use crate::db::folders::test_folder;
    use crate::db::messages::{self, test_message, NewMessage};
    use crate::db::{test_account, test_pool};
    use crate::models::{AddressList, AttachmentDisposition, MessageFlags};

    struct Mailbox {
        pool: SqlitePool,
        account: AccountId,
        inbox: FolderId,
        uid: i64,
    }

    impl Mailbox {
        async fn new() -> Self {
            let pool = test_pool().await;
            let account = test_account(&pool).await;
            let inbox = test_folder(&pool, account, "INBOX", FolderRole::Inbox).await;
            Self {
                pool,
                account,
                inbox,
                uid: 0,
            }
        }

        async fn add(&mut self, subject: &str, change: impl FnOnce(&mut NewMessage)) -> MessageId {
            self.uid += 1;
            let mut message = test_message(self.account, self.inbox, self.uid);
            message.subject = Some(subject.into());
            change(&mut message);
            messages::create(&self.pool, &message).await.unwrap()
        }

        async fn find(&self, text: &str) -> Vec<String> {
            let query = Query::parse(text).unwrap();
            let hits = search(&self.pool, &query, 50, 0).await.unwrap();
            let mut subjects: Vec<String> = hits
                .into_iter()
                .filter_map(|hit| hit.message.subject)
                .collect();
            subjects.sort();
            subjects
        }
    }

    #[tokio::test]
    async fn test_search_words_match_in_any_order_and_by_prefix() {
        let mut mailbox = Mailbox::new().await;
        mailbox.add("Invoice for March", |_| {}).await;
        mailbox.add("March holidays", |_| {}).await;
        assert_eq!(mailbox.find("march invo").await, ["Invoice for March"]);
        assert_eq!(mailbox.find("march").await.len(), 2);
        assert_eq!(mailbox.find("march -invoice").await, ["March holidays"]);
        assert_eq!(mailbox.find("\"invoice for\"").await, ["Invoice for March"]);
        assert!(mailbox.find("\"for invoice\"").await.is_empty());
        assert_eq!(mailbox.find("").await.len(), 2);
    }

    #[tokio::test]
    async fn test_search_takes_punctuation_literally() {
        let mut mailbox = Mailbox::new().await;
        mailbox
            .add("Re: a-b (c) \"d\"", |m| {
                m.from_addr = "x_y@example.com".into()
            })
            .await;
        for text in [
            "a-b",
            "(c)",
            "c AND",
            "NEAR(",
            "x_y@example.com",
            "re: a",
            "***",
        ] {
            let query = Query::parse(text).unwrap();
            search(&mailbox.pool, &query, 5, 0).await.unwrap();
        }
        assert_eq!(mailbox.find("from:x_y").await.len(), 1);
        assert!(mailbox.find("from:x%y").await.is_empty());
        assert_eq!(mailbox.find("subject:a-b").await.len(), 1);
        assert_eq!(mailbox.find("subject:\"a b\"").await.len(), 1);
    }

    #[tokio::test]
    async fn test_search_from_finds_names_and_addresses() {
        let mut mailbox = Mailbox::new().await;
        mailbox.add("one", |_| {}).await;
        mailbox
            .add("two", |m| {
                m.from_addr = "carol@example.com".into();
                m.from_name = None;
                m.cc_addrs = AddressList::from(["dave@example.com"]);
            })
            .await;
        assert_eq!(mailbox.find("from:smith").await, ["one"]);
        assert_eq!(mailbox.find("from:\"alice smith\"").await, ["one"]);
        assert_eq!(mailbox.find("from:carol@").await, ["two"]);
        assert_eq!(mailbox.find("to:dave").await, ["two"]);
        assert_eq!(mailbox.find("smith").await, ["one"]);
        assert_eq!(mailbox.find("-from:smith").await, ["two"]);
        assert_eq!(mailbox.find("-from:carol").await, ["one"]);
        assert_eq!(mailbox.find("-to:dave").await, ["one"]);
    }

    #[tokio::test]
    async fn test_search_finds_words_of_languages_without_spaces() {
        let mut mailbox = Mailbox::new().await;
        mailbox.add("明日の会議について", |_| {}).await;
        mailbox
            .add("lunch", |m| m.text_body = Some("今日の会議室".into()))
            .await;
        mailbox.add("empty", |m| m.text_body = None).await;
        assert_eq!(mailbox.find("会議").await.len(), 2);
        assert_eq!(mailbox.find("会議 lunch").await, ["lunch"]);
        assert_eq!(mailbox.find("subject:会議").await, ["明日の会議について"]);
        assert_eq!(mailbox.find("-会議").await, ["empty"]);
        assert!(mailbox.find("\"会議 室\"").await.is_empty());
    }

    #[tokio::test]
    async fn test_search_filters_flags_and_dates() {
        let mut mailbox = Mailbox::new().await;
        mailbox
            .add("old read", |m| {
                m.flags = MessageFlags::from(["\\Seen"]);
                m.internal_date = "2020-05-05T12:00:00Z".parse().unwrap();
            })
            .await;
        mailbox
            .add("new star", |m| m.flags = MessageFlags::from(["\\Flagged"]))
            .await;
        assert_eq!(mailbox.find("is:unread").await, ["new star"]);
        assert_eq!(mailbox.find("is:read").await, ["old read"]);
        assert_eq!(mailbox.find("is:starred").await, ["new star"]);
        assert_eq!(mailbox.find("-is:starred").await, ["old read"]);
        assert_eq!(mailbox.find("before:2021-01-01").await, ["old read"]);
        assert_eq!(mailbox.find("after:7d").await, ["new star"]);
        assert!(mailbox.find("has:attachment").await.is_empty());
        assert_eq!(mailbox.find("-has:attachment").await.len(), 2);
    }

    #[tokio::test]
    async fn test_search_lists_a_message_in_two_folders_once_and_skips_trash() {
        let mut mailbox = Mailbox::new().await;
        let all = test_folder(&mailbox.pool, mailbox.account, "All", FolderRole::All).await;
        let trash = test_folder(&mailbox.pool, mailbox.account, "Bin", FolderRole::Trash).await;
        let same = Some("same@example.com".to_string());
        mailbox
            .add("twice", |m| {
                m.message_id_header = same.clone();
                m.folder_id = all;
            })
            .await;
        mailbox
            .add("twice", |m| m.message_id_header = same.clone())
            .await;
        mailbox.add("deleted", |m| m.folder_id = trash).await;
        for folder in [trash, all] {
            let stale = Some("stale@example.com".to_string());
            mailbox
                .add("stale", |m| {
                    m.message_id_header = stale;
                    m.folder_id = folder;
                })
                .await;
        }

        let hits = search(&mailbox.pool, &Query::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].folder_name, "INBOX");
        assert_eq!(mailbox.find("in:Trash").await, ["deleted", "stale"]);
        assert_eq!(mailbox.find("in:bin").await, ["deleted", "stale"]);
        assert_eq!(mailbox.find("in:anywhere").await.len(), 5);
        assert!(mailbox.find("in:nowhere").await.is_empty());
        assert!(mailbox.find("-in:all").await.is_empty());
        assert_eq!(mailbox.find("-in:bin").await, ["twice"]);
        assert_eq!(mailbox.find("in:anywhere -in:all").await, ["deleted"]);
    }

    #[tokio::test]
    async fn test_search_check_for_a_better_copy_reads_only_the_copies_index() {
        let pool = test_pool().await;
        let mut sql = QueryBuilder::new("EXPLAIN QUERY PLAN SELECT m.id FROM ");
        push_matches(&mut sql, &Query::parse("invoice").unwrap());
        let plan: Vec<(i64, i64, i64, String)> =
            sql.build_query_as().fetch_all(&pool).await.unwrap();
        let index = "SEARCH o USING COVERING INDEX idx_messages_copies";
        assert!(plan.iter().any(|row| row.3.contains(index)), "{plan:#?}");
    }

    #[tokio::test]
    async fn test_search_lists_two_messages_of_one_folder_with_the_same_message_id() {
        let mut mailbox = Mailbox::new().await;
        for subject in ["scan 1", "scan 2"] {
            mailbox
                .add(subject, |m| m.message_id_header = Some("scan@x".into()))
                .await;
        }
        assert_eq!(mailbox.find("").await, ["scan 1", "scan 2"]);
    }

    #[tokio::test]
    async fn test_search_has_attachment_ignores_pictures_in_the_text() {
        let mut mailbox = Mailbox::new().await;
        for (subject, disposition) in [
            ("picture", AttachmentDisposition::Inline),
            ("file", AttachmentDisposition::Attachment),
        ] {
            let file = NewAttachment {
                message_id: mailbox.add(subject, |_| {}).await,
                filename: "f".into(),
                content_type: "image/png".into(),
                content_id: None,
                size_bytes: 1,
                disposition,
                storage_path: "f".into(),
            };
            crate::db::attachments::create(&mailbox.pool, &file)
                .await
                .unwrap();
        }
        assert_eq!(mailbox.find("has:attachment").await, ["file"]);
        assert_eq!(mailbox.find("-has:attachment").await, ["picture"]);
    }

    #[tokio::test]
    async fn test_search_lists_the_same_second_in_arrival_order_and_pages() {
        let mut mailbox = Mailbox::new().await;
        let now = Utc::now();
        for (subject, age) in [("first", 0), ("second", 0), ("old", 5)] {
            let date = now - chrono::Duration::seconds(age);
            mailbox.add(subject, |m| m.internal_date = date).await;
        }
        let query = Query::default();
        let page = |limit, offset| search(&mailbox.pool, &query, limit, offset);
        let uids =
            |hits: Vec<SearchHit>| hits.iter().map(|hit| hit.message.uid).collect::<Vec<_>>();
        assert_eq!(uids(page(10, 0).await.unwrap()), [2, 1, 3]);
        assert_eq!(uids(page(1, 1).await.unwrap()), [1]);
        assert_eq!(uids(page(-1, -1).await.unwrap()), [2]);
    }

    #[tokio::test]
    async fn test_conversations_come_complete_and_are_counted_as_one() {
        let mut mailbox = Mailbox::new().await;
        let (pool, account) = (mailbox.pool.clone(), mailbox.account);
        let thread = crate::db::threads::create(&pool, account, None)
            .await
            .unwrap();
        let archive = test_folder(&pool, account, "Archive", FolderRole::Archive).await;
        let time = |day: &str| format!("2026-01-{day}T00:00:00Z").parse().unwrap();
        for (subject, day, is_in_thread) in [
            ("first", "01", true),
            ("other", "02", false),
            ("newest", "03", false),
            ("answer", "04", true),
        ] {
            let change = |m: &mut NewMessage| {
                m.internal_date = time(day);
                m.thread_id = is_in_thread.then_some(thread);
            };
            mailbox.add(subject, change).await;
        }
        let in_archive = |m: &mut NewMessage| {
            m.folder_id = archive;
            m.thread_id = Some(thread);
        };
        mailbox.add("archived", in_archive).await;

        let list = async |folder, limit, offset| {
            let hits = conversations(&pool, folder, limit, offset).await.unwrap();
            hits.into_iter()
                .filter_map(|hit| hit.message.subject)
                .collect::<Vec<_>>()
        };
        assert_eq!(list(None, 1, 0).await, ["answer", "first"]);
        assert_eq!(list(None, 2, 1).await, ["newest", "other"]);
        assert!(list(None, 2, 3).await.is_empty());
        assert_eq!(list(Some(archive), 9, 0).await, ["archived"]);
        assert!(list(Some(FolderId::new()), 9, 0).await.is_empty());
    }

    #[tokio::test]
    async fn test_conversations_page_reads_only_the_conversation_index() {
        let pool = test_pool().await;
        let explain = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {CONVERSATIONS}"));
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(explain).fetch_all(&pool).await.unwrap();
        let index = "COVERING INDEX idx_messages_folder_conversation";
        assert!(plan.iter().any(|row| row.3.contains(index)), "{plan:#?}");
    }

    #[tokio::test]
    async fn test_search_is_new_finds_senders_without_a_decision() {
        use crate::db::senders;
        use crate::models::SenderState;
        let mut mailbox = Mailbox::new().await;
        for (subject, from, state) in [
            ("a", "new@example.com", SenderState::New),
            ("b", "known@example.com", SenderState::Accepted),
        ] {
            mailbox.add(subject, |m| m.from_addr = from.into()).await;
            senders::note(&mailbox.pool, from, None, state)
                .await
                .unwrap();
        }
        assert_eq!(mailbox.find("is:new").await, ["a"]);
        let all = search(&mailbox.pool, &Query::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(all.iter().filter(|hit| hit.is_new_sender).count(), 1);
    }

    #[tokio::test]
    async fn test_search_is_limited_to_the_accounts_of_the_query() {
        let mut mailbox = Mailbox::new().await;
        mailbox.add("mine", |_| {}).await;
        let other = test_account(&mailbox.pool).await;
        for (accounts, count) in [
            (None, 1),
            (Some(vec![mailbox.account]), 1),
            (Some(vec![other]), 0),
            (Some(vec![]), 0),
        ] {
            let query = Query {
                accounts,
                ..Query::default()
            };
            let hits = search(&mailbox.pool, &query, 10, 0).await.unwrap();
            assert_eq!(hits.len(), count);
        }
    }

    #[tokio::test]
    async fn test_outlines_have_the_hits_of_search_in_its_order() {
        let mut mailbox = Mailbox::new().await;
        let pool = mailbox.pool.clone();
        let all = test_folder(&pool, mailbox.account, "All", FolderRole::All).await;
        let trash = test_folder(&pool, mailbox.account, "Bin", FolderRole::Trash).await;
        let now = Utc::now();
        let same = Some("same@example.com".to_string());
        mailbox
            .add("Invoice for March", |m| {
                m.flags = MessageFlags::from(["\\Seen", "\\Flagged"]);
                m.reply_to = Some("desk@example.com".into());
                m.internal_date = now;
            })
            .await;
        mailbox
            .add("March holidays", |m| {
                m.from_addr = "carol@example.com".into();
                m.cc_addrs = AddressList::from(["dave@example.com", "erin@example.com"]);
                m.bcc_addrs = AddressList::from(["frank@example.com"]);
                m.internal_date = now;
            })
            .await;
        mailbox
            .add("Grüße aus Köln", |m| {
                m.internal_date = "2020-05-05T12:00:00Z".parse().unwrap();
                m.message_id_header = same.clone();
            })
            .await;
        mailbox
            .add("Grüße aus Köln", |m| {
                m.folder_id = all;
                m.message_id_header = same;
            })
            .await;
        mailbox.add("deleted march", |m| m.folder_id = trash).await;
        mailbox.add("", |m| m.subject = None).await;
        let other = test_account(&pool).await;
        let elsewhere = test_folder(&pool, other, "INBOX", FolderRole::Inbox).await;
        let mut theirs = messages::test_message(other, elsewhere, 1);
        theirs.subject = Some("March for them".into());
        messages::create(&pool, &theirs).await.unwrap();

        let texts = [
            "",
            "march",
            "march -invoice",
            "from:carol",
            "to:erin",
            "subject:grüße",
            "in:anywhere",
            "in:bin",
            "-in:bin",
            "in:anywhere -in:all",
            "is:unread",
            "is:starred",
            "has:attachment",
            "-has:attachment",
            "after:7d",
            "before:2021-01-01",
            "zebra",
        ];
        let choices = [
            None,
            Some(vec![mailbox.account]),
            Some(vec![mailbox.account, other]),
            Some(vec![]),
        ];
        for text in texts {
            for accounts in choices.clone() {
                let query = Query {
                    accounts,
                    ..Query::parse(text).unwrap()
                };
                let hits = search(&pool, &query, 100, 0).await.unwrap();
                let expected: Vec<Outline> = hits
                    .into_iter()
                    .map(|hit| Outline {
                        id: hit.message.id,
                        account_id: hit.message.account_id,
                        from_addr: hit.message.from_addr,
                        reply_to: hit.message.reply_to,
                        to_addrs: hit.message.to_addrs,
                        cc_addrs: hit.message.cc_addrs,
                        bcc_addrs: hit.message.bcc_addrs,
                        subject: hit.message.subject,
                    })
                    .collect();
                let found = outlines(&pool, &query, 100).await.unwrap();
                assert_eq!(found, expected, "{text} {:?}", query.accounts);
            }
        }
        let everywhere = Query::parse("in:anywhere").unwrap();
        assert_eq!(outlines(&pool, &everywhere, 100).await.unwrap().len(), 7);
        for limit in [-1, 0, 1] {
            let found = outlines(&pool, &Query::default(), limit).await.unwrap();
            assert_eq!(found.len(), 1);
        }
    }

    #[tokio::test]
    async fn test_hits_come_in_the_order_of_the_ids() {
        let mut mailbox = Mailbox::new().await;
        let pool = mailbox.pool.clone();
        for subject in ["a", "b", "c"] {
            mailbox
                .add(subject, |m| m.from_addr = format!("{subject}@example.com"))
                .await;
        }
        crate::db::senders::note(
            &pool,
            "b@example.com",
            None,
            crate::models::SenderState::New,
        )
        .await
        .unwrap();
        let found = search(&pool, &Query::default(), 10, 0).await.unwrap();
        let file = NewAttachment {
            message_id: found[2].message.id,
            filename: "f".into(),
            content_type: "text/plain".into(),
            content_id: None,
            size_bytes: 1,
            disposition: AttachmentDisposition::Attachment,
            storage_path: "f".into(),
        };
        crate::db::attachments::create(&pool, &file).await.unwrap();
        let found = search(&pool, &Query::default(), 10, 0).await.unwrap();
        assert!(found[1].is_new_sender);
        assert_eq!(found[2].attachment_count, 1);
        let ids: Vec<MessageId> = found.iter().map(|hit| hit.message.id).collect();

        assert!(hits(&pool, &[]).await.unwrap().is_empty());
        assert_eq!(hits(&pool, &ids[1..2]).await.unwrap(), found[1..2]);
        assert_eq!(hits(&pool, &ids).await.unwrap(), found);
        let order = [ids[2], ids[0], ids[1]];
        let expected = [found[2].clone(), found[0].clone(), found[1].clone()];
        assert_eq!(hits(&pool, &order).await.unwrap(), expected);
        let with_gone = [MessageId::new(), ids[0]];
        assert_eq!(hits(&pool, &with_gone).await.unwrap(), found[..1]);
    }

    #[test]
    fn test_parse_refuses_values_that_mean_nothing() {
        for text in [
            "is:big",
            "has:cake",
            "after:soon",
            "before:",
            "after:9é",
            "-spam",
            "-in:anywhere",
        ] {
            let parsed = Query::parse(text);
            if text == "before:" {
                assert_eq!(parsed, Ok(Query::default()));
            } else {
                assert!(parsed.is_err(), "{text}");
            }
        }
    }

    #[test]
    fn test_parse_unclosed_quote_takes_the_rest() {
        assert_eq!(
            Query::parse("\"two words").unwrap(),
            Query::parse("\"two words\"").unwrap()
        );
    }
}
