//! Times of the requests that a person or an agent waits for, with 20,000
//! messages in the database, and the time of a first sync. Run it with
//! `just bench`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, Criterion, SamplingMode};
use postblox::auth::MailCredential;
use postblox::config::AgentsConfig;
use postblox::daemon::{Daemon, Services};
use postblox::db::{
    self, accounts::NewAccount, folders::NewFolder, messages::NewMessage, rules::NewRule,
};
use postblox::imap::fake::FakeServer;
use postblox::ipc::{self, Client, Hub};
use postblox::models::{
    AccountId, Action, AuthKind, Effect, FolderId, FolderRole, ThreadId, TransportSecurity,
};
use postblox::oauth::google::GoogleOAuthHttpClient;
use postblox::one_click::OneClickClient;
use postblox::ops::{Op, Role};
use postblox::secrets::file::FileSecretStore;
use postblox::smtp::LiveSubmitter;
use postblox::sync::{Command, CredentialSource, SyncConfig, SyncError, SyncManager};
use serde_json::Value;
use sqlx::SqlitePool;

const MESSAGES: i64 = 20_000;

/// Messages of the conversation with HTML.
const CONVERSATION: i64 = 50;

/// Messages on the server before the first sync, in conversations of 20.
const SYNC_MESSAGES: u32 = 5_000;
const SYNC_CONVERSATION: u32 = 20;

const WORDS: [&str; 16] = [
    "invoice", "meeting", "release", "contract", "berlin", "lunch", "report", "customer", "design",
    "server", "question", "answer", "budget", "travel", "ticket", "plan",
];

/// Words that no search of this bench finds.
const OTHER_WORDS: [&str; 16] = [
    "harbor", "garden", "violin", "orchard", "lantern", "meadow", "copper", "falcon", "glacier",
    "pepper", "quartz", "saddle", "timber", "velvet", "willow", "canyon",
];

fn account() -> NewAccount {
    NewAccount {
        email: "me@example.com".into(),
        display_name: None,
        auth_kind: AuthKind::Password,
        imap_host: "imap.example.com".into(),
        imap_port: 993,
        imap_security: TransportSecurity::Tls,
        smtp_host: "smtp.example.com".into(),
        smtp_port: 465,
        smtp_security: TransportSecurity::Tls,
        tls_fingerprint: None,
        username: None,
        server_saves_sent: false,
    }
}

/// Returns the conversation with HTML.
async fn fill(pool: &SqlitePool) -> anyhow::Result<ThreadId> {
    let account = db::accounts::create(pool, &account()).await?.id;
    let inbox = NewFolder {
        account_id: account,
        name: "INBOX".into(),
        delimiter: "/".into(),
        role: FolderRole::Inbox,
        selectable: true,
    };
    let inbox = db::folders::upsert(pool, &inbox).await?;
    // The account has no password, so the daemon does not compare this mail
    // with the empty server and does not delete it.
    let mut tx = pool.begin().await?;
    for uid in 1..=MESSAGES {
        let word = |step: i64| WORDS[((uid * step) % 16) as usize];
        let text = (1..200).map(word).collect::<Vec<_>>().join(" ");
        let thread = db::threads::create(&mut *tx, account, None).await?;
        let date = chrono::Utc::now() - chrono::Duration::minutes(uid);
        let message = NewMessage {
            account_id: account,
            folder_id: inbox,
            thread_id: Some(thread),
            uid,
            message_id_header: Some(format!("{uid}@example.com")),
            in_reply_to: None,
            references_header: None,
            from_addr: format!("person{}@example.com", uid % 300),
            from_name: Some(format!("Person {}", uid % 300)),
            to_addrs: ["me@example.com"].into(),
            cc_addrs: Vec::<String>::new().into(),
            bcc_addrs: Vec::<String>::new().into(),
            reply_to: None,
            subject: Some(format!("{} {} {uid}", word(3), word(5))),
            snippet: Some(text.chars().take(120).collect()),
            text_body: Some(text),
            html_body: None,
            raw_size: 2_000,
            flags: vec!["\\Seen"].into(),
            internal_date: date,
            sent_at: Some(date),
        };
        db::messages::create(&mut *tx, &message).await?;
    }
    tx.commit().await?;
    fill_conversation(pool, account, inbox).await
}

