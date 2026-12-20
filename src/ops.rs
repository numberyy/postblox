//! What a client can ask of the daemon.
//!
//! The TUI, the command line and the MCP bridge build an [`Op`]; the daemon
//! reads the same type. A wrong name or argument is a compile error, not a
//! failure at run time.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::accounts::NewAccount;
use crate::db::folders::FolderCounts;
use crate::db::rules::NewRule;
use crate::mail::{unsubscribe::Unsubscribe, Prefill, ReplyKind};
use crate::models::{
    AccountId, Action, ApprovalState, Attachment, AttachmentId, Draft, DraftAttachment, DraftId,
    Folder, FolderId, Message, MessageId, SenderState, ThreadId,
};

/// A request. The comment of each variant names its answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", deny_unknown_fields)]
pub enum Op {
    /// Say who is calling. The first request of every connection.
    /// Answer: [`Welcome`].
    #[serde(rename = "session.open")]
    SessionOpen {
        /// What the caller may do.
        role: Role,
        /// Name of the client, such as `claude-code`.
        name: String,
        /// Version of the client.
        version: String,
    },

    /// List accounts. Answer: [`Account`](crate::models::Account) list.
    #[serde(rename = "account.list")]
    AccountList {},
    /// Sign in and store an account. Answer: the account.
    #[serde(rename = "account.add")]
    AccountAdd {
        /// Address and servers.
        account: Box<NewAccount>,
        /// Password or Google code.
        credential: Credential,
    },
    /// Replace the credential of an account. Answer: nothing.
    #[serde(rename = "account.set_credential")]
    AccountSetCredential {
        /// The account.
        account_id: AccountId,
        /// The new credential.
        credential: Credential,
    },
    /// Delete an account with its local copy. Answer: nothing.
    #[serde(rename = "account.remove")]
    AccountRemove {
        /// The account.
        account_id: AccountId,
    },
    /// Compare with the mail server now. Answer:
    /// [`FolderReport`](crate::sync::FolderReport).
    #[serde(rename = "account.sync")]
    AccountSync {
        /// Id or address, or `None` for all accounts.
        #[serde(default)]
        account: Option<String>,
    },

    /// List the folders of all accounts. Answer: [`FolderView`] list.
    #[serde(rename = "folder.list")]
    FolderList {},
    /// List the newest conversations of a folder with all their messages in
    /// it. Answer: [`SearchHit`](crate::db::search::SearchHit) list.
    #[serde(rename = "conversation.list")]
    ConversationList {
        /// The folder, or `None` for the inboxes of all accounts.
        #[serde(default)]
        folder_id: Option<FolderId>,
        /// Most conversations to return.
        limit: i64,
        /// Conversations to skip.
        #[serde(default)]
        offset: i64,
    },
    /// Search. Answer: [`SearchHit`](crate::db::search::SearchHit) list.
    #[serde(rename = "message.search")]
    MessageSearch {
        /// Query as a person writes it; empty for everything.
        query: String,
        /// Most rows to return.
        limit: i64,
        /// Rows to skip.
        #[serde(default)]
        offset: i64,
    },
    /// Read one message. Answer: [`MessageView`].
    #[serde(rename = "message.get")]
    MessageGet {
        /// The message.
        id: MessageId,
    },
    /// Read a conversation, oldest message first. Answer: [`MessageView`]
    /// list.
    #[serde(rename = "thread.get")]
    ThreadGet {
        /// The conversation.
        id: ThreadId,
    },
    /// Prepare a reply or a forward. Answer: [`Prepared`].
    #[serde(rename = "message.prepare")]
    MessagePrepare {
        /// The original message.
        id: MessageId,
        /// Reply or forward.
        kind: ReplyKind,
    },
    /// List the links of a message. Answer:
    /// [`Link`](crate::mail::links::Link) list.
    #[serde(rename = "message.links")]
    MessageLinks {
        /// The message.
        id: MessageId,
    },
    /// Find out how to leave the mailing list of a message. Answer:
    /// [`Preview::Unsubscribe`].
    #[serde(rename = "message.list")]
    MessageList {
        /// The message.
        id: MessageId,
    },
    /// Look at an attachment. Answer: [`AttachmentView`].
    #[serde(rename = "attachment.get")]
    AttachmentGet {
        /// The attachment.
        id: AttachmentId,
    },
    /// Copy an attachment to a new file. Answer: nothing.
    #[serde(rename = "attachment.export")]
    AttachmentExport {
        /// The attachment.
        id: AttachmentId,
        /// Absolute path of the new file.
        destination: std::path::PathBuf,
    },

