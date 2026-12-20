//! IMAP client: one authenticated connection to one account.
//!
//! [`ImapConnector`] opens a connection, [`ImapSession`] is the open
//! connection. Sync owns exactly one session per account and sends every
//! read and write through it, so nothing here needs a lock. Both are
//! traits, so tests can use a mail server that lives in memory.

mod error;
#[cfg(any(test, feature = "demo"))]
#[doc(hidden)]
pub mod fake;
mod live;
mod roles;
mod wire;

pub use error::ImapError;
pub use live::LiveConnector;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::auth::MailCredential;
use crate::models::{FolderRole, MessageFlags};
use crate::net::MailServer;

/// Opens authenticated connections.
#[async_trait::async_trait]
pub trait ImapConnector: Send + Sync {
    /// Connect to `server` and log in.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError::Auth`] when the server rejects the credential
    /// and [`ImapError::Net`] when the connection fails.
    async fn open(
        &self,
        server: &MailServer,
        username: &str,
        credential: &MailCredential,
    ) -> Result<Box<dyn ImapSession>, ImapError>;
}

/// An open connection. UIDs are always UIDs of the selected folder.
///
/// Every method returns [`ImapError::Net`] when the connection is lost or
/// silent, and [`ImapError::Refused`] when the server answers `NO`.
#[async_trait::async_trait]
#[allow(clippy::missing_errors_doc)]
pub trait ImapSession: Send {
    /// List the folders with their roles. The other methods take the names
    /// that this one returns.
    async fn folders(&mut self) -> Result<Vec<FolderInfo>, ImapError>;

    /// Select a folder.
    async fn select(&mut self, folder: &str) -> Result<FolderState, ImapError>;

    /// List the messages of the folder without their content. With
    /// `changed_since`, list only new messages and messages whose flags
    /// changed after that modification number.
    async fn list(&mut self, changed_since: Option<u64>) -> Result<Vec<ListedMessage>, ImapError>;

    /// List all UIDs of the folder.
    async fn uids(&mut self) -> Result<Vec<u32>, ImapError>;

    /// Download messages without marking them as read. A message that the
    /// server does not deliver is absent from the result.
    async fn fetch(&mut self, uids: &[u32]) -> Result<Vec<FetchedMessage>, ImapError>;

    /// Add and remove flags.
    async fn store_flags(
        &mut self,
        uids: &[u32],
        add: &[String],
        remove: &[String],
    ) -> Result<(), ImapError>;

    /// Move messages to another folder. Returns the new UIDs, if the server
    /// reports them.
    async fn move_to(&mut self, uids: &[u32], folder: &str) -> Result<Option<NewUids>, ImapError>;

    /// Delete messages without a way back.
    async fn expunge(&mut self, uids: &[u32]) -> Result<(), ImapError>;

    /// Store a message in `folder` as read.
    async fn append(&mut self, folder: &str, message: &[u8]) -> Result<(), ImapError>;

    /// Wait until the selected folder changes, `timeout` passes, or `wake`
    /// completes.
    async fn idle(
        &mut self,
        timeout: Duration,
        wake: Pin<&mut (dyn Future<Output = ()> + Send)>,
    ) -> Result<IdleOutcome, ImapError>;

    /// Say goodbye. The connection is closed in all cases.
    async fn logout(&mut self);
}

/// A folder on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderInfo {
    /// Folder name for people.
    pub name: String,
    /// Hierarchy delimiter.
    pub delimiter: String,
    /// What the folder is for.
    pub role: FolderRole,
    /// Whether the folder can hold messages.
    pub selectable: bool,
}

/// What the server reports when a folder is selected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderState {
    /// Changes when the server gave new UIDs to all messages.
    pub uid_validity: u32,
    /// UID that the next new message gets.
    pub uid_next: Option<u32>,
    /// Number of messages.
    pub exists: u32,
    /// Changes when a flag changes. `None` without `CONDSTORE`.
    pub highest_modseq: Option<u64>,
}

/// One line of [`ImapSession::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedMessage {
    /// UID of the message.
    pub uid: u32,
    /// Flags of the message.
    pub flags: MessageFlags,
    /// Size in bytes, if the server tells it.
    pub size: Option<u32>,
}

/// A downloaded message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedMessage {
    /// UID of the message.
    pub uid: u32,
    /// Flags of the message.
    pub flags: MessageFlags,
    /// When the server received the message.
    pub internal_date: Option<DateTime<Utc>>,
    /// The message as it was sent.
    pub raw: Vec<u8>,
}

/// The UIDs that moved messages have in their new folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUids {
    /// [`FolderState::uid_validity`] of the new folder.
    pub uid_validity: u32,
    /// New UID for each old UID.
    pub uids: HashMap<u32, u32>,
}

/// Why [`ImapSession::idle`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleOutcome {
    /// The folder changed.
    Changed,
    /// The time passed.
    Timeout,
    /// `wake` completed.
    Woken,
}
