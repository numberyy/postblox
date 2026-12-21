//! Sync against a mail server in memory.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use super::folder::{CHUNK, STEP_MESSAGES};
use super::{Command, CredentialSource, SyncConfig, SyncError, SyncManager};
use crate::auth::MailCredential;
use crate::db::messages::message_summary_cols;
use crate::db::{self, drafts, folders, messages};
use crate::imap::fake::FakeServer;
use crate::imap::ImapError;
use crate::ipc::hub::{Hub, HubEvent, Topic};
use crate::models::{
    AccountId, FolderId, Message, MessageSummary, SendState, SenderState, SyncStatus,
};

/// Panics one time when it is set.
#[derive(Default)]
struct Password(AtomicBool);

#[async_trait::async_trait]
impl CredentialSource for Password {
    async fn credential(&self, _: AccountId) -> Result<MailCredential, SyncError> {
        assert!(!self.0.swap(false, Ordering::SeqCst), "test");
        Ok(MailCredential::Password("pass".to_string().into()))
    }
}

struct Lab {
    pool: SqlitePool,
    hub: Hub,
    server: FakeServer,
    sync: SyncManager,
    password: Arc<Password>,
    account: AccountId,
    _files: tempfile::TempDir,
}

fn mail(id: &str, headers: &str, body: &str) -> String {
    format!("Message-ID: <{id}>\r\nFrom: a@example.com\r\n{headers}\r\n{body}")
}

fn mail_with_file(id: &str) -> String {
    mail(
        id,
        "Subject: file\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n",
        "--b\r\n\r\ntext\r\n--b\r\nContent-Type: text/csv; name=\"a.csv\"\r\n\
         Content-Disposition: attachment; filename=\"a.csv\"\r\n\r\n1,2\r\n--b--\r\n",
    )
}

impl Lab {
    async fn new() -> Self {
        Self::with_config(SyncConfig {
            full_pass_interval: Duration::from_secs(3600),
            first_retry: Duration::from_millis(10),
            last_retry: Duration::from_millis(40),
        })
        .await
    }

    async fn with_config(config: SyncConfig) -> Self {
        let files = tempfile::tempdir().unwrap();
        let pool = db::connect(&files.path().join("postblox.db"))
            .await
            .unwrap();
        let account = db::test_account(&pool).await;
        let hub = Hub::new();
        let server = FakeServer::new();
        let password = Arc::new(Password::default());
        let sync = SyncManager::new(
            pool.clone(),
            hub.clone(),
            Arc::new(server.clone()),
            password.clone(),
            config,
        );
        Self {
            pool,
            hub,
            server,
            sync,
            password,
            account,
            _files: files,
        }
    }

    /// Start, and wait until every folder was compared once.
    async fn started() -> Self {
        let lab = Self::new().await;
        lab.start().await;
        lab
    }

    async fn start(&self) {
        self.sync.start(self.account).await;
        self.settle().await;
    }

    /// Compare every folder, and wait until the task waits for changes.
    async fn settle(&self) {
        let sync = |reply| Command::Sync { reply };
        self.request(sync).await.unwrap();
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(super::account::Reply<T>) -> Command,
    ) -> Result<T, SyncError> {
        self.sync.request(self.account, command).await
    }

    async fn folder(&self, name: &str) -> FolderId {
        let all = folders::list_by_account(&self.pool, self.account);
        let folder = all.await.unwrap().into_iter().find(|f| f.name == name);
        folder.expect("folder exists").id
    }

    async fn rows(&self, folder: FolderId) -> Vec<MessageSummary> {
        let q = concat!(
            "SELECT ",
            message_summary_cols!(""),
            " FROM messages WHERE folder_id = ? ORDER BY internal_date DESC, uid DESC"
        );
        let rows = sqlx::query_as(q).bind(folder).fetch_all(&self.pool).await;
        rows.unwrap()
    }

    /// Subjects and UIDs, newest first.
    async fn list(&self, folder: &str) -> Vec<(String, i64)> {
        let folder = self.folder(folder).await;
        let rows = self.rows(folder).await;
        rows.into_iter()
            .map(|m| (m.subject.unwrap_or_default(), m.uid))
            .collect()
    }

    async fn message(&self, folder: &str, uid: i64) -> Message {
        let folder = self.folder(folder).await;
        let rows = self.rows(folder).await;
        let id = rows.into_iter().find(|m| m.uid == uid).unwrap().id;
        messages::get(&self.pool, id).await.unwrap().unwrap()
    }