    /// Copy all attachments of a message to a directory, under names that are
    /// free there. Answer: the list of paths.
    #[serde(rename = "attachment.export_all")]
    AttachmentExportAll {
        /// The message.
        message_id: MessageId,
        /// Absolute path of a directory.
        directory: std::path::PathBuf,
    },

    /// List the addresses in a state of the screener. Answer:
    /// [`Sender`](crate::db::senders::Sender) list.
    #[serde(rename = "sender.list")]
    SenderList {
        /// The state.
        state: SenderState,
    },
    /// Accept or block an address. Answer: nothing.
    #[serde(rename = "sender.decide")]
    SenderDecide {
        /// The address.
        address: String,
        /// The decision.
        state: SenderState,
    },

    /// List requests of agents. Answer:
    /// [`Approval`](crate::models::Approval) list.
    #[serde(rename = "approval.list")]
    ApprovalList {
        /// Only this state.
        #[serde(default)]
        state: Option<ApprovalState>,
    },
    /// Approve or deny a request. An approved change runs in the
    /// background. Answer: the approval.
    #[serde(rename = "approval.decide")]
    ApprovalDecide {
        /// The request.
        id: Uuid,
        /// The decision.
        approve: bool,
    },
    /// List the rules for agents. Answer: [`Rule`](crate::models::Rule) list.
    #[serde(rename = "rule.list")]
    RuleList {},
    /// Add a rule for agents. Answer: the rule.
    #[serde(rename = "rule.create")]
    RuleCreate {
        /// The rule.
        rule: NewRule,
    },
    /// Delete a rule. Answer: nothing.
    #[serde(rename = "rule.delete")]
    RuleDelete {
        /// The rule.
        id: Uuid,
    },
    /// List who changed what, newest first. Answer:
    /// [`AuditEntry`](crate::models::AuditEntry) list.
    #[serde(rename = "audit.list")]
    AuditList {
        /// Most rows to return.
        limit: i64,
    },

    /// Start a draft. Answer: [`DraftView`].
    #[serde(rename = "draft.create")]
    DraftCreate {
        /// Id or address of the sending account. Not needed for a reply or
        /// when there is only one account.
        #[serde(default)]
        account: Option<String>,
        /// The message to answer or forward.
        #[serde(default)]
        reply: Option<ReplySource>,
        /// Content. A reply fills in what is missing.
        content: DraftPatch,
    },
    /// Change a draft. Answer: [`DraftView`].
    #[serde(rename = "draft.update")]
    DraftUpdate {
        /// The draft.
        id: DraftId,
        /// The fields to change.
        content: DraftPatch,
    },
    /// Delete a draft. Answer: nothing.
    #[serde(rename = "draft.delete")]
    DraftDelete {
        /// The draft.
        id: DraftId,
    },
    /// List drafts. Answer: [`DraftView`] list, without the texts.
    #[serde(rename = "draft.list")]
    DraftList {
        /// Id or address, or `None` for all accounts.
        #[serde(default)]
        account: Option<String>,
    },
    /// Read a draft. Answer: [`DraftView`].
    #[serde(rename = "draft.get")]
    DraftGet {
        /// The draft.
        id: DraftId,
    },

    /// Change mail on the server, or send a draft. Answer: what was done,
    /// or that a person must approve it first.
    #[serde(rename = "message.change")]
    Change(Change),

    /// Stop a message that did not go out yet. It is a draft again. Answer:
    /// nothing.
    #[serde(rename = "send.stop")]
    SendStop {
        /// The draft of the message.
        draft_id: DraftId,
    },

