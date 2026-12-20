//! Settings from `postblox.toml`.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use crate::secrets::Secret;
use crate::tui::theme::ThemeName;

/// The whole file. Every section and every setting is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where passwords are kept.
    pub secrets: SecretsConfig,
    /// Looks of the TUI.
    pub tui: TuiConfig,
    /// How mail goes out.
    pub sending: SendingConfig,
    /// Limits for agents.
    pub agents: AgentsConfig,
}

/// `[secrets]`
#[derive(Debug, Deserialize)]
#[serde(
    tag = "backend",
    rename_all = "snake_case",
    deny_unknown_fields,
    expecting = "`[secrets]` needs backend = \"keyring\" or backend = \"file\""
)]
pub enum SecretsConfig {
    /// The keyring of the operating system.
    Keyring {},
    /// An encrypted file.
    File {
        /// Protects the file.
        passphrase: Passphrase,
        /// Place of the file, or `None` for `secrets.bin` beside the
        /// database.
        path: Option<PathBuf>,
    },
}

impl Default for SecretsConfig {
    fn default() -> Self {
        Self::Keyring {}
    }
}

/// A passphrase that is not empty and that logs do not show.
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub struct Passphrase(pub Secret);

impl TryFrom<String> for Passphrase {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.is_empty() {
            return Err("the passphrase is empty");
        }
        Ok(Self(Secret::new(text)))
    }
}

impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// `[tui]`
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TuiConfig {
    /// Colors at the start.
    pub theme: ThemeName,
}

/// Longest [`SendingConfig::undo_seconds`]. An agent waits for the end of its
/// send, and its client gives up after about a minute.
const MAX_UNDO_SECONDS: u8 = 30;

/// `[sending]`
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SendingConfig {
    /// Seconds in which the person can stop a message. With 0, it goes out at
    /// once.
    #[serde(deserialize_with = "undo_seconds")]
    pub undo_seconds: u8,
}

impl Default for SendingConfig {
    fn default() -> Self {
        Self { undo_seconds: 10 }
    }
}

fn undo_seconds<'de, D: serde::Deserializer<'de>>(value: D) -> Result<u8, D::Error> {
    let seconds = u8::deserialize(value)?;
    if seconds > MAX_UNDO_SECONDS {
        let text = format!("undo_seconds can be 0 to {MAX_UNDO_SECONDS}");
        return Err(serde::de::Error::custom(text));
    }
    Ok(seconds)
}

/// `[agents]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentsConfig {
    /// Messages that all agents together can send in 24 hours without an
    /// approval, when a rule allows it.
    pub sends_per_day: u32,
    /// Hide subject and text of a new sender until the person accepts them.
    pub screen_new_senders: bool,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            sends_per_day: 20,
            screen_new_senders: false,
        }
    }
}

/// Why the settings can not be used.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The file can not be read.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// What failed.
        source: std::io::Error,
    },
    /// The file has a wrong or unknown setting.
    #[error("{}: {source}", path.display())]
    Toml {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        source: toml::de::Error,
    },
}

/// Read the settings. Without a file, all settings have their default.
///
/// # Errors
///
/// Returns [`ConfigError`] when the file can not be read or has a wrong or
/// unknown setting.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.into(),
                source,
            })
        }
    };
    toml::from_str(&text).map_err(|source| ConfigError::Toml {
        path: path.into(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("postblox.toml");
        std::fs::write(&path, text).unwrap();
        load(&path)
    }

    #[test]
    fn test_load_without_file_or_content_uses_defaults() {
        let missing = load(Path::new("/nonexistent/postblox.toml")).unwrap();
        for config in [missing, read("").unwrap(), read("[tui]\n[agents]").unwrap()] {
            assert!(matches!(config.secrets, SecretsConfig::Keyring {}));
            assert_eq!(config.tui.theme, ThemeName::Dark);
            assert_eq!(config.agents.sends_per_day, 20);
            assert!(!config.agents.screen_new_senders);
            assert_eq!(config.sending.undo_seconds, 10);
        }
    }

    #[test]
    fn test_load_reads_every_setting() {
        let config = read(
            "[secrets]\nbackend = \"file\"\npassphrase = \"hunter2\"\npath = \"/s\"\n\
             [tui]\ntheme = \"hc\"\n[sending]\nundo_seconds = 30\n\
             [agents]\nsends_per_day = 0\nscreen_new_senders = true\n",
        )
        .unwrap();
        assert!(!format!("{config:?}").contains("hunter2"));
        let SecretsConfig::File { passphrase, path } = config.secrets else {
            panic!("expected the file backend");
        };
        assert_eq!(passphrase.0.as_str(), "hunter2");
        assert_eq!(path.unwrap(), Path::new("/s"));
        assert_eq!(config.tui.theme, ThemeName::HighContrast);
        assert_eq!(config.sending.undo_seconds, 30);
        assert_eq!(config.agents.sends_per_day, 0);
        assert!(config.agents.screen_new_senders);
    }

    #[test]
    fn test_load_refuses_wrong_settings() {
        for text in [
            "x",
            "[unknown]",
            "[tui]\ntheme = \"wat\"",
            "[tui]\nextra = 1",
            "[agents]\nsends_per_day = -1",
            "[sending]\nundo_seconds = 31",
            "[secrets]\npassphrase = \"x\"",
            "[secrets]\nbackend = \"file\"",
            "[secrets]\nbackend = \"file\"\npassphrase = \"\"",
            "[secrets]\nbackend = \"keyring\"\npath = \"/s\"",
        ] {
            assert!(read(text).is_err(), "{text}");
        }
        assert!(load(Path::new("/")).is_err());
    }

    #[test]
    fn test_example_file_is_valid_with_every_setting_on() {
        let example = include_str!("../postblox.toml.example");
        read(example).unwrap();
        let settings: Vec<&str> = example
            .lines()
            .filter_map(|line| line.strip_prefix("#: "))
            .collect();
        let config = read(&settings.join("\n")).unwrap();
        assert!(matches!(config.secrets, SecretsConfig::File { .. }));
    }
}
