//! Hands messages to the mail server of an account.
//!
//! The result says what is known about the message: it was accepted, it was
//! not accepted, or the connection broke at a moment when nobody can tell
//! ([`SmtpError::Unknown`]). A message with an unknown result must never be
//! sent again without a person.

use std::io::Cursor;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use lettre::address::{Address, Envelope};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, AsyncTokioStream};
use lettre::transport::smtp::commands::{Data, Mail, Rcpt};
use lettre::transport::smtp::extension::{ClientId, Extension, MailBodyParameter, MailParameter};
use lettre::transport::smtp::response::Severity;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};

use crate::auth::MailCredential;
use crate::models::TransportSecurity;
use crate::net::{self, ByteStream, CountedStream, MailServer, NetError, STALL_TIMEOUT};

/// A server may check a message for a long time before it answers.
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Longest answer to accept before the connection is encrypted.
const MAX_PLAIN_ANSWER: usize = 64 * 1024;

/// One message and the account that sends it.
#[derive(Debug)]
pub struct Submission {
    /// Server of the account.
    pub server: MailServer,
    /// Login name.
    pub username: String,
    /// Password or token.
    pub credential: MailCredential,
    /// Envelope sender.
    pub from: String,
    /// Envelope recipients, `Bcc` included.
    pub recipients: Vec<String>,
    /// The message.
    pub mime: Vec<u8>,
}

/// Error returned by [`SmtpSubmitter`]. The message was not sent, except for
/// [`SmtpError::Unknown`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SmtpError {
    /// The server did not accept the user name or the password.
    #[error("the server did not accept the user name or the password: {0}")]
    Auth(String),

    /// The addresses or the message can not be sent.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// The server settings of the account can not be used.
    #[error("invalid config: {0}")]
    InvalidConfig(String),

    /// The server could not be reached, or asked to try later.
    #[error("try again later: {0}")]
    Transient(String),

    /// The server refused the message for good.
    #[error("the server refused the message: {0}")]
    Rejected(String),

    /// The connection broke before the server answered. The message may have
    /// been sent.
    #[error("the connection broke during sending, so the message may have been sent: {0}")]
    Unknown(String),
}

impl From<NetError> for SmtpError {
    fn from(error: NetError) -> Self {
        match error {
            NetError::InvalidConfig(text) => Self::InvalidConfig(text),
            NetError::Tls(_) => Self::InvalidConfig(error.to_string()),
            NetError::Io(_) | NetError::Timeout(_) => Self::Transient(error.to_string()),
        }
    }
}

/// Sends messages.
#[async_trait::async_trait]
pub trait SmtpSubmitter: Send + Sync {
    /// Connect and sign in, without sending anything.
    ///
    /// # Errors
    ///
    /// Returns [`SmtpError::Auth`] for wrong credentials and the matching
    /// variant when the server can not be used.
    async fn check(
        &self,
        server: &MailServer,
        username: &str,
        credential: &MailCredential,
    ) -> Result<(), SmtpError>;

    /// Send one message.
    ///
    /// # Errors
    ///
    /// See [`SmtpError`]. Only [`SmtpError::Unknown`] means that the message
    /// may have been sent.
    async fn submit(&self, submission: Submission) -> Result<(), SmtpError>;
}

/// [`SmtpSubmitter`] for real mail servers.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveSubmitter;

#[async_trait::async_trait]
impl SmtpSubmitter for LiveSubmitter {
    async fn check(
        &self,
        server: &MailServer,
        username: &str,
        credential: &MailCredential,
    ) -> Result<(), SmtpError> {
        let (connection, _) = sign_in(server, username, credential).await?;
        close(connection).await;
        Ok(())
    }

