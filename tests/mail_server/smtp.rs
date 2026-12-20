//! An SMTP server that takes one message for each connection.

use std::sync::Arc;

use postblox::models::TransportSecurity;
use postblox::net::MailServer;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

use super::Servers;

pub struct Received {
    pub from: String,
    pub to: Vec<String>,
    pub data: Vec<u8>,
}

pub struct SmtpServer {
    pub address: MailServer,
    pub messages: mpsc::Receiver<Received>,
}

pub async fn start(servers: &Servers, security: TransportSecurity) -> SmtpServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = MailServer {
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
        security,
        tls_fingerprint: servers.imap.tls_fingerprint.clone(),
    };
    let tls = TlsAcceptor::from(Arc::clone(&servers.tls));
    let (sender, messages) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (tls, sender) = (tls.clone(), sender.clone());
            // A client that leaves early ends its own connection only.
            tokio::spawn(async move { serve(stream, security, tls, sender).await.ok() });
        }
    });
    SmtpServer { address, messages }
}

async fn serve(
    mut stream: TcpStream,
    security: TransportSecurity,
    tls: TlsAcceptor,
    sender: mpsc::Sender<Received>,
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
        return talk(tls.accept(stream).await?, sender).await;
    }
    let mut stream = tls.accept(stream).await?;
    stream.write_all(b"220 test\r\n").await?;
    talk(stream, sender).await
}

async fn talk(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    sender: mpsc::Sender<Received>,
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
