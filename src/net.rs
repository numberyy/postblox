//! Transport shared by IMAP and SMTP: where to connect, how to protect the
//! connection, which certificate to trust, and how to notice a stall.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::models::{Account, TransportSecurity};

/// A connection that moves no bytes for this long is dead.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// What a connection waits for when it stalls before the encryption.
pub(crate) const STARTTLS: &str = "starttls (does this port use TLS from the start?)";

/// One mail server endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailServer {
    /// Server hostname.
    pub host: String,
    /// Server port.
    pub port: u16,
    /// How the connection is protected.
    pub security: TransportSecurity,
    /// SHA-256 fingerprint of the only certificate to accept. `None` means
    /// the certificate store of the operating system decides.
    pub tls_fingerprint: Option<String>,
}

/// Error returned while opening or protecting a connection.
#[derive(Debug, Error)]
pub enum NetError {
    /// TCP or stream failure.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// TLS handshake or certificate failure.
    #[error("tls: {0}")]
    Tls(String),
    /// The configuration can not be used.
    #[error("{0}")]
    InvalidConfig(String),
    /// No bytes moved for [`STALL_TIMEOUT`].
    #[error("timed out: {0}")]
    Timeout(&'static str),
}

impl MailServer {
    /// The IMAP endpoint of an account.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::InvalidConfig`] when the stored port is invalid.
    pub fn imap(account: &Account) -> Result<Self, NetError> {
        Self::new(
            &account.imap_host,
            account.imap_port,
            account.imap_security,
            account.tls_fingerprint.clone(),
        )
    }

    /// The SMTP endpoint of an account.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::InvalidConfig`] when the stored port is invalid.
    pub fn smtp(account: &Account) -> Result<Self, NetError> {
        Self::new(
            &account.smtp_host,
            account.smtp_port,
            account.smtp_security,
            account.tls_fingerprint.clone(),
        )
    }

    /// An endpoint that is not stored yet.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::InvalidConfig`] when the port is invalid.
    pub fn new(
        host: &str,
        port: i64,
        security: TransportSecurity,
        tls_fingerprint: Option<String>,
    ) -> Result<Self, NetError> {
        Ok(Self {
            host: host.to_string(),
            port: u16::try_from(port)
                .map_err(|_| NetError::InvalidConfig(format!("invalid port: {port}")))?,
            security,
            tls_fingerprint,
        })
    }