    async fn submit(&self, submission: Submission) -> Result<(), SmtpError> {
        let envelope = envelope(&submission.from, &submission.recipients)?;
        let (mut connection, bytes) = sign_in(
            &submission.server,
            &submission.username,
            &submission.credential,
        )
        .await?;
        let offer = offer(&mut connection, &envelope, &submission.mime);
        let offered = net::until_stalled("submit", &bytes, SUBMIT_TIMEOUT, offer).await;
        let result = match offered {
            Ok(Ok(())) => {
                let content = connection.message(&submission.mime);
                let sent = net::until_stalled("submit", &bytes, SUBMIT_TIMEOUT, content).await;
                match sent {
                    Ok(Ok(answer)) if answer.code().severity == Severity::PositiveCompletion => {
                        Ok(())
                    }
                    Ok(Ok(answer)) => Err(SmtpError::Unknown(answer.code().to_string())),
                    Ok(Err(error)) => Err(refusal(&error, SmtpError::Unknown)),
                    Err(error) => Err(SmtpError::Unknown(error.to_string())),
                }
            }
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error.into()),
        };
        close(connection).await;
        result
    }
}

/// Tell the server about a message. It is not sent before the server asks
/// for the content, so every error here means that it was not sent.
async fn offer(
    connection: &mut AsyncSmtpConnection,
    envelope: &Envelope,
    mime: &[u8],
) -> Result<(), SmtpError> {
    let needs = |extension, what: &str| {
        if connection.server_info().supports_feature(extension) {
            return Ok(());
        }
        Err(SmtpError::InvalidRequest(format!(
            "the server does not accept {what}"
        )))
    };
    let mut options = Vec::new();
    let mut addresses = envelope.from().into_iter().chain(envelope.to());
    let is_ascii = |address: &Address| AsRef::<str>::as_ref(address).is_ascii();
    if !addresses.all(is_ascii) {
        needs(Extension::SmtpUtfEight, "addresses with special letters")?;
        options.push(MailParameter::SmtpUtfEight);
    }
    if !mime.is_ascii() {
        needs(Extension::EightBitMime, "text with special letters")?;
        options.push(MailParameter::Body(MailBodyParameter::EightBitMime));
    }

    let refused = |error| refusal(&error, SmtpError::Transient);
    let sender = Mail::new(envelope.from().cloned(), options);
    connection.command(sender).await.map_err(refused)?;
    for recipient in envelope.to() {
        let recipient = Rcpt::new(recipient.clone(), Vec::new());
        connection.command(recipient).await.map_err(refused)?;
    }
    let answer = connection.command(Data).await.map_err(refused)?;
    if answer.code().severity != Severity::PositiveIntermediate {
        return Err(SmtpError::Transient(format!(
            "the server answered {} to DATA",
            answer.code()
        )));
    }
    Ok(())
}

/// Say goodbye. The result of the work is known, so a server that does not
/// answer must not hold it back.
async fn close(mut connection: AsyncSmtpConnection) {
    // The connection closes in all cases, so the answer does not matter.
    let _ = tokio::time::timeout(Duration::from_secs(2), connection.quit()).await;
}

async fn sign_in(
    server: &MailServer,
    username: &str,
    credential: &MailCredential,
) -> Result<(AsyncSmtpConnection, Arc<AtomicU64>), SmtpError> {
    server.check_security()?;
    let tcp = net::connect_tcp(server).await?;
    let peer = tcp.peer_addr().map_err(NetError::Io)?;
    let (stream, greeting): (Box<dyn ByteStream>, &'static [u8]) = match server.security {
        TransportSecurity::Plain => (Box::new(tcp), b""),
        TransportSecurity::Tls => (net::start_tls(server, Box::new(tcp)).await?, b""),
        TransportSecurity::Starttls => {
            (upgrade(server, Box::new(tcp)).await?, b"220 encrypted\r\n")
        }
    };
    let stream = CountedStream::new(stream);
    let bytes = stream.counter();
    let stream = Box::new(SmtpStream {
        greeting: Cursor::new(greeting),
        stream,
        peer,
    });

    let hello = ClientId::default();
    let exchange = async {
        let mut connection = AsyncSmtpConnection::connect_with_transport(stream, &hello)
            .await
            .map_err(|error| SmtpError::Transient(error.to_string()))?;
        let mechanisms: &[Mechanism] = match credential {
            MailCredential::Password(_) => &[Mechanism::Plain, Mechanism::Login],
            MailCredential::OAuth2Bearer(_) => &[Mechanism::Xoauth2],
        };
        let credentials = Credentials::new(username.to_string(), credential.secret().to_string());
        match connection.auth(mechanisms, &credentials).await {
            Ok(_) => Ok(connection),
            Err(error) => {
                let error = auth_error(&error);
                close(connection).await;
                Err(error)
            }
        }
    };
    let connection = net::until_stalled("smtp login", &bytes, STALL_TIMEOUT, exchange).await??;
    Ok((connection, bytes))
}

