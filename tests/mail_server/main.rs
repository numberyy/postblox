//! The real program against a real IMAP server and a small SMTP server that
//! speak TLS. Start it with `just test-mail-server`, which brings up Dovecot.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use postblox::auth::MailCredential;
use postblox::db::{accounts::NewAccount, search::SearchHit};
use postblox::imap::{FetchedMessage, ImapConnector, ImapSession, LiveConnector};
use postblox::ipc::{Client, ClientError};
use postblox::models::{Account, AuditEntry, AuthKind, TransportSecurity};
use postblox::net::MailServer;
use postblox::ops::{Credential, Op, Role};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use smtp::AfterData;
use support::{json_of, wait_until, Agent, Home, Lines, Terminal, SECRETS, WAIT};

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

fn subject_of(message: &FetchedMessage) -> String {
    let text = String::from_utf8_lossy(&message.raw).into_owned();
    let line = text.lines().find_map(|line| line.strip_prefix("Subject: "));
    line.unwrap_or_default().to_string()
}

fn find<'a>(messages: &'a [FetchedMessage], subject: &str) -> Option<&'a FetchedMessage> {
    messages
        .iter()
        .find(|message| subject_of(message) == subject)
}

fn has_flag(message: &FetchedMessage, flag: &str) -> bool {
    message.flags.as_slice().iter().any(|have| have == flag)
}

