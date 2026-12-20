//! [`ImapSession`] over a real connection.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use base64::engine::general_purpose::{GeneralPurpose, NO_PAD, STANDARD};
use base64::{alphabet, Engine};
use chrono::{DateTime, Utc};
use imap_proto::rfc4315::UidSetMember;
use imap_proto::{
    AttributeValue, Capability, MailboxDatum, NameAttribute, Outcome, Response, ResponseCode,
};
use zeroize::Zeroizing;

use super::wire::Connection;
use super::{
    roles, FetchedMessage, FolderInfo, FolderState, IdleOutcome, ImapConnector, ImapError,
    ImapSession, ListedMessage, NewUids,
};
use crate::auth::MailCredential;
use crate::models::{MessageFlags, TransportSecurity};
use crate::net::{self, MailServer};
use crate::oauth::google::xoauth2_sasl_string;

/// How often to look at the folder when the server can not push changes.
const POLL_WITHOUT_IDLE: Duration = Duration::from_secs(60);

/// Opens connections to real mail servers.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveConnector;

#[async_trait::async_trait]
impl ImapConnector for LiveConnector {
    async fn open(
        &self,
        server: &MailServer,
        username: &str,
        credential: &MailCredential,
    ) -> Result<Box<dyn ImapSession>, ImapError> {
        server.check_security()?;
        let tcp: Box<dyn net::ByteStream> = Box::new(net::connect_tcp(server).await?);
        let connection = match server.security {
            TransportSecurity::Starttls => {
                let mut plain = Connection::new(tcp);
                plain.greet(net::STARTTLS).await?;
                plain.run(net::STARTTLS, "STARTTLS", |_| false).await?;
                Connection::new(net::start_tls(server, plain.into_stream()?).await?)
            }
            TransportSecurity::Tls | TransportSecurity::Plain => {
                let stream = match server.security {
                    TransportSecurity::Tls => net::start_tls(server, tcp).await?,
                    _ => tcp,
                };
                let mut connection = Connection::new(stream);
                connection.greet("greeting").await?;
                connection
            }
        };
        let session = LiveSession::sign_in(connection, username, credential).await?;
        Ok(Box::new(session))
    }
}

/// A `NO` to a login is a wrong password, unless the server says that it is
/// only busy (RFC 5530).
fn login_error(error: ImapError) -> ImapError {
    match error {
        ImapError::Refused(message) => {
            let upper = message.to_ascii_uppercase();
            let is_busy = ["UNAVAILABLE", "INUSE", "LIMIT", "TOO MANY"]
                .iter()
                .any(|word| upper.contains(word));
            if is_busy {
                ImapError::Refused(message)
            } else {
                ImapError::Auth(message)
            }
        }
        other => other,
    }
}

struct LiveSession {
    connection: Connection,
    can_idle: bool,
    can_move: bool,
    has_uidplus: bool,
    has_condstore: bool,
    has_special_use: bool,
    /// The selected folder can not be changed.
    is_read_only: bool,
    /// Names of the folders in the encoding of the server, if it differs.
    names: HashMap<String, String>,
}