/// A conversation of HTML mail that is older than all other mail and has
/// none of the words that the searches look for, so that the other cases
/// give the same answers as without it.
async fn fill_conversation(
    pool: &SqlitePool,
    account: AccountId,
    inbox: FolderId,
) -> anyhow::Result<ThreadId> {
    let mut tx = pool.begin().await?;
    let subject = "Harbor letter";
    let thread = db::threads::create(&mut *tx, account, Some(subject)).await?;
    let id = |index: i64| format!("letter{index}@news.example.org");
    for index in 0..CONVERSATION {
        let html = newsletter(index);
        let text = postblox_mail::html::to_text(&html);
        let date = chrono::Utc::now() - chrono::Duration::minutes(MESSAGES + 100 - index);
        let earlier: Vec<String> = (0..index).map(|one| format!("<{}>", id(one))).collect();
        let message = NewMessage {
            account_id: account,
            folder_id: inbox,
            thread_id: Some(thread),
            uid: MESSAGES + 1 + index,
            message_id_header: Some(id(index)),
            in_reply_to: (index > 0).then(|| id(index - 1)),
            references_header: (index > 0).then(|| earlier.join(" ")),
            from_addr: "letter@news.example.org".into(),
            from_name: Some(subject.into()),
            to_addrs: ["me@example.com"].into(),
            cc_addrs: Vec::<String>::new().into(),
            bcc_addrs: Vec::<String>::new().into(),
            reply_to: None,
            subject: Some(subject.into()),
            snippet: Some(text.chars().take(120).collect()),
            text_body: Some(text),
            raw_size: html.len() as i64,
            html_body: Some(html),
            flags: vec!["\\Seen"].into(),
            internal_date: date,
            sent_at: Some(date),
        };
        db::messages::create(&mut *tx, &message).await?;
    }
    tx.commit().await?;
    Ok(thread)
}

/// About 20 KB of HTML as a newsletter has it: a style sheet, a hidden
/// preview line, tables, many links and a tracking picture.
fn newsletter(issue: i64) -> String {
    let word = |step: i64| OTHER_WORDS[((issue + step * 7) % 16) as usize];
    let mut html = String::from(
        "<html><head><style>p { margin: 0 } td { padding: 4px }</style></head><body>\
         <div style=\"display:none\">The news of the harbor this week</div>",
    );
    for story in 0..36 {
        let title = (story..story + 3).map(word).collect::<Vec<_>>().join(" ");
        let text = (story..story + 60).map(word).collect::<Vec<_>>().join(" ");
        html += &format!(
            "<table><tr><td><h2><a href=\"https://news.example.org/{issue}/{story}?from=letter\">\
             {title}</a></h2><p>{text}</p></td></tr></table>"
        );
    }
    html += "<p><a href=\"https://news.example.org/leave\">Leave this list</a></p>\
             <img src=\"https://news.example.org/seen.gif\" width=\"1\" height=\"1\"></body></html>";
    html
}

/// The person, an agent, and agents from which a rule hides all mail, the
/// mail of one sender, and the mail of all senders except one.
async fn start(
    directory: &std::path::Path,
) -> anyhow::Result<([Client; 5], ThreadId, ipc::Server)> {
    let (database, socket) = (directory.join("x.db"), directory.join("x.sock"));
    let pool = db::connect(&database).await?;
    let conversation = fill(&pool).await?;
    let hub = Hub::new();
    let daemon = Daemon::start(Services {
        pool,
        read_pool: db::connect_readonly(&database).await?,
        hub: hub.clone(),
        secrets: Arc::new(FileSecretStore::new(directory.join("secrets.bin"), "x")),
        oauth: Arc::new(GoogleOAuthHttpClient::new()?),
        imap: Arc::new(FakeServer::new()),
        smtp: Arc::new(LiveSubmitter),
        sync: Default::default(),
        one_click: Arc::new(OneClickClient::new()?),
        undo_time: std::time::Duration::ZERO,
        agents: AgentsConfig::default(),
    })
    .await?;
    let server = ipc::listen(&socket, daemon, hub).await?;
    let (owner, _) = Client::connect(&socket, Role::Owner, "bench").await?;
    let (agent, _) = Client::connect(&socket, Role::Agent, "bench").await?;
    let blind = hidden_from(&owner, &socket, "blind", "*@example.com").await?;
    let without_person1 =
        hidden_from(&owner, &socket, "without-person1", "person1@example.com").await?;
    let all_but_person0 = (1..=9)
        .map(|digit| format!("person{digit}*@example.com"))
        .collect::<Vec<_>>()
        .join(",");
    let only_person0 = hidden_from(&owner, &socket, "only-person0", &all_but_person0).await?;
    let clients = [owner, agent, blind, without_person1, only_person0];
    Ok((clients, conversation, server))
}

/// An agent from which a rule hides the mail with these addresses.
async fn hidden_from(
    owner: &Client,
    socket: &std::path::Path,
    agent: &str,
    addresses: &str,
) -> anyhow::Result<Client> {
    let rule = NewRule {
        agent: Some(agent.into()),
        account_id: None,
        action: Action::Read,
        effect: Effect::Deny,
        addresses: Some(addresses.into()),
        subject: None,
    };
    let _: Value = owner.call(&Op::RuleCreate { rule }).await?;
    Ok(Client::connect(socket, Role::Agent, agent).await?.0)
}