/// Wait until the messages of `folder` pass `check`, for a change that the
/// program makes on the server.
async fn wait_on_server(
    client: &mut Box<dyn ImapSession>,
    folder: &str,
    what: &str,
    check: impl Fn(&[FetchedMessage]) -> bool,
) {
    let deadline = Instant::now() + WAIT;
    loop {
        let messages = on_server(client, folder).await;
        if check(&messages) {
            return;
        }
        let subjects: Vec<String> = messages.iter().map(subject_of).collect();
        assert!(
            Instant::now() < deadline,
            "{what} did not happen in {WAIT:?}: {folder} has {subjects:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until the message with `subject` is in `to` and no longer in `from`.
async fn wait_moved(client: &mut Box<dyn ImapSession>, subject: &str, from: &str, to: &str) {
    let what = format!("the move of {subject} from {from}");
    let is_in = |messages: &[FetchedMessage]| find(messages, subject).is_some();
    wait_on_server(client, to, &what, is_in).await;
    wait_on_server(client, from, &what, |messages| !is_in(messages)).await;
}

/// Search in the mail program, from any page. Wait for its first screen
/// before: until then, the terminal reads ctrl-u as "delete the line".
fn search(terminal: &mut Terminal, query: &str) {
    // ctrl-u: the prompt starts with the search that is shown.
    terminal.press(&format!("/\x15{query}\r"));
}

/// `postblox watch`, after it said that it waits for new mail.
struct Watch {
    child: Child,
    output: Lines,
}

impl Watch {
    fn start(home: &Home) -> Self {
        let mut child = home
            .command(&["watch"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut errors = Lines::new(child.stderr.take().unwrap());
        assert_eq!(errors.next_line(), "postblox: waiting for new mail");
        Self {
            output: Lines::new(child.stdout.take().unwrap()),
            child,
        }
    }

    /// The next message that it printed.
    fn next(&mut self) -> Value {
        json_of(self.output.next_line().as_bytes())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Both fail only when it has ended.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
        let is_read = has_flag(&message, "\\Seen");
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
    // The kill takes a moment, and a command before its end reaches the dying
    // daemon.
    wait_until("the end of the daemon", || {
        UnixStream::connect(lab.home.socket())
            .is_err()
            .then_some(())
    });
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

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_changes_from_keys_and_from_agents_reach_the_server() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "changes@example.com";
    let mut other = servers.other_client(user).await;
    for subject in ["one", "two", "three", "four", "five"] {
        other.append("INBOX", &mail(subject)).await.unwrap();
    }
    // Another program appends mail as read.
    other.select("INBOX").await.unwrap();
    let seen = ["\\Seen".to_string()];
    other
        .store_flags(&[1, 2, 3, 4, 5], &[], &seen)
        .await
        .unwrap();
    let lab = Lab::new(user, "").await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 5).then_some(())
    });
    let id_of = |subject: &str| {
        let found = lab.agent(&["search", &format!("subject:{subject}")]);
        rows(&found)[0]["id"].as_str().unwrap().to_string()
    };

    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("Body of one");
    search(&mut terminal, "subject:one");
    terminal.sees("[INBOX] one");
    terminal.press("s");
    terminal.sees("Star added");
    terminal.press("u");
    terminal.sees("Marked as read");
    wait_on_server(&mut other, "INBOX", "star and read", |messages| {
        find(messages, "one")
            .is_some_and(|one| has_flag(one, "\\Flagged") && has_flag(one, "\\Seen"))
    })
    .await;
    terminal.press("e");
    // The change is done when the program offers to undo it.
    terminal.sees("Archived: 1 message. Undo: z");
    wait_moved(&mut other, "one", "INBOX", "Archive").await;
    terminal.press("z");
    // The list loads again, with the message in its old folder.
    terminal.sees_all(&["Undone", "[INBOX] one"]);
    wait_moved(&mut other, "one", "Archive", "INBOX").await;
    terminal.press("m");
    terminal.sees("Move to");
    terminal.press("archive\r");
    terminal.sees("Moved to Archive: 1 message");
    wait_moved(&mut other, "one", "INBOX", "Archive").await;

    search(&mut terminal, "subject:two");
    terminal.sees("[INBOX] two");
    terminal.press("d");
    terminal.sees("Moved to the trash: 1 message");
    wait_moved(&mut other, "two", "INBOX", "Trash").await;
    terminal.press("gtrash\r");
    terminal.sees("Body of two");
    terminal.press("d");
    terminal.sees("Delete 1 message for good?");
    terminal.press("y");
    terminal.sees("Deleted: 1 message");
    wait_on_server(&mut other, "Trash", "purge", |messages| {
        find(messages, "two").is_none()
    })
    .await;
    search(&mut terminal, "subject:three");
    terminal.sees("[INBOX] three");
    terminal.press("!");
    terminal.sees("Moved to spam: 1 message");
    wait_moved(&mut other, "three", "INBOX", "Junk").await;

    terminal.press("grules\r");
    terminal.sees("There are no rules.");
    terminal.press("a");
    terminal.sees("New rule for agents");
    terminal.press("allow change\r");
    terminal.sees("New rule: allow change");
    let four = id_of("four");
    let archived = lab.agent(&["archive", &four, &id_of("five")]);
    assert_eq!(archived, json!({"status": "done", "changed": 2}));
    for subject in ["four", "five"] {
        wait_moved(&mut other, subject, "INBOX", "Archive").await;
    }
    let asked = lab.agent(&["trash", &four]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");
    terminal.press("A");
    terminal.sees("move to the trash");
    terminal.press_until("y", "Approved");
    wait_moved(&mut other, "four", "Archive", "Trash").await;

    terminal.press("gactivity\r");
    terminal.sees("approved by you");
    let marked = lab.agent(&["mark", &id_of("one"), "--read", "false"]);
    assert_eq!(marked["changed"], 1, "{marked}");
    terminal.sees("mark as unread: one");
    wait_on_server(&mut other, "Archive", "unread by the agent", |messages| {
        find(messages, "one").is_some_and(|one| !has_flag(one, "\\Seen"))
    })
    .await;
    other.logout().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_new_mail_arrives_by_itself_for_the_person_and_for_agents() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "arrive@example.com";
    let mut other = servers.other_client(user).await;
    for subject in ["first", "second"] {
        other.append("INBOX", &mail(subject)).await.unwrap();
    }
    let lab = Lab::new(user, "").await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 2).then_some(())
    });
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("Body of first");
    let mut watch = Watch::start(&lab.home);

    other.append("INBOX", &mail("pushed")).await.unwrap();
    terminal.sees("pushed");
    // Mail of the first sync came first, so it would be printed first.
    let new = watch.next();
    assert_eq!(new["subject"], "pushed", "{new}");
    assert!(
        new["text"].as_str().unwrap().contains("Body of pushed"),
        "{new}"
    );

    let first = on_server(&mut other, "INBOX").await;
    let first = find(&first, "first").unwrap().uid;
    other.expunge(&[first]).await.unwrap();
    let report = lab.agent(&["sync"]);
    for count in ["added", "removed", "updated", "failed"] {
        assert!(report[count].is_u64(), "{report}");
    }
    wait_until("the end of the deleted message", || {
        let left = lab.agent(&["search", ""]);
        let subjects: Vec<&Value> = rows(&left).iter().map(|row| &row["subject"]).collect();
        (subjects == ["pushed", "second"]).then_some(())
    });
    other.logout().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_rules_hide_mail_from_agents_by_person_or_subject() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "hide@example.com";
    let message = |id: &str, from: &str, to: &str, subject: &str| {
        format!(
            "Message-ID: <{id}@example.com>\r\nFrom: {from}\r\nTo: {to}\r\nSubject: {subject}\r\n\
             Date: Sun, 20 Dec 2026 10:00:00 +0000\r\n"
        )
    };
    let walrus = message("walrus", "Ann <ann@example.com>", user, "Walrus")
        + "Cc: card@bank.example\r\nMIME-Version: 1.0\r\n\
           Content-Type: multipart/mixed; boundary=\"part\"\r\n\r\n\
           --part\r\nContent-Type: text/plain\r\n\r\nThe walrus is here.\r\n\
           --part\r\nContent-Type: text/plain; name=\"a.txt\"\r\n\
           Content-Disposition: attachment; filename=\"a.txt\"\r\n\r\nalpha\r\n--part--\r\n";
    let salary = message("salary", "Bob <bob@example.com>", user, "salary 1") + "\r\nMore.\r\n";
    let lunch = message("lunch", "Carl <carl@example.com>", user, "lunch") + "\r\nAt noon?\r\n";
    let notes = message("notes", user, "Ann <ann@example.com>", "notes") + "\r\nMy notes.\r\n";
    let mut other = servers.other_client(user).await;
    for mail in [&walrus, &salary, &lunch] {
        other.append("INBOX", mail.as_bytes()).await.unwrap();
    }
    other.append("Sent", notes.as_bytes()).await.unwrap();
    let lab = Lab::new(user, "").await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", "in:anywhere"])).len() == 4).then_some(())
    });
    let found = lab.agent(&["search", "walrus"]);
    let id = rows(&found)[0]["id"].as_str().unwrap().to_string();
    let read = lab.agent(&["read", &id]);
    let file = read["items"][0]["attachments"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("Walrus");
    search(&mut terminal, "walrus");
    terminal.sees("[INBOX] Walrus");
    terminal.press("\r");
    // The list shows the text too, but only the open message shows the copy.
    terminal.sees("Cc     card@bank.example");
    terminal.press("h");
    terminal.sees("deny read with ann@example.com");
    terminal.press("\r");
    terminal.sees("New rule: deny read with ann@example.com");
    // The person writes from their own address, so the rule names the other.
    search(&mut terminal, "in:sent");
    terminal.sees("[Sent] notes");
    terminal.press("\r");
    terminal.sees("To     ann@example.com");
    terminal.press("h");
    terminal.sees("deny read with ann@example.com");
    // ctrl-c closes the question without a second rule. Esc would wait for
    // the next key.
    terminal.press("\x03grules\r");
    terminal.sees("deny read with ann@example.com");
    terminal.press("a");
    terminal.sees("New rule for agents");
    terminal.press("deny read subject salary\r");
    terminal.sees("New rule: deny read subject salary");

    assert!(rows(&lab.agent(&["search", "walrus"])).is_empty());
    assert!(rows(&lab.agent(&["search", "salary"])).is_empty());
    assert_eq!(rows(&lab.agent(&["search", "lunch"])).len(), 1);
    let reply = ["draft", "--reply-to", &id];
    for arguments in [&["read", &id][..], &["attachment", &file], &reply] {
        let refused = lab.home.run(arguments);
        assert_eq!(refused.status.code(), Some(3), "{arguments:?}");
        let error = json_of(&refused.stderr);
        assert_eq!(error["error"]["code"], "not_found", "{error}");
        assert!(!error.to_string().contains("rule"), "{error}");
    }
    let sql = lab.home.run(&["sql", "SELECT 1"]);
    assert_eq!(sql.status.code(), Some(4));

    let mut watch = Watch::start(&lab.home);
    terminal.press("ginbox\r");
    terminal.sees_all(&["Walrus", "salary 1", "lunch"]);
    let again = message("again", "Ann <ann@example.com>", user, "Ann again") + "\r\nHi.\r\n";
    other.append("INBOX", again.as_bytes()).await.unwrap();
    // Mail of one pass can come in any order, and the hidden mail must come
    // before the visible one.
    lab.wait_for("subject:again").await;
    terminal.sees("Ann again");
    let visible = message("visible", "Dave <dave@example.com>", user, "visible") + "\r\nHi.\r\n";
    other.append("INBOX", visible.as_bytes()).await.unwrap();
    assert_eq!(watch.next()["subject"], "visible");
    other.logout().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_false_senders_and_new_senders_wait_for_the_person() {
    let servers = Servers::from_environment();
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "screen@example.com";
    let mut other = servers.other_client(user).await;
    // The first sync accepts the senders of the mail that is already there.
    other.append("INBOX", &mail("known")).await.unwrap();
    let lab = Lab::new(user, "[agents]\nscreen_new_senders = true\n").await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 1).then_some(())
    });
    let mail_from = |from: &str, subject: &str, text: &str| {
        format!(
            "Message-ID: <{subject}@example.com>\r\nFrom: {from}\r\nTo: {user}\r\n\
             Subject: {subject}\r\nDate: Sun, 20 Dec 2026 11:00:00 +0000\r\n\r\n{text}\r\n"
        )
        .into_bytes()
    };
    let false_sender = mail_from("Ann <ann@examp1e.com>", "two", "Pay now");
    other.append("INBOX", &false_sender).await.unwrap();
    let two = wait_until("the mail of the false sender", || {
        rows(&lab.agent(&["search", "subject:two"]))
            .first()
            .cloned()
    });
    // The senders page shows the newest first.
    let newsletter = mail_from("Shop <news@shop.example>", "Sale", "Big sale");
    other.append("INBOX", &newsletter).await.unwrap();
    let news = wait_until("the newsletter", || {
        rows(&lab.agent(&["search", "from:news"])).first().cloned()
    });

    assert_eq!(two["new_sender"], true, "{two}");
    let warning = two["sender_warning"].as_str().unwrap();
    assert!(warning.starts_with("this sender looks like"), "{two}");
    let read = lab.agent(&["read", two["id"].as_str().unwrap()]);
    for answer in [&two, &read] {
        let text = answer.to_string();
        assert!(!text.contains("example.com, which"), "{text}");
        assert!(!text.contains("Pay now"), "{text}");
    }
    let draft = lab.agent(&["draft", "--to", "ann@examp1e.com"]);
    let warnings = draft["warnings"].to_string();
    assert!(
        warnings.contains("looks like somebody else whom you know"),
        "{draft}"
    );
    let read_news = || lab.agent(&["read", news["id"].as_str().unwrap()]);
    assert!(!read_news().to_string().contains("Big sale"));

    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("[check] two");
    search(&mut terminal, "subject:two");
    terminal.sees("[INBOX] two");
    terminal.press("\r");
    terminal.sees("This can be a false sender");
    terminal.press("gsenders\r");
    terminal.sees_all(&[
        "news@shop.example",
        "ann@examp1e.com",
        "! examp1e.com looks like",
    ]);
    terminal.press("y");
    terminal.sees("Accepted: news@shop.example");
    let text = read_news()["items"][0]["text"].clone();
    assert_eq!(text, "Big sale\n", "{text}");
    terminal.press("n");
    terminal.sees("Block ann@examp1e.com?");
    terminal.press("y");
    terminal.sees("Blocked: ann@examp1e.com");
    wait_on_server(&mut other, "INBOX", "block", |messages| {
        find(messages, "two").is_none()
    })
    .await;
    wait_on_server(&mut other, "Junk", "block", |messages| {
        find(messages, "two").is_some()
    })
    .await;
    other.logout().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_person_adds_checks_changes_and_removes_an_account_with_the_commands() {
    let servers = Servers::from_environment();
    // The check of a new account signs in to both servers.
    let smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "signin@example.com";
    let mut other = servers.other_client(user).await;
    other.append("INBOX", &mail("kept")).await.unwrap();
    let lab = Lab::new(user, "").await;
    let imap = format!("{}:{}:tls", servers.imap.host, servers.imap.port);
    let outgoing = format!("{}:{}:tls", smtp.address.host, smtp.address.port);
    let fingerprint = servers.imap.tls_fingerprint.clone().unwrap();
    let add = [
        "account",
        "add",
        user,
        "--name",
        "Zoë",
        "--imap",
        &imap,
        "--smtp",
        &outgoing,
        "--fingerprint",
        &fingerprint,
    ];
    // The command reads the password from the terminal, not from its input.
    let sign_in = |arguments: &[&str], password: &str| {
        let mut terminal = Terminal::open(lab.home.command(arguments));
        terminal.sees("Password (not shown): ");
        terminal.press(&format!("{password}\r"));
        terminal
    };

    let mut terminal = sign_in(&add, "wrong");
    terminal.sees("did not accept");
    terminal.sees("Use the password.");
    assert_eq!(terminal.ends().code(), Some(1));
    let mut terminal = sign_in(&add, "pass");
    terminal.sees(&format!("{user} is ready"));
    assert!(terminal.ends().success());
    let doctor = lab.home.run(&["doctor"]);
    let report = String::from_utf8_lossy(&doctor.stdout);
    assert!(doctor.status.success(), "{report}");
    assert!(
        report.contains(&format!("ok    {user}: synced")),
        "{report}"
    );
    let mut terminal = sign_in(&["account", "password", user], "pass");
    terminal.sees(&format!("{user} has a new sign-in."));
    assert!(terminal.ends().success());

    for (answer, result, code) in [("no", "nothing was removed", 1), ("yes", "is removed", 0)] {
        let mut terminal = Terminal::open(lab.home.command(&["account", "remove", user]));
        terminal.sees("Type yes: ");
        terminal.press(&format!("{answer}\r"));
        terminal.sees(result);
        assert_eq!(terminal.ends().code(), Some(code), "{answer}");
    }
    assert_eq!(lab.agent(&["accounts"])["items"], json!([]));
    let left = on_server(&mut other, "INBOX").await;
    assert!(
        find(&left, "kept").is_some(),
        "the mail on the server is gone"
    );
    other.logout().await;
}

