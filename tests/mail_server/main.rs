//! The daemon against a real IMAP server and a small SMTP server that speak
//! TLS. Start it with `just test-mail-server`, which brings up Dovecot.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use postblox::auth::MailCredential;
use postblox::config::AgentsConfig;
use postblox::daemon::{Daemon, Services};
use postblox::db::{self, accounts::NewAccount, search::SearchHit};
use postblox::imap::{FetchedMessage, ImapConnector, ImapSession, LiveConnector};
use postblox::ipc::{self, Client, ClientError, Hub};
use postblox::models::{Account, Approval, AuthKind, MessageId, TransportSecurity};
use postblox::net::MailServer;
use postblox::oauth::google::GoogleOAuthHttpClient;
use postblox::one_click::OneClickClient;
use postblox::ops::{Change, Credential, Op, Role};
use postblox::secrets::file::FileSecretStore;
use postblox::smtp::LiveSubmitter;
use postblox::tools::Tool;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

mod smtp;

/// What the script of this test says about the servers.
struct Servers {
    imap: MailServer,
    tls: Arc<rustls::ServerConfig>,
}

impl Servers {
    fn from_environment() -> Self {
        use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

        let variable = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| panic!("{name} is missing: use the script"))
        };
        let directory = variable("POSTBLOX_TEST_CERTS");
        let directory = Path::new(&directory);
        let certificate = CertificateDer::from_pem_file(directory.join("tls.crt")).unwrap();
        let key = PrivateKeyDer::from_pem_file(directory.join("tls.key")).unwrap();
        let fingerprint = Sha256::digest(&certificate)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
        let address = variable("POSTBLOX_TEST_IMAP");
        let (host, port) = address.split_once(':').unwrap();
        Self {
            imap: MailServer {
                host: host.into(),
                port: port.parse().unwrap(),
                security: TransportSecurity::Tls,
                tls_fingerprint: Some(fingerprint),
            },
            tls: tls.into(),
        }
    }

    /// Another mail program on the same account.
    async fn other_client(&self, user: &str) -> Box<dyn ImapSession> {
        let password = MailCredential::Password("pass".to_string().into());
        LiveConnector
            .open(&self.imap, user, &password)
            .await
            .unwrap()
    }
}

struct Lab {
    owner: Client,
    agent: Client,
    server: ipc::Server,
    daemon: Arc<Daemon>,
    _directory: tempfile::TempDir,
}

impl Lab {
    async fn new() -> Self {
        // The first test of the process sets it for all.
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("postblox.db");
        let socket = directory.path().join("postblox.sock");
        let hub = Hub::new();
        let secrets = FileSecretStore::new(directory.path().join("secrets.bin"), "test");
        let daemon = Daemon::start(Services {
            pool: db::connect(&path).await.unwrap(),
            read_pool: db::connect_readonly(&path).await.unwrap(),
            hub: hub.clone(),
            secrets: Arc::new(secrets),
            oauth: Arc::new(GoogleOAuthHttpClient::new().unwrap()),
            imap: Arc::new(LiveConnector),
            smtp: Arc::new(LiveSubmitter),
            sync: Default::default(),
            one_click: Arc::new(OneClickClient::new().unwrap()),
            undo_time: std::time::Duration::ZERO,
            agents: AgentsConfig::default(),
        })
        .await
        .unwrap();
        let server = ipc::listen(&socket, daemon.clone(), hub).await.unwrap();
        let connect = |role| Client::connect(&socket, role, "test");
        Self {
            owner: connect(Role::Owner).await.unwrap().0,
            agent: connect(Role::Agent).await.unwrap().0,
            server,
            daemon,
            _directory: directory,
        }
    }

    async fn stop(self) {
        self.server.shutdown().await;
        self.daemon.stop().await;
    }

    async fn add(&self, account: NewAccount, password: &str) -> Result<Account, ClientError> {
        let op = Op::AccountAdd {
            account: Box::new(account),
            credential: Credential::Password {
                password: password.into(),
            },
        };
        self.owner.call(&op).await
    }

    async fn find(&self, query: &str) -> Vec<SearchHit> {
        let op = Op::MessageSearch {
            query: query.into(),
            limit: 100,
            offset: 0,
        };
        self.owner.call(&op).await.unwrap()
    }