impl LiveSession {
    async fn sign_in(
        mut connection: Connection,
        username: &str,
        credential: &MailCredential,
    ) -> Result<Self, ImapError> {
        let login = match credential {
            MailCredential::Password(password) => {
                let command = format!("LOGIN {} {}", quote(username)?, quote(password)?);
                let command = Zeroizing::new(command);
                connection.run("login", &command, |_| false).await
            }
            MailCredential::OAuth2Bearer(token) => {
                let token = Zeroizing::new(xoauth2_sasl_string(username, token));
                let token = Zeroizing::new(STANDARD.encode(token.as_bytes()));
                match connection.start("login", "AUTHENTICATE XOAUTH2").await {
                    Ok(tag) => connection.finish("login", &tag, token.as_bytes()).await,
                    Err(error) => Err(error),
                }
            }
        };
        login.map_err(login_error)?;

        let mut capabilities: Vec<String> = Vec::new();
        connection
            .run("capability", "CAPABILITY", |answer| {
                let Response::Capabilities(list) = answer else {
                    return false;
                };
                capabilities.extend(list.iter().filter_map(|capability| match capability {
                    Capability::Atom(name) => Some(name.to_ascii_uppercase()),
                    _ => None,
                }));
                true
            })
            .await?;
        let has = |wanted: &str| capabilities.iter().any(|name| name == wanted);
        Ok(Self {
            can_idle: has("IDLE"),
            can_move: has("MOVE"),
            has_uidplus: has("UIDPLUS"),
            has_condstore: has("CONDSTORE") || has("QRESYNC"),
            has_special_use: has("SPECIAL-USE") && has("LIST-EXTENDED"),
            connection,
            is_read_only: false,
            names: HashMap::new(),
        })
    }

    fn quoted_folder(&self, folder: &str) -> Result<String, ImapError> {
        quote(self.names.get(folder).map_or(folder, String::as_str))
    }

    /// Run a command that moves or copies, and return the new UIDs if the
    /// server sends them.
    async fn relocate(
        &mut self,
        what: &'static str,
        command: &str,
    ) -> Result<Option<NewUids>, ImapError> {
        let mut moved = None;
        self.connection
            .run(what, command, |answer| {
                let new = outcome(answer).and_then(new_uids);
                let is_known = new.is_some();
                moved = new.or(moved.take());
                is_known
            })
            .await?;
        Ok(moved)
    }
}

#[async_trait::async_trait]
impl ImapSession for LiveSession {
    async fn folders(&mut self) -> Result<Vec<FolderInfo>, ImapError> {
        let command = match self.has_special_use {
            true => "LIST \"\" \"*\" RETURN (SPECIAL-USE)",
            false => "LIST \"\" \"*\"",
        };
        self.names.clear();
        let mut found: Vec<roles::Named> = Vec::new();
        let names = &mut self.names;
        self.connection
            .run("list", command, |answer| {
                let Response::MailboxData(MailboxDatum::List(list)) = answer else {
                    return false;
                };
                let is_taken = |name: &String| found.iter().any(|folder| folder.name == *name);
                let name = decode_name(&list.name)
                    .filter(|name| !is_taken(name))
                    .unwrap_or_else(|| list.name.to_string());
                if is_taken(&name) {
                    tracing::warn!(%name, "the server lists this folder two times");
                    return true;
                }
                if name != list.name {
                    names.insert(name.clone(), list.name.to_string());
                }
                found.push(roles::Named {
                    name,
                    delimiter: list.delimiter.as_deref().unwrap_or_default().to_string(),
                    declared: roles::declared(&list.name_attributes),
                    selectable: !list.name_attributes.iter().any(is_unselectable),
                });
                true
            })
            .await?;
        Ok(roles::assign(found))
    }

    async fn select(&mut self, folder: &str) -> Result<FolderState, ImapError> {
        let options = if self.has_condstore {
            " (CONDSTORE)"
        } else {
            ""
        };
        let command = format!("SELECT {}{options}", self.quoted_folder(folder)?);
        self.connection.is_changed = false;
        let mut uid_validity = None;
        let mut is_read_only = false;
        let mut state = FolderState::default();
        self.connection
            .run("select", &command, |answer| {
                if let Response::MailboxData(MailboxDatum::Exists(count)) = answer {
                    state.exists = *count;
                }
                match outcome(answer).and_then(|outcome| outcome.code.as_ref()) {
                    Some(ResponseCode::UidValidity(number)) => uid_validity = Some(*number),
                    Some(ResponseCode::UidNext(uid)) => state.uid_next = Some(*uid),
                    Some(ResponseCode::HighestModSeq(number)) => {
                        state.highest_modseq = Some(*number);
                    }
                    Some(ResponseCode::ReadOnly) => is_read_only = true,
                    _ => {}
                }
                true
            })
            .await?;
        self.is_read_only = is_read_only;
        state.highest_modseq = state.highest_modseq.filter(|_| self.has_condstore);
        state.uid_validity = uid_validity.ok_or_else(|| {
            ImapError::Unsupported(format!("the server has no UIDs for the folder '{folder}'"))
        })?;
        Ok(state)
    }

