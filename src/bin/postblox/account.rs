//! `postblox account`: the sign-in of the person. It needs a terminal, so
//! that a password does not go through the chat of an agent.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{bail, Context};
use clap::{Args, Subcommand};
use postblox::db::accounts::NewAccount;
use postblox::ipc::{Client, ErrorCode};
use postblox::launch::{self, LaunchError};
use postblox::models::{Account, AuthKind, TransportSecurity};
use postblox::oauth::google::{self, GoogleOAuthConfig};
use postblox::ops::{Credential, Op, Role};
use postblox::providers::{self, Guess};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Longest request of the browser after the Google sign-in.
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Longest time for one connection of the browser.
const REQUEST_TIME: Duration = Duration::from_secs(10);

#[derive(Subcommand)]
pub enum Command {
    /// Sign in to a mail account. The password goes to the keyring.
    Add(Box<Add>),
    /// Give a new password to an account.
    Password {
        /// Address of the account.
        email: String,
        /// Sign in again with Google, not with a password.
        #[arg(long, value_name = "FILE")]
        google_client: Option<PathBuf>,
    },
    /// Remove an account and its local copy. The mail stays on the server.
    Remove {
        /// Address of the account.
        email: String,
    },
}

#[derive(Args)]
pub struct Add {
    /// Your address. postblox knows the servers of Gmail, Fastmail, iCloud,
    /// Yahoo, and the Proton Mail Bridge.
    email: String,
    /// Your name, which recipients see.
    #[arg(long)]
    name: Option<String>,
    /// IMAP server as HOST:PORT. The protection follows from the port; add
    /// :tls, :starttls or :plain to choose it.
    #[arg(long, requires = "smtp")]
    imap: Option<Server>,
    /// SMTP server as HOST:PORT.
    #[arg(long, requires = "imap")]
    smtp: Option<Server>,
    /// Login name, if it is not the address.
    #[arg(long)]
    username: Option<String>,
    /// Accept only the certificate with this SHA-256 fingerprint, for a
    /// server that has no public certificate, such as the Proton Mail Bridge.
    #[arg(long, value_name = "SHA256")]
    fingerprint: Option<String>,
    /// The server saves sent mail by itself.
    #[arg(long, requires = "imap")]
    server_saves_sent: bool,
    /// Sign in with Google in the browser, not with a password. FILE is the
    /// client secret (JSON, type "Desktop app") from the Google Cloud console.
    #[arg(long, value_name = "FILE")]
    google_client: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Server {
    host: String,
    port: u16,
    security: TransportSecurity,
}

impl From<(&str, u16, TransportSecurity)> for Server {
    fn from((host, port, security): (&str, u16, TransportSecurity)) -> Self {
        Self {
            host: host.into(),
            port,
            security,
        }
    }
}

impl FromStr for Server {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = || format!("'{text}' is not HOST:PORT or HOST:PORT:starttls");
        let (address, security) = match text.rsplit_once(':').ok_or_else(wrong)? {
            (address, last) if last.parse::<u16>().is_err() => {
                (address, Some(last.parse().map_err(|_| wrong())?))
            }
            _ => (text, None),
        };
        let (host, port) = address.rsplit_once(':').ok_or_else(wrong)?;
        let port = port.parse().map_err(|_| wrong())?;
        if host.is_empty() {
            return Err(wrong());
        }
        Ok(Self {
            host: host.trim_matches(['[', ']']).into(),
            port,
            security: security.unwrap_or(match port {
                465 | 993 => TransportSecurity::Tls,
                _ => TransportSecurity::Starttls,
            }),
        })
    }
}

pub fn run(command: Command) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("a person must run this command in a terminal, because it asks for a secret");
    }
    super::runtime()?.block_on(async {
        match command {
            Command::Add(add) => run_add(*add).await,
            Command::Password {
                email,
                google_client,
            } => set_password(&email, google_client.as_deref()).await,
            Command::Remove { email } => remove(&email).await,
        }
    })
}

