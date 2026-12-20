//! AES-256-GCM file backend for [`SecretStore`].
//!
//! File format (little-endian byte stream, all fields fixed-width):
//!   [ 1 byte version = 0x01 ]
//!   [ 16 byte Argon2id salt ]
//!   [ 12 byte AES-GCM nonce ]
//!   [ ciphertext || 16-byte AEAD tag ]
//!
//! The text inside is JSON: `{ "<account id>": "<secret>" }`.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::models::AccountId;

use super::{Secret, SecretError, SecretStore};

const VERSION: u8 = 0x01;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

/// Costs of the key that Argon2id makes from the passphrase.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KdfParams {
    mem_kib: u32,
    iterations: u32,
    parallelism: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        // OWASP 2023 minimum for Argon2id: 19 MiB, 2 iters, 1 lane.
        Self {
            mem_kib: 19_456,
            iterations: 2,
            parallelism: 1,
        }
    }
}

impl KdfParams {
    #[cfg(test)]
    pub(crate) fn insecure_for_tests() -> Self {
        Self {
            mem_kib: Params::MIN_M_COST,
            iterations: Params::MIN_T_COST,
            parallelism: 1,
        }
    }

    fn build(&self) -> Result<Argon2<'static>, SecretError> {
        let p = Params::new(
            self.mem_kib,
            self.iterations,
            self.parallelism,
            Some(KEY_LEN),
        )
        .map_err(|e| SecretError::Crypto(format!("argon2 params: {e}")))?;
        Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, p))
    }
}

type Secrets = BTreeMap<AccountId, Secret>;

/// A [`SecretStore`] in one encrypted file.
pub struct FileSecretStore {
    path: PathBuf,
    passphrase: Secret,
    kdf: KdfParams,
    /// Held while the file is read, changed and written again.
    writing: Mutex<()>,
}

impl FileSecretStore {
    /// Use the file at `path`. It is made with the first secret.
    pub fn new(path: impl Into<PathBuf>, passphrase: impl Into<String>) -> Self {
        Self::with_params(path, passphrase, KdfParams::default())
    }

    /// Use other costs for the key. The file does not say which costs it has.
    pub(crate) fn with_params(
        path: impl Into<PathBuf>,
        passphrase: impl Into<String>,
        kdf: KdfParams,
    ) -> Self {
        Self {
            path: path.into(),
            passphrase: Zeroizing::new(passphrase.into()),
            kdf,
            writing: Mutex::new(()),
        }
    }

    async fn read(&self) -> Result<Secrets, SecretError> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) if bytes.is_empty() => Ok(Secrets::new()),
            Ok(bytes) => {
                let (passphrase, kdf) = (self.passphrase.clone(), self.kdf);
                // The key costs a lot of time on purpose.
                tokio::task::spawn_blocking(move || decrypt(&bytes, &passphrase, &kdf)).await?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Secrets::new()),
            Err(error) => Err(error.into()),
        }
    }

    /// Write a second file and put it in the place of the first, so that a
    /// crash can not leave half a file.
    async fn write(&self, secrets: Secrets) -> Result<(), SecretError> {
        crate::paths::create_parent(&self.path)?;
        let (passphrase, kdf) = (self.passphrase.clone(), self.kdf);
        let encrypted = tokio::task::spawn_blocking(move || encrypt(&secrets, &passphrase, &kdf));
        let payload = encrypted.await??;
        let new = tmp_path(&self.path);
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)
            .await?;
        file.write_all(&payload).await?;
        file.sync_all().await?;
        tokio::fs::rename(&new, &self.path).await?;
        Ok(())
    }
}

#[async_trait]
impl SecretStore for FileSecretStore {
    async fn put(&self, account: AccountId, secret: Secret) -> Result<(), SecretError> {
        let _guard = self.writing.lock().await;
        let mut secrets = self.read().await?;
        secrets.insert(account, secret);
        self.write(secrets).await
    }

    async fn get(&self, account: AccountId) -> Result<Option<Secret>, SecretError> {
        Ok(self.read().await?.remove(&account))
    }