    async fn list(&mut self, changed_since: Option<u64>) -> Result<Vec<ListedMessage>, ImapError> {
        let mut command = "UID FETCH 1:* (UID FLAGS RFC822.SIZE)".to_string();
        if let Some(modseq) = changed_since {
            command.push_str(&format!(" (CHANGEDSINCE {modseq})"));
        }
        let mut listed = Vec::new();
        self.connection
            .run("list messages", &command, |answer| {
                let message = Fetched::of(answer).and_then(|fetched| {
                    Some(ListedMessage {
                        uid: fetched.uid?,
                        flags: fetched.flags?,
                        size: fetched.size,
                    })
                });
                let is_listed = message.is_some();
                listed.extend(message);
                is_listed
            })
            .await?;
        Ok(listed)
    }

    async fn uids(&mut self) -> Result<Vec<u32>, ImapError> {
        let mut uids = Vec::new();
        self.connection
            .run("search", "UID SEARCH ALL", |answer| match answer {
                Response::MailboxData(MailboxDatum::Search(found)) => {
                    uids.extend(found);
                    true
                }
                _ => false,
            })
            .await?;
        Ok(uids)
    }

    async fn fetch(&mut self, uids: &[u32]) -> Result<Vec<FetchedMessage>, ImapError> {
        let command = format!(
            "UID FETCH {} (UID FLAGS INTERNALDATE BODY.PEEK[])",
            uid_set(uids)
        );
        let mut messages = Vec::new();
        self.connection
            .run("download", &command, |answer| {
                let message = Fetched::of(answer).and_then(|fetched| {
                    Some(FetchedMessage {
                        uid: fetched.uid?,
                        raw: fetched.body?.to_vec(),
                        flags: fetched.flags.unwrap_or_default(),
                        internal_date: fetched.date,
                    })
                });
                let is_message = message.is_some();
                messages.extend(message);
                is_message
            })
            .await?;
        Ok(messages)
    }

    async fn store_flags(
        &mut self,
        uids: &[u32],
        add: &[String],
        remove: &[String],
    ) -> Result<(), ImapError> {
        for (sign, flags) in [('+', add), ('-', remove)] {
            if !flags.is_empty() {
                let command = format!(
                    "UID STORE {} {sign}FLAGS ({})",
                    uid_set(uids),
                    flag_list(flags)?
                );
                self.connection
                    .run("store flags", &command, |_| false)
                    .await?;
            }
        }
        Ok(())
    }

    async fn move_to(&mut self, uids: &[u32], folder: &str) -> Result<Option<NewUids>, ImapError> {
        let set = uid_set(uids);
        let folder = self.quoted_folder(folder)?;
        if self.can_move {
            return self
                .relocate("move", &format!("UID MOVE {set} {folder}"))
                .await;
        }
        if !self.has_uidplus {
            return Err(no_single_expunge());
        }
        // The copy would work, and each new attempt would make one more.
        if self.is_read_only {
            return Err(ImapError::Refused("the folder is read-only".into()));
        }
        let moved = self
            .relocate("copy", &format!("UID COPY {set} {folder}"))
            .await?;
        self.expunge(uids).await?;
        Ok(moved)
    }

    async fn expunge(&mut self, uids: &[u32]) -> Result<(), ImapError> {
        if !self.has_uidplus {
            return Err(no_single_expunge());
        }
        let set = uid_set(uids);
        let mark = format!("UID STORE {set} +FLAGS (\\Deleted)");
        self.connection.run("store flags", &mark, |_| false).await?;
        self.connection
            .run("expunge", &format!("UID EXPUNGE {set}"), |_| false)
            .await
    }