/// The bytes of the files of a sent message, by name.
fn files_of(message: &[u8]) -> Vec<(String, Vec<u8>)> {
    let parsed = postblox::mail::parser::parse(message).unwrap();
    let files = parsed.attachments.into_iter();
    files.map(|file| (file.filename, file.data)).collect()
}

fn file(name: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    (name.into(), bytes.into())
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_reply_to_everybody_and_forward_reach_the_right_people() {
    let servers = Servers::from_environment();
    let mut smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "answer@example.com";
    let head = |id: &str, from: &str, subject: &str, hour: u8| {
        format!(
            "Message-ID: <{id}@example.com>\r\nFrom: {from}\r\nTo: {user}\r\n\
             Subject: {subject}\r\nDate: Sun, 20 Dec 2026 {hour:02}:00:00 +0000\r\n"
        )
    };
    let plan = head("plan", "Ann <ann@example.com>", "Plan", 9)
        + "Cc: Bob <bob@example.com>\r\nMIME-Version: 1.0\r\n\
           Content-Type: multipart/mixed; boundary=\"part\"\r\n\r\n\
           --part\r\nContent-Type: text/plain\r\n\r\nHere is the budget.\r\n\
           --part\r\nContent-Type: text/plain; name=\"plan.txt\"\r\n\
           Content-Disposition: attachment; filename=\"plan.txt\"\r\n\r\nsteps\r\n--part--\r\n";
    // Newer messages of the conversation from other people: a reply to them
    // would go to other addresses.
    let carl = head("carl", "Carl <carl@example.com>", "Re: Plan", 10)
        + "In-Reply-To: <plan@example.com>\r\nReferences: <plan@example.com>\r\n\r\nFine.\r\n";
    let dave = head("dave", "Dave <dave@example.com>", "Re: Plan", 11)
        + "In-Reply-To: <carl@example.com>\r\n\
           References: <plan@example.com> <carl@example.com>\r\n\r\nMe too.\r\n";
    // The newest message that the search finds, in another conversation.
    let other_budget =
        head("budget", "Eve <eve@example.com>", "Numbers", 12) + "\r\nThe budget is late.\r\n";
    let mut other = servers.other_client(user).await;
    for message in [&plan, &carl, &dave, &other_budget] {
        other.append("INBOX", message.as_bytes()).await.unwrap();
    }
    let lab = Lab::new(user, AT_ONCE).await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 4).then_some(())
    });
    let found = lab.agent(&["search", "from:ann"]);
    let plan_id = rows(&found)[0]["id"].as_str().unwrap().to_string();
    // The found message is not the newest of its conversation.
    let thread = lab.agent(&["read", &plan_id, "--thread"]);
    let senders: Vec<&Value> = rows(&thread).iter().map(|row| &row["from"]).collect();
    let people = [
        "Ann <ann@example.com>",
        "Carl <carl@example.com>",
        "Dave <dave@example.com>",
    ];
    assert_eq!(senders, people, "{thread}");

    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("Numbers");
    search(&mut terminal, "budget");
    terminal.sees_all(&["[INBOX] Numbers", "[INBOX] Plan"]);
    terminal.press("j\r");
    // The list shows the start of the text too, but only an open message its
    // head. Before that, R answers the row of the list.
    terminal.sees(&format!("To     {user}"));
    terminal.press("R");
    terminal.sees("Subject  Re: Plan");
    // The cursor is above the quote of the original.
    terminal.press("Yes.\x18");
    terminal.sees("Send to 2 addresses: ann@example.com, bob@example.com?");
    terminal.press_until("y", "Sending");
    let sent = smtp.received().await;
    assert_eq!(sent.from, user);
    assert_eq!(sent.to, ["ann@example.com", "bob@example.com"]);
    let reply = postblox::mail::parser::parse(&sent.data).unwrap();
    assert_eq!(reply.in_reply_to.as_deref(), Some("plan@example.com"));
    assert_eq!(reply.subject.as_deref(), Some("Re: Plan"));
    let text = reply.text_body.unwrap_or_default();
    assert!(text.starts_with("Yes."), "{text}");
    wait_on_server(&mut other, "INBOX", "the mark of the answer", |messages| {
        find(messages, "Plan").is_some_and(|plan| has_flag(plan, "\\Answered"))
    })
    .await;
    wait_on_server(&mut other, "Sent", "the copy in Sent", |messages| {
        find(messages, "Re: Plan").is_some()
    })
    .await;

    let forward = lab.draft(&["--forward", &plan_id, "--to", "carl@example.com"]);
    let asked = lab.agent(&["send", &forward]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");
    terminal.sees(WAITS);
    terminal.press("A");
    terminal.sees("To       carl@example.com");
    terminal.press_until("y", "Approved");
    let sent = smtp.received().await;
    assert_eq!(sent.to, ["carl@example.com"]);
    assert_eq!(files_of(&sent.data), [file("plan.txt", b"steps")]);
    other.logout().await;
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_unsubscribe_by_message_and_by_web_page_and_agents_always_ask() {
    let servers = Servers::from_environment();
    let mut smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "lists@example.com";
    let letter = |subject: &str, from: &str, list: &str| {
        format!(
            "Message-ID: <{subject}@example.com>\r\nFrom: {from}\r\nTo: {user}\r\n\
             Subject: {subject}\r\nDate: Sun, 20 Dec 2026 10:00:00 +0000\r\n{list}\r\n\
             Letter {subject}\r\n"
        )
    };
    let by_mail = "List-Unsubscribe: <mailto:out@a.example?subject=stop&body=id%3D7>\r\n";
    let alpha = letter("Alpha", "News <news@a.example>", by_mail);
    let delta = letter("Delta", "News <news@a.example>", by_mail);
    let by_page = "List-Unsubscribe: <https://a.example/page>\r\n";
    let beta = letter("Beta", "Page <news@b.example>", by_page);
    // Only a signature that covers the promise of one request counts.
    let one_click = "List-Unsubscribe: <https://shop.example/u>\r\n\
                     List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
                     DKIM-Signature: v=1; d=shop.example; \
                     h=From:List-Unsubscribe:List-Unsubscribe-Post; b=x\r\n";
    let gamma = letter("Gamma", "Shop <news@shop.example>", one_click);
    let mut other = servers.other_client(user).await;
    for message in [&alpha, &delta, &beta, &gamma] {
        other.append("INBOX", message.as_bytes()).await.unwrap();
    }
    other.logout().await;
    let lab = Lab::new(user, AT_ONCE).await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 4).then_some(())
    });
    let id_of = |subject: &str| {
        let found = lab.agent(&["search", &format!("subject:{subject}")]);
        rows(&found)[0]["id"].as_str().unwrap().to_string()
    };

    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("Alpha");
    search(&mut terminal, "subject:alpha");
    terminal.sees("[INBOX] Alpha");
    terminal.press("\r");
    terminal.sees(&format!("To     {user}"));
    terminal.press("U");
    terminal.sees_all(&[
        "Unsubscribe from news@a.example?",
        "It sends a message to out@a.example: stop id=7",
    ]);
    terminal.press_until("y", "You asked the list to stop");
    let sent = smtp.received().await;
    assert_eq!(sent.from, user);
    assert_eq!(sent.to, ["out@a.example"]);
    let message = postblox::mail::parser::parse(&sent.data).unwrap();
    assert_eq!(message.subject.as_deref(), Some("stop"));
    assert_eq!(message.text_body.as_deref().map(str::trim), Some("id=7"));

    search(&mut terminal, "subject:beta");
    terminal.sees("[INBOX] Beta");
    terminal.press("\r");
    terminal.sees(&format!("To     {user}"));
    terminal.press("U");
    terminal.sees_all(&[
        "news@b.example has only a web page for this. Open it in the browser?",
        "https://a.example/page",
    ]);
    terminal.press_until("y", "Opening it in another program");
    wait_until("the browser", || {
        (lab.home.calls("open") == "https://a.example/page\n").then_some(())
    });

    search(&mut terminal, "subject:gamma");
    terminal.sees("[INBOX] Gamma");
    terminal.press("\r");
    terminal.sees(&format!("To     {user}"));
    terminal.press("U");
    terminal.sees_all(&[
        "Unsubscribe from news@shop.example?",
        "It sends one request to https://shop.example/u",
    ]);
    terminal.press("n");

    terminal.press("grules\r");
    terminal.sees("There are no rules.");
    terminal.press("a");
    terminal.sees("New rule for agents");
    terminal.press("allow change\r");
    terminal.sees("New rule: allow change");
    // The address comes from a stranger, so the person sees it each time.
    let asked = lab.agent(&["unsubscribe", &id_of("delta")]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");
    terminal.sees(WAITS);
    terminal.press("A");
    terminal.sees("unsubscribe from news@a.example");
    terminal.press("a");
    terminal.sees("Each unsubscribe needs your approval");
    terminal.press_until("y", "Approved");
    let sent = smtp.received().await;
    assert_eq!(sent.to, ["out@a.example"]);
    let page_only = lab.home.run(&["unsubscribe", &id_of("beta")]);
    assert_eq!(page_only.status.code(), Some(5));
    assert_eq!(json_of(&page_only.stderr)["error"]["code"], "refused");

    let done: Vec<AuditEntry> = lab.owner.call(&Op::AuditList { limit: 100 }).await.unwrap();
    let unsubscribed: Vec<Option<String>> = done
        .into_iter()
        .filter(|entry| entry.action == "message.unsubscribe")
        .map(|entry| entry.target)
        .collect();
    assert!(
        unsubscribed.contains(&Some(id_of("alpha"))),
        "{unsubscribed:?}"
    );
    assert!(
        !unsubscribed.contains(&Some(id_of("gamma"))),
        "{unsubscribed:?}"
    );
    assert!(smtp.messages.try_recv().is_err());
}