    /// List accounts and folders for an agent.
    #[serde(rename = "mail.accounts")]
    MailAccounts {},
    /// Search for an agent: compact rows.
    #[serde(rename = "mail.search")]
    MailSearch {
        /// Query as a person writes it; empty for the newest mail.
        #[serde(default)]
        query: String,
        /// Id or address of one account.
        #[serde(default)]
        account: Option<String>,
        /// Most rows to return.
        limit: i64,
        /// Rows to skip.
        #[serde(default)]
        offset: i64,
    },
    /// Read messages for an agent.
    #[serde(rename = "mail.read")]
    MailRead {
        /// The messages.
        ids: Vec<MessageId>,
        /// Also read the other messages of their conversations.
        #[serde(default)]
        thread: bool,
        /// Characters of the text to skip.
        #[serde(default)]
        offset: usize,
        /// Most characters of text for each message.
        limit: usize,
        /// Also give the links whose address the text does not show.
        #[serde(default)]
        links: bool,
    },
    /// Read how a request ended. Waits until it ends or the time passes.
    #[serde(rename = "approval.get")]
    ApprovalGet {
        /// The request.
        id: Uuid,
        /// Longest wait in seconds.
        #[serde(default)]
        wait_seconds: u64,
    },
    /// Run a read-only SQL query.
    #[serde(rename = "sql.query")]
    SqlQuery {
        /// One `SELECT` statement.
        sql: String,
        /// Most rows to return.
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Describe the tables.
    #[serde(rename = "sql.schema")]
    SqlSchema {},
}

/// What a connection may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The person at the keyboard.
    Owner,
    /// A program. The rules for agents apply.
    Agent,
}

/// Answer to [`Op::SessionOpen`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// Version of the daemon.
    pub version: String,
}

/// Something to sign in with.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Credential {
    /// Password or app password.
    Password {
        /// The password.
        password: String,
    },
    /// The code that Google gave after the sign-in in a browser.
    Google {
        /// OAuth client id.
        client_id: String,
        /// OAuth client secret.
        client_secret: String,
        /// Redirect address of the sign-in.
        redirect_uri: String,
        /// One-time code.
        code: String,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Password { .. } => "Password(<redacted>)",
            Self::Google { .. } => "Google(<redacted>)",
        })
    }
}

/// A change that the rules for agents apply to. A request that waits for a
/// person keeps it as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// Set or clear flags.
    Mark {
        /// The messages.
        ids: Vec<MessageId>,
        /// Mark as read or unread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read: Option<bool>,
        /// Add or remove the star.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        starred: Option<bool>,
    },
    /// Move to the archive.
    Archive {
        /// The messages.
        ids: Vec<MessageId>,
    },
    /// Move to a folder.
    Move {
        /// The messages.
        ids: Vec<MessageId>,
        /// Id, name or role of the folder.
        folder: String,
    },
    /// Move to the trash.
    Trash {
        /// The messages.
        ids: Vec<MessageId>,
    },
    /// Delete without a way back. Only for the owner.
    Purge {
        /// The messages.
        ids: Vec<MessageId>,
    },
    /// Leave the mailing list that sent a message.
    Unsubscribe {
        /// The message.
        id: MessageId,
    },
    /// Send a draft.
    Send {
        /// The draft.
        draft_id: DraftId,
        /// Send again although the result of the last attempt is unknown.
        /// Only for the owner.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resend: bool,
        /// Last change of the draft that the caller saw. A draft that changed
        /// later is not sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<DateTime<Utc>>,
    },
}

/// The message that a draft answers or forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplySource {
    /// The message.
    pub message_id: MessageId,
    /// Reply or forward.
    pub kind: ReplyKind,
    /// Put the original text below the new text, and for a forward also the
    /// files.
    #[serde(default)]
    pub include_original: bool,
}

/// Fields of a draft to set. A missing field keeps its value.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DraftPatch {
    /// `To` addresses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<Vec<String>>,
    /// `Cc` addresses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc: Option<Vec<String>>,
    /// `Bcc` addresses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bcc: Option<Vec<String>>,
    /// Subject line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Text of the message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The complete list of files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<AttachmentSource>>,
}

/// A file for a draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentSource {
    /// A file on this computer, as an absolute path.
    Path(std::path::PathBuf),
    /// A file that the draft already has, or a file of a received message.
    Id(Uuid),
}

/// A folder with its number of messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderView {
    /// The folder.
    #[serde(flatten)]
    pub folder: Folder,
    /// Number of messages.
    #[serde(flatten)]
    pub counts: FolderCounts,
}

/// A message with its files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageView {
    /// The message.
    #[serde(flatten)]
    pub message: Message,
    /// Whether the text is longer than what is here.
    pub is_cut: bool,
    /// Attached files.
    pub attachments: Vec<Attachment>,
    /// Number of links, for [`Op::MessageLinks`].
    pub link_count: usize,
    /// Whether the sender waits in the screener.
    pub is_new_sender: bool,
    /// As in [`Sender::warning`](crate::db::senders::Sender::warning).
    pub sender_warning: Option<String>,
}

