//! Errors for the IMAP transport.

use thiserror::Error;

use crate::net::NetError;

/// Error returned by IMAP transport operations.
#[derive(Debug, Error)]
pub enum ImapError {
    /// The connection could not be opened, was lost, or stopped moving.
    #[error(transparent)]
    Net(#[from] NetError),

    /// The server answered something that is not valid here.
    #[error("imap protocol: {0}")]
    Protocol(String),

    /// The server rejected the user name or the password.
    #[error("the server did not accept the user name or the password: {0}")]
    Auth(String),

    /// The server understood the command and answered `NO`.
    #[error("the server refused: {0}")]
    Refused(String),

    /// The server does not have a needed capability.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// The caller passed a value that IMAP can not carry.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

impl ImapError {
    /// Whether the connection is still in step with the server after this
    /// error. Anything else needs a new connection.
    pub fn keeps_connection(&self) -> bool {
        matches!(
            self,
            Self::Refused(_) | Self::Unsupported(_) | Self::InvalidRequest(_)
        )
    }
}

impl From<std::io::Error> for ImapError {
    fn from(error: std::io::Error) -> Self {
        Self::Net(NetError::Io(error))
    }
}
