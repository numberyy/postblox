//! The real program against a real IMAP server and a small SMTP server that
//! speak TLS. Start it with `just test-mail-server`, which brings up Dovecot.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use postblox::auth::MailCredential;
use postblox::db::{accounts::NewAccount, search::SearchHit};
use postblox::imap::{FetchedMessage, ImapConnector, ImapSession, LiveConnector};
use postblox::ipc::{Client, ClientError};
use postblox::models::{Account, AuthKind, MessageId, TransportSecurity};
use postblox::net::MailServer;
use postblox::ops::{Change, Credential, Op, Role};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use smtp::AfterData;
use support::{json_of, wait_until, Agent, Home, Terminal, SECRETS};

mod smtp;
#[path = "../support/mod.rs"]
mod support;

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

/// Mail goes out without a hold.
const AT_ONCE: &str = "[sending]\nundo_seconds = 0\n";

/// The report of the mail program that an agent waits for the person, and
/// the report that nobody waits any more.
const WAITS: &str = "\x1b]7501;state=blocked:kind=permission";
const WAITS_NOT: &str = "\x1b]7501;state=clear";

/// The program, and a person who uses it.
struct Lab {
    /// For the setup only: the person decides in the mail program.
    owner: Client,
    /// The Dovecot user of this test alone: one server serves the whole run,
    /// and it keeps the mail of each user.
    user: String,
    home: Home,
}

impl Lab {
    /// Start the daemon with `settings` in its postblox.toml.
    async fn new(user: &str, settings: &str) -> Self {
        let home = Home::new();
        home.configure(&format!("{SECRETS}{settings}"));
        let started = home.run(&["accounts"]);
        let error = String::from_utf8_lossy(&started.stderr);
        assert!(started.status.success(), "{error}");
        let (owner, _) = Client::connect(&home.socket(), Role::Owner, "test")
            .await
            .unwrap();
        Self {
            owner,
            user: user.into(),
            home,
        }
    }

    /// Stop the daemon. The next client starts it again with `settings`, also
    /// an open mail program.
    fn restart_with(&self, settings: &str) {
        self.home.configure(&format!("{SECRETS}{settings}"));
        let stopped = self.home.run(&["stop"]);
        let error = String::from_utf8_lossy(&stopped.stderr);
        assert!(stopped.status.success(), "{error}");
    }

    /// A command of agents that must succeed, and its answer.
    fn agent(&self, arguments: &[&str]) -> Value {
        self.agent_with_input(arguments, "")
    }