    async fn append(&mut self, folder: &str, message: &[u8]) -> Result<(), ImapError> {
        let folder = self.quoted_folder(folder)?;
        let command = format!("APPEND {folder} (\\Seen) {{{}}}", message.len());
        let tag = self.connection.start("append", &command).await?;
        self.connection.finish("append", &tag, message).await
    }

    async fn idle(
        &mut self,
        timeout: Duration,
        mut wake: Pin<&mut (dyn Future<Output = ()> + Send)>,
    ) -> Result<IdleOutcome, ImapError> {
        // Servers do not always tell during IDLE what changed just before it.
        // Dovecot then waits 30 seconds.
        self.connection.run("noop", "NOOP", |_| false).await?;
        if self.connection.is_changed {
            return Ok(IdleOutcome::Changed);
        }
        if !self.can_idle {
            return Ok(tokio::select! {
                _ = &mut wake => IdleOutcome::Woken,
                _ = tokio::time::sleep(timeout.min(POLL_WITHOUT_IDLE)) => IdleOutcome::Timeout,
            });
        }

        let tag = self.connection.start("idle", "IDLE").await?;
        let outcome = tokio::select! {
            changed = self.connection.change(&tag) => {
                changed?;
                IdleOutcome::Changed
            }
            _ = &mut wake => IdleOutcome::Woken,
            _ = tokio::time::sleep(timeout) => IdleOutcome::Timeout,
        };
        self.connection.finish("idle", &tag, b"DONE").await?;
        Ok(match self.connection.is_changed {
            true => IdleOutcome::Changed,
            false => outcome,
        })
    }

    async fn logout(&mut self) {
        let goodbye = self.connection.run("logout", "LOGOUT", |_| false);
        // The connection closes in all cases, so the answer does not matter.
        let _ = tokio::time::timeout(Duration::from_secs(2), goodbye).await;
    }
}

fn no_single_expunge() -> ImapError {
    ImapError::Unsupported(
        "this server can only delete all marked messages at once (no MOVE, no UIDPLUS)".into(),
    )
}

fn is_unselectable(attribute: &NameAttribute<'_>) -> bool {
    match attribute {
        NameAttribute::NoSelect => true,
        NameAttribute::Extension(name) => name.eq_ignore_ascii_case("\\NonExistent"),
        _ => false,
    }
}

/// Decode the folder names of IMAP, a kind of UTF-7 (RFC 3501, 5.1.3). Returns
/// `None` for a name that is written in another way.
fn decode_name(name: &str) -> Option<String> {
    const BASE64: GeneralPurpose = GeneralPurpose::new(&alphabet::IMAP_MUTF7, NO_PAD);
    let mut parts = name.split('&');
    let mut decoded = parts.next()?.to_string();
    for part in parts {
        let (encoded, text) = part.split_once('-')?;
        if encoded.is_empty() {
            decoded.push('&');
        } else {
            let bytes = BASE64.decode(encoded).ok()?;
            let (pairs, rest) = bytes.as_chunks::<2>();
            let units: Vec<u16> = pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect();
            decoded.push_str(
                &String::from_utf16(&units)
                    .ok()
                    .filter(|_| rest.is_empty())?,
            );
        }
        decoded.push_str(text);
    }
    (!decoded.chars().any(char::is_control)).then_some(decoded)
}

/// The text and code of an answer that has them.
fn outcome<'a>(answer: &'a Response<'a>) -> Option<&'a Outcome<'a>> {
    match answer {
        Response::Data { outcome, .. } | Response::Done { outcome, .. } => Some(outcome),
        _ => None,
    }
}