    /// Path of the first attachment of a message.
    async fn stored_file(&self, folder: &str, uid: i64) -> std::path::PathBuf {
        let message = self.message(folder, uid).await.head.id;
        let files = db::attachments::list_for_message(&self.pool, message);
        let root = crate::attachments::attachment_root(&self.pool);
        let path = &files.await.unwrap()[0].storage_path;
        root.await.unwrap().join(path)
    }

    async fn status(&self) -> (SyncStatus, Option<String>) {
        let account = db::accounts::get(&self.pool, self.account);
        let account = account.await.unwrap().unwrap();
        (account.sync_status, account.sync_error)
    }
}

/// Wait until `condition` is true.
async fn until<F: std::future::Future<Output = bool>>(condition: impl Fn() -> F) {
    let wait = async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("the condition is true in time");
}

/// Hears one topic.
struct Listener {
    events: broadcast::Receiver<HubEvent>,
    topic: Topic,
}

impl Listener {
    fn new(hub: &Hub, topic: Topic) -> Self {
        Self {
            events: hub.subscribe(),
            topic,
        }
    }

    async fn next(&mut self) -> Arc<Value> {
        let next = async {
            loop {
                let (topic, data) = self.events.recv().await.unwrap();
                if topic == self.topic {
                    return data;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("an event in time")
    }

    fn heard_nothing(&mut self) -> bool {
        std::iter::from_fn(|| self.events.try_recv().ok()).all(|(topic, _)| topic != self.topic)
    }
}

#[tokio::test]
async fn test_first_sync_downloads_every_folder_and_leaves_the_server_alone() {
    let lab = Lab::new().await;
    let mut new_mail = Listener::new(&lab.hub, Topic::MailNew);
    for n in 1..=250 {
        lab.server.state().deliver(
            "INBOX",
            mail(&format!("{n}@x"), &format!("Subject: s{n}\r\n"), "hi"),
        );
    }
    lab.server
        .state()
        .deliver("Work", mail("w@x", "Subject: work\r\n", "hi"));
    lab.start().await;

    let inbox = lab.list("INBOX").await;
    assert_eq!(inbox.len(), 250);
    assert_eq!(inbox[0], ("s250".to_string(), 250));
    assert_eq!(lab.list("Work").await.len(), 1);
    assert_eq!(lab.status().await.0, SyncStatus::Idle);
    assert!(new_mail.heard_nothing(), "old mail is not new mail");
    assert!(lab.server.state().message("INBOX", 1).flags.is_empty());
    assert_eq!(lab.server.state().logins, 1);
}

#[tokio::test]
async fn test_new_mail_arrives_without_a_request() {
    let lab = Lab::started().await;
    let mut new_mail = Listener::new(&lab.hub, Topic::MailNew);
    lab.server
        .change(|s| s.deliver("INBOX", mail("n@x", "Subject: news\r\n", "hi")));
    let event = new_mail.next().await;
    assert_eq!(event["account_id"], serde_json::json!(lab.account));
    assert_eq!(lab.list("INBOX").await, [("news".to_string(), 1)]);
}

#[tokio::test]
async fn test_changes_on_the_server_reach_the_local_copy() {
    for has_modseq in [true, false] {
        let lab = Lab::new().await;
        lab.server.state().has_modseq = has_modseq;
        for n in 1..=3 {
            lab.server
                .state()
                .deliver("INBOX", mail(&format!("{n}@x"), "", "hi"));
        }
        lab.start().await;
        let mut updates = Listener::new(&lab.hub, Topic::MailUpdated);

        lab.server.change(|s| {
            s.flag("INBOX", 1, &["\\Seen", "\\Flagged"]);
            s.remove("INBOX", 2);
        });
        let (removed, flagged) = (updates.next().await, updates.next().await);

        assert_eq!(removed["removed"].as_array().unwrap().len(), 1);
        assert_eq!(flagged["flags"].as_array().unwrap().len(), 1);
        let uids: Vec<i64> = lab.list("INBOX").await.iter().map(|m| m.1).collect();
        assert_eq!(uids, [3, 1], "modseq: {has_modseq}");
        let flags = lab.message("INBOX", 1).await.head.flags;
        assert_eq!(flags.to_vec(), ["\\Seen", "\\Flagged"]);
        assert_eq!(lab.server.state().fetches, 1, "bodies are not loaded again");
    }
}

#[tokio::test]
async fn test_message_gone_from_the_server_takes_its_files_and_thread_along() {
    let lab = Lab::new().await;
    lab.server.state().deliver("INBOX", mail_with_file("f@x"));
    lab.start().await;
    let path = lab.stored_file("INBOX", 1).await;
    assert!(path.exists());

    lab.server.change(|s| s.remove("INBOX", 1));
    lab.settle().await;

    assert!(lab.list("INBOX").await.is_empty());
    assert!(!path.exists());
    let threads: i64 = sqlx::query_scalar("SELECT count(*) FROM threads")
        .fetch_one(&lab.pool)
        .await
        .unwrap();
    assert_eq!(threads, 0);
}

#[tokio::test]
async fn test_set_flags_changes_the_server_first() {
    let lab = Lab::new().await;
    lab.server.state().deliver("INBOX", mail("1@x", "", "hi"));
    lab.start().await;
    let id = lab.message("INBOX", 1).await.head.id;
    let star = |reply| Command::SetFlags {
        ids: vec![id],
        add: vec!["\\Flagged".into()],
        remove: vec!["\\Seen".into()],
        reply,
    };

    lab.server.state().refuses_changes = true;
    let refused = lab.request(star).await;
    assert!(matches!(
        refused,
        Err(SyncError::Imap(ImapError::Refused(_)))
    ));
    assert!(lab.message("INBOX", 1).await.head.flags.to_vec().is_empty());

    lab.server.state().refuses_changes = false;
    lab.request(star).await.unwrap();
    assert_eq!(lab.server.state().message("INBOX", 1).flags, ["\\Flagged"]);
    assert_eq!(
        lab.message("INBOX", 1).await.head.flags.to_vec(),
        ["\\Flagged"]
    );
    assert_eq!(
        lab.server.state().logins,
        1,
        "a refusal keeps the connection"
    );
}

#[tokio::test]
async fn test_move_keeps_the_message_id_and_uses_the_new_uid() {
    let lab = Lab::new().await;
    for n in 1..=2 {
        lab.server
            .state()
            .deliver("INBOX", mail(&format!("{n}@x"), "", "hi"));
        lab.server
            .state()
            .deliver("Archive", mail(&format!("old{n}@x"), "", "hi"));
    }
    lab.start().await;
    let id = lab.message("INBOX", 1).await.head.id;
    let target = lab.folder("Archive").await;

    lab.request(|reply| Command::Move {
        ids: vec![id],
        target,
        reply,
    })
    .await
    .unwrap();

    let moved = lab.message("Archive", 3).await;
    assert_eq!(moved.head.id, id);
    assert_eq!(moved.head.message_id_header.as_deref(), Some("1@x"));
    assert_eq!(lab.list("Archive").await.len(), 3);
    assert_eq!(lab.list("INBOX").await.len(), 1);
    lab.settle().await;
    assert_eq!(lab.message("Archive", 3).await.head.id, id);
    assert_eq!(lab.server.state().folder("Archive").messages.len(), 3);
}

#[tokio::test]
async fn test_move_on_a_server_without_new_uids_downloads_the_message_again() {
    let lab = Lab::new().await;
    lab.server.state().reports_new_uids = false;
    lab.server
        .state()
        .deliver("INBOX", mail("1@x", "Subject: s\r\n", "hi"));
    lab.start().await;
    let id = lab.message("INBOX", 1).await.head.id;
    let target = lab.folder("Work").await;
    lab.request(|reply| Command::Move {
        ids: vec![id],
        target,
        reply,
    })
    .await
    .unwrap();
    assert!(lab.list("INBOX").await.is_empty());
    until(|| async { lab.list("Work").await == [("s".to_string(), 1)] }).await;
}

#[tokio::test]
async fn test_move_to_a_folder_with_an_unknown_numbering() {
    for (stored, keeps_id) in [(None, true), (Some(9), false)] {
        let lab = Lab::new().await;
        lab.server.state().deliver("INBOX", mail("1@x", "", "hi"));
        lab.start().await;
        let id = lab.message("INBOX", 1).await.head.id;
        let target = lab.folder("Archive").await;
        sqlx::query("UPDATE folders SET uid_validity = ?, uid_next = NULL WHERE id = ?")
            .bind(stored)
            .bind(target)
            .execute(&lab.pool)
            .await
            .unwrap();
        lab.request(|reply| Command::Move {
            ids: vec![id],
            target,
            reply,
        })
        .await
        .unwrap();
        lab.settle().await;
        let moved = lab.rows(target).await;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id == id, keeps_id, "{stored:?}");
    }
}

#[tokio::test]
async fn test_move_replaces_a_stale_message_with_its_files() {
    let lab = Lab::new().await;
    lab.server.state().deliver("Archive", mail_with_file("f@x"));
    lab.server.state().deliver("INBOX", mail("1@x", "", "hi"));
    lab.start().await;
    let files = lab.stored_file("Archive", 1).await;
    assert!(files.exists());
    {
        let mut state = lab.server.state();
        state.remove("Archive", 1);
        state.folder("Archive").uid_next = 1;
    }
    let id = lab.message("INBOX", 1).await.head.id;
    let target = lab.folder("Archive").await;
    lab.request(|reply| Command::Move {
        ids: vec![id],
        target,
        reply,
    })
    .await
    .unwrap();
    assert_eq!(lab.message("Archive", 1).await.head.id, id);
    assert!(!files.exists());
}

#[tokio::test]
async fn test_copies_in_other_folders_are_compared_after_a_change() {
    let lab = Lab::new().await;
    for folder in ["INBOX", "Work"] {
        lab.server.state().deliver(folder, mail("1@x", "", "hi"));
    }
    lab.start().await;
    let ids = vec![lab.message("INBOX", 1).await.head.id];
    // Gmail also takes the copy out of the other labels.
    lab.server.state().remove("Work", 1);
    lab.request(|reply| Command::Expunge { ids, reply })
        .await
        .unwrap();
    until(|| async { lab.list("Work").await.is_empty() }).await;
}

#[tokio::test]
async fn test_expunge_and_fetch() {
    let lab = Lab::new().await;
    let raw = mail("1@x", "Subject: s\r\n", "hi");
    lab.server.state().deliver("Trash", raw.clone());
    lab.start().await;
    let id = lab.message("Trash", 1).await.head.id;
    let fetched = lab.request(|reply| Command::Fetch { id, reply }).await;
    assert_eq!(fetched.unwrap(), raw.as_bytes());

    let delete = |reply| Command::Expunge {
        ids: vec![id],
        reply,
    };
    lab.request(delete).await.unwrap();
    assert!(lab.server.state().folder("Trash").messages.is_empty());
    assert!(lab.list("Trash").await.is_empty());
    assert!(matches!(
        lab.request(delete).await,
        Err(SyncError::NotFound(_))
    ));
}

#[tokio::test]
async fn test_server_that_renumbers_a_folder_gets_a_new_download() {
    let lab = Lab::new().await;
    for n in 1..=3 {
        lab.server.state().deliver(
            "INBOX",
            mail(&format!("{n}@x"), &format!("Subject: s{n}\r\n"), ""),
        );
    }
    lab.start().await;
    let stale = lab.message("INBOX", 2).await.head.id;
    {
        let mut state = lab.server.state();
        let inbox = state.folder("INBOX");
        inbox.uid_validity = 2;
        inbox.messages.remove(0);
        inbox.messages[0].uid = 1;
        inbox.messages[1].uid = 2;
    }
    let command = |reply| Command::Expunge {
        ids: vec![stale],
        reply,
    };
    let refused = lab.request(command).await;
    assert!(matches!(refused, Err(SyncError::FolderRebuilt(_))));
    assert_eq!(lab.server.state().folder("INBOX").messages.len(), 2);

    lab.settle().await;
    assert_eq!(
        lab.list("INBOX").await,
        [("s3".to_string(), 2), ("s2".to_string(), 1)]
    );
}

#[tokio::test]
async fn test_lost_connection_is_opened_again() {
    let lab = Lab::started().await;
    lab.server.change(|s| {
        s.deliver("INBOX", mail("1@x", "Subject: s\r\n", ""));
        s.drops_connection = true;
    });
    let mut new_mail = Listener::new(&lab.hub, Topic::MailNew);
    if lab.list("INBOX").await.is_empty() {
        new_mail.next().await;
    }
    assert_eq!(lab.list("INBOX").await.len(), 1);
    assert_eq!(lab.server.state().logins, 2);
}

#[tokio::test]
async fn test_command_that_finds_a_dead_connection_runs_on_the_next_one() {
    let lab = Lab::new().await;
    lab.server.state().deliver("INBOX", mail("1@x", "", "hi"));
    lab.start().await;
    let ids = vec![lab.message("INBOX", 1).await.head.id];
    lab.server.state().drops_connection = true;
    lab.request(|reply| Command::SetFlags {
        ids,
        add: vec!["\\Seen".into()],
        remove: vec![],
        reply,
    })
    .await
    .unwrap();
    assert_eq!(lab.server.state().message("INBOX", 1).flags, ["\\Seen"]);
    assert_eq!(lab.server.state().logins, 2);
}

#[tokio::test]
async fn test_account_works_again_after_a_panic() {
    let lab = Lab::new().await;
    lab.password.0.store(true, Ordering::SeqCst);
    lab.start().await;
    assert!(!lab.password.0.load(Ordering::SeqCst));
    assert_eq!(lab.status().await, (SyncStatus::Idle, None));
}

#[tokio::test]
async fn test_wrong_password_stops_until_the_account_is_started_again() {
    let lab = Lab::new().await;
    lab.server.state().password = "other".into();
    lab.sync.start(lab.account).await;
    for _ in 0..2 {
        let refused = lab.request(|reply| Command::Sync { reply }).await;
        assert!(matches!(refused, Err(SyncError::NotConnected(_))));
    }
    // A task that tries again logs in before it answers the second request.
    assert_eq!(lab.server.state().logins, 1, "no more attempts");
    let (status, error) = lab.status().await;
    assert_eq!(status, SyncStatus::Error);
    assert!(error.unwrap().contains("wrong password"));

    lab.server.state().password = "pass".into();
    lab.start().await;
    assert_eq!(lab.status().await, (SyncStatus::Idle, None));
}

#[tokio::test]
async fn test_login_that_is_refused_for_another_reason_is_tried_again() {
    let lab = Lab::new().await;
    lab.server.state().password = "other".into();
    lab.server.state().login_refusal = "the bridge starts";
    lab.sync.start(lab.account).await;
    until(|| async { lab.server.state().logins > 2 }).await;
    lab.server.state().password = "pass".into();
    until(|| async { lab.status().await == (SyncStatus::Idle, None) }).await;
}

/// Waits of one hour, so that no attempt comes from the clock in a test.
fn slow_retry() -> SyncConfig {
    SyncConfig {
        full_pass_interval: Duration::from_secs(3600),
        first_retry: Duration::from_secs(3600),
        last_retry: Duration::from_secs(3600),
    }
}

#[tokio::test]
async fn test_commands_after_a_refused_login_get_one_early_login_in_the_wait() {
    for refusal in ["the bridge starts", "[UNAVAILABLE] try later"] {
        let lab = Lab::with_config(slow_retry()).await;
        lab.server.state().password = "other".into();
        lab.server.state().login_refusal = refusal;
        lab.sync.start(lab.account).await;
        until(|| async { lab.status().await.0 == SyncStatus::Error }).await;

        for _ in 0..10 {
            let refused = lab.request(|reply| Command::Sync { reply }).await;
            let Err(SyncError::NotConnected(text)) = refused else {
                panic!("{refusal}: {refused:?}");
            };
            assert!(text.contains(refusal), "{text}");
        }
        assert_eq!(lab.server.state().logins, 2, "{refusal}");
    }
}

#[tokio::test]
async fn test_command_after_a_refused_login_logs_in_when_the_server_is_ready() {
    let lab = Lab::with_config(slow_retry()).await;
    lab.server.state().password = "other".into();
    lab.server.state().login_refusal = "the bridge starts";
    lab.sync.start(lab.account).await;
    until(|| async { lab.status().await.0 == SyncStatus::Error }).await;

    lab.server.state().password = "pass".into();
    lab.request(|reply| Command::Sync { reply }).await.unwrap();
    assert_eq!(lab.server.state().logins, 2);
}

#[tokio::test]
async fn test_command_after_a_lost_connection_connects_at_once() {
    let lab = Lab::with_config(slow_retry()).await;
    lab.server.state().deliver("INBOX", mail("1@x", "", "hi"));
    lab.start().await;
    let ids = vec![lab.message("INBOX", 1).await.head.id];
    lab.server.change(|s| s.drops_connection = true);
    until(|| async { lab.status().await.0 == SyncStatus::Error }).await;

    lab.request(|reply| Command::SetFlags {
        ids,
        add: vec!["\\Seen".into()],
        remove: vec![],
        reply,
    })
    .await
    .unwrap();
    assert_eq!(lab.server.state().message("INBOX", 1).flags, ["\\Seen"]);
    assert_eq!(lab.server.state().logins, 2);
}

#[tokio::test]
async fn test_mail_that_arrives_during_a_download_is_found_at_once() {
    let lab = Lab::started().await;
    lab.server.change(|state| {
        state.arrives_during_fetch = Some(mail("2@x", "Subject: second\r\n", "").into());
        state.deliver("INBOX", mail("1@x", "Subject: first\r\n", ""));
    });
    until(|| async { lab.list("INBOX").await.len() == 2 }).await;
}

#[tokio::test]
async fn test_undelivered_message_is_tried_again() {
    let lab = Lab::new().await;
    for n in 1..=3 {
        lab.server
            .state()
            .deliver("INBOX", mail(&format!("{n}@x"), "", ""));
    }
    lab.server.state().undelivered.insert(2);
    lab.start().await;
    let uids: Vec<i64> = lab.list("INBOX").await.iter().map(|m| m.1).collect();
    assert_eq!(uids, [3, 1]);

    lab.server.state().undelivered.clear();
    lab.settle().await;
    assert_eq!(lab.list("INBOX").await.len(), 3);
}

#[tokio::test]
async fn test_undelivered_message_does_not_stop_the_news_of_a_folder() {
    let lab = Lab::started().await;
    let mut new_mail = Listener::new(&lab.hub, Topic::MailNew);
    let deliver = |n: u32| {
        lab.server.change(|s| {
            s.deliver("INBOX", mail(&format!("{n}@x"), "", ""));
        });
    };
    lab.server.state().undelivered.insert(1);
    for n in 1..=3 {
        deliver(n);
        lab.settle().await;
    }
    let first = new_mail.next().await;
    let second = new_mail.next().await;
    assert_eq!(
        [&first["message_id"], &second["message_id"]],
        [
            &serde_json::json!(lab.message("INBOX", 2).await.head.id),
            &serde_json::json!(lab.message("INBOX", 3).await.head.id),
        ]
    );
    assert!(new_mail.heard_nothing());

    lab.server.state().undelivered.clear();
    lab.settle().await;
    let late = new_mail.next().await;
    let id = lab.message("INBOX", 1).await.head.id;
    assert_eq!(late["message_id"], serde_json::json!(id));
}

#[tokio::test]
async fn test_message_that_gets_a_label_is_announced_once() {
    let lab = Lab::started().await;
    let mut new_mail = Listener::new(&lab.hub, Topic::MailNew);
    lab.server.state().deliver("INBOX", mail("1@x", "", ""));
    lab.settle().await;
    new_mail.next().await;
    lab.server.state().deliver("Work", mail("1@x", "", ""));
    lab.settle().await;
    assert_eq!(lab.list("Work").await.len(), 1);
    assert!(new_mail.heard_nothing());
}

#[tokio::test]
async fn test_many_flag_changes_arrive_in_parts() {
    let lab = Lab::new().await;
    let total = CHUNK + 200;
    for n in 1..=total {
        lab.server
            .state()
            .deliver("INBOX", mail(&format!("{n}@x"), "", ""));
    }
    lab.start().await;
    let mut updates = Listener::new(&lab.hub, Topic::MailUpdated);
    for uid in 1..=total {
        lab.server.state().flag("INBOX", uid as u32, &["\\Seen"]);
    }
    let report = lab.request(|reply| Command::Sync { reply }).await.unwrap();
    assert_eq!(report.updated, total as u64);
    for expected in [CHUNK, 200] {
        let update = updates.next().await;
        assert_eq!(update["flags"].as_array().unwrap().len(), expected);
    }
    assert!(updates.heard_nothing());
}

#[tokio::test]
async fn test_interrupted_first_download_goes_on_and_shows_the_newest_mail_first() {
    let lab = Lab::new().await;
    let (step, total) = (STEP_MESSAGES as u64, 2 * STEP_MESSAGES as u64 + 50);
    for n in 1..=total {
        lab.server
            .state()
            .deliver("INBOX", mail(&format!("{n}@x"), "", ""));
    }
    let mut progress = Listener::new(&lab.hub, Topic::AccountSynced);
    lab.sync.start(lab.account).await;
    let first = progress.next().await;
    assert_eq!(
        (&first["added"], &first["remaining"]),
        (&step.into(), &(total - step).into())
    );
    assert_eq!(lab.list("INBOX").await[0].1, total as i64);
    lab.sync.stop(lab.account).await;

    let before = lab.list("INBOX").await.len() as u64;
    lab.sync.start(lab.account).await;
    let next = progress.next().await;
    let left = next["added"].as_u64().unwrap() + next["remaining"].as_u64().unwrap();
    assert!(
        left <= total - step && before >= step,
        "{left} after {before}"
    );
    lab.settle().await;
    assert_eq!(lab.list("INBOX").await.len() as u64, total);
}

#[tokio::test]
async fn test_long_download_selects_its_folder_once() {
    let lab = Lab::started().await;
    let total = 2 * STEP_MESSAGES + 50;
    for n in 1..=total {
        lab.server
            .state()
            .deliver("INBOX", mail(&format!("{n}@x"), "", ""));
    }
    let before = lab.server.state().selects;
    lab.settle().await;
    assert_eq!(lab.list("INBOX").await.len(), total);
    // The inbox for the download, each of the 5 folders for the pass that
    // the request asked for, and the inbox again at the end.
    assert_eq!(lab.server.state().selects - before, 1 + 5 + 1);
}

#[tokio::test]
async fn test_command_during_a_long_download_leaves_the_download_in_its_folder() {
    let lab = Lab::new().await;
    lab.server
        .state()
        .deliver("Archive", mail("a@x", "Subject: archived\r\n", ""));
    lab.start().await;
    let archived = lab.message("Archive", 1).await.head.id;
    let total = 4 * STEP_MESSAGES as i64;
    for n in 1..=total {
        let subject = format!("Subject: s{n}\r\n");
        lab.server
            .state()
            .deliver("INBOX", mail(&format!("{n}@x"), &subject, ""));
    }
    let mut progress = Listener::new(&lab.hub, Topic::AccountSynced);
    lab.server.change(|_| {});
    progress.next().await;
    lab.request(|reply| Command::SetFlags {
        ids: vec![archived],
        add: vec!["\\Seen".into()],
        remove: vec![],
        reply,
    })
    .await
    .unwrap();
    lab.settle().await;

    assert_eq!(lab.server.state().message("Archive", 1).flags, ["\\Seen"]);
    let inbox = lab.list("INBOX").await;
    assert_eq!(inbox.len() as i64, total);
    // The Archive has a message with UID 1 too.
    let wrong: Vec<_> = inbox
        .iter()
        .filter(|(subject, uid)| *subject != format!("s{uid}"))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[tokio::test]
async fn test_commands_one_after_another_do_not_wait_for_changes_between_them() {
    let lab = Lab::new().await;
    lab.server.state().deliver("INBOX", mail("1@x", "", ""));
    lab.start().await;
    let ids = vec![lab.message("INBOX", 1).await.head.id];
    let before = lab.server.state().idles;
    for n in 0..5 {
        let seen = vec!["\\Seen".to_string()];
        let (add, remove) = match n % 2 {
            0 => (seen, vec![]),
            _ => (vec![], seen),
        };
        let ids = ids.clone();
        lab.request(|reply| Command::SetFlags {
            ids,
            add,
            remove,
            reply,
        })
        .await
        .unwrap();
    }
    lab.settle().await;
    // Each command came while the task compared the inbox after the one
    // before, so only the last request is followed by a wait.
    assert_eq!(lab.server.state().idles - before, 1);
}

#[tokio::test]
async fn test_reply_that_is_downloaded_first_is_in_the_same_thread() {
    let lab = Lab::new().await;
    {
        let mut state = lab.server.state();
        state.deliver("INBOX", mail("1@x", "Subject: Plan\r\n", ""));
        for n in 10..110 {
            state.deliver("INBOX", mail(&format!("{n}@x"), "", ""));
        }
        state.deliver("INBOX", mail("3@x", "References: <1@x> <2@x>\r\n", ""));
        state.deliver("Sent", mail("2@x", "In-Reply-To: <1@x>\r\n", ""));
    }
    lab.start().await;
    let thread = lab.message("INBOX", 1).await.head.thread_id.unwrap();
    let ids = messages::list_by_thread(&lab.pool, thread).await.unwrap();
    assert_eq!(ids.len(), 3);
}

#[tokio::test]
async fn test_folder_deleted_on_the_server_is_removed() {
    let lab = Lab::new().await;
    lab.server.state().deliver("Work", mail("1@x", "", ""));
    lab.start().await;
    lab.server.state().folders.remove("Work");
    lab.settle().await;
    let names = folders::list_by_account(&lab.pool, lab.account).await;
    assert!(!names.unwrap().iter().any(|folder| folder.name == "Work"));
}

#[tokio::test]
async fn test_folder_list_without_an_inbox_deletes_nothing() {
    let lab = Lab::new().await;
    lab.server.state().deliver("Work", mail("1@x", "", ""));
    lab.start().await;
    let folders = std::mem::take(&mut lab.server.state().folders);
    let refused = lab.request(|reply| Command::Sync { reply }).await;
    assert!(
        matches!(refused, Err(SyncError::NotConnected(_))),
        "{refused:?}"
    );
    assert_eq!(lab.list("Work").await.len(), 1);

    lab.server.state().folders = folders;
    lab.settle().await;
    assert_eq!(lab.list("Work").await.len(), 1);
}

#[tokio::test]
async fn test_sent_copy_answers_an_unknown_send() {
    let lab = Lab::started().await;
    let draft = drafts::test_draft(&lab.pool, lab.account).await;
    drafts::set_send_state(&lab.pool, draft.id, Some(SendState::Unknown))
        .await
        .unwrap();
    let message_id = draft.message_id_header.unwrap();
    let mime = mail(&message_id, "Subject: mine\r\n", "").into_bytes();
    lab.request(|reply| Command::SaveSent { mime, reply })
        .await
        .unwrap();
    until(|| async { lab.list("Sent").await == [("mine".to_string(), 1)] }).await;
    assert_eq!(lab.message("Sent", 1).await.head.flags.to_vec(), ["\\Seen"]);
    assert!(drafts::get(&lab.pool, draft.id).await.unwrap().is_none());
}

#[tokio::test]
async fn test_sent_copy_of_a_new_account_waits_for_the_folder_list() {
    let lab = Lab::new().await;
    lab.sync.start(lab.account).await;
    let mime = mail("1@x", "Subject: mine\r\n", "").into_bytes();
    lab.request(|reply| Command::SaveSent { mime, reply })
        .await
        .unwrap();
    until(|| async { lab.list("Sent").await == [("mine".to_string(), 1)] }).await;
}

#[tokio::test]
async fn test_screener_learns_who_is_new_and_removes_blocked_mail() {
    let lab = Lab::new().await;
    let from = |id: &str, address: &str| {
        format!("Message-ID: <{id}>\r\nFrom: {address}\r\nTo: friend@example.com\r\n\r\nhi")
    };
    lab.server
        .state()
        .deliver("INBOX", from("1@x", "old@example.com"));
    lab.start().await;
    let state = async |address: &str| {
        let sender = db::senders::get(&lab.pool, address).await.unwrap();
        sender.map(|sender| sender.state)
    };
    assert_eq!(state("old@example.com").await, Some(SenderState::Accepted));

    lab.server.change(|s| {
        s.deliver("INBOX", from("2@x", "stranger@example.com"));
        s.deliver("Sent", from("3@x", "me@example.com"));
    });
    lab.settle().await;
    assert_eq!(state("stranger@example.com").await, Some(SenderState::New));
    for known in ["friend@example.com", "me@example.com"] {
        let found = state(known).await;
        assert_eq!(found, Some(SenderState::Accepted), "{known}");
    }

    db::senders::decide(&lab.pool, "stranger@example.com", SenderState::Blocked)
        .await
        .unwrap();
    let mut new_mail = Listener::new(&lab.hub, Topic::MailNew);
    lab.server
        .change(|s| s.deliver("INBOX", from("4@x", "Stranger@example.com")));
    until(|| async { lab.server.state().folder("Trash").messages.len() == 2 }).await;
    assert_eq!(lab.server.state().folder("INBOX").messages.len(), 1);
    assert!(new_mail.heard_nothing(), "blocked mail is not announced");
}

#[tokio::test]
async fn test_new_sender_who_looks_like_a_known_one_has_a_warning() {
    let lab = Lab::new().await;
    let from = |id: &str, from: &str| {
        format!("Message-ID: <{id}>\r\nFrom: {from}\r\nTo: me@example.com\r\n\r\nhi")
    };
    lab.server.change(|s| {
        s.deliver("INBOX", from("1@x", "Ann Lee <ann@acme.example>"));
    });
    lab.start().await;
    lab.server.change(|s| {
        s.deliver("INBOX", from("2@x", "Newsletter <hi@shop.example>"));
        s.deliver("INBOX", from("3@x", "Ann Lee <ann@evil.example>"));
        s.deliver("INBOX", from("4@x", "Ann Lee <ann@acme.example>"));
    });
    lab.settle().await;
    let warning = async |address: &str| {
        let sender = db::senders::get(&lab.pool, address).await.unwrap();
        sender.unwrap().warning
    };
    assert_eq!(warning("hi@shop.example").await, None);
    assert_eq!(warning("ann@acme.example").await, None);
    let text = warning("ann@evil.example").await.unwrap();
    assert!(
        text.ends_with("another address: ann@acme.example"),
        "{text}"
    );

    lab.server.change(|s| {
        s.deliver("INBOX", from("5@x", "Ann Lee <hi@shop.example>"));
    });
    lab.settle().await;
    assert!(
        warning("hi@shop.example").await.is_some(),
        "a later name counts too"
    );
}

#[tokio::test]
async fn test_request_for_an_account_without_a_task_is_refused() {
    let lab = Lab::new().await;
    let refused = lab.request(|reply| Command::Sync { reply });
    assert!(matches!(refused.await, Err(SyncError::MissingCredentials)));
}
