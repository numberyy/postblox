//! Accounts, their credentials, and the screener.

use std::sync::Arc;

use sqlx::SqlitePool;
use tokio::sync::Mutex;

use super::Daemon;
use crate::auth::MailCredential;
use crate::db::{self, accounts::NewAccount};
use crate::ipc::{Caller, ErrorCode, RpcError};
use crate::models::{Account, AccountId, AuthKind, SenderState};
use crate::net::MailServer;
use crate::oauth::google::{
    self, GoogleOAuth, GoogleOAuthConfig, GoogleOAuthError, StoredGoogleOAuth,
};
use crate::ops::Credential;
use crate::secrets::{Secret, SecretStore};
use crate::sync::{Command, CredentialSource, FolderReport, SyncError};

/// Reads credentials and renews Google tokens.
pub(super) struct Credentials {
    pool: SqlitePool,
    secrets: Arc<dyn SecretStore>,
    oauth: Arc<dyn GoogleOAuth>,
    /// Held while a token is renewed, so that it happens once.
    renewal: Mutex<()>,
}

/// A credential that was not stored yet.
enum Unstored {
    Password(Secret),
    Google(StoredGoogleOAuth),
}

impl Unstored {
    fn credential(&self) -> MailCredential {
        match self {
            Self::Password(secret) => MailCredential::Password(secret.clone()),
            Self::Google(stored) => bearer(stored),
        }
    }

    fn auth_kind(&self) -> AuthKind {
        match self {
            Self::Password(_) => AuthKind::Password,
            Self::Google(_) => AuthKind::OAuth2Google,
        }
    }
}

impl Credentials {
    pub(super) fn new(
        pool: SqlitePool,
        secrets: Arc<dyn SecretStore>,
        oauth: Arc<dyn GoogleOAuth>,
    ) -> Self {
        Self {
            pool,
            secrets,
            oauth,
            renewal: Mutex::new(()),
        }
    }

    /// Turn what the person gave into something to sign in with. A Google
    /// code works only once, so this happens only once.
    async fn accept(&self, given: Credential) -> Result<Unstored, RpcError> {
        match given {
            Credential::Password { password } if password.is_empty() => {
                Err(RpcError::bad_args("the password is empty"))
            }
            Credential::Password { password } => Ok(Unstored::Password(Secret::new(password))),
            Credential::Google {
                client_id,
                client_secret,
                redirect_uri,
                code,
            } => {
                let config = GoogleOAuthConfig {
                    client_id,
                    client_secret,
                    redirect_uri,
                };
                let token = self.oauth.exchange_code(&config, &code).await?;
                Ok(Unstored::Google(StoredGoogleOAuth { config, token }))
            }
        }
    }

