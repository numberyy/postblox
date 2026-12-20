//! Times of the requests that a person or an agent waits for, with 20,000
//! messages in the database. Run it with `just bench`.

use std::sync::Arc;

use criterion::{criterion_group, criterion_main, Criterion};
use postblox::config::AgentsConfig;
use postblox::daemon::{Daemon, Services};
use postblox::db::{
    self, accounts::NewAccount, folders::NewFolder, messages::NewMessage, rules::NewRule,
};
use postblox::imap::fake::FakeServer;
use postblox::ipc::{self, Client, Hub};
use postblox::models::{Action, AuthKind, Effect, FolderRole, TransportSecurity};
use postblox::oauth::google::GoogleOAuthHttpClient;
use postblox::one_click::OneClickClient;
use postblox::ops::{Op, Role};
use postblox::secrets::file::FileSecretStore;
use postblox::smtp::LiveSubmitter;
use serde_json::Value;
use sqlx::SqlitePool;

const MESSAGES: i64 = 20_000;

const WORDS: [&str; 16] = [
    "invoice", "meeting", "release", "contract", "berlin", "lunch", "report", "customer", "design",
    "server", "question", "answer", "budget", "travel", "ticket", "plan",
];

async fn fill(pool: &SqlitePool) -> anyhow::Result<()> {
    let account = NewAccount {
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
    };
    let account = db::accounts::create(pool, &account).await?.id;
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
    Ok(())
}

/// The person, an agent, and an agent that can see no message.
async fn start(directory: &std::path::Path) -> anyhow::Result<([Client; 3], ipc::Server)> {
    let (database, socket) = (directory.join("x.db"), directory.join("x.sock"));
    let pool = db::connect(&database).await?;
    fill(&pool).await?;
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
    let (blind, _) = Client::connect(&socket, Role::Agent, "blind").await?;
    let rule = NewRule {
        agent: Some("blind".into()),
        account_id: None,
        action: Action::Read,
        effect: Effect::Deny,
        addresses: Some("*@example.com".into()),
        subject: None,
    };
    let _: Value = owner.call(&Op::RuleCreate { rule }).await?;
    Ok(([owner, agent, blind], server))
}

fn bench_requests(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let directory = tempfile::tempdir().expect("a directory");
    let ([owner, agent, blind], _server) = runtime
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
    for (name, client, op) in [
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
    ] {
        c.bench_function(name, |b| {
            b.iter(|| {
                runtime
                    .block_on(client.call::<Value>(&op))
                    .expect("an answer")
            });
        });
    }
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = bench_requests
}
criterion_main!(benches);
