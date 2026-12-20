//! The request that ends a mailing list (RFC 8058). The address comes from a
//! stranger, so it must not reach this computer or the network around it.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{redirect, ClientBuilder, StatusCode, Url};
use thiserror::Error;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Why a list did not take the request.
#[derive(Debug, Error)]
pub enum OneClickError {
    /// The address is not for this request.
    #[error("the list names an address that postblox does not open")]
    Address,
    /// The list can not be reached, or it did not answer.
    #[error("no answer from the list: {}", cause(.0))]
    Http(#[from] reqwest::Error),
    /// The list said no.
    #[error("the list answered with HTTP status {0}")]
    Status(StatusCode),
}

/// The last cause says what happened. The others only say where.
fn cause(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// Sends the request. Tests replace it.
#[async_trait::async_trait]
pub trait OneClick: Send + Sync {
    /// Ask the list at this address to stop.
    async fn leave(&self, url: &str) -> Result<(), OneClickError>;
}

/// The real [`OneClick`].
pub struct OneClickClient {
    http: reqwest::Client,
}

impl OneClickClient {
    /// A client that opens only public addresses over HTTPS.
    ///
    /// # Errors
    ///
    /// Returns [`OneClickError::Http`] when TLS is not available.
    pub fn new() -> Result<Self, OneClickError> {
        let builder = builder().https_only(true).dns_resolver(Arc::new(Public));
        Ok(Self {
            http: builder.build()?,
        })
    }
}

/// A proxy would look up the name itself, past the check for public
/// addresses. A redirect is not allowed for this request.
fn builder() -> ClientBuilder {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect::Policy::none())
        .no_proxy()
}

#[async_trait::async_trait]
impl OneClick for OneClickClient {
    async fn leave(&self, url: &str) -> Result<(), OneClickError> {
        let url = Url::parse(url).map_err(|_| OneClickError::Address)?;
        // A number instead of a name does not go through the resolver.
        if url.domain().is_none() {
            return Err(OneClickError::Address);
        }
        post(&self.http, url).await
    }
}

async fn post(http: &reqwest::Client, url: Url) -> Result<(), OneClickError> {
    let request = http.post(url).form(&[("List-Unsubscribe", "One-Click")]);
    let status = request.send().await?.status();
    match status.is_success() {
        true => Ok(()),
        false => Err(OneClickError::Status(status)),
    }
}

/// Finds only addresses of the public internet.
struct Public;

impl Resolve for Public {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = found.filter(|found| is_public(found.ip())).collect();
            match public.is_empty() {
                true => Err("the name belongs to a private network".into()),
                false => Ok(Box::new(public.into_iter()) as Addrs),
            }
        })
    }
}

fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            let is_special = matches!(
                (a, b, c),
                (0 | 10 | 127 | 224.., _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 168, _)
                    | (192, 0, 0 | 2)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            );
            !is_special
        }
        // Only 2000::/3 is in use. Parts of it are tunnels, which can end in
        // any IPv4 network, and examples for documents.
        IpAddr::V6(address) => match address.segments() {
            [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] => false,
            [first, ..] => first & 0xe000 == 0x2000,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn test_is_public_refuses_every_special_network() {
        for address in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "fc00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        for address in [
            "1.1.1.1",
            "100.128.0.1",
            "172.32.0.1",
            "192.0.1.1",
            "198.20.0.1",
            "223.255.255.255",
            "2001:4860:4860::8888",
            "2606:4700::1111",
        ] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
    }

    #[tokio::test]
    async fn test_leave_refuses_addresses_of_this_computer() {
        let client = OneClickClient::new().unwrap();
        for url in [
            "https://127.0.0.1/u",
            "https://[::1]/u",
            "https://2130706433/u",
            "x",
        ] {
            let error = client.leave(url).await.unwrap_err();
            assert!(matches!(error, OneClickError::Address), "{url}: {error}");
        }
        let error = client.leave("https://localhost/u").await.unwrap_err();
        assert!(error.to_string().contains("private network"), "{error}");
        assert!(client.leave("http://localhost/u").await.is_err());
    }

    /// A server that gives one answer. Returns the result and the request.
    async fn ask(answer: &'static str) -> (Result<(), OneClickError>, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/u?x=1", listener.local_addr().unwrap());
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"One-Click") {
                assert!(stream.read_buf(&mut request).await.unwrap() > 0);
            }
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        };
        let http = builder().build().unwrap();
        tokio::join!(post(&http, url.parse().unwrap()), server)
    }

    #[tokio::test]
    async fn test_post_sends_only_the_promise_and_follows_no_redirect() {
        let (result, request) = ask("HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n").await;
        result.unwrap();
        assert!(request.starts_with("POST /u?x=1 HTTP/1.1\r\n"), "{request}");
        assert!(request.ends_with("\r\n\r\nList-Unsubscribe=One-Click"));
        let lower = request.to_lowercase();
        assert!(lower.contains("content-type: application/x-www-form-urlencoded"));
        for secret in ["cookie", "authorization", "user-agent", "referer"] {
            assert!(!lower.contains(secret), "{request}");
        }

        let moved =
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n";
        let (result, _) = ask(moved).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "the list answered with HTTP status 302 Found");
    }
}