async fn run_add(add: Add) -> anyhow::Result<()> {
    let (imap, smtp, server_saves_sent, hint) = match (add.imap, add.smtp) {
        (Some(imap), Some(smtp)) => (imap, smtp, add.server_saves_sent, "the password"),
        _ => match providers::guess(&add.email) {
            Guess::Known(provider) => {
                println!("Provider: {}", provider.name);
                (
                    provider.imap.into(),
                    provider.smtp.into(),
                    provider.server_saves_sent,
                    provider.password_hint,
                )
            }
            Guess::Unsupported => {
                bail!("Microsoft accepts only its own sign-in, which postblox does not have yet")
            }
            Guess::Unknown => bail!(
                "the servers of {} are not known; give them with --imap HOST:PORT --smtp HOST:PORT",
                add.email
            ),
        },
    };
    let client = connect().await?;
    let name = match add.name {
        Some(name) => name,
        None => ask("Your name, which recipients see (can be empty): ")?,
    };
    let credential = credential(add.google_client.as_deref(), hint).await?;
    println!("Signing in to the mail servers ...");
    let account = NewAccount {
        email: add.email,
        display_name: Some(name).filter(|name| !name.is_empty()),
        auth_kind: AuthKind::Password,
        imap_host: imap.host,
        imap_port: imap.port.into(),
        imap_security: imap.security,
        smtp_host: smtp.host,
        smtp_port: smtp.port.into(),
        smtp_security: smtp.security,
        tls_fingerprint: add.fingerprint,
        username: add.username,
        server_saves_sent,
    };
    let account = Box::new(account);
    let op = Op::AccountAdd {
        account,
        credential,
    };
    let account: Account = client.call(&op).await.map_err(|error| {
        let error = LaunchError::from(error);
        let advice = match error.code() {
            Some(ErrorCode::AuthFailed) => format!("\nUse {hint}."),
            Some(ErrorCode::Offline) if error.to_string().contains("fingerprint") => {
                "\nIf this is the certificate of your own server or Bridge, \
                 run the command again with --fingerprint and this value."
                    .into()
            }
            _ => String::new(),
        };
        anyhow::anyhow!("{error}{advice}")
    })?;
    println!(
        "{} is ready. The mail of the last days arrives first. Open it with: postblox\n\
         For your coding agent: postblox setup claude (or codex)",
        account.email
    );
    Ok(())
}

async fn set_password(email: &str, google_client: Option<&Path>) -> anyhow::Result<()> {
    let client = connect().await?;
    let account = find(&client, email).await?;
    match (account.auth_kind, google_client) {
        (AuthKind::OAuth2Google, None) => {
            bail!("this account signs in with Google; add --google-client FILE")
        }
        (AuthKind::Password, Some(_)) => {
            bail!("this account signs in with a password; leave out --google-client")
        }
        _ => {}
    }
    let hint = match providers::guess(email) {
        Guess::Known(provider) => provider.password_hint,
        Guess::Unsupported | Guess::Unknown => "the password",
    };
    let credential = credential(google_client, hint).await?;
    let op = Op::AccountSetCredential {
        account_id: account.id,
        credential,
    };
    let () = client.call(&op).await?;
    println!("{} has a new sign-in.", account.email);
    Ok(())
}

async fn remove(email: &str) -> anyhow::Result<()> {
    let client = connect().await?;
    let account = find(&client, email).await?;
    let question = format!(
        "Remove {} with its drafts from this computer? Type yes: ",
        account.email
    );
    if ask(&question)? != "yes" {
        bail!("nothing was removed");
    }
    let op = Op::AccountRemove {
        account_id: account.id,
    };
    let () = client.call(&op).await?;
    println!("{} is removed.", account.email);
    Ok(())
}

async fn connect() -> anyhow::Result<Client> {
    Ok(launch::connect_or_start(Role::Owner, "cli").await?.0)
}

async fn find(client: &Client, email: &str) -> anyhow::Result<Account> {
    let accounts: Vec<Account> = client.call(&Op::AccountList {}).await?;
    accounts
        .into_iter()
        .find(|account| account.email.eq_ignore_ascii_case(email))
        .with_context(|| format!("there is no account {email}"))
}

fn ask(question: &str) -> anyhow::Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().into())
}

async fn credential(google_client: Option<&Path>, hint: &str) -> anyhow::Result<Credential> {
    match google_client {
        Some(file) => sign_in_with_google(file).await,
        None => {
            println!("Needed: {hint}.");
            let password = rpassword::prompt_password("Password (not shown): ")?;
            Ok(Credential::Password {
                password: without_spaces(password),
            })
        }
    }
}

/// Google and Apple show an app password in groups. The spaces are not a
/// part of it.
fn without_spaces(password: String) -> String {
    let groups: Vec<&str> = password.split(' ').collect();
    if groups.len() == 4 && groups.iter().all(|group| group.len() == 4) {
        groups.concat()
    } else {
        password
    }
}

/// The JSON file that Google gives for an application.
#[derive(Deserialize)]
struct GoogleClientFile {
    installed: GoogleClient,
}

#[derive(Deserialize)]
struct GoogleClient {
    client_id: String,
    client_secret: String,
}

