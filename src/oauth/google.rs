//! Sign-in at Google for Gmail, and the tokens that come from it.

use std::fmt;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

use crate::models::AccountId;
use crate::secrets::{SecretError, SecretStore};

const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// Permission for IMAP and SMTP.
const SCOPE: &str = "https://mail.google.com/";

const REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(10);

/// A token is renewed this long before it ends.
const RENEW_BEFORE: Duration = Duration::seconds(60);

/// Longest life of an access token that is believed. Google gives one hour;
/// a much larger number would not fit into a date.
const MAX_LIFE_SECONDS: i64 = 24 * 60 * 60;

/// The application that the person made at Google.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleOAuthConfig {
    /// Public id.
    pub client_id: String,
    /// Secret.
    pub client_secret: String,
    /// Address that the browser opens after the sign-in.
    pub redirect_uri: String,
}

impl fmt::Debug for GoogleOAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleOAuthConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

impl Drop for GoogleOAuthConfig {
    fn drop(&mut self) {
        self.client_secret.zeroize();
    }
}

/// The tokens for one account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleOAuthToken {
    /// Signs in to IMAP and SMTP for about an hour.
    pub access_token: String,
    /// Gets the next access token.
    pub refresh_token: String,
    /// End of the access token.
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for GoogleOAuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleOAuthToken")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl Drop for GoogleOAuthToken {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

impl GoogleOAuthToken {
    /// Whether the access token ended or ends soon.
    pub fn needs_refresh(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now + RENEW_BEFORE
    }
}

/// What the secret store keeps for a Google account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredGoogleOAuth {
    /// The application.
    #[serde(flatten)]
    pub config: GoogleOAuthConfig,
    /// The newest tokens.
    pub token: GoogleOAuthToken,
}

/// Why a sign-in or a renewal failed.
#[derive(Debug, Error)]
pub enum GoogleOAuthError {
    /// Google gave no token for the time after the first hour.
    #[error("google did not send a refresh token")]
    MissingRefreshToken,

    /// Google refused, for example because the person withdrew the access.
    #[error("google answered with status {0}")]
    HttpStatus(u16),