/// First content of a reply or forward.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prepared {
    /// Recipients, subject and quoted text.
    #[serde(flatten)]
    pub prefill: Prefill,
    /// Files of the original message, for a forward.
    pub attachments: Vec<Attachment>,
}

/// An attachment with its text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachmentView {
    /// The attachment. Its file is on this computer.
    #[serde(flatten)]
    pub attachment: Attachment,
    /// First part of the content, if it is text.
    pub text: Option<String>,
    /// Whether the file is longer than `text`.
    pub is_cut: bool,
}

/// A draft with its files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftView {
    /// The draft.
    #[serde(flatten)]
    pub draft: Draft,
    /// Attached files.
    pub attachments: Vec<DraftAttachment>,
    /// What the person may want to check before sending.
    pub warnings: Vec<String>,
}

/// What an agent asks for, as the person sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Preview {
    /// A message to send.
    Send {
        /// Address of the sender.
        from: String,
        /// `To` addresses.
        to: Vec<String>,
        /// `Cc` addresses.
        cc: Vec<String>,
        /// `Bcc` addresses.
        bcc: Vec<String>,
        /// Subject line.
        subject: String,
        /// First part of the text.
        text: String,
        /// Web addresses in the whole text.
        links: Vec<String>,
        /// Names and sizes of the files.
        attachments: Vec<(String, i64)>,
        /// What the person may want to check.
        warnings: Vec<String>,
    },
    /// A change of messages.
    Messages {
        /// What happens, such as `move to Trash`.
        what: String,
        /// The kind of action that a rule can allow.
        action: Action,
        /// Sender and subject of each message.
        messages: Vec<(String, String)>,
    },
    /// The end of a mailing list.
    Unsubscribe {
        /// Address of the list.
        from: String,
        /// Subject of the message.
        subject: String,
        /// What happens.
        way: Unsubscribe,
        /// What the person may want to check.
        warnings: Vec<String>,
    },
}

impl Preview {
    /// The change in one line.
    pub fn title(&self) -> String {
        match self {
            Self::Send { to, subject, .. } => send_title(to, subject),
            Self::Messages { what, messages, .. } => match messages.as_slice() {
                [(_, subject)] => format!("{what}: {}", subject_or_none(subject)),
                messages => format!("{what}: {} messages", messages.len()),
            },
            Self::Unsubscribe { from, .. } => format!("unsubscribe from {from}"),
        }
    }
}

/// A send in one line.
pub(crate) fn send_title(to: &[String], subject: &str) -> String {
    format!("send to {}: {}", to.join(", "), subject_or_none(subject))
}

fn subject_or_none(subject: &str) -> &str {
    match subject {
        "" => "(no subject)",
        subject => subject,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn read(op: &str, args: Value) -> Result<Op, serde_json::Error> {
        serde_json::from_value(json!({"op": op, "args": args}))
    }

    #[test]
    fn test_op_round_trips_through_json() {
        let id = MessageId::new();
        for op in [
            Op::AccountList {},
            Op::Change(Change::Mark {
                ids: vec![id],
                read: Some(true),
                starred: None,
            }),
            Op::DraftCreate {
                account: None,
                reply: Some(ReplySource {
                    message_id: id,
                    kind: ReplyKind::ReplyAll,
                    include_original: true,
                }),
                content: DraftPatch {
                    attachments: Some(vec![AttachmentSource::Path("/a".into())]),
                    ..DraftPatch::default()
                },
            },
        ] {
            let json = serde_json::to_value(&op).unwrap();
            let back: Op = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(serde_json::to_value(&back).unwrap(), json);
        }
    }

    #[test]
    fn test_op_refuses_unknown_names_and_arguments() {
        assert!(read("account.list", json!({})).is_ok());
        for (op, args) in [
            ("nope", json!({})),
            ("account.list", json!({"x": 1})),
            ("message.get", json!({})),
            ("message.change", json!({"kind": "mark", "ids": [], "x": 1})),
            ("message.change", json!({"kind": "explode"})),
            ("draft.create", json!({"content": {"html": "x"}})),
        ] {
            assert!(read(op, args.clone()).is_err(), "{op} {args}");
        }
    }

    #[test]
    fn test_credential_debug_hides_the_secret() {
        let credential = Credential::Password {
            password: "hunter2".into(),
        };
        assert!(!format!("{credential:?}").contains("hunter2"));
    }
}
