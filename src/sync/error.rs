//! Errors of the sync layer.

use thiserror::Error;

use crate::imap::ImapError;

/// Error returned by sync and by commands that change mail on the server.
#[derive(Debug, Error)]
pub enum SyncError {
    /// IMAP failure.
    #[error(transparent)]
    Imap(#[from] ImapError),

    /// Local database failure.
    #[error("db: {0}")]
    Db(#[from] crate::db::DbError),

    /// An attachment could not be stored.
    #[error("attachment: {0}")]
    Attachment(#[from] crate::attachments::AttachmentError),

    /// No account has this id.
    #[error("unknown account")]
    UnknownAccount,

    /// The message, or the place to move it to, is gone.
    #[error("{0}")]
    NotFound(String),

    /// No password or token is stored for the account.
    #[error("no password is stored for this account")]
    MissingCredentials,

    /// The stored credential could not be read or renewed.
    #[error("credential: {0}")]
    Credential(String),

    /// The server gave new numbers to the messages of a folder.
    #[error("the server rebuilt folder '{0}'; try again after the next sync")]
    FolderRebuilt(String),

    /// The account has no connection to send the command through.
    #[error("the account is not connected: {0}")]
    NotConnected(String),

    /// A panic while this account was synced.
    #[error(transparent)]
    Defect(#[from] crate::guard::Defect),

    /// Too many commands wait for this account.
    #[error("too many changes wait for the mail server; nothing was changed")]
    Busy,

    /// The server did not answer in time. The command can still run.
    #[error("the mail server did not answer in time; the change may still happen")]
    TimedOut,
}

impl SyncError {
    /// Whether a person must act (new password, new sign-in) before another
    /// attempt can succeed. Only this code says that the password is wrong.
    /// Other refusals can end by themselves, for example when a local bridge
    /// was not ready yet.
    pub fn needs_sign_in(&self) -> bool {
        match self {
            Self::Imap(ImapError::Auth(text)) => {
                text.to_ascii_uppercase().contains("[AUTHENTICATIONFAILED]")
            }
            Self::MissingCredentials => true,
            _ => false,
        }
    }

    pub(super) fn keeps_connection(&self) -> bool {
        match self {
            Self::Imap(error) => error.keeps_connection(),
            _ => true,
        }
    }
}

impl From<sqlx::Error> for SyncError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error.into())
    }
}
