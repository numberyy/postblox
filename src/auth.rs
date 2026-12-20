//! What signs in to IMAP and SMTP.

use std::fmt;

use crate::secrets::Secret;

/// A password or a token. It is erased from memory when it is dropped.
#[derive(Clone)]
pub enum MailCredential {
    /// For `LOGIN` and `PLAIN`.
    Password(Secret),
    /// An access token for `XOAUTH2`.
    OAuth2Bearer(Secret),
}

impl MailCredential {
    /// The password or the token.
    pub fn secret(&self) -> &str {
        match self {
            Self::Password(secret) | Self::OAuth2Bearer(secret) => secret,
        }
    }
}

impl fmt::Debug for MailCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Password(_) => "Password(<redacted>)",
            Self::OAuth2Bearer(_) => "OAuth2Bearer(<redacted>)",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_debug_hides_the_secret() {
        let secret = Secret::new("hunter2".into());
        for credential in [
            MailCredential::Password(secret.clone()),
            MailCredential::OAuth2Bearer(secret),
        ] {
            assert!(!format!("{credential:?}").contains("hunter2"));
        }
    }
}