    /// Google was not reachable, or its answer was not readable.
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),

    /// The secret store failed.
    #[error("secret store: {0}")]
    Secret(#[from] SecretError),

    /// The stored text is not what [`store_stored_oauth`] writes.
    #[error("stored sign-in: {0}")]
    Decode(#[from] serde_json::Error),
}

/// Gets tokens from Google. Tests replace it.
#[async_trait::async_trait]
pub trait GoogleOAuth: Send + Sync {
    /// Turn the code from the browser into tokens. A code works once.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleOAuthError::HttpStatus`] when Google refuses the
    /// code, [`GoogleOAuthError::MissingRefreshToken`] when the answer has
    /// no refresh token, and [`GoogleOAuthError::Http`] for everything else.
    async fn exchange_code(
        &self,
        config: &GoogleOAuthConfig,
        code: &str,
    ) -> Result<GoogleOAuthToken, GoogleOAuthError>;

    /// Get a new access token. The refresh token stays when Google sends no
    /// other one.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleOAuthError::HttpStatus`] when Google does not accept
    /// the refresh token any more, and [`GoogleOAuthError::Http`] for
    /// everything else.
    async fn refresh_token(
        &self,
        config: &GoogleOAuthConfig,
        token: &GoogleOAuthToken,
    ) -> Result<GoogleOAuthToken, GoogleOAuthError>;
}

/// The real [`GoogleOAuth`].
pub struct GoogleOAuthHttpClient {
    http: reqwest::Client,
    token_endpoint: String,
}

impl GoogleOAuthHttpClient {
    /// Use the token endpoint of Google.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleOAuthError::Http`] when TLS is not available.
    pub fn new() -> Result<Self, GoogleOAuthError> {
        Self::at(TOKEN_ENDPOINT.into(), REQUEST_TIMEOUT)
    }

    fn at(token_endpoint: String, timeout: StdDuration) -> Result<Self, GoogleOAuthError> {
        Ok(Self {
            http: reqwest::Client::builder().timeout(timeout).build()?,
            token_endpoint,
        })
    }

    async fn request(
        &self,
        config: &GoogleOAuthConfig,
        form: &[(&str, &str)],
        old_refresh_token: Option<&str>,
    ) -> Result<GoogleOAuthToken, GoogleOAuthError> {
        let client = [
            ("client_id", config.client_id.as_str()),
            ("client_secret", config.client_secret.as_str()),
        ];
        let form = [&client, form].concat();
        let response = self.http.post(&self.token_endpoint).form(&form);
        let response = response.send().await?;
        if !response.status().is_success() {
            return Err(GoogleOAuthError::HttpStatus(response.status().as_u16()));
        }
        let answer: TokenAnswer = response.json().await?;
        let life = Duration::seconds(answer.expires_in.clamp(0, MAX_LIFE_SECONDS));
        Ok(GoogleOAuthToken {
            access_token: answer.access_token,
            refresh_token: answer
                .refresh_token
                .filter(|token| !token.is_empty())
                .or_else(|| old_refresh_token.map(String::from))
                .ok_or(GoogleOAuthError::MissingRefreshToken)?,
            expires_at: Utc::now() + life,
        })
    }
}

#[async_trait::async_trait]
impl GoogleOAuth for GoogleOAuthHttpClient {
    async fn exchange_code(
        &self,
        config: &GoogleOAuthConfig,
        code: &str,
    ) -> Result<GoogleOAuthToken, GoogleOAuthError> {
        let form = [
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", config.redirect_uri.as_str()),
        ];
        self.request(config, &form, None).await
    }

    async fn refresh_token(
        &self,
        config: &GoogleOAuthConfig,
        token: &GoogleOAuthToken,
    ) -> Result<GoogleOAuthToken, GoogleOAuthError> {
        let old = token.refresh_token.as_str();
        let form = [("grant_type", "refresh_token"), ("refresh_token", old)];
        self.request(config, &form, Some(old)).await
    }
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
}

/// The address where the person signs in. Google sends `state` back.
pub fn authorization_url(config: &GoogleOAuthConfig, state: &str) -> Url {
    let mut url = Url::parse(AUTH_ENDPOINT).expect("BUG: a constant is not an address");
    url.query_pairs_mut()
        .append_pair("client_id", &config.client_id)
        .append_pair("redirect_uri", &config.redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("state", state)
        // Without these two, Google sends no refresh token.
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    url
}

/// The text that signs in with a token, for IMAP and SMTP.
pub fn xoauth2_sasl_string(username: &str, access_token: &str) -> String {
    format!("user={username}\x01auth=Bearer {access_token}\x01\x01")
}

/// Load the sign-in of an account, if there is one.
///
/// # Errors
///
/// Returns [`GoogleOAuthError::Secret`] if the store fails and
/// [`GoogleOAuthError::Decode`] if it has something else for the account.
pub async fn load_stored_oauth(
    secrets: &dyn SecretStore,
    account_id: AccountId,
) -> Result<Option<StoredGoogleOAuth>, GoogleOAuthError> {
    match secrets.get(account_id).await? {
        Some(secret) => Ok(Some(serde_json::from_str(&secret)?)),
        None => Ok(None),
    }
}

/// Store the sign-in of an account.
///
/// # Errors
///
/// Returns [`GoogleOAuthError::Secret`] if the store fails.
pub async fn store_stored_oauth(
    secrets: &dyn SecretStore,
    account_id: AccountId,
    stored: &StoredGoogleOAuth,
) -> Result<(), GoogleOAuthError> {
    let text = Zeroizing::new(serde_json::to_string(stored)?);
    Ok(secrets.put(account_id, text).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> GoogleOAuthConfig {
        GoogleOAuthConfig {
            client_id: "client id".into(),
            client_secret: "client-secret".into(),
            redirect_uri: "http://127.0.0.1/callback".into(),
        }
    }

    fn token(expires_at: DateTime<Utc>) -> GoogleOAuthToken {
        GoogleOAuthToken {
            access_token: "old-access".into(),
            refresh_token: "old-refresh".into(),
            expires_at,
        }
    }

    /// A server that gives one answer. The task returns the request.
    async fn serve(answer: String) -> (GoogleOAuthHttpClient, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let request = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let size = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..size]).into_owned()
        });
        let client = GoogleOAuthHttpClient::at(endpoint, REQUEST_TIMEOUT).unwrap();
        (client, request)
    }

    fn ok(body: &str) -> String {
        let size = body.len();
        format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{body}")
    }

    #[test]
    fn test_authorization_url_encodes_every_value() {
        let url = authorization_url(&config(), "state/with &=");
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        for (name, value) in [
            ("client_id", "client id"),
            ("redirect_uri", "http://127.0.0.1/callback"),
            ("scope", "https://mail.google.com/"),
            ("state", "state/with &="),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ] {
            assert!(pairs.contains(&(name.into(), value.into())), "{name}");
        }
    }

    #[test]
    fn test_debug_hides_secrets() {
        let stored = StoredGoogleOAuth {
            config: config(),
            token: token(Utc::now()),
        };
        let printed = format!("{stored:?}");
        for secret in ["client-secret", "old-access", "old-refresh"] {
            assert!(!printed.contains(secret), "{printed}");
        }
    }

    #[test]
    fn test_xoauth2_sasl_string_matches_gmail_format() {
        assert_eq!(
            xoauth2_sasl_string("me@example.com", "ya29.token"),
            "user=me@example.com\x01auth=Bearer ya29.token\x01\x01"
        );
    }

    #[test]
    fn test_token_is_renewed_shortly_before_its_end() {
        let now = Utc::now();
        assert!(token(now + Duration::seconds(30)).needs_refresh(now));
        assert!(!token(now + Duration::seconds(120)).needs_refresh(now));
    }

    #[test]
    fn test_sign_in_stored_by_the_first_release_is_readable() {
        let text = r#"{"client_id":"a","client_secret":"b","redirect_uri":"c",
            "scopes":["https://mail.google.com/"],"token":{"access_token":"d",
            "refresh_token":"e","expires_at":"2026-01-31T12:00:00Z",
            "token_type":"Bearer","scope":null}}"#;
        let stored: StoredGoogleOAuth = serde_json::from_str(text).unwrap();
        assert_eq!(stored.config.client_secret, "b");
        assert_eq!(stored.token.refresh_token, "e");
    }

    #[tokio::test]
    async fn test_code_becomes_tokens_with_a_believable_end() {
        let body =
            r#"{"access_token":"a","refresh_token":"r","expires_in":9223372036854775807,"x":1}"#;
        let (client, request) = serve(ok(body)).await;
        let token = client.exchange_code(&config(), "code-1").await.unwrap();
        assert_eq!((&*token.access_token, &*token.refresh_token), ("a", "r"));
        assert!(token.expires_at <= Utc::now() + Duration::days(1));
        let request = request.await.unwrap();
        for part in [
            "POST /token",
            "grant_type=authorization_code",
            "code=code-1",
            "client_id=client+id",
        ] {
            assert!(request.contains(part), "{part}");
        }
    }

    #[tokio::test]
    async fn test_refresh_keeps_the_refresh_token_when_google_sends_none() {
        let (client, request) = serve(ok(r#"{"access_token":"new","expires_in":3600}"#)).await;
        let old = token(Utc::now());
        let new = client.refresh_token(&config(), &old).await.unwrap();
        assert_eq!(
            (&*new.access_token, &*new.refresh_token),
            ("new", "old-refresh")
        );
        assert!(!new.needs_refresh(Utc::now()));
        let request = request.await.unwrap();
        assert!(request.contains("grant_type=refresh_token&refresh_token=old-refresh"));
    }

    #[tokio::test]
    async fn test_failures_say_what_happened() {
        let (client, _) = serve(ok(r#"{"access_token":"a","expires_in":3600}"#)).await;
        let error = client.exchange_code(&config(), "x").await.unwrap_err();
        assert!(matches!(error, GoogleOAuthError::MissingRefreshToken));

        let refused = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n";
        let (client, _) = serve(refused.into()).await;
        let error = client.exchange_code(&config(), "x").await.unwrap_err();
        assert!(matches!(error, GoogleOAuthError::HttpStatus(400)));
    }

    #[tokio::test]
    async fn test_request_ends_when_google_does_not_answer() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", silent.local_addr().unwrap());
        let client = GoogleOAuthHttpClient::at(endpoint, StdDuration::from_millis(20)).unwrap();
        let error = client.exchange_code(&config(), "x").await.unwrap_err();
        assert!(matches!(error, GoogleOAuthError::Http(error) if error.is_timeout()));
    }
}
