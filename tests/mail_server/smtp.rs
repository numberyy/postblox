//! An SMTP server that takes one message for each connection.

use std::sync::Arc;

use postblox::models::TransportSecurity;
use postblox::net::MailServer;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, Notify};
use tokio_rustls::TlsAcceptor;

use super::support::WAIT;
use super::Servers;

pub struct Received {
    pub from: String,
    pub to: Vec<String>,
    pub data: Vec<u8>,
}

/// What the server does after the text of a message. It first gives the
/// message to the test in each case.
#[derive(Clone, Copy)]
pub enum AfterData {
    /// It takes the message.
    Take,
    /// It answers when the test calls [`SmtpServer::release`].
    Hold,
    /// It closes the connection without an answer, so that nobody knows
    /// whether the message went out.
    #[expect(dead_code, reason = "for a test of a send with an unknown result")]
    Close,
}

pub struct SmtpServer {
    pub address: MailServer,
    pub messages: mpsc::Receiver<Received>,
    release: Arc<Notify>,
    /// The server has its own thread: a test that waits for the program
    /// blocks the thread of the test.
    runtime: Option<Runtime>,
}

impl SmtpServer {
    /// Answer a message that [`AfterData::Hold`] holds.
    pub fn release(&self) {
        self.release.notify_one();
    }

    /// The next message. Panics when none comes in time.
    pub async fn received(&mut self) -> Received {
        let next = tokio::time::timeout(WAIT, self.messages.recv()).await;
        next.expect("a message in time").expect("the server runs")
    }
}

impl Drop for SmtpServer {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // The test runs in a runtime, where a runtime must not wait for its end.
            runtime.shutdown_background();
        }
    }
}

pub fn start(servers: &Servers, security: TransportSecurity, after: AfterData) -> SmtpServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = MailServer {
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
        security,
        tls_fingerprint: servers.imap.tls_fingerprint.clone(),
    };
    let tls = TlsAcceptor::from(Arc::clone(&servers.tls));
    let (sender, messages) = mpsc::channel(8);
    let release = Arc::new(Notify::new());
    let held = Arc::clone(&release);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.spawn(async move {
        let listener = TcpListener::from_std(listener).unwrap();
        while let Ok((stream, _)) = listener.accept().await {
            let (tls, sender, held) = (tls.clone(), sender.clone(), Arc::clone(&held));
            // A client that leaves early ends its own connection only.
            let served = serve(stream, security, tls, sender, after, held);
            tokio::spawn(async move { served.await.ok() });
        }
    });
    SmtpServer {
        address,
        messages,
        release,
        runtime: Some(runtime),
    }
}

async fn serve(
    mut stream: TcpStream,
    security: TransportSecurity,
    tls: TlsAcceptor,
    sender: mpsc::Sender<Received>,
    after: AfterData,
    held: Arc<Notify>,
) -> std::io::Result<()> {
    if security == TransportSecurity::Starttls {
        stream.write_all(b"220 test\r\n").await?;
        let mut plain = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            plain.read_line(&mut line).await?;
            if line.starts_with("STARTTLS") {
                plain.write_all(b"220 go\r\n").await?;
                break;
            }
            assert!(line.starts_with("EHLO"), "before TLS: {line}");
            plain.write_all(b"250-test\r\n250 STARTTLS\r\n").await?;
        }
        stream = plain.into_inner();
        return talk(tls.accept(stream).await?, sender, after, held).await;
    }
    let mut stream = tls.accept(stream).await?;
    stream.write_all(b"220 test\r\n").await?;
    talk(stream, sender, after, held).await
}

async fn talk(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    sender: mpsc::Sender<Received>,
    after: AfterData,
    held: Arc<Notify>,
) -> std::io::Result<()> {
    use base64::Engine;

    let mut stream = BufReader::new(stream);
    let mut message = Received {
        from: String::new(),
        to: Vec::new(),
        data: Vec::new(),
    };
    let address = |line: &str| {
        let (_, rest) = line.split_once('<').unwrap();
        rest.split_once('>').unwrap().0.to_string()
    };
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let line = line.trim_end();
        let verb = line.split([' ', ':']).next().unwrap_or_default();
        let answer = match verb.to_ascii_uppercase().as_str() {
            "EHLO" => "250-test\r\n250-AUTH PLAIN\r\n250-SMTPUTF8\r\n250 8BITMIME\r\n",
            "AUTH" => {
                let token = line.split(' ').nth(2).unwrap_or_default();
                let token = base64::engine::general_purpose::STANDARD.decode(token);
                match token.unwrap_or_default().ends_with(b"\0pass") {
                    true => "235 ok\r\n",
                    false => "535 wrong password\r\n",
                }
            }
            "MAIL" => {
                message.from = address(line);
                "250 ok\r\n"
            }
            "RCPT" => {
                message.to.push(address(line));
                "250 ok\r\n"
            }
            "DATA" => {
                stream.write_all(b"354 go\r\n").await?;
                loop {
                    let mut line = Vec::new();
                    stream.read_until(b'\n', &mut line).await?;
                    if line == b".\r\n" {
                        break;
                    }
                    let is_escaped = line.starts_with(b".");
                    message
                        .data
                        .extend_from_slice(&line[usize::from(is_escaped)..]);
                }
                let received = std::mem::replace(
                    &mut message,
                    Received {
                        from: String::new(),
                        to: Vec::new(),
                        data: Vec::new(),
                    },
                );
                sender.send(received).await.expect("the test waits");
                match after {
                    AfterData::Take => {}
                    AfterData::Hold => held.notified().await,
                    AfterData::Close => return Ok(()),
                }
                "250 taken\r\n"
            }
            "QUIT" => {
                stream.write_all(b"221 bye\r\n").await?;
                return Ok(());
            }
            _ => "250 ok\r\n",
        };
        stream.write_all(answer.as_bytes()).await?;
    }
}