/// Ask for `STARTTLS` and encrypt the stream. Answers that arrive before the
/// handshake are refused, so nobody can inject them.
async fn upgrade(
    server: &MailServer,
    stream: Box<dyn ByteStream>,
) -> Result<Box<dyn ByteStream>, SmtpError> {
    let stream = CountedStream::new(stream);
    let bytes = stream.counter();
    let mut stream = BufReader::new(stream);
    net::until_stalled(net::STARTTLS, &bytes, STALL_TIMEOUT, async {
        expect(&mut stream, "220").await?;
        command(&mut stream, "EHLO [127.0.0.1]\r\n", "250").await?;
        command(&mut stream, "STARTTLS\r\n", "220").await
    })
    .await??;
    if !stream.buffer().is_empty() {
        return Err(SmtpError::InvalidConfig(
            "the server sent data before the encryption started".into(),
        ));
    }
    Ok(net::start_tls(server, stream.into_inner().into_inner()).await?)
}

async fn command(
    stream: &mut BufReader<CountedStream>,
    line: &str,
    code: &str,
) -> Result<(), SmtpError> {
    stream
        .write_all(line.as_bytes())
        .await
        .map_err(NetError::Io)?;
    stream.flush().await.map_err(NetError::Io)?;
    expect(stream, code).await
}

/// Read one answer, which can have more than one line, and check its code.
async fn expect(stream: &mut BufReader<CountedStream>, code: &str) -> Result<(), SmtpError> {
    let mut total = 0;
    loop {
        let mut line = Vec::new();
        loop {
            let available = stream.fill_buf().await.map_err(NetError::Io)?;
            if available.is_empty() {
                return Err(SmtpError::Transient(
                    "the server closed the connection".into(),
                ));
            }
            let end = available.iter().position(|byte| *byte == b'\n');
            let taken = end.map_or(available.len(), |end| end + 1);
            line.extend_from_slice(&available[..taken]);
            stream.consume(taken);
            total += taken;
            if total > MAX_PLAIN_ANSWER {
                return Err(SmtpError::Transient(
                    "the answer of the server is too long".into(),
                ));
            }
            if end.is_some() {
                break;
            }
        }
        if line.get(3) != Some(&b'-') {
            if line.starts_with(code.as_bytes()) {
                return Ok(());
            }
            let line = String::from_utf8_lossy(&line).trim().to_string();
            return Err(SmtpError::InvalidConfig(format!(
                "the server can not use starttls: {line}"
            )));
        }
    }
}

/// The stream that `lettre` uses. A server does not greet again after
/// `STARTTLS`, but `lettre` waits for a greeting, so one is added.
#[derive(Debug)]
struct SmtpStream {
    greeting: Cursor<&'static [u8]>,
    stream: CountedStream,
    peer: SocketAddr,
}

impl AsyncTokioStream for SmtpStream {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.peer)
    }
}