    /// Wait for mail that the daemon gets by itself.
    async fn wait_for(&self, query: &str) -> SearchHit {
        for _ in 0..200 {
            if let Some(hit) = self.find(query).await.pop() {
                return hit;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("nothing came for {query}");
    }

    async fn change(&self, change: Change) {
        let answer: Value = self.owner.call(&Op::Change(change)).await.unwrap();
        assert_eq!(answer["status"], "done", "{answer}");
    }

    async fn agent(&self, tool: Value) -> Value {
        let tool: Tool = serde_json::from_value(tool).unwrap();
        self.agent.call(&tool.into_op().unwrap()).await.unwrap()
    }
}

fn account(user: &str, imap: &MailServer, smtp: &MailServer) -> NewAccount {
    NewAccount {
        email: user.into(),
        display_name: Some("Zoë Müller".into()),
        auth_kind: AuthKind::Password,
        imap_host: imap.host.clone(),
        imap_port: imap.port.into(),
        imap_security: imap.security,
        smtp_host: smtp.host.clone(),
        smtp_port: smtp.port.into(),
        smtp_security: smtp.security,
        tls_fingerprint: imap.tls_fingerprint.clone(),
        username: None,
        server_saves_sent: false,
    }
}

fn mail(subject: &str) -> Vec<u8> {
    format!(
        "Message-ID: <{subject}@example.com>\r\nFrom: Ann <ann@example.com>\r\n\
         To: me@example.com\r\nSubject: {subject}\r\nDate: Sun, 20 Dec 2026 10:00:00 +0000\r\n\
         \r\nBody of {subject}\r\n"
    )
    .into_bytes()
}

/// All messages that the server has in a folder.
async fn on_server(client: &mut Box<dyn ImapSession>, folder: &str) -> Vec<FetchedMessage> {
    client.select(folder).await.unwrap();
    let uids = client.uids().await.unwrap();
    match uids.is_empty() {
        true => Vec::new(),
        false => client.fetch(&uids).await.unwrap(),
    }
}

fn subjects(messages: &[FetchedMessage]) -> Vec<String> {
    let subject = |message: &FetchedMessage| {
        let text = String::from_utf8_lossy(&message.raw).into_owned();
        let line = text.lines().find_map(|line| line.strip_prefix("Subject: "));
        line.unwrap_or_default().to_string()
    };
    messages.iter().map(subject).collect()
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_account_is_stored_only_when_both_servers_accept_it() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls).await;
    let lab = Lab::new().await;
    let good = account("check@example.com", &servers.imap, &smtp.address);

    let wrong_password = lab.add(good.clone(), "wrong").await.unwrap_err();
    assert!(
        wrong_password.to_string().contains("did not accept"),
        "{wrong_password}"
    );

    let mut unknown = good.clone();
    unknown.tls_fingerprint = None;
    let refused = lab.add(unknown, "pass").await.unwrap_err().to_string();
    let fingerprint = servers.imap.tls_fingerprint.as_deref().unwrap();
    assert!(refused.contains(fingerprint), "{refused}");

    let mut other = good.clone();
    other.tls_fingerprint = Some("00".repeat(32));
    assert!(lab.add(other, "pass").await.is_err());

    let mut closed = good.clone();
    closed.smtp_port = 1;
    let no_smtp = lab.add(closed, "pass").await.unwrap_err().to_string();
    assert!(no_smtp.contains("127.0.0.1:1:"), "{no_smtp}");

    let accounts: Vec<Account> = lab.owner.call(&Op::AccountList {}).await.unwrap();
    assert!(accounts.is_empty());
    lab.add(good, "pass").await.unwrap();
    lab.stop().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_mail_stays_the_same_on_the_server_and_in_postblox() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls).await;
    let user = "sync@example.com";
    let mut other = servers.other_client(user).await;
    for subject in ["first", "second"] {
        other.append("INBOX", &mail(subject)).await.unwrap();
    }
    let uids = [1, 2];
    let seen = ["\\Seen".to_string()];
    other.select("INBOX").await.unwrap();
    other.store_flags(&uids, &[], &seen).await.unwrap();

    let lab = Lab::new().await;
    let new = account(user, &servers.imap, &smtp.address);
    lab.add(new, "pass").await.unwrap();
    let first = lab.wait_for("subject:first").await.message;
    let second = lab.wait_for("subject:second").await.message;
    for message in on_server(&mut other, "INBOX").await {
        let is_read = message.flags.as_slice().iter().any(|flag| flag == "\\Seen");
        assert!(!is_read, "reading mail into postblox marked it as read");
    }

