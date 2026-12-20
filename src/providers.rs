//! Server settings of common mail providers.

use crate::models::TransportSecurity::{self, Starttls, Tls};

/// Settings of a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    /// Name to show.
    pub name: &'static str,
    /// Domains of its addresses.
    domains: &'static [&'static str],
    /// IMAP host, port and protection.
    pub imap: (&'static str, u16, TransportSecurity),
    /// SMTP host, port and protection.
    pub smtp: (&'static str, u16, TransportSecurity),
    /// Whether it files sent mail by itself.
    pub server_saves_sent: bool,
    /// Which password it wants.
    pub password_hint: &'static str,
}

/// All known providers.
pub const ALL: [Provider; 5] = [
    Provider {
        name: "Gmail",
        domains: &["gmail.com", "googlemail.com"],
        imap: ("imap.gmail.com", 993, Tls),
        smtp: ("smtp.gmail.com", 465, Tls),
        server_saves_sent: true,
        password_hint: "an app password from https://myaccount.google.com/apppasswords",
    },
    Provider {
        name: "Fastmail",
        domains: &[
            "fastmail.com",
            "fastmail.fm",
            "sent.com",
            "messagingengine.com",
        ],
        imap: ("imap.fastmail.com", 993, Tls),
        smtp: ("smtp.fastmail.com", 465, Tls),
        server_saves_sent: false,
        password_hint: "an app password from Settings, Privacy & Security",
    },
    Provider {
        name: "Proton Mail Bridge",
        domains: &["proton.me", "protonmail.com", "protonmail.ch", "pm.me"],
        imap: ("127.0.0.1", 1143, Starttls),
        smtp: ("127.0.0.1", 1025, Starttls),
        server_saves_sent: true,
        password_hint: "the password that the Bridge app shows (the Bridge must run)",
    },
    Provider {
        name: "iCloud",
        domains: &["icloud.com", "me.com", "mac.com"],
        imap: ("imap.mail.me.com", 993, Tls),
        smtp: ("smtp.mail.me.com", 587, Starttls),
        server_saves_sent: false,
        password_hint: "an app-specific password from https://account.apple.com",
    },
    Provider {
        name: "Yahoo",
        domains: &["yahoo.com", "ymail.com", "rocketmail.com"],
        imap: ("imap.mail.yahoo.com", 993, Tls),
        smtp: ("smtp.mail.yahoo.com", 465, Tls),
        server_saves_sent: true,
        password_hint: "an app password from the account security page",
    },
];

/// Domains of Microsoft, which accepts only its own sign-in. postblox does
/// not have it.
const MICROSOFT: [&str; 4] = ["outlook.com", "hotmail.com", "live.com", "msn.com"];

/// What the domain of an address tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guess {
    /// The provider of the domain.
    Known(Provider),
    /// The provider can not be used.
    Unsupported,
    /// The domain says nothing, for example a company domain.
    Unknown,
}

/// Find the provider of an address.
pub fn guess(email: &str) -> Guess {
    let domain = email.rsplit('@').next().unwrap_or_default();
    let is = |known: &&str| known.eq_ignore_ascii_case(domain);
    if MICROSOFT.iter().any(is) {
        return Guess::Unsupported;
    }
    ALL.into_iter()
        .find(|provider| provider.domains.iter().any(is))
        .map_or(Guess::Unknown, Guess::Known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_guess_uses_the_whole_domain() {
        assert_eq!(guess("a@Gmail.com"), Guess::Known(ALL[0]));
        assert_eq!(guess("a@proton.me"), Guess::Known(ALL[2]));
        assert_eq!(guess("a@hotmail.com"), Guess::Unsupported);
        for other in ["a@notgmail.com", "a@gmail.com.example", "gmail", ""] {
            assert_eq!(guess(other), Guess::Unknown, "{other}");
        }
    }

    #[test]
    fn test_plain_connections_are_not_a_preset() {
        for provider in ALL {
            for (_, _, security) in [provider.imap, provider.smtp] {
                assert_ne!(security, TransportSecurity::Plain, "{}", provider.name);
            }
        }
    }
}