impl AsyncRead for SmtpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        if Pin::new(&mut self.greeting).poll_read(cx, buf)?.is_ready()
            && buf.filled().len() > before
        {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for SmtpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

fn envelope(from: &str, recipients: &[String]) -> Result<Envelope, SmtpError> {
    let address = |text: &str| {
        text.parse::<Address>()
            .map_err(|error| SmtpError::InvalidRequest(format!("address '{text}': {error}")))
    };
    let to = recipients
        .iter()
        .map(|recipient| address(recipient))
        .collect::<Result<Vec<_>, _>>()?;
    Envelope::new(Some(address(from)?), to)
        .map_err(|error| SmtpError::InvalidRequest(error.to_string()))
}

fn auth_error(error: &lettre::transport::smtp::Error) -> SmtpError {
    if error.is_permanent() {
        SmtpError::Auth(error.to_string())
    } else if error.is_client() {
        SmtpError::InvalidConfig(error.to_string())
    } else {
        SmtpError::Transient(error.to_string())
    }
}

/// What an error of a command means. `lost` is the meaning when the server
/// gave no answer.
fn refusal(
    error: &lettre::transport::smtp::Error,
    lost: impl FnOnce(String) -> SmtpError,
) -> SmtpError {
    let text = error.to_string();
    if error.is_permanent() {
        SmtpError::Rejected(text)
    } else if error.is_transient() {
        SmtpError::Transient(text)
    } else if error.is_client() {
        SmtpError::InvalidRequest(text)
    } else {
        lost(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// An answer that closes the connection instead.
    const HANG_UP: &str = "";

    /// No answer: the connection stays open and the server reads on.
    const SILENT: &str = "(silent)";

    /// Plays a server with these answers to AUTH, RCPT, the content and QUIT.
    async fn serve(
        listener: TcpListener,
        auth: &'static str,
        rcpt: &'static str,
        end: &'static str,
        quit: &'static str,
    ) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        stream.write_all(b"220 test\r\n").await.unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap() == 0 {
                return;
            }
            let answer = match line.get(..4).unwrap_or_default() {
                "EHLO" => "250-test\r\n250 AUTH PLAIN",
                "AUTH" => auth,
                "RCPT" => rcpt,
                "DATA" => {
                    stream.write_all(b"354 go\r\n").await.unwrap();
                    while line != ".\r\n" {
                        line.clear();
                        stream.read_line(&mut line).await.unwrap();
                    }
                    end
                }
                "QUIT" => quit,
                _ => "250 ok",
            };
            if answer == HANG_UP {
                return;
            }
            if answer == SILENT {
                continue;
            }
            stream
                .write_all(format!("{answer}\r\n").as_bytes())
                .await
                .unwrap();
        }
    }

    async fn submit(
        auth: &'static str,
        rcpt: &'static str,
        end: &'static str,
        quit: &'static str,
        recipients: &[&str],
    ) -> Result<(), SmtpError> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve(listener, auth, rcpt, end, quit));
        let result = LiveSubmitter
            .submit(Submission {
                server: MailServer {
                    host: "127.0.0.1".into(),
                    port,
                    security: TransportSecurity::Plain,
                    tls_fingerprint: None,
                },
                username: "me@example.com".into(),
                credential: MailCredential::Password("secret".to_string().into()),
                from: "me@example.com".into(),
                recipients: recipients.iter().map(ToString::to_string).collect(),
                mime: b"Subject: hi\r\n\r\nbody\r\n".to_vec(),
            })
            .await;
        server.abort();
        result
    }

    const OK: &str = "250 queued";
    const BYE: &str = "221 bye";
    const TO: &[&str] = &["you@example.com"];

    #[tokio::test]
    async fn test_submit_accepted_returns_ok() {
        assert_eq!(submit("235 ok", "250 ok", OK, BYE, TO).await, Ok(()));
    }

    #[tokio::test]
    async fn test_submit_wrong_password_returns_auth() {
        let result = submit("535 no", "250 ok", OK, BYE, TO).await;
        assert!(matches!(result, Err(SmtpError::Auth(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_submit_refused_recipient_was_not_sent() {
        let result = submit("235 ok", "550 unknown user", OK, BYE, TO).await;
        assert!(matches!(result, Err(SmtpError::Rejected(_))), "{result:?}");
        let result = submit("235 ok", "451 later", OK, BYE, TO).await;
        assert!(matches!(result, Err(SmtpError::Transient(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_submit_connection_lost_after_the_content_is_unknown() {
        for end in [HANG_UP, "354 what"] {
            let result = submit("235 ok", "250 ok", end, BYE, TO).await;
            assert!(matches!(result, Err(SmtpError::Unknown(_))), "{result:?}");
        }
        let refused = submit("235 ok", "250 ok", "554 spam", BYE, TO).await;
        assert!(
            matches!(refused, Err(SmtpError::Rejected(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn test_submit_connection_lost_before_the_content_was_not_sent() {
        let result = submit("235 ok", HANG_UP, OK, BYE, TO).await;
        assert!(matches!(result, Err(SmtpError::Transient(_))), "{result:?}");
    }

    #[tokio::test]
    async fn test_submit_address_that_the_server_can_not_take_is_refused() {
        let result = submit("235 ok", "250 ok", OK, BYE, &["jörg@example.com"]).await;
        assert!(
            matches!(result, Err(SmtpError::InvalidRequest(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn test_submit_without_or_with_bad_recipients_is_refused() {
        for recipients in [&[][..], &["not an address"][..]] {
            let result = submit("235 ok", "250 ok", OK, BYE, recipients).await;
            assert!(matches!(result, Err(SmtpError::InvalidRequest(_))));
        }
    }

    #[tokio::test]
    async fn test_check_plain_to_another_computer_is_refused() {
        let server = MailServer {
            host: "mail.example.com".into(),
            port: 25,
            security: TransportSecurity::Plain,
            tls_fingerprint: None,
        };
        let result = LiveSubmitter
            .check(
                &server,
                "me",
                &MailCredential::Password("secret".to_string().into()),
            )
            .await;
        assert!(matches!(result, Err(SmtpError::InvalidConfig(_))));
    }

    #[tokio::test]
    async fn test_check_server_without_starttls_names_its_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let answers = b"220 test\r\n250-test\r\n250 SIZE\r\n502 not here\r\n";
            stream.write_all(answers).await.unwrap();
            std::future::pending::<()>().await;
        });
        let target = MailServer {
            host: "127.0.0.1".into(),
            port,
            security: TransportSecurity::Starttls,
            tls_fingerprint: None,
        };
        let result = LiveSubmitter
            .check(
                &target,
                "me",
                &MailCredential::Password("secret".to_string().into()),
            )
            .await;
        server.abort();
        let Err(SmtpError::InvalidConfig(text)) = result else {
            panic!("{result:?}");
        };
        assert!(text.contains("502 not here"), "{text}");
    }

    /// Longer than [`close`] waits for the answer to QUIT, and much shorter
    /// than [`STALL_TIMEOUT`].
    const QUIT_LIMIT: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn test_submit_server_that_does_not_answer_quit_ends_after_a_while() {
        let sent = submit("235 ok", "250 ok", OK, SILENT, TO);
        assert_eq!(tokio::time::timeout(QUIT_LIMIT, sent).await, Ok(Ok(())));
    }

    #[tokio::test]
    async fn test_submit_wrong_password_and_no_answer_to_quit_ends_after_a_while() {
        let refused = submit("535 no", "250 ok", OK, SILENT, TO);
        let result = tokio::time::timeout(QUIT_LIMIT, refused).await;
        assert!(matches!(result, Ok(Err(SmtpError::Auth(_)))), "{result:?}");
    }

    #[tokio::test]
    async fn test_check_server_that_does_not_answer_quit_ends_after_a_while() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve(listener, "235 ok", "250 ok", OK, SILENT));
        let target = MailServer {
            host: "127.0.0.1".into(),
            port,
            security: TransportSecurity::Plain,
            tls_fingerprint: None,
        };
        let password = MailCredential::Password("secret".to_string().into());
        let check = LiveSubmitter.check(&target, "me", &password);
        let result = tokio::time::timeout(QUIT_LIMIT, check).await;
        server.abort();
        assert_eq!(result, Ok(Ok(())));
    }
}