    other.append("INBOX", &mail("pushed")).await.unwrap();
    let pushed = lab.wait_for("subject:pushed").await.message;

    lab.change(Change::Mark {
        ids: vec![first.id],
        read: Some(true),
        starred: Some(true),
    })
    .await;
    let flags = on_server(&mut other, "INBOX").await.swap_remove(0).flags;
    for flag in ["\\Seen", "\\Flagged"] {
        assert!(
            flags.as_slice().iter().any(|have| have == flag),
            "{flags:?}"
        );
    }

    let ids: Vec<MessageId> = vec![second.id, pushed.id];
    lab.change(Change::Archive { ids: ids.clone() }).await;
    assert_eq!(subjects(&on_server(&mut other, "INBOX").await), ["first"]);
    let archive = subjects(&on_server(&mut other, "Archive").await);
    assert_eq!(archive, ["second", "pushed"]);
    let folder = "inbox".to_string();
    lab.change(Change::Move { ids, folder }).await;
    assert!(on_server(&mut other, "Archive").await.is_empty());

    lab.change(Change::Trash {
        ids: vec![first.id],
    })
    .await;
    lab.change(Change::Purge {
        ids: vec![first.id],
    })
    .await;
    assert!(on_server(&mut other, "Trash").await.is_empty());

    other.select("INBOX").await.unwrap();
    let uids = other.uids().await.unwrap();
    other.expunge(&uids).await.unwrap();
    for _ in 0..200 {
        if lab.find("in:inbox").await.is_empty() {
            other.logout().await;
            return lab.stop().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("mail that another program deleted is still in postblox");
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_mail_that_arrives_during_a_download_is_not_late() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls).await;
    let user = "busy@example.com";
    let lab = Lab::new().await;
    let new = account(user, &servers.imap, &smtp.address);
    lab.add(new, "pass").await.unwrap();
    let mut other = servers.other_client(user).await;
    for round in 0..8 {
        let mut large = mail(&format!("large{round}"));
        large.extend(b"0123456789\r\n".repeat(200_000));
        other.append("INBOX", &large).await.unwrap();
        for part in 0..10 {
            let small = mail(&format!("small{round}x{part}"));
            other.append("INBOX", &small).await.unwrap();
        }
        lab.wait_for(&format!("subject:small{round}x9")).await;
    }
    other.logout().await;
    lab.stop().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_agent_mail_leaves_after_the_approval_and_is_kept_in_sent() {
    let servers = Servers::from_environment();
    for (user, security) in [
        ("tls@example.com", TransportSecurity::Tls),
        ("starttls@example.com", TransportSecurity::Starttls),
    ] {
        let mut smtp = smtp::start(&servers, security).await;
        let lab = Lab::new().await;
        let new = account(user, &servers.imap, &smtp.address);
        lab.add(new, "pass").await.unwrap();
        let file = lab._directory.path().join("größe.txt");
        std::fs::write(&file, "12 cm").unwrap();
        let draft = lab
            .agent(json!({"name": "draft", "arguments": {
                "to": ["Ann <ann@example.com>"],
                "bcc": ["hidden@example.com"],
                "subject": "Grüße 🎄",
                "text": "Hallo Ann,\n.\nFrom here on\n",
                "attach": [file],
            }}))
            .await;
        let send = json!({"name": "send", "arguments": {"id": draft["id"]}});
        let asked = lab.agent(send).await;
        assert_eq!(asked["status"], "pending_approval", "{asked}");
        assert!(smtp.messages.try_recv().is_err());

        let id = serde_json::from_value(asked["approval_id"].clone()).unwrap();
        let decide = Op::ApprovalDecide { id, approve: true };
        let _: Approval = lab.owner.call(&decide).await.unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(10), smtp.messages.recv());
        let sent = sent.await.unwrap().unwrap();
        assert_eq!(sent.from, user);
        assert_eq!(sent.to, ["ann@example.com", "hidden@example.com"]);
        let text = String::from_utf8(sent.data).unwrap();
        assert!(!text.contains("hidden@example.com"), "{text}");
        let parsed = postblox::mail::parser::parse(text.as_bytes()).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("Grüße 🎄"));
        assert_eq!(parsed.attachments[0].filename, "größe.txt");

        lab.wait_for("in:sent").await;
        let mut other = servers.other_client(user).await;
        assert_eq!(on_server(&mut other, "Sent").await.len(), 1);
        other.logout().await;
        lab.stop().await;
    }
}