#[tokio::test]
#[ignore = "needs Dovecot: just test-mail-server"]
async fn test_files_and_links_of_mail_for_the_person_and_for_agents() {
    use base64::{engine::general_purpose::STANDARD, Engine};

    let servers = Servers::from_environment();
    let mut smtp = smtp::start(&servers, TransportSecurity::Tls, AfterData::Take);
    let user = "files@example.com";
    let mut red = std::io::Cursor::new(Vec::new());
    let picture = image::RgbImage::from_pixel(40, 20, image::Rgb([200, 30, 30]));
    picture.write_to(&mut red, image::ImageFormat::Png).unwrap();
    let red = red.into_inner();
    let part = |name: &str, kind: &str| {
        format!(
            "--mixed\r\nContent-Type: {kind}; name=\"{name}\"\r\n\
             Content-Disposition: attachment; filename=\"{name}\"\r\n"
        )
    };
    // The plain text shows one address. The HTML also has a link whose words
    // name another site, a link to a mail address, and a link that it hides.
    let files = format!(
        "Message-ID: <files@example.com>\r\nFrom: Bob <bob@example.com>\r\nTo: {user}\r\n\
         Subject: Files\r\nDate: Sun, 20 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"mixed\"\r\n\r\n\
         --mixed\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
         --alt\r\nContent-Type: text/plain\r\n\r\nSee https://a.example/x for the files.\r\n\
         --alt\r\nContent-Type: text/html\r\n\r\n\
         <p>Sign in at <a href=\"https://evil.example/login\">paypal.com</a>.</p>\
         <p style=\"display:none\"><a href=\"https://hidden.example/\">secret</a></p>\
         <p>See https://a.example/x or ask \
         <a href=\"mailto:help@a.example?subject=x\">Help</a>.</p>\r\n--alt--\r\n\
         {}\r\nfirst\r\n{}\r\nsecond\r\n{}Content-Transfer-Encoding: base64\r\n\r\n{}\r\n\
         --mixed--\r\n",
        part("a.txt", "text/plain"),
        part("a.txt", "text/plain"),
        part("red.png", "image/png"),
        STANDARD.encode(&red),
    );
    let mut other = servers.other_client(user).await;
    for message in [files.as_bytes(), &mail("plain")] {
        other.append("INBOX", message).await.unwrap();
    }
    other.logout().await;
    let lab = Lab::new(user, AT_ONCE).await;
    lab.add(lab.account(&servers.imap, &smtp.address), "pass")
        .await
        .unwrap();
    wait_until("the first sync", || {
        (rows(&lab.agent(&["search", ""])).len() == 2).then_some(())
    });

    let found = lab.agent(&["search", "subject:files"]);
    let id = rows(&found)[0]["id"].as_str().unwrap().to_string();
    let read = lab.agent(&["read", &id]);
    let message = &read["items"][0];
    assert_eq!(message["links_not_shown"], 2, "{message}");
    let attachments = message["attachments"].as_array().unwrap();
    let names: Vec<&Value> = attachments.iter().map(|file| &file["filename"]).collect();
    assert_eq!(names, ["a.txt", "a.txt", "red.png"]);
    let id_of_file = |index: usize| attachments[index]["id"].as_str().unwrap().to_string();
    let read = lab.agent(&["read", &id, "--links"]);
    let links = json!([
        {"text": "paypal.com", "url": "https://evil.example/login", "named_host": "paypal.com"},
        {"text": "Help", "url": "mailto:help@a.example?subject=x"},
    ]);
    assert_eq!(read["items"][0]["links"], links, "{read}");
    let first = lab.agent(&["attachment", &id_of_file(0)]);
    assert_eq!(first["text"], "first", "{first}");
    let path = first["storage_path"].as_str().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"first");
    let mut mcp = Agent::new(&lab.home);
    let answer = mcp.call("attachment", json!({"id": id_of_file(2)}));
    let content = answer["content"].as_array().unwrap();
    let shown = content.iter().find(|part| part["type"] == "image");
    let shown = shown.unwrap_or_else(|| panic!("no picture in {answer}"));
    assert_eq!(shown["mimeType"], "image/png");
    let bytes = STANDARD.decode(shown["data"].as_str().unwrap()).unwrap();
    let shown = image::load_from_memory(&bytes).unwrap();
    assert_eq!((shown.width(), shown.height()), (40, 20));

    let saved = lab.home.path().join("saved");
    std::fs::create_dir(&saved).unwrap();
    let saved_files = || {
        let mut names: Vec<String> = std::fs::read_dir(&saved)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let bytes_of = |name: &str| std::fs::read(saved.join(name)).unwrap();
    let mut terminal = Terminal::open(lab.home.command(&[]));
    terminal.sees("Files");
    search(&mut terminal, "subject:files");
    terminal.sees("[INBOX] Files");
    terminal.press("\r");
    terminal.sees("Links  3  open: l");
    terminal.press("o");
    terminal.sees("Type a part of the name");
    terminal.press("\r");
    terminal.sees("1 of 3  a.txt");
    terminal.sees("first");
    terminal.press("n");
    terminal.sees("2 of 3  a.txt");
    terminal.sees("second");
    // The path in the question is the folder of the person: replace it.
    let save_all = format!("S\x15{}\r", saved.display());
    terminal.press(&save_all);
    terminal.sees("Saved 3 files");
    assert_eq!(saved_files(), ["a (2).txt", "a.txt", "red.png"]);
    assert_eq!(bytes_of("a.txt"), b"first");
    assert_eq!(bytes_of("a (2).txt"), b"second");
    assert_eq!(bytes_of("red.png"), red);
    // The second copy has free names. Its notice is the same as the first,
    // and the files are written one after the other.
    terminal.press(&save_all);
    let copies = [b"first".to_vec(), b"second".to_vec(), red.clone()];
    wait_until("the second copies", || {
        let names = ["a (3).txt", "a (4).txt", "red (2).png"];
        let bytes = names.map(|name| std::fs::read(saved.join(name)).unwrap_or_default());
        (bytes == copies).then_some(())
    });
    assert_eq!(saved_files().len(), 6, "{:?}", saved_files());
    terminal.press("s");
    terminal.sees("Path of the new file");
    terminal.press(&format!("\x15{}\r", saved.join("a.txt").display()));
    terminal.sees("exists");
    // The question stays, and takes another path.
    terminal.press(&format!("\x15{}\r", saved.join("b.txt").display()));
    wait_until("the copy with a new name", || {
        std::fs::read(saved.join("b.txt"))
            .ok()
            .filter(|bytes| bytes == b"second")
    });

    terminal.press("q");
    terminal.sees("Links  3  open: l");
    terminal.press("l");
    terminal.sees("Type a part of the name");
    terminal.press("paypal\r");
    terminal.sees_all(&[
        "Open evil.example in the browser?",
        "https://evil.example/login",
        "The words of the link name another site: paypal.com",
    ]);
    assert_eq!(lab.home.calls("open"), "");
    terminal.press_until("y", "Opening it in another program");
    wait_until("the browser", || {
        (lab.home.calls("open") == "https://evil.example/login\n").then_some(())
    });
    terminal.press("l");
    terminal.sees("Type a part of the name");
    terminal.press("help\r");
    terminal.sees("To       help@a.example");
    // ctrl-c keeps the message as a draft.
    terminal.press("\x03");
    terminal.sees("Saved in Drafts");
    search(&mut terminal, "subject:plain");
    terminal.sees("[INBOX] plain");
    terminal.press("\r");
    terminal.sees("To     me@example.com");
    terminal.press("l");
    terminal.sees("This message has no links");

    let (one, two) = (
        lab.home.path().join("one.txt"),
        lab.home.path().join("two.txt"),
    );
    std::fs::write(&one, "one").unwrap();
    std::fs::write(&two, "two").unwrap();
    terminal.press("c");
    terminal.sees("Subject");
    terminal.paste(&format!("{} {}", one.display(), two.display()));
    terminal.sees("Attached: one.txt, two.txt");
    // ctrl-r, then Enter on the first file: only the second must leave.
    terminal.press("\x12");
    terminal.sees("Remove a file");
    terminal.press("\rann@example.com\t\t\tdropped\tOne file\x18");
    terminal.sees("Send to ann@example.com?");
    terminal.press_until("y", "Sending");
    let sent = smtp.received().await;
    assert_eq!(files_of(&sent.data), [file("two.txt", b"two")]);

    let disk = lab.home.path().join("disk.txt");
    std::fs::write(&disk, "from the disk").unwrap();
    let draft = lab.draft(&[
        "--to",
        "ann@example.com",
        "--subject",
        "Two files",
        "--attach",
        &id_of_file(0),
        "--attach",
        disk.to_str().unwrap(),
    ]);
    let asked = lab.agent(&["send", &draft]);
    assert_eq!(asked["status"], "pending_approval", "{asked}");
    terminal.sees(WAITS);
    terminal.press("A");
    terminal.sees("disk.txt");
    terminal.press_until("y", "Approved");
    let sent = smtp.received().await;
    let expected = [file("a.txt", b"first"), file("disk.txt", b"from the disk")];
    assert_eq!(files_of(&sent.data), expected);
}