/// The parts of a `FETCH` answer that are used here.
#[derive(Default)]
struct Fetched<'a> {
    uid: Option<u32>,
    flags: Option<MessageFlags>,
    size: Option<u32>,
    date: Option<DateTime<Utc>>,
    body: Option<&'a [u8]>,
}

impl<'a> Fetched<'a> {
    fn of(answer: &'a Response<'a>) -> Option<Self> {
        let Response::Fetch(_, attributes) = answer else {
            return None;
        };
        let mut fetched = Self::default();
        for attribute in attributes {
            match attribute {
                AttributeValue::Uid(uid) => fetched.uid = Some(*uid),
                AttributeValue::Flags(flags) => fetched.flags = Some(message_flags(flags)),
                AttributeValue::Rfc822Size(size) => fetched.size = Some(*size),
                AttributeValue::InternalDate(date) => fetched.date = internal_date(date),
                AttributeValue::BodySection {
                    section: None,
                    data,
                    ..
                } => fetched.body = data.as_deref(),
                _ => {}
            }
        }
        Some(fetched)
    }
}

fn internal_date(text: &str) -> Option<DateTime<Utc>> {
    let date = DateTime::parse_from_str(text, "%d-%b-%Y %H:%M:%S %z").ok()?;
    Some(date.to_utc())
}