/// Open the sign-in of Google in the browser and wait until the browser
/// comes back with a code.
async fn sign_in_with_google(file: &Path) -> anyhow::Result<Credential> {
    let text = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let GoogleClientFile { installed: client } = serde_json::from_str(&text)
        .with_context(|| format!("{} is not a \"Desktop app\" client", file.display()))?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let config = GoogleOAuthConfig {
        client_id: client.client_id,
        client_secret: client.client_secret,
        redirect_uri,
    };
    let state = uuid::Uuid::new_v4().to_string();
    let url = google::authorization_url(&config, &state);
    println!("Open this address in your browser and allow the access:\n\n{url}\n");
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(error) = std::process::Command::new(opener)
        .arg(url.as_str())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        println!("(The browser did not open by itself: {error})");
    }
    let code = wait_for_code(&listener, &state).await?;
    Ok(Credential::Google {
        client_id: config.client_id.clone(),
        client_secret: config.client_secret.clone(),
        redirect_uri: config.redirect_uri.clone(),
        code,
    })
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> anyhow::Result<String> {
    loop {
        let (stream, _) = listener.accept().await?;
        // Browsers also open connections that they do not use.
        let answer = tokio::time::timeout(REQUEST_TIME, answer_browser(stream, state)).await;
        if let Ok(Some(answer)) = answer {
            return answer.map_err(|reason| anyhow::anyhow!("Google said: {reason}"));
        }
    }
}

/// Answer one request. Returns the code or the error of Google, if it has one.
async fn answer_browser(mut stream: TcpStream, state: &str) -> Option<Result<String, String>> {
    let mut request = Vec::new();
    while !request.windows(4).any(|end| end == b"\r\n\r\n") && request.len() < MAX_REQUEST_BYTES {
        if stream.read_buf(&mut request).await.ok()? == 0 {
            break;
        }
    }
    let answer = code_from_request(&String::from_utf8_lossy(&request), state);
    let (status, text) = match &answer {
        Some(Ok(_)) => ("200 OK", "Done. You can close this page."),
        Some(Err(_)) => ("200 OK", "Google did not allow the access."),
        None => ("404 Not Found", "Nothing is here."),
    };
    let page = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    );
    // The code counts, also when the browser does not wait for the page.
    let _ = stream.write_all(page.as_bytes()).await;
    let _ = stream.shutdown().await;
    answer
}

/// The code or the error of Google, or `None` for any other request, such as
/// one for an icon or one with a wrong `state`.
fn code_from_request(request: &str, state: &str) -> Option<Result<String, String>> {
    let path = request.strip_prefix("GET ")?.split(' ').next()?;
    let url = reqwest::Url::parse("http://127.0.0.1")
        .ok()?
        .join(path)
        .ok()?;
    let value = |name: &str| {
        let mut pairs = url.query_pairs();
        pairs.find_map(|(key, value)| (key == name).then(|| value.into_owned()))
    };
    if value("state")? != state {
        return None;
    }
    match value("code") {
        Some(code) => Some(Ok(code)),
        None => value("error").map(Err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_server_protection_follows_the_port_unless_it_is_given() {
        let server = |host: &str, port, security| Ok(Server::from((host, port, security)));
        for (text, expected) in [
            ("mail.x:993", server("mail.x", 993, TransportSecurity::Tls)),
            (
                "mail.x:143",
                server("mail.x", 143, TransportSecurity::Starttls),
            ),
            (
                "mail.x:143:plain",
                server("mail.x", 143, TransportSecurity::Plain),
            ),
            ("[::1]:993", server("::1", 993, TransportSecurity::Tls)),
        ] {
            assert_eq!(text.parse::<Server>(), expected, "{text}");
        }
        for wrong in [
            "",
            "mail.x",
            "mail.x:",
            ":993",
            "mail.x:99999",
            "mail.x:993:ssl",
        ] {
            assert!(wrong.parse::<Server>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn test_code_from_request_needs_the_same_state() {
        let code = |request| code_from_request(request, "s 1");
        assert_eq!(
            code("GET /?state=s%201&code=4%2Fab HTTP/1.1\r\n\r\n"),
            Some(Ok("4/ab".into()))
        );
        assert_eq!(
            code("GET /?error=access_denied&state=s+1 HTTP/1.1\r\n"),
            Some(Err("access_denied".into()))
        );
        for other in [
            "GET /?state=other&code=x HTTP/1.1",
            "GET /favicon.ico HTTP/1.1",
            "POST /?state=s+1&code=x HTTP/1.1",
            "",
        ] {
            assert_eq!(code(other), None, "{other}");
        }
    }

    #[test]
    fn test_without_spaces_changes_only_app_passwords() {
        assert_eq!(
            without_spaces("abcd efgh ijkl mnop".into()),
            "abcdefghijklmnop"
        );
        assert_eq!(
            without_spaces("my own pass word".into()),
            "my own pass word"
        );
    }
}
