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

    /// What an error of a login means. A `NO` is a wrong password, unless
    /// the server says that it is only busy (RFC 5530).
    pub(super) fn of_login(self) -> Self {
        match self {
            Self::Refused(message) => {
                let upper = message.to_ascii_uppercase();
                let is_busy = ["UNAVAILABLE", "INUSE", "LIMIT", "TOO MANY"]
                    .iter()
                    .any(|word| upper.contains(word));
                if is_busy {
                    Self::Refused(message)
                } else {
                    Self::Auth(message)
                }
            }
            other => other,
        }
    }
}

impl From<std::io::Error> for ImapError {
    fn from(error: std::io::Error) -> Self {
        Self::Net(NetError::Io(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_of_login_busy_server_is_not_a_wrong_password() {
        let busy = ImapError::Refused("[UNAVAILABLE] try later".into()).of_login();
        assert!(matches!(busy, ImapError::Refused(_)));
        let wrong = ImapError::Refused("[AUTHENTICATIONFAILED] no".into()).of_login();
        assert!(matches!(wrong, ImapError::Auth(_)));
        let lost = ImapError::Protocol("bye".into()).of_login();
        assert!(matches!(lost, ImapError::Protocol(_)));
    }
}
