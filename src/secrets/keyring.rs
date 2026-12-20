//! The keyring of the operating system.

use async_trait::async_trait;
use keyring::{Entry, Error};
use zeroize::Zeroizing;

use super::{Secret, SecretError, SecretStore};
use crate::models::AccountId;

/// A [`SecretStore`] in the keyring. The entries have the name `service` and
/// the id of the account.
#[derive(Debug, Clone)]
pub struct KeyringSecretStore {
    service: String,
}

impl Default for KeyringSecretStore {
    fn default() -> Self {
        Self::new("postblox")
    }
}

impl KeyringSecretStore {
    /// Use entries with the name `service`.
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    /// Work on an entry. The keyring can wait for a person to unlock it, so it
    /// has its own thread.
    async fn with_entry<T: Send + 'static>(
        &self,
        account: AccountId,
        work: impl FnOnce(Entry) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, SecretError> {
        let service = self.service.clone();
        let work = move || work(Entry::new(&service, &account.to_string())?);
        Ok(tokio::task::spawn_blocking(work).await??)
    }
}

#[async_trait]
impl SecretStore for KeyringSecretStore {
    async fn put(&self, account: AccountId, secret: Secret) -> Result<(), SecretError> {
        self.with_entry(account, move |entry| entry.set_password(&secret))
            .await
    }

    async fn get(&self, account: AccountId) -> Result<Option<Secret>, SecretError> {
        self.with_entry(account, |entry| match entry.get_password() {
            Ok(secret) => Ok(Some(Zeroizing::new(secret))),
            Err(Error::NoEntry) => Ok(None),
            Err(error) => Err(error),
        })
        .await
    }

    async fn delete(&self, account: AccountId) -> Result<(), SecretError> {
        self.with_entry(account, |entry| match entry.delete_credential() {
            Err(Error::NoEntry) => Ok(()),
            other => other,
        })
        .await
    }

    fn secret_ref(&self, account: AccountId) -> String {
        format!("keyring:{}:{account}", self.service)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_ref_names_the_service_and_the_account() {
        let id = AccountId::new();
        let store = KeyringSecretStore::new("postblox-test");
        assert_eq!(store.secret_ref(id), format!("keyring:postblox-test:{id}"));
    }

    #[tokio::test]
    #[ignore = "writes to the keyring of the system: cargo test keyring -- --ignored"]
    async fn test_keyring_stores_replaces_and_deletes() {
        let store = KeyringSecretStore::new(format!("postblox-test-{}", uuid::Uuid::new_v4()));
        let id = AccountId::new();
        assert!(store.get(id).await.unwrap().is_none());
        for password in ["v1", "v2"] {
            store.put(id, Secret::new(password.into())).await.unwrap();
            assert_eq!(store.get(id).await.unwrap().unwrap().as_str(), password);
        }
        for _ in 0..2 {
            store.delete(id).await.unwrap();
            assert!(store.get(id).await.unwrap().is_none());
        }
    }
}