    async fn delete(&self, account: AccountId) -> Result<(), SecretError> {
        let _guard = self.writing.lock().await;
        let mut secrets = self.read().await?;
        match secrets.remove(&account) {
            Some(_) => self.write(secrets).await,
            None => Ok(()),
        }
    }

    fn secret_ref(&self, account: AccountId) -> String {
        format!("account:{account}")
    }
}

fn tmp_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(".tmp");
    PathBuf::from(s)
}

fn derive_key(
    passphrase: &str,
    salt: &[u8],
    kdf: &KdfParams,
) -> Result<Zeroizing<[u8; KEY_LEN]>, SecretError> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    kdf.build()?
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|e| SecretError::Crypto(format!("argon2: {e}")))?;
    Ok(key)
}

fn encrypt(secrets: &Secrets, passphrase: &str, kdf: &KdfParams) -> Result<Vec<u8>, SecretError> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::fill(&mut salt);
    rand::fill(&mut nonce_bytes);

    let key = derive_key(passphrase, &salt, kdf)?;
    let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key));
    let plaintext = serde_json::to_vec(secrets)
        .map(Zeroizing::new)
        .map_err(|e| SecretError::Decode(format!("write json: {e}")))?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce_bytes), plaintext.as_slice())
        .map_err(|e| SecretError::Crypto(format!("encrypt: {e}")))?;

    let mut out = Vec::with_capacity(1 + SALT_LEN + NONCE_LEN + ciphertext.len());
    out.push(VERSION);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