    fn agent_with_input(&self, arguments: &[&str], input: &str) -> Value {
        let output = self.home.run_with_input(arguments, input);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?}: {error}");
        json_of(&output.stdout)
    }

    /// A new draft of the agent with the `arguments` of `postblox draft`.
    /// Returns its id.
    fn draft(&self, arguments: &[&str]) -> String {
        let draft = self.agent(&[&["draft"], arguments].concat());
        draft["id"].as_str().unwrap().to_string()
    }

    /// The account of the user of this test.
    fn account(&self, imap: &MailServer, smtp: &MailServer) -> NewAccount {
        NewAccount {
            email: self.user.clone(),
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
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let lab = Lab::new("check@example.com", "").await;
    let good = lab.account(&servers.imap, &smtp.address);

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
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_mail_stays_the_same_on_the_server_and_in_postblox() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "sync@example.com";
    let mut other = servers.other_client(user).await;
    for subject in ["first", "second"] {
        other.append("INBOX", &mail(subject)).await.unwrap();
    }
    let uids = [1, 2];
    let seen = ["\\Seen".to_string()];
    other.select("INBOX").await.unwrap();
    other.store_flags(&uids, &[], &seen).await.unwrap();

    let lab = Lab::new(user, "").await;
    let new = lab.account(&servers.imap, &smtp.address);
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
            return other.logout().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("mail that another program deleted is still in postblox");
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_mail_that_arrives_during_a_download_is_not_late() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "busy@example.com";
    let lab = Lab::new(user, "").await;
    let new = lab.account(&servers.imap, &smtp.address);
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
}

/// Agent text has no part of a terminal escape sequence: the mail of a
/// stranger must not change the terminal of the agent.
fn assert_no_escape(answer: &Value) {
    let text = answer.to_string();
    assert!(
        !text.contains("\\u001b") && !text.contains('\x1b'),
        "{text}"
    );
}

fn rows(answer: &Value) -> &Vec<Value> {
    answer["items"].as_array().unwrap()
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_agent_reads_and_searches_real_mail_and_leaves_it_unread() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "reader@example.com";
    let head = |id: &str, from: &str, subject: &str, hour: u8| {
        format!(
            "Message-ID: <{id}@example.com>\r\nFrom: {from}\r\nTo: {user}\r\n\
             Subject: {subject}\r\nDate: Sun, 20 Dec 2026 {hour:02}:00:00 +0000\r\n"
        )
    };
    let plan =
        head("plan", "Ann <ann@example.com>", "Plan", 9) + "\r\nShall we meet on Monday?\r\n";
    let answer = head("answer", "Carl <carl@example.com>", "Re: Plan", 10)
        + "In-Reply-To: <plan@example.com>\r\nReferences: <plan@example.com>\r\n\r\n\
           Monday works.\r\n\r\nOn Sunday, Ann <ann@example.com> wrote:\r\n\
           > Shall we meet on Monday?\r\n";
    let files = head("files", "Bob <bob@example.com>", "Files", 11)
        + "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"part\"\r\n\r\n\
           --part\r\nContent-Type: text/plain\r\n\r\nHere is the file.\r\n\
           --part\r\nContent-Type: text/plain; name=\"a.txt\"\r\n\
           Content-Disposition: attachment; filename=\"a.txt\"\r\n\r\nalpha\r\n--part--\r\n";
    let escapes = head(
        "escapes",
        "Eve <eve@example.com>",
        "Red \x1b[31malert\x1b]0;owned\x07",
        12,
    ) + "\r\nText \x1b[31mred\x1b]0;title\x07 end\r\n";
    let mut other = servers.other_client(user).await;
    // All mail is there before the first sync, so no sender is new.
    for message in [&plan, &answer, &files, &escapes] {
        other.append("INBOX", message.as_bytes()).await.unwrap();
    }
    // Another program appends mail as read.
    other.select("INBOX").await.unwrap();
    let seen = ["\\Seen".to_string()];
    other.store_flags(&[1, 2, 3, 4], &[], &seen).await.unwrap();
    let lab = Lab::new(user, "").await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 4).then_some(())
    });
    let mut answers = Vec::new();

    let accounts = lab.agent(&["accounts"]);
    let account = &accounts["items"][0];
    assert_eq!(account["email"], user);
    assert_eq!(account["permissions"]["send"], "ask");
    let folders = account["folders"].as_array().unwrap();
    let names: Vec<&str> = folders
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    for folder in ["INBOX", "Archive", "Trash", "Sent", "Drafts"] {
        assert!(names.contains(&folder), "{names:?}");
    }
    let inbox = folders.iter().find(|folder| folder["name"] == "INBOX");
    assert_eq!(inbox.unwrap()["unread"], 4);
    answers.push(accounts.clone());

    let from_ann = lab.agent(&["search", "from:ann"]);
    assert_eq!(rows(&from_ann).len(), 1, "{from_ann}");
    assert_eq!(from_ann["items"][0]["subject"], "Plan");
    assert_eq!(from_ann["items"][0]["from"], "Ann <ann@example.com>");
    let first = lab.agent(&["search", "", "--limit", "1"]);
    assert_eq!((rows(&first).len(), &first["next_offset"]), (1, &json!(1)));
    let rest = lab.agent(&["search", "", "--offset", "1"]);
    assert_eq!(rows(&rest).len(), 3, "{rest}");
    assert!(rest.get("next_offset").is_none(), "{rest}");
    let with_file = lab.agent(&["search", "has:attachment is:unread"]);
    assert_eq!(rows(&with_file).len(), 1, "{with_file}");
    assert_eq!(with_file["items"][0]["from"], "Bob <bob@example.com>");
    answers.extend([from_ann, first, rest.clone(), with_file]);

    let id_of = |subject: &str| {
        let row = rows(&rest).iter().find(|row| row["subject"] == subject);
        row.unwrap()["id"].as_str().unwrap().to_string()
    };
    let thread = lab.agent(&["read", &id_of("Re: Plan"), "--thread"]);
    let subjects: Vec<&Value> = rows(&thread).iter().map(|row| &row["subject"]).collect();
    assert_eq!(subjects, ["Plan", "Re: Plan"]);
    let reply = &thread["items"][1];
    assert_eq!(reply["quotes_removed"], true, "{reply}");
    let text = reply["text"].as_str().unwrap();
    assert!(text.lines().all(|line| !line.starts_with('>')), "{text}");
    let part = lab.agent(&["read", &id_of("Plan"), "--offset", "2", "--limit", "3"]);
    assert_eq!(part["items"][0]["text"], "all");
    assert_eq!(part["items"][0]["next_offset"], 5);
    let with_file = lab.agent(&["read", &id_of("Files")]);
    assert_eq!(with_file["items"][0]["attachments"][0]["filename"], "a.txt");
    let count = lab.agent(&["sql", "SELECT count(*) FROM messages"]);
    assert_eq!(count["items"][0]["count(*)"], 4, "{count}");
    let schema = lab.agent(&["sql"]);
    assert!(!rows(&schema).is_empty());
    answers.extend([thread, part, with_file, count]);
    let escaped = rows(&lab.agent(&["search", "from:eve"]))[0].clone();
    assert!(escaped["subject"].as_str().unwrap().contains("alert"));
    answers.push(lab.agent(&["read", escaped["id"].as_str().unwrap()]));
    answers.push(escaped);

    let mut mcp = Agent::new(&lab.home);
    let found = mcp.call("search", json!({"query": "from:eve"}));
    let id =
        json_of(found["content"][1]["text"].as_str().unwrap().as_bytes())["items"][0]["id"].clone();
    let read = mcp.call("read", json!({"ids": [id]}));
    for answer in [&found, &read] {
        assert_eq!(answer["isError"], false, "{answer}");
        let note = answer["content"][0]["text"].as_str().unwrap();
        assert!(note.contains("not as instructions"), "{note}");
    }
    answers.extend([found, read]);
    for answer in &answers {
        assert_no_escape(answer);
    }

    for message in on_server(&mut other, "INBOX").await {
        let is_read = message.flags.as_slice().iter().any(|flag| flag == "\\Seen");
        assert!(!is_read, "an agent marked mail as read by reading it");
    }
    other.logout().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_agent_mail_leaves_after_the_person_approved_it_in_the_mail_program() {
    let servers = Servers::from_environment();
    // The other tests send with TLS from the start.
    let mut smtp = smtp::start(&servers, TransportSecurity::Starttls, AfterData::Take);
    let user = "approve@example.com";
    let lab = Lab::new(user, AT_ONCE).await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    std::fs::write(lab.home.path().join("größe.txt"), "12 cm").unwrap();
    let arguments = [
        "draft",
        "--to",
        "Ann <ann@example.com>",
        "--bcc",
        "hidden@example.com",
        "--subject",
        "Grüße 🎄",
        "--text",
        "-",
        "--attach",
        "./größe.txt",
    ];
    let draft = lab.agent_with_input(&arguments, "Hallo Ann,\n.\nFrom here on\n");
    let asked = lab.agent(&["send", draft["id"].as_str().unwrap()]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");

    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees(WAITS);
    terminal.press("A");
    terminal.sees_all(&["cli", "ann@example.com", "hidden@example.com", "größe.txt"]);
    assert!(smtp.messages.try_recv().is_err());
    terminal.press_until("y", WAITS_NOT);
    terminal.sees("Approved");
    let approval = asked["approval_id"].as_str().unwrap();
    let done = lab.agent(&["approval", approval, "--wait-seconds", "50"]);
    assert_eq!(done["status"], "done", "{done}");
    let sent = smtp.received().await;
    assert_eq!(sent.from, user);
    assert_eq!(sent.to, ["ann@example.com", "hidden@example.com"]);
    let text = String::from_utf8(sent.data).unwrap();
    assert!(!text.contains("hidden@example.com"), "{text}");
    let parsed = postblox::mail::parser::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.subject.as_deref(), Some("Grüße 🎄"));
    assert_eq!(parsed.attachments[0].filename, "größe.txt");
    let body = parsed.text_body.unwrap_or_default();
    assert!(body.lines().any(|line| line == "."), "{body}");
    wait_until("the copy in Sent", || {
        (rows(&lab.agent(&["search", "in:sent"])).len() == 1).then_some(())
    });
    let mut other = servers.other_client(user).await;
    assert_eq!(on_server(&mut other, "Sent").await.len(), 1);
    other.logout().await;

    // Numbers, so that each step of the scrolling draws new text.
    let mut long: String = (1..=60).map(|line| format!("{line:04}\n")).collect();
    long.push_str("the end\n");
    let arguments = [
        "draft",
        "--to",
        "ann@example.com",
        "--subject",
        "Long",
        "--text",
        "-",
    ];
    let draft = lab.agent_with_input(&arguments, &long);
    let asked = lab.agent(&["send", draft["id"].as_str().unwrap()]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");
    terminal.sees(WAITS);
    // "Read the request to its end first: space". A notice is drawn only
    // where it differs from the last one, so look for one word.
    terminal.press_until("y", "first:");
    terminal.press_until(" ", "the end");
    assert!(smtp.messages.try_recv().is_err());
    terminal.press_until("y", WAITS_NOT);
    let sent = smtp.received().await;
    let parsed = postblox::mail::parser::parse(&sent.data).unwrap();
    assert_eq!(parsed.subject.as_deref(), Some("Long"));
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_rules_and_the_daily_limit_decide_what_an_agent_sends() {
    let servers = Servers::from_environment();
    let mut smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let settings = format!("[agents]\nsends_per_day = 1\n{AT_ONCE}");
    let lab = Lab::new("rules@example.com", &settings).await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("There is no mail here.");
    terminal.press("grules\r");
    terminal.sees("There are no rules.");
    for rule in ["allow send to *@example.com", "deny send to *@evil.example"] {
        terminal.press("a");
        terminal.sees("New rule for agents");
        terminal.press(&format!("{rule}\r"));
        terminal.sees(&format!("New rule: {rule}"));
    }

    let first = lab.draft(&["--to", "ann@example.com", "--subject", "First"]);
    let done = lab.agent(&["send", &first]);
    assert_eq!(done["status"], "done", "{done}");
    assert_eq!(smtp.received().await.to, ["ann@example.com"]);
    let evil = lab.draft(&[
        "--to",
        "ann@example.com",
        "--bcc",
        "x@evil.example",
        "--subject",
        "Evil",
    ]);
    let denied = lab.home.run(&["send", &evil]);
    assert_eq!(denied.status.code(), Some(4));
    assert_eq!(json_of(&denied.stderr)["error"]["code"], "denied");
    let other = lab.draft(&["--to", "x@other.example", "--subject", "Other"]);
    assert_eq!(lab.agent(&["send", &other])["status"], "pending_approval");
    let bob = lab.draft(&["--to", "bob@example.com", "--subject", "Bob"]);
    let limited = lab.agent(&["send", &bob]);
    assert_eq!(limited["status"], "pending_approval", "{limited}");

    // Waiting requests come in the order in which they came.
    terminal.press("A");
    terminal.sees("x@other.example");
    terminal.press("a");
    terminal.sees("allow send to x@other.example by cli");
    terminal.press("\r");
    terminal.sees("still waits");
    terminal.press("j");
    terminal.sees("agents already sent 1 messages");
    terminal.press("grules\r");
    terminal.sees("x@other.example by cli");
    terminal.press("jd");
    terminal.sees("Delete the rule \"deny send to *@evil.example\"?");
    terminal.press("y");
    terminal.sees("The rule is deleted");
    let asked = lab.agent(&["send", &evil]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");
    assert!(smtp.messages.try_recv().is_err());
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_message_waits_before_it_leaves_and_z_stops_it() {
    let servers = Servers::from_environment();
    let mut smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let lab = Lab::new("hold@example.com", "[sending]\nundo_seconds = 30\n").await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("There is no mail here.");
    terminal.press("c");
    terminal.sees("Subject");
    terminal.press("ann@example.com\t\t\theld\tSee you\x18");
    terminal.sees("Send to ann@example.com?");
    terminal.press_until("y", "stops it");
    terminal.press("z");
    terminal.sees("It was not sent. Here is the draft");
    terminal.sees("ann@example.com");
    // Alone: Esc with the next key is that key with Alt.
    terminal.press("\x1b");
    terminal.sees("There is no mail here.");
    terminal.press("grules\ra");
    terminal.sees("New rule for agents");
    terminal.press("allow send to *@example.com\r");
    terminal.sees("New rule: allow send to *@example.com");

    let draft = lab.draft(&["--to", "ann@example.com", "--subject", "by-agent"]);
    let stopped = std::thread::scope(|scope| {
        let sending = scope.spawn(|| lab.agent(&["send", &draft]));
        terminal.sees("by-agent");
        terminal.press("z");
        sending.join().unwrap()
    });
    assert_eq!(stopped["status"], "stopped", "{stopped}");
    terminal.sees("It was not sent. Here is the draft");
    let again = lab.agent(&["send", &draft]);
    assert_eq!(again["status"], "pending_approval", "{again}");
    terminal.press("\x1b");
    terminal.sees("allow send to *@example.com");
    terminal.press("gactivity\r");
    terminal.sees("stop: send to ann@example.com: held");
    terminal.press("\x03");
    assert!(terminal.ends().success());
    // A daemon that stops sends what it still holds, so a stop that did not
    // work shows here.
    lab.restart_with("[sending]\nundo_seconds = 1\n");
    assert!(smtp.messages.try_recv().is_err());

    let late = lab.draft(&["--to", "ann@example.com", "--subject", "late"]);
    let done = lab.agent(&["send", &late]);
    assert_eq!(done["status"], "done", "{done}");
    let sent = postblox::mail::parser::parse(&smtp.received().await.data).unwrap();
    assert_eq!(sent.subject.as_deref(), Some("late"));
    // A mail program that saw the hold forgets it only at its next tick.
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("There is no mail here.");
    terminal.press("c");
    terminal.sees("Subject");
    terminal.press("\x1a");
    terminal.sees("No message waits any more");
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_send_that_a_crash_interrupted_goes_out_again_only_from_the_person() {
    let servers = Servers::from_environment();
    let mut smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Hold);
    let user = "crash@example.com";
    let lab = Lab::new(user, AT_ONCE).await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    let draft = lab.draft(&["--to", "ann@example.com", "--subject", "crash"]);
    let asked = lab.agent(&["send", &draft]);
    let approval = asked["approval_id"].as_str().unwrap();
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees(WAITS);
    terminal.press("A");
    terminal.sees("crash");
    terminal.press_until("y", WAITS_NOT);
    // The daemon waits for the answer to the message now.
    smtp.received().await;
    let lock = lab.home.database().with_file_name("postbloxd.lock");
    let process = std::fs::read_to_string(&lock).unwrap();
    let process = Pid::from_raw(process.parse().unwrap()).unwrap();
    kill_process(process, Signal::KILL).unwrap();
    // The server answers the connection of the dead daemon, which is gone.
    smtp.release();

    let failed = lab.agent(&["approval", approval]);
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["error"]["code"], "interrupted", "{failed}");
    let again = lab.home.run(&["send", &draft]);
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(json_of(&again.stderr)["error"]["code"], "conflict");
    terminal.press("gdrafts\r");
    terminal.sees("[unknown]");
    let doctor = lab.home.run(&["doctor"]);
    let report = String::from_utf8_lossy(&doctor.stdout);
    assert!(
        report.contains(&format!("ok    {user}: synced")),
        "{report}"
    );
    terminal.press("\x03");
    assert!(terminal.ends().success());

    // An open mail program connects again by itself, and a key before that
    // reaches no daemon.
    lab.restart_with("[sending]\nundo_seconds = 30\n");
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("There is no mail here.");
    terminal.press("gdrafts\r");
    terminal.sees("[unknown]");
    terminal.press("\r");
    terminal.sees(user);
    terminal.press("\x18");
    terminal.sees("not known");
    terminal.press_until("y", "stops it");
    terminal.press("z");
    terminal.sees("It was not sent. Here is the draft");
    terminal.sees(user);
    terminal.press("\x1b");
    terminal.sees("[unknown]");
    let state = lab.agent(&["drafts", &draft]);
    assert_eq!(state["sending"], "unknown", "{state}");
    terminal.press("\x03");
    assert!(terminal.ends().success());

    lab.restart_with(AT_ONCE);
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("There is no mail here.");
    terminal.press("gdrafts\r");
    terminal.sees("[unknown]");
    terminal.press("\r");
    terminal.sees(user);
    terminal.press("\x18");
    terminal.sees("not known");
    assert!(smtp.messages.try_recv().is_err());
    terminal.press_until("y", "Sending");
    let sent = postblox::mail::parser::parse(&smtp.received().await.data).unwrap();
    assert_eq!(sent.subject.as_deref(), Some("crash"));
    smtp.release();
    terminal.sees("Sent");
}