/// Flags in one spelling, because servers can write `\SEEN`. `\Recent` belongs
/// to one connection, not to the message.
fn message_flags(flags: &[Cow<'_, str>]) -> MessageFlags {
    const SYSTEM: [&str; 5] = ["\\Seen", "\\Answered", "\\Flagged", "\\Deleted", "\\Draft"];
    let flags: Vec<String> = flags
        .iter()
        .filter(|flag| !flag.eq_ignore_ascii_case("\\Recent"))
        .map(|flag| {
            let system = SYSTEM.iter().find(|name| name.eq_ignore_ascii_case(flag));
            system.map_or_else(|| flag.to_string(), ToString::to_string)
        })
        .collect();
    MessageFlags::from(flags)
}

fn new_uids(outcome: &Outcome<'_>) -> Option<NewUids> {
    let Some(ResponseCode::CopyUid(uid_validity, from, to)) = &outcome.code else {
        return None;
    };
    let flat = |members: &[UidSetMember]| -> Vec<u32> {
        members
            .iter()
            .flat_map(|member| match member {
                UidSetMember::Uid(uid) => *uid..=*uid,
                UidSetMember::UidRange(range) => range.clone(),
            })
            .take(MAX_COPIED_UIDS)
            .collect()
    };
    Some(NewUids {
        uid_validity: *uid_validity,
        uids: flat(from).into_iter().zip(flat(to)).collect(),
    })
}

/// A range like `1:4294967295` from a broken server must not fill the memory.
const MAX_COPIED_UIDS: usize = 100_000;

/// Write UIDs as an IMAP set, with ranges where they are consecutive.
fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for uid in sorted {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == uid => *end = uid,
            _ => ranges.push((uid, uid)),
        }
    }
    ranges
        .iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}:{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn quote(text: &str) -> Result<String, ImapError> {
    if text.chars().any(char::is_control) {
        return Err(ImapError::InvalidRequest(
            "names and passwords can not contain control characters".into(),
        ));
    }
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn flag_list(flags: &[String]) -> Result<String, ImapError> {
    for flag in flags {
        let name = flag.strip_prefix('\\').unwrap_or(flag);
        let is_valid = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'$' | b'_' | b'-' | b'.'));
        if !is_valid {
            return Err(ImapError::InvalidRequest(format!("invalid flag '{flag}'")));
        }
    }
    Ok(flags.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::FolderRole;

    #[test]
    fn test_uid_set_joins_consecutive_uids() {
        assert_eq!(uid_set(&[5]), "5");
        assert_eq!(uid_set(&[9, 3, 1, 2, 3, 10]), "1:3,9:10");
        assert_eq!(uid_set(&[]), "");
        assert_eq!(uid_set(&[u32::MAX, u32::MAX - 1]), "4294967294:4294967295");
    }

    #[test]
    fn test_quote_escapes_and_refuses_control_characters() {
        assert_eq!(quote(r#"a "b" \c"#).unwrap(), r#""a \"b\" \\c""#);
        assert!(quote("a\r\nb LOGOUT").is_err());
    }

    #[test]
    fn test_flag_list_refuses_command_injection() {
        let good = ["\\Seen".to_string(), "$Label1".to_string()];
        assert_eq!(flag_list(&good).unwrap(), "\\Seen $Label1");
        for bad in ["", "\\", "a b", "x) EXPUNGE", "é", "a\r\n"] {
            assert!(flag_list(&[bad.to_string()]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_new_uids_expands_ranges_in_order() {
        let outcome = |code| Outcome {
            code: Some(code),
            information: None,
        };
        let copied = outcome(ResponseCode::CopyUid(
            7,
            vec![UidSetMember::Uid(4), UidSetMember::UidRange(7..=8)],
            vec![UidSetMember::UidRange(20..=22)],
        ));
        let expected = NewUids {
            uid_validity: 7,
            uids: HashMap::from([(4, 20), (7, 21), (8, 22)]),
        };
        assert_eq!(new_uids(&copied), Some(expected));
        assert_eq!(new_uids(&outcome(ResponseCode::ReadOnly)), None);
    }

    #[test]
    fn test_decode_name_reads_only_the_encoding_of_imap() {
        for (name, expected) in [
            ("INBOX", Some("INBOX")),
            ("", Some("")),
            ("Entw&APw-rfe", Some("Entwürfe")),
            ("R&-D", Some("R&D")),
            ("&ZeVnLIqe-/&2D3eAA-", Some("日本語/😀")),
            ("Größe", Some("Größe")),
            ("Tom & Jerry", None),
            ("a&AAo-b", None),
            ("&AP-", None),
            ("&2D0-", None),
            ("&", None),
        ] {
            assert_eq!(decode_name(name).as_deref(), expected, "{name}");
        }
    }

    #[test]
    fn test_message_flags_have_one_spelling() {
        let flags = ["\\SEEN", "\\recent", "$Label1"].map(Cow::Borrowed);
        assert_eq!(message_flags(&flags).to_vec(), ["\\Seen", "$Label1"]);
    }

    #[test]
    fn test_internal_date_reads_a_day_with_one_digit() {
        let date = internal_date(" 1-Feb-2026 10:00:00 +0100").unwrap();
        assert_eq!(date.to_rfc3339(), "2026-02-01T09:00:00+00:00");
        assert_eq!(internal_date("yesterday"), None);
    }

    #[test]
    fn test_login_error_busy_server_is_not_a_wrong_password() {
        let busy = login_error(ImapError::Refused("[UNAVAILABLE] try later".into()));
        assert!(matches!(busy, ImapError::Refused(_)));
        let wrong = login_error(ImapError::Refused("[AUTHENTICATIONFAILED] no".into()));
        assert!(matches!(wrong, ImapError::Auth(_)));
    }

    /// Answers each command with the next text, after it checks the start of
    /// the command. `{tag}` stands for the name of the command.
    async fn session(exchange: &'static [(&'static str, &'static str)]) -> LiveSession {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (connection, mut server) = crate::imap::wire::pair();
        tokio::spawn(async move {
            let login = [("LOGIN \"me\" \"pass\"", "{tag} OK in\r\n")];
            let mut tag = String::new();
            for (command, answer) in login.iter().chain(exchange) {
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                let sent = match line.split_once(' ') {
                    Some((name, sent)) if line.starts_with('A') => {
                        tag = name.to_string();
                        sent
                    }
                    _ => &line,
                };
                assert!(sent.starts_with(command), "{line:?} instead of {command:?}");
                let answer = answer.replace("{tag}", &tag);
                server.write_all(answer.as_bytes()).await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        let password = MailCredential::Password("pass".to_string().into());
        LiveSession::sign_in(connection, "me", &password)
            .await
            .unwrap()
    }

    const ALL: (&str, &str) = (
        "CAPABILITY",
        "* CAPABILITY IMAP4rev1 IDLE UIDPLUS CONDSTORE\r\n{tag} OK\r\n",
    );
    const SELECTED: (&str, &str) = (
        "SELECT \"INBOX\" (CONDSTORE)",
        "* 2 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 9] ok\r\n\
         * OK [HIGHESTMODSEQ 5] ok\r\n{tag} OK [READ-ONLY] done\r\n",
    );

    fn never() -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }

    #[tokio::test]
    async fn test_refused_commands_are_errors_and_not_empty_answers() {
        let mut session = session(&[
            ALL,
            ("LIST", "{tag} NO later\r\n"),
            ("UID FETCH 1:*", "{tag} NO later\r\n"),
            ("UID SEARCH", "{tag} NO later\r\n"),
            ("UID FETCH 1", "{tag} NO later\r\n"),
            ("SELECT", "* 4 EXISTS\r\n{tag} OK done\r\n"),
        ])
        .await;
        assert!(session.folders().await.is_err());
        assert!(session.list(None).await.is_err());
        assert!(session.uids().await.is_err());
        assert!(session.fetch(&[1]).await.is_err());
        let no_uids = session.select("INBOX").await.unwrap_err();
        assert!(matches!(no_uids, ImapError::Unsupported(_)), "{no_uids}");
    }

    #[tokio::test]
    async fn test_idle_after_a_pass_waits_for_a_change() {
        let mut session = session(&[
            ALL,
            SELECTED,
            (
                "UID FETCH 1:* (UID FLAGS RFC822.SIZE) (CHANGEDSINCE 3)",
                "* 1 FETCH (UID 4 FLAGS (\\SEEN) RFC822.SIZE 10 MODSEQ (4))\r\n{tag} OK\r\n",
            ),
            ("UID SEARCH ALL", "* SEARCH 4 8\r\n{tag} OK\r\n"),
            (
                "UID FETCH 8 ",
                "* 2 FETCH (UID 8 FLAGS () INTERNALDATE \"01-Feb-2026 10:00:00 +0000\" \
                 BODY[] {4}\r\na\r\nb)\r\n{tag} OK\r\n",
            ),
            ("NOOP", "{tag} OK\r\n"),
            ("IDLE", "+ idling\r\n"),
            ("DONE", "{tag} OK\r\n"),
            ("NOOP", "{tag} OK\r\n"),
            ("IDLE", "+ idling\r\n* OK still here\r\n* 3 EXISTS\r\n"),
            ("DONE", "{tag} OK\r\n"),
            ("NOOP", "* 1 EXPUNGE\r\n{tag} OK\r\n"),
        ])
        .await;
        let state = session.select("INBOX").await.unwrap();
        let expected = FolderState {
            uid_validity: 7,
            uid_next: Some(9),
            exists: 2,
            highest_modseq: Some(5),
        };
        assert_eq!(state, expected);
        let listed = session.list(Some(3)).await.unwrap();
        assert_eq!((listed[0].uid, listed[0].size), (4, Some(10)));
        assert_eq!(listed[0].flags.to_vec(), ["\\Seen"]);
        assert_eq!(session.uids().await.unwrap(), [4, 8]);
        let message = session.fetch(&[8]).await.unwrap().remove(0);
        assert_eq!((message.uid, message.raw.as_slice()), (8, &b"a\r\nb"[..]));

        let short = Duration::from_millis(20);
        let long = Duration::from_secs(60);
        let quiet = session.idle(short, never().as_mut()).await.unwrap();
        assert_eq!(quiet, IdleOutcome::Timeout);
        let pushed = session.idle(long, never().as_mut()).await.unwrap();
        assert_eq!(pushed, IdleOutcome::Changed);
        session.connection.is_changed = false;
        let noticed = session.idle(long, never().as_mut()).await.unwrap();
        assert_eq!(noticed, IdleOutcome::Changed);
    }

    #[tokio::test]
    async fn test_folder_names_go_back_in_the_encoding_of_the_server() {
        let mut session = session(&[
            ALL,
            (
                "LIST \"\" \"*\"",
                "* LIST () \"/\" INBOX\r\n* LIST (\\Drafts) \"/\" \"Entw&APw-rfe\"\r\n\
                 * LIST () \"/\" \"Entwürfe\"\r\n* LIST (\\Noselect) \"/\" \"a & b\"\r\n{tag} OK\r\n",
            ),
            ("APPEND \"Entw&APw-rfe\" (\\Seen) {2}", "* 1 EXISTS\r\n+ go\r\n"),
            ("hi", "{tag} OK\r\n"),
            ("SELECT \"a & b\"", "{tag} NO no such folder\r\n"),
        ])
        .await;
        let folders = session.folders().await.unwrap();
        let names: Vec<_> = folders
            .iter()
            .map(|folder| (folder.name.as_str(), folder.role, folder.selectable))
            .collect();
        assert_eq!(
            names,
            [
                ("INBOX", FolderRole::Inbox, true),
                ("Entwürfe", FolderRole::Drafts, true),
                ("a & b", FolderRole::Custom, false),
            ]
        );
        session.append("Entwürfe", b"hi").await.unwrap();
        let refused = session.select("a & b").await;
        assert!(matches!(refused, Err(ImapError::Refused(_))));
    }

    #[tokio::test]
    async fn test_move_without_the_move_command_never_leaves_a_second_copy() {
        let mut session = session(&[ALL, SELECTED]).await;
        session.select("INBOX").await.unwrap();
        let refused = session.move_to(&[4], "Archive").await.unwrap_err();
        assert!(matches!(refused, ImapError::Refused(_)), "{refused}");

        let mut session = self::session(&[
            ALL,
            (
                "UID COPY 4 \"Archive\"",
                "{tag} OK [COPYUID 3 4 11] done\r\n",
            ),
            ("UID STORE 4 +FLAGS (\\Deleted)", "{tag} OK\r\n"),
            ("UID EXPUNGE 4", "* 1 EXPUNGE\r\n{tag} OK\r\n"),
        ])
        .await;
        let moved = session.move_to(&[4], "Archive").await.unwrap().unwrap();
        assert_eq!((moved.uid_validity, moved.uids[&4]), (3, 11));
    }

    #[tokio::test]
    async fn test_sign_in_with_a_token_gets_the_reason_of_a_refusal() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (connection, mut server) = crate::imap::wire::pair();
        let token = MailCredential::OAuth2Bearer("ya29.token".to_string().into());
        let (result, ()) = tokio::join!(
            LiveSession::sign_in(connection, "user@example.com", &token),
            async {
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                server.write_all(b"+ \r\n").await.unwrap();
                server.read_line(&mut line).await.unwrap();
                server
                    .write_all(b"+ eyJzdGF0dXMiOiI0MDAifQ==\r\n")
                    .await
                    .unwrap();
                server.read_line(&mut line).await.unwrap();
                server
                    .write_all(b"A1 NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                    .await
                    .unwrap();
                let sasl =
                    STANDARD.encode("user=user@example.com\x01auth=Bearer ya29.token\x01\x01");
                assert_eq!(line, format!("A1 AUTHENTICATE XOAUTH2\r\n{sasl}\r\n\r\n"));
            }
        );
        let Err(ImapError::Auth(text)) = result.map(|_| ()) else {
            panic!("a refused token is an error of the sign-in");
        };
        assert_eq!(text, "[AUTHENTICATIONFAILED] Invalid credentials");
    }
}