    async fn store(&self, account: AccountId, credential: &Unstored) -> Result<(), RpcError> {
        match credential {
            Unstored::Password(secret) => self
                .secrets
                .put(account, secret.clone())
                .await
                .map_err(RpcError::internal)?,
            Unstored::Google(stored) => {
                google::store_stored_oauth(&*self.secrets, account, stored).await?;
            }
        }
        let reference = self.secrets.secret_ref(account);
        db::accounts::set_secret_ref(&self.pool, account, &reference).await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl CredentialSource for Credentials {
    async fn credential(&self, account: AccountId) -> Result<MailCredential, SyncError> {
        let account = db::accounts::get(&self.pool, account)
            .await?
            .ok_or(SyncError::UnknownAccount)?;
        let failed = |error: &dyn std::fmt::Display| SyncError::Credential(error.to_string());
        if account.auth_kind == AuthKind::Password {
            let secret = self.secrets.get(account.id).await;
            return secret
                .map_err(|error| failed(&error))?
                .map(MailCredential::Password)
                .ok_or(SyncError::MissingCredentials);
        }

        let _renewal = self.renewal.lock().await;
        let mut stored = google::load_stored_oauth(&*self.secrets, account.id)
            .await
            .map_err(|error| failed(&error))?
            .ok_or(SyncError::MissingCredentials)?;
        if stored.token.needs_refresh(chrono::Utc::now()) {
            let token = self
                .oauth
                .refresh_token(&stored.config, &stored.token)
                .await;
            stored.token = token.map_err(|error| {
                tracing::warn!(account = %account.id, %error, "token renewal failed");
                if needs_sign_in(&error) {
                    SyncError::MissingCredentials
                } else {
                    failed(&error)
                }
            })?;
            google::store_stored_oauth(&*self.secrets, account.id, &stored)
                .await
                .map_err(|error| failed(&error))?;
        }
        Ok(bearer(&stored))
    }
}

fn bearer(stored: &StoredGoogleOAuth) -> MailCredential {
    MailCredential::OAuth2Bearer(Secret::new(stored.token.access_token.clone()))
}

/// Google does not accept the stored sign-in any more.
fn needs_sign_in(error: &GoogleOAuthError) -> bool {
    matches!(
        error,
        GoogleOAuthError::HttpStatus(400 | 401 | 403) | GoogleOAuthError::MissingRefreshToken
    )
}

impl From<GoogleOAuthError> for RpcError {
    fn from(error: GoogleOAuthError) -> Self {
        let code = match &error {
            error if needs_sign_in(error) => ErrorCode::AuthFailed,
            GoogleOAuthError::Http(_) | GoogleOAuthError::HttpStatus(_) => ErrorCode::Offline,
            _ => ErrorCode::Internal,
        };
        Self::new(code, format!("google sign-in: {error}"))
    }
}

impl Daemon {
    /// Sign in to both servers, then store the account. A failure stores
    /// nothing.
    pub(super) async fn add_account(
        &self,
        mut new: NewAccount,
        credential: Credential,
    ) -> Result<Account, RpcError> {
        new.email = one_address(&new.email)?;
        let known = db::accounts::list(&self.pool).await?;
        if known
            .iter()
            .any(|account| account.email.eq_ignore_ascii_case(&new.email))
        {
            return Err(RpcError::conflict(format!("{} already exists", new.email)));
        }
        let credential = self.credentials.accept(credential).await?;
        new.auth_kind = credential.auth_kind();
        let login = new.username.as_deref().unwrap_or(&new.email);
        let server = |host, port, security| {
            MailServer::new(host, port, security, new.tls_fingerprint.clone())
        };
        let imap = server(&new.imap_host, new.imap_port, new.imap_security)?;
        let smtp = server(&new.smtp_host, new.smtp_port, new.smtp_security)?;
        self.check_sign_in(imap, smtp, login, &credential).await?;

        let account = db::accounts::create(&self.pool, &new).await?;
        if let Err(error) = self.credentials.store(account.id, &credential).await {
            db::accounts::delete(&self.pool, account.id).await?;
            return Err(error);
        }
        self.sync.start(account.id).await;
        self.audit(
            &Caller::Owner,
            "account.add",
            Some(account.id.to_string()),
            serde_json::json!({"what": format!("add the account {}", account.email)}),
        )
        .await;
        self.existing_account(account.id).await
    }

    pub(super) async fn set_credential(
        &self,
        id: AccountId,
        credential: Credential,
    ) -> Result<(), RpcError> {
        let account = self.existing_account(id).await?;
        let credential = self.credentials.accept(credential).await?;
        if credential.auth_kind() != account.auth_kind {
            return Err(RpcError::bad_args(
                "the account signs in another way; remove it and add it again",
            ));
        }
        let imap = MailServer::imap(&account)?;
        let smtp = MailServer::smtp(&account)?;
        self.check_sign_in(imap, smtp, account.login_name(), &credential)
            .await?;
        self.credentials.store(id, &credential).await?;
        self.sync.start(id).await;
        Ok(())
    }

    async fn check_sign_in(
        &self,
        imap: MailServer,
        smtp: MailServer,
        login: &str,
        credential: &Unstored,
    ) -> Result<(), RpcError> {
        let credential = credential.credential();
        let at = |server: &MailServer, error: RpcError| {
            RpcError::new(
                error.code,
                format!("{}:{}: {}", server.host, server.port, error.message),
            )
        };
        let receiving = async {
            let opened = self.imap.open(&imap, login, &credential).await;
            let mut session = opened.map_err(|error| at(&imap, SyncError::from(error).into()))?;
            session.logout().await;
            Ok(())
        };
        let sending = async {
            let checked = self.smtp.check(&smtp, login, &credential).await;
            checked.map_err(|error| at(&smtp, error.into()))
        };
        tokio::try_join!(receiving, sending)?;
        Ok(())
    }

    pub(super) async fn remove_account(&self, id: AccountId) -> Result<(), RpcError> {
        let account = self.existing_account(id).await?;
        self.sync.stop(id).await;
        let messages = db::messages::ids_of_account(&self.pool, id).await?;
        db::accounts::delete(&self.pool, id).await?;
        if let Ok(root) = crate::attachments::attachment_root(&self.pool).await {
            crate::attachments::remove_for_messages(&root, &messages).await;
        }
        self.audit(
            &Caller::Owner,
            "account.remove",
            Some(id.to_string()),
            serde_json::json!({"what": format!("remove the account {}", account.email)}),
        )
        .await;
        self.credentials.secrets.delete(id).await.map_err(|error| {
            RpcError::internal(format!(
                "the account is removed, but its password is still stored: {error}"
            ))
        })
    }

    pub(super) async fn existing_account(&self, id: AccountId) -> Result<Account, RpcError> {
        db::accounts::get(&self.pool, id)
            .await?
            .ok_or_else(|| RpcError::not_found("the account does not exist"))
    }

    /// Compare accounts with their servers now. When some accounts fail, the
    /// error names them; the others are up to date.
    pub(super) async fn sync_now(&self, accounts: &[Account]) -> Result<FolderReport, RpcError> {
        let requests = accounts.iter().map(|account| {
            self.sync
                .request(account.id, |reply| Command::Sync { reply })
        });
        let mut total = FolderReport::default();
        let mut failed: Option<RpcError> = None;
        let reports = futures::future::join_all(requests).await;
        for (account, report) in accounts.iter().zip(reports) {
            match report {
                Ok(report) => total += report,
                Err(error) => {
                    let error = RpcError::from(error);
                    let text = format!("{}: {}", account.email, error.message);
                    match &mut failed {
                        Some(first) => first.message.push_str(&format!("; {text}")),
                        None => failed = Some(RpcError::new(error.code, text)),
                    }
                }
            }
        }
        failed.map_or(Ok(total), Err)
    }

    /// Store a decision about a sender. The sync moves the mail of a blocked
    /// sender to spam.
    pub(super) async fn decide_sender(
        self: &Arc<Self>,
        address: &str,
        state: SenderState,
    ) -> Result<(), RpcError> {
        if state == SenderState::New {
            return Err(RpcError::bad_args("accept or block the sender"));
        }
        let address = one_address(address)?;
        db::senders::decide(&self.pool, &address, state).await?;
        let what = match state {
            SenderState::Blocked => format!("block {address}"),
            _ => format!("accept {address}"),
        };
        self.audit(
            &Caller::Owner,
            "sender.decide",
            Some(address),
            serde_json::json!({"what": what}),
        )
        .await;
        if state == SenderState::Blocked {
            let accounts = db::accounts::list(&self.pool).await?;
            let daemon = self.clone();
            self.running.spawn(async move {
                if let Err(error) = daemon.sync_now(&accounts).await {
                    tracing::warn!(
                        message = error.message,
                        "blocked mail moves with the next sync"
                    );
                }
            });
        }
        Ok(())
    }
}

fn one_address(text: &str) -> Result<String, RpcError> {
    super::drafts::addresses(&[text.to_string()])?
        .pop()
        .ok_or_else(|| RpcError::bad_args("the address is empty"))
}