fn decrypt(bytes: &[u8], passphrase: &str, kdf: &KdfParams) -> Result<Secrets, SecretError> {
    if bytes.len() < 1 + SALT_LEN + NONCE_LEN + 16 {
        return Err(SecretError::Decode("file too short".into()));
    }
    if bytes[0] != VERSION {
        return Err(SecretError::Decode(format!(
            "unknown version 0x{:02x}",
            bytes[0]
        )));
    }
    let (salt, rest) = bytes[1..].split_at(SALT_LEN);
    let (nonce, ct) = rest
        .split_first_chunk::<NONCE_LEN>()
        .ok_or_else(|| SecretError::Decode("file too short".into()))?;
    let key = derive_key(passphrase, salt, kdf)?;
    let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key));
    let plaintext = cipher
        .decrypt(&Nonce::from(*nonce), ct)
        .map(Zeroizing::new)
        .map_err(|_| SecretError::Crypto("wrong passphrase or damaged file".into()))?;
    serde_json::from_slice(&plaintext)
        .map_err(|e| SecretError::Decode(format!("plaintext json: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store(dir: &TempDir, pass: &str) -> FileSecretStore {
        FileSecretStore::with_params(
            dir.path().join("secrets.bin"),
            pass,
            KdfParams::insecure_for_tests(),
        )
    }

    #[tokio::test]
    async fn test_get_opens_a_file_written_by_the_first_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.bin");
        std::fs::write(&path, include_bytes!("../../tests/fixtures/secrets-v1.bin")).unwrap();
        let store = FileSecretStore::new(&path, "fixture passphrase");
        let account: AccountId = "11111111-2222-4333-8444-555555555555".parse().unwrap();

        let secret = store.get(account).await.unwrap().unwrap();

        assert_eq!(secret.as_str(), "pässwörd-from-v1");
    }

    #[tokio::test]
    async fn missing_file_returns_none_for_get() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "pass");
        let id = AccountId::new();
        assert!(s.get(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn put_then_get_round_trip() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "correct horse battery staple");
        let id = AccountId::new();
        s.put(id, Zeroizing::new("hunter2".into())).await.unwrap();
        let got = s.get(id).await.unwrap().unwrap();
        assert_eq!(got.as_str(), "hunter2");
    }

    #[tokio::test]
    async fn delete_removes_entry_but_leaves_others() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "p");
        let a = AccountId::new();
        let b = AccountId::new();
        s.put(a, Zeroizing::new("aa".into())).await.unwrap();
        s.put(b, Zeroizing::new("bb".into())).await.unwrap();
        s.delete(a).await.unwrap();
        assert!(s.get(a).await.unwrap().is_none());
        assert_eq!(s.get(b).await.unwrap().unwrap().as_str(), "bb");
    }

    #[tokio::test]
    async fn delete_unknown_id_is_no_op() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "p");
        s.delete(AccountId::new()).await.unwrap();
    }

    #[tokio::test]
    async fn wrong_passphrase_fails_to_decrypt() {
        let dir = TempDir::new().unwrap();
        let id = AccountId::new();
        {
            let s = store(&dir, "good");
            s.put(id, Zeroizing::new("secret".into())).await.unwrap();
        }
        let bad = store(&dir, "wrong");
        let err = bad.get(id).await.unwrap_err();
        assert!(matches!(err, SecretError::Crypto(_)));
    }

    #[tokio::test]
    async fn tampered_ciphertext_fails_aead() {
        let dir = TempDir::new().unwrap();
        let id = AccountId::new();
        let path = dir.path().join("secrets.bin");
        let kdf = KdfParams::insecure_for_tests();
        {
            let s = FileSecretStore::with_params(&path, "pass", kdf);
            s.put(id, Zeroizing::new("v".into())).await.unwrap();
        }
        // Flip a single bit in the body.
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();

        let s = FileSecretStore::with_params(&path, "pass", kdf);
        let err = s.get(id).await.unwrap_err();
        assert!(matches!(err, SecretError::Crypto(_)));
    }

    #[tokio::test]
    async fn corrupted_header_returns_decode_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secrets.bin");
        std::fs::write(&path, b"\xff\xff\xff\xff").unwrap();
        let s = FileSecretStore::with_params(&path, "pass", KdfParams::insecure_for_tests());
        let err = s.get(AccountId::new()).await.unwrap_err();
        assert!(matches!(err, SecretError::Decode(_)));
    }

    #[tokio::test]
    async fn put_overwrites_existing_value() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "p");
        let id = AccountId::new();
        s.put(id, Zeroizing::new("v1".into())).await.unwrap();
        s.put(id, Zeroizing::new("v2".into())).await.unwrap();
        assert_eq!(s.get(id).await.unwrap().unwrap().as_str(), "v2");
    }

    #[tokio::test]
    async fn concurrent_puts_all_persist() {
        let dir = TempDir::new().unwrap();
        let s = std::sync::Arc::new(store(&dir, "p"));
        let mut handles = Vec::new();
        let ids: Vec<AccountId> = (0..16).map(|_| AccountId::new()).collect();
        for id in ids.iter().copied() {
            let s2 = s.clone();
            handles.push(tokio::spawn(async move {
                s2.put(id, Zeroizing::new(format!("v-{id}"))).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        for id in ids {
            assert_eq!(
                s.get(id).await.unwrap().unwrap().as_str(),
                format!("v-{id}")
            );
        }
    }

    #[tokio::test]
    async fn parent_dir_is_created_lazily() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a").join("b").join("c").join("secrets.bin");
        let s = FileSecretStore::with_params(&nested, "pass", KdfParams::insecure_for_tests());
        s.put(AccountId::new(), Zeroizing::new("v".into()))
            .await
            .unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = nested.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn nonces_differ_between_writes() {
        // GCM is catastrophic if a nonce is reused with the same key.
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "p");
        let id = AccountId::new();
        s.put(id, Zeroizing::new("v1".into())).await.unwrap();
        let first = std::fs::read(dir.path().join("secrets.bin")).unwrap();
        s.put(id, Zeroizing::new("v1".into())).await.unwrap();
        let second = std::fs::read(dir.path().join("secrets.bin")).unwrap();
        let nonce_range = 1 + SALT_LEN..1 + SALT_LEN + NONCE_LEN;
        assert_ne!(first[nonce_range.clone()], second[nonce_range]);
    }
}
