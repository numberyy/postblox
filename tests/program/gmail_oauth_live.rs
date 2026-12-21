use chrono::{Duration, Utc};

use postblox::oauth::google::{
    GoogleOAuth, GoogleOAuthConfig, GoogleOAuthHttpClient, GoogleOAuthToken,
};

#[tokio::test]
#[ignore = "needs a Google account in POSTBLOX_GMAIL_CLIENT_ID, POSTBLOX_GMAIL_CLIENT_SECRET and POSTBLOX_GMAIL_REFRESH_TOKEN"]
async fn test_google_renews_a_token() {
    let value = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let config = GoogleOAuthConfig {
        client_id: value("POSTBLOX_GMAIL_CLIENT_ID"),
        client_secret: value("POSTBLOX_GMAIL_CLIENT_SECRET"),
        redirect_uri: "http://127.0.0.1".into(),
    };
    let old = GoogleOAuthToken {
        access_token: "expired".into(),
        refresh_token: value("POSTBLOX_GMAIL_REFRESH_TOKEN"),
        expires_at: Utc::now() - Duration::seconds(1),
    };
    let google = GoogleOAuthHttpClient::new().unwrap();
    let new = google.refresh_token(&config, &old).await.unwrap();
    assert!(!new.access_token.is_empty() && !new.needs_refresh(Utc::now()));
}