fn bench_requests(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let directory = tempfile::tempdir().expect("a directory");
    let ([owner, agent, blind, without_person1, only_person0], conversation, _server) = runtime
        .block_on(start(directory.path()))
        .expect("a daemon with mail");
    let list = |offset| Op::ConversationList {
        folder_id: None,
        limit: 50,
        offset,
    };
    let search = |query: &str| Op::MailSearch {
        query: query.into(),
        account: None,
        limit: 20,
        offset: 0,
    };
    let cases = [
        ("accounts", &owner, Op::AccountList {}),
        ("folders", &owner, Op::FolderList {}),
        ("newest 50 conversations", &owner, list(0)),
        ("50 conversations after 10,000", &owner, list(10_000)),
        ("search a common word", &agent, search("invoice")),
        (
            "search a sender and a word",
            &agent,
            search("from:person7 budget"),
        ),
        ("search nothing", &agent, search("zebra")),
        ("search where a rule hides all", &blind, search("invoice")),
        // The first rows are enough.
        (
            "search where a rule hides one sender",
            &without_person1,
            search("invoice"),
        ),
        // The first rows are not enough, so the search goes on.
        (
            "search where a rule hides most senders",
            &only_person0,
            search("invoice"),
        ),
        (
            "open a conversation of 50 messages with HTML",
            &owner,
            Op::ThreadGet { id: conversation },
        ),
    ];
    // Each new case does what its name says.
    let answer = |client: &Client, op: &Op| {
        runtime
            .block_on(client.call::<Value>(op))
            .expect("an answer")
    };
    let senders = |client: &Client| -> Vec<String> {
        let items = answer(client, &search("invoice"))["items"].clone();
        let items = items.as_array().cloned().unwrap_or_default();
        items.iter().map(|item| item["from"].to_string()).collect()
    };
    let visible = senders(&without_person1);
    assert_eq!(visible.len(), 20);
    assert!(
        !visible.iter().any(|from| from.contains("<person1@")),
        "{visible:?}"
    );
    let visible = senders(&only_person0);
    assert_eq!(visible.len(), 20);
    assert!(
        visible.iter().all(|from| from.contains("<person0@")),
        "{visible:?}"
    );
    let views = answer(&owner, &Op::ThreadGet { id: conversation });
    assert_eq!(views.as_array().map(Vec::len), Some(CONVERSATION as usize));
    for (name, client, op) in &cases {
        c.bench_function(name, |b| {
            b.iter(|| {
                runtime
                    .block_on(client.call::<Value>(op))
                    .expect("an answer")
            });
        });
    }
}

/// One message of a conversation of 20. A reply names all earlier messages
/// of its conversation.
fn sync_mail(index: u32) -> String {
    let word = |step: u32| WORDS[((index * step) % 16) as usize];
    let first = index - index % SYNC_CONVERSATION;
    let earlier: Vec<String> = (first..index)
        .map(|one| format!("<{one}@example.com>"))
        .collect();
    let date = sync_date(index).to_rfc2822();
    let sender = index % 300;
    let re = if index == first { "" } else { "Re: " };
    let mut mail = format!(
        "Message-ID: <{index}@example.com>\r\nDate: {date}\r\n\
         From: Person {sender} <person{sender}@example.com>\r\nTo: me@example.com\r\n\
         Subject: {re}{} {} {first}\r\n",
        word(3),
        word(5),
    );
    if let Some(parent) = earlier.last() {
        mail += &format!(
            "In-Reply-To: {parent}\r\nReferences: {}\r\n",
            earlier.join(" ")
        );
    }
    mail += "Content-Type: text/plain; charset=utf-8\r\n\r\n";
    for line in 0..15 {
        let words: Vec<&str> = (line * 10 + 1..line * 10 + 11).map(word).collect();
        mail += &words.join(" ");
        mail += "\r\n";
    }
    mail
}

fn sync_date(index: u32) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::minutes(i64::from(SYNC_MESSAGES - index))
}

struct Password;

#[async_trait::async_trait]
impl CredentialSource for Password {
    async fn credential(&self, _: AccountId) -> Result<MailCredential, SyncError> {
        Ok(MailCredential::Password("pass".to_string().into()))
    }
}

/// Time from the start of the account until all its mail is in an empty
/// database.
async fn first_sync(server: &FakeServer) -> anyhow::Result<Duration> {
    let directory = tempfile::tempdir()?;
    let pool = db::connect(&directory.path().join("x.db")).await?;
    let account = db::accounts::create(&pool, &account()).await?.id;
    let connector = Arc::new(server.clone());
    let config = SyncConfig::default();
    let sync = SyncManager::new(pool, Hub::new(), connector, Arc::new(Password), config);
    let started = Instant::now();
    sync.start(account).await;
    let report = sync
        .request(account, |reply| Command::Sync { reply })
        .await?;
    let time = started.elapsed();
    sync.stop_all().await;
    anyhow::ensure!(report.added == u64::from(SYNC_MESSAGES), "{report:?}");
    Ok(time)
}

fn bench_first_sync(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let server = FakeServer::new();
    server.change(|state| {
        for index in 0..SYNC_MESSAGES {
            state.deliver_at("INBOX", sync_mail(index), sync_date(index));
        }
    });
    let mut group = c.benchmark_group("first sync");
    group
        .sample_size(10)
        .sampling_mode(SamplingMode::Flat)
        .measurement_time(Duration::from_secs(45));
    group.bench_function("5,000 messages", |b| {
        b.iter_custom(|iterations| {
            runtime.block_on(async {
                let mut time = Duration::ZERO;
                for _ in 0..iterations {
                    time += first_sync(&server).await.expect("a first sync");
                }
                time
            })
        });
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = bench_requests, bench_first_sync
}
criterion_main!(benches);
