//! Passwords and tokens of the accounts, in the keyring of the system
//! ([`keyring`](mod@keyring)) or in an encrypted file ([`file`](mod@file)).

pub mod file;
pub mod keyring;

use async_trait::async_trait;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::models::AccountId;

/// A password in memory. The memory is cleared when it is dropped.
pub type Secret = Zeroizing<String>;

/// Why a secret could not be read or stored.
#[derive(Debug, Error)]
pub enum SecretError {
    /// The file could not be read or written.
    #[error("{0}")]
    Io(#[from] std::io::Error),

    /// The file could not be encrypted or decrypted.
    #[error("crypto: {0}")]
    Crypto(String),

    /// The file is not a file of secrets.
    #[error("decode: {0}")]
    Decode(String),

    /// The keyring of the system refused or is not there.
    #[error("keyring: {0}")]
    Keyring(#[from] ::keyring::Error),

    /// The work on the keyring did not end.
    #[error("keyring: {0}")]
    Stopped(#[from] tokio::task::JoinError),
}

/// A place for one secret per account. Calls can come at the same time.
#[async_trait]
pub trait SecretStore: Send + Sync {
    /// Store a secret. It replaces the old one.
    ///
    /// # Errors
    ///
    /// Returns the [`SecretError`] of the place.
    async fn put(&self, account: AccountId, secret: Secret) -> Result<(), SecretError>;

    /// Read a secret. `None` if there is none.
    ///
    /// # Errors
    ///
    /// Returns the [`SecretError`] of the place.
    async fn get(&self, account: AccountId) -> Result<Option<Secret>, SecretError>;

    /// Remove a secret. It is not an error when there is none.
    ///
    /// # Errors
    ///
    /// Returns the [`SecretError`] of the place.
    async fn delete(&self, account: AccountId) -> Result<(), SecretError>;

    /// Names the place of a secret, without the secret.
    fn secret_ref(&self, account: AccountId) -> String;
}