    /// Refuse a connection that would show the password to the network.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::InvalidConfig`] for an unencrypted connection to
    /// another computer.
    pub fn check_security(&self) -> Result<(), NetError> {
        if self.security == TransportSecurity::Plain && !is_loopback(&self.host) {
            return Err(NetError::InvalidConfig(format!(
                "refusing an unencrypted connection to {}; use tls or starttls",
                self.host
            )));
        }
        Ok(())
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Byte stream of a mail connection.
pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send + Sync + std::fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + std::fmt::Debug> ByteStream for T {}

/// Counts the bytes that cross a stream, so a slow download can be told
/// apart from a dead connection.
#[derive(Debug)]
pub struct CountedStream {
    inner: Box<dyn ByteStream>,
    bytes: Arc<AtomicU64>,
}

impl CountedStream {
    /// Wrap `inner`.
    pub fn new(inner: Box<dyn ByteStream>) -> Self {
        Self {
            inner,
            bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Shared counter of bytes read and written.
    pub fn counter(&self) -> Arc<AtomicU64> {
        self.bytes.clone()
    }

    /// Give the wrapped stream back.
    pub fn into_inner(self) -> Box<dyn ByteStream> {
        self.inner
    }
}

impl AsyncRead for CountedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        let moved = buf.filled().len() - before;
        self.bytes.fetch_add(moved as u64, Ordering::Relaxed);
        result
    }
}

impl AsyncWrite for CountedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = &result {
            self.bytes.fetch_add(*written as u64, Ordering::Relaxed);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Run `work` until it ends or until `bytes` stops moving for `stall`.
///
/// # Errors
///
/// Returns [`NetError::Timeout`] when a whole `stall` period passes without
/// a byte.
pub async fn until_stalled<T>(
    what: &'static str,
    bytes: &AtomicU64,
    stall: Duration,
    work: impl Future<Output = T>,
) -> Result<T, NetError> {
    tokio::pin!(work);
    let mut seen = bytes.load(Ordering::Relaxed);
    loop {
        if let Ok(output) = tokio::time::timeout(stall, &mut work).await {
            return Ok(output);
        }
        let now = bytes.load(Ordering::Relaxed);
        if now == seen {
            return Err(NetError::Timeout(what));
        }
        seen = now;
    }
}

/// Open a TCP connection to `server`.
///
/// # Errors
///
/// Returns [`NetError::Io`] when the connection is refused and
/// [`NetError::Timeout`] when nothing answers.
pub async fn connect_tcp(server: &MailServer) -> Result<TcpStream, NetError> {
    match tokio::time::timeout(
        STALL_TIMEOUT,
        TcpStream::connect((server.host.as_str(), server.port)),
    )
    .await
    {
        Ok(stream) => {
            let stream = stream?;
            // A command goes out in several small writes and the answer must
            // come before the next one. With Nagle's algorithm, each write
            // after the first waits for the delayed ACK of the server: about
            // 40 ms for each command.
            stream.set_nodelay(true)?;
            Ok(stream)
        }
        Err(_) => Err(NetError::Timeout("connect")),
    }
}

/// Run the TLS handshake on `stream`.
///
/// # Errors
///
/// Returns [`NetError::Tls`] when the certificate is not trusted or the
/// handshake fails, and [`NetError::InvalidConfig`] when the host name or
/// the stored fingerprint is malformed.
pub async fn start_tls(
    server: &MailServer,
    stream: Box<dyn ByteStream>,
) -> Result<Box<dyn ByteStream>, NetError> {
    let name = ServerName::try_from(server.host.clone())
        .map_err(|_| NetError::InvalidConfig(format!("invalid server name: {}", server.host)))?;
    let connector = tokio_rustls::TlsConnector::from(client_config(server)?);
    match tokio::time::timeout(STALL_TIMEOUT, connector.connect(name, stream)).await {
        Ok(Ok(stream)) => Ok(Box::new(stream)),
        Ok(Err(error)) => Err(NetError::Tls(error.to_string())),
        Err(_) => Err(NetError::Timeout("tls handshake")),
    }
}

fn client_config(server: &MailServer) -> Result<Arc<rustls::ClientConfig>, NetError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let pinned = server
        .tls_fingerprint
        .as_deref()
        .map(parse_fingerprint)
        .transpose()?;
    let platform = rustls_platform_verifier::Verifier::new(provider.clone())
        .map_err(|error| NetError::Tls(error.to_string()))?;
    let verifier = CertificateCheck {
        pinned,
        platform,
        provider: provider.clone(),
    };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| NetError::Tls(error.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// SHA-256 fingerprint of a DER certificate, as lowercase hex.
pub fn fingerprint(certificate: &[u8]) -> String {
    digest(certificate)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn digest(certificate: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(certificate).into()
}

/// Read a fingerprint written as hex, with or without `:` separators.
fn parse_fingerprint(text: &str) -> Result<[u8; 32], NetError> {
    let invalid = || {
        NetError::InvalidConfig(
            "a certificate fingerprint is 64 hexadecimal digits (SHA-256)".into(),
        )
    };
    let digits: Vec<u8> = text
        .bytes()
        .filter(|byte| !matches!(byte, b':' | b' '))
        .map(|byte| (byte as char).to_digit(16).map(|digit| digit as u8))
        .collect::<Option<_>>()
        .ok_or_else(invalid)?;
    if digits.len() != 64 {
        return Err(invalid());
    }
    let mut bytes = [0; 32];
    for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = pair[0] << 4 | pair[1];
    }
    Ok(bytes)
}

/// Trusts one pinned certificate, or asks the operating system. A refusal
/// names the fingerprint, so a person can compare it and pin it.
#[derive(Debug)]
struct CertificateCheck {
    pinned: Option<[u8; 32]>,
    platform: rustls_platform_verifier::Verifier,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for CertificateCheck {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(pinned) = self.pinned {
            return if digest(end_entity) == pinned {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::General(format!(
                    "the server certificate changed; its SHA-256 fingerprint is {}",
                    fingerprint(end_entity)
                )))
            };
        }
        self.platform
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|error| match error {
                // Trust in one certificate does not help: it is a date that
                // is wrong, on the server or on this computer.
                rustls::Error::InvalidCertificate(
                    CertificateError::Expired
                    | CertificateError::ExpiredContext { .. }
                    | CertificateError::NotValidYet
                    | CertificateError::NotValidYetContext { .. },
                ) => error,
                other => rustls::Error::General(format!(
                    "{other}; the SHA-256 fingerprint of the certificate is {}",
                    fingerprint(end_entity)
                )),
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(host: &str, security: TransportSecurity) -> MailServer {
        MailServer {
            host: host.into(),
            port: 1,
            security,
            tls_fingerprint: None,
        }
    }

    #[test]
    fn test_check_security_plain_is_only_for_this_computer() {
        for host in ["127.0.0.1", "::1", "localhost"] {
            assert!(server(host, TransportSecurity::Plain)
                .check_security()
                .is_ok());
        }
        let refused = server("mail.example.com", TransportSecurity::Plain).check_security();
        assert!(matches!(refused, Err(NetError::InvalidConfig(_))));
        assert!(server("mail.example.com", TransportSecurity::Starttls)
            .check_security()
            .is_ok());
    }

    #[test]
    fn test_fingerprint_round_trip_accepts_colons_and_case() {
        let hex = fingerprint(b"certificate");
        let colons = hex
            .as_bytes()
            .chunks(2)
            .map(|pair| std::str::from_utf8(pair).unwrap().to_uppercase())
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(parse_fingerprint(&hex).unwrap(), digest(b"certificate"));
        assert_eq!(parse_fingerprint(&colons).unwrap(), digest(b"certificate"));
    }

    #[test]
    fn test_parse_fingerprint_malformed_returns_error() {
        for text in [
            "",
            "abcd",
            "zz",
            &"0".repeat(63),
            &"0".repeat(65),
            &"é".repeat(32),
        ] {
            assert!(parse_fingerprint(text).is_err(), "{text}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_until_stalled_slow_progress_is_not_a_timeout() {
        let bytes = Arc::new(AtomicU64::new(0));
        let counter = bytes.clone();
        let slow = async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(20)).await;
                counter.fetch_add(1, Ordering::Relaxed);
            }
            "done"
        };
        let result = until_stalled("fetch", &bytes, STALL_TIMEOUT, slow).await;
        assert_eq!(result.unwrap(), "done");
    }

    #[tokio::test(start_paused = true)]
    async fn test_until_stalled_silent_connection_times_out() {
        let bytes = AtomicU64::new(7);
        let result =
            until_stalled("fetch", &bytes, STALL_TIMEOUT, std::future::pending::<()>()).await;
        assert!(matches!(result, Err(NetError::Timeout("fetch"))));
    }

    #[tokio::test]
    async fn test_connect_tcp_refused_returns_io() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut target = server("127.0.0.1", TransportSecurity::Plain);
        target.port = port;
        assert!(matches!(connect_tcp(&target).await, Err(NetError::Io(_))));
    }

    #[tokio::test]
    async fn test_connect_tcp_sends_small_writes_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut target = server("127.0.0.1", TransportSecurity::Plain);
        target.port = listener.local_addr().unwrap().port();
        let stream = connect_tcp(&target).await.unwrap();
        assert!(stream.nodelay().unwrap());
    }
}
