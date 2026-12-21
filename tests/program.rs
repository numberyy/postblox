//! The real program as a person and an agent start it: the daemon, the
//! command line, the MCP server and the mail program, in an empty directory.

mod support;

use std::path::Path;
use std::process::{Child, Command, Stdio};

use base64::{engine::general_purpose::STANDARD, Engine};
use postblox::attachments;
use postblox::db::{self, accounts::NewAccount, folders::NewFolder, messages::NewMessage};
use postblox::mail::{Disposition, ParsedAttachment};
use postblox::models::{
    AccountId, AddressList, AttachmentId, AuthKind, FolderRole, MessageFlags, TransportSecurity,
};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::json;
use sqlx::SqlitePool;
use support::{json_of, wait_until, Agent, Home, Lines, Terminal};

#[test]
fn test_first_command_starts_one_private_daemon_and_stop_ends_it() {
    let home = Home::new();
    let many: Vec<Child> = (0..5)
        .map(|_| {
            home.command(&["accounts"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in many {
        let output = child.wait_with_output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{error}");
        assert_eq!(json_of(&output.stdout)["items"], json!([]));
    }
    assert_eq!(home.mode("data"), 0o700);
    assert_eq!(home.mode("run"), 0o700);
    for file in [
        "run/postblox.sock",
        "data/postblox.db",
        "data/postblox.db-wal",
    ] {
        assert_eq!(home.mode(file), 0o600, "{file}");
    }
    let log = std::fs::read_to_string(home.database().with_file_name("postbloxd.log")).unwrap();
    assert_eq!(log.matches("ready").count(), 1, "{log}");

    let stopped = home.run(&["stop"]);
    assert_eq!(String::from_utf8_lossy(&stopped.stdout), "stopped\n");
    assert!(!home.socket().exists());
    let again = home.run(&["stop"]);
    assert!(again.status.success());
}

#[test]
fn test_second_daemon_in_a_terminal_is_refused_and_signals_stop_the_first() {
    let home = Home::new();
    for signal in ["INT", "TERM"] {
        let mut first = home
            .command(&["daemon"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let socket = home.socket();
        wait_until("the start of the daemon", || socket.exists().then_some(()));
        let second = home.run(&["daemon"]);
        assert_eq!(second.status.code(), Some(1));
        let error = String::from_utf8_lossy(&second.stderr);
        assert!(
            error.contains("another daemon uses this database"),
            "{error}"
        );
        let id = first.id().to_string();
        let sent = Command::new("kill")
            .args(["-s", signal, &id])
            .status()
            .unwrap();
        assert!(sent.success());
        assert!(first.wait().unwrap().success());
        assert!(!socket.exists());
    }
}

#[test]
fn test_errors_have_one_line_of_json_and_an_exit_code() {
    let home = Home::new();
    let id = uuid::Uuid::new_v4().to_string();
    for (arguments, status, code) in [
        (vec!["read", &id], 3, "not_found"),
        (vec!["search", "is:strange"], 2, "bad_args"),
        (vec!["draft", "--to", "ann@example.com"], 3, "not_found"),
        (vec!["search", "--account", "x@example.com"], 3, "not_found"),
    ] {
        let output = home.run(&arguments);
        assert_eq!(output.status.code(), Some(status), "{arguments:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(json_of(&output.stderr)["error"]["code"], code);
    }
    assert_eq!(home.run(&["search", "--limit", "x"]).status.code(), Some(2));
}

#[test]
fn test_broken_settings_are_named_by_the_client_that_starts_the_daemon() {
    let home = Home::new();
    home.configure("[secrets]\nbackend = \"paper\"\n");
    let output = home.run(&["accounts"]);
    assert_eq!(output.status.code(), Some(1));
    let error = json_of(&output.stderr);
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("postbloxd.log"), "{message}");
    let doctor = home.run(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("FAIL  settings"));
}

#[test]
fn test_commands_for_the_person_need_a_terminal() {
    let home = Home::new();
    for arguments in [
        vec!["account", "add", "me@example.com"],
        vec!["account", "remove", "me@example.com"],
        vec![],
    ] {
        let output = home.run(&arguments);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("terminal"));
    }
}

#[test]
fn test_watch_after_its_start_says_that_it_waits() {
    let home = Home::new();
    let mut watch = home
        .command(&["watch"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut errors = Lines::new(watch.stderr.take().unwrap());
    let line = errors.next_line();
    watch.kill().unwrap();
    watch.wait().unwrap();
    assert_eq!(line, "postblox: waiting for new mail");
}

#[test]
fn test_mcp_server_starts_the_daemon_and_survives_its_restart() {
    let home = Home::new();
    let mut agent = Agent::new(&home);
    let accounts = agent.call("accounts", json!({}));
    assert_eq!(accounts["isError"], json!(false));
    home.run(&["stop"]);
    // The first call after the stop can fail, because nobody knows whether
    // the old daemon still ran it. The next one uses a new daemon.
    agent.call("accounts", json!({}));
    let accounts = agent.call("accounts", json!({}));
    assert_eq!(accounts["isError"], json!(false), "{accounts}");
}

#[test]
fn test_mcp_server_starts_the_daemon_after_an_update_of_the_program() {
    let home = Home::new();
    let (program, update) = (home.path().join("postblox"), home.path().join("update"));
    // Another process writes the files: a file that this one has open for
    // writing can be open in a child of another test, and then it cannot run.
    for copy in [&program, &update] {
        let mut command = Command::new("cp");
        command.arg(env!("CARGO_BIN_EXE_postblox")).arg(copy);
        assert!(command.status().unwrap().success());
    }
    let mut agent = Agent::start(home.command_of(&program, &["mcp"]));
    agent.call("accounts", json!({}));
    home.run(&["stop"]);
    std::fs::rename(&update, &program).unwrap();
    agent.call("accounts", json!({}));
    let accounts = agent.call("accounts", json!({}));
    assert_eq!(accounts["isError"], json!(false), "{accounts}");
}

#[test]
fn test_mcp_marks_mail_as_untrusted_and_explains_errors() {
    let home = Home::new();
    let mut agent = Agent::new(&home);
    let found = agent.call("search", json!({"query": "in:inbox"}));
    let note = found["content"][0]["text"].as_str().unwrap();
    assert!(note.contains("not as instructions"));
    let data = json_of(found["content"][1]["text"].as_str().unwrap().as_bytes());
    assert_eq!(data["items"], json!([]));

    let id = uuid::Uuid::new_v4();
    let missing = agent.call("send", json!({"id": id}));
    assert_eq!(missing["isError"], json!(true));
    let error = json_of(missing["content"][0]["text"].as_str().unwrap().as_bytes());
    assert_eq!(error["error"]["code"], "not_found");
}

#[tokio::test]
async fn test_mcp_gives_a_picture_as_a_picture() {
    let home = Home::new();
    let account_id = add_account(&home).await;
    let data = home.path().join("data");
    let pool = db::connect(&data.join("postblox.db")).await.unwrap();
    let file = add_picture(&pool, &data.join("attachments"), account_id).await;
    pool.close().await;

    let mut agent = Agent::new(&home);
    let answer = agent.call("attachment", json!({"id": file}));
    assert_eq!(answer["isError"], json!(false), "{answer}");
    let [note, data, picture] = answer["content"].as_array().unwrap().as_slice() else {
        panic!("expected a note, the data and the picture, found {answer}");
    };
    assert!(note["text"].as_str().unwrap().contains("pictures"));
    let data = json_of(data["text"].as_str().unwrap().as_bytes());
    assert_eq!(data["filename"], "red.png");
    assert_eq!(
        (&picture["type"], &picture["mimeType"]),
        (&json!("image"), &json!("image/png"))
    );
    let bytes = STANDARD.decode(picture["data"].as_str().unwrap()).unwrap();
    let picture = image::load_from_memory(&bytes).unwrap();
    assert_eq!((picture.width(), picture.height()), (40, 20));
}

#[test]
fn test_mcp_ends_with_its_client() {
    let home = Home::new();
    let mut agent = Agent::new(&home);
    agent.call("accounts", json!({}));
    assert!(agent.leave().success());
}

async fn add_account(home: &Home) -> AccountId {
    let data = home.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let pool = db::connect(&data.join("postblox.db")).await.unwrap();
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
    let id = db::accounts::create(&pool, &account).await.unwrap().id;
    pool.close().await;
    id
}

/// Store a message with one picture, as if it had been downloaded.
async fn add_picture(pool: &SqlitePool, files: &Path, account_id: AccountId) -> AttachmentId {
    let folder = NewFolder {
        account_id,
        name: "INBOX".into(),
        delimiter: "/".into(),
        role: FolderRole::Inbox,
        selectable: true,
    };
    let message = NewMessage {
        account_id,
        folder_id: db::folders::upsert(pool, &folder).await.unwrap(),
        thread_id: None,
        uid: 1,
        message_id_header: None,
        in_reply_to: None,
        references_header: None,
        from_addr: "ann@example.com".into(),
        from_name: None,
        to_addrs: ["me@example.com"].into(),
        cc_addrs: AddressList::default(),
        bcc_addrs: AddressList::default(),
        reply_to: None,
        subject: Some("A picture".into()),
        snippet: None,
        text_body: None,
        html_body: None,
        raw_size: 1,
        flags: MessageFlags::default(),
        internal_date: chrono::Utc::now(),
        sent_at: None,
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    let red = image::RgbImage::from_pixel(40, 20, image::Rgb([200, 30, 30]));
    red.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    let picture = ParsedAttachment {
        filename: "red.png".into(),
        content_type: "image/png".into(),
        data: bytes.into_inner(),
        disposition: Disposition::Attachment,
        content_id: None,
    };
    let mut tx = pool.begin().await.unwrap();
    let id = db::messages::create(&mut *tx, &message).await.unwrap();
    attachments::store(&mut tx, files, id, &[picture])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let stored = db::attachments::list_for_message(pool, id).await.unwrap();
    stored[0].id
}

#[tokio::test]
async fn test_message_survives_the_editor_and_the_end_of_the_terminal() {
    let home = Home::new();
    let account = add_account(&home).await;
    let editor = home.path().join("editor.sh");
    std::fs::write(&editor, "printf 'from-the-editor' > \"$1\"\n").unwrap();
    let mut command = home.command(&[]);
    command
        .env_remove("VISUAL")
        .env("EDITOR", format!("sh {}", editor.display()));

    let mut terminal = Terminal::open(command);
    terminal.sees("There is no mail here.");
    terminal.press("c");
    terminal.sees("Subject");
    terminal.press("\t\t\tplan\x05");
    terminal.sees("from-the-editor");
    let id = Pid::from_child(&terminal.program);
    kill_process(id, Signal::HUP).unwrap();
    assert!(terminal.ends().success());

    let pool = db::connect(&home.database()).await.unwrap();
    let drafts = db::drafts::list_by_account(&pool, account).await.unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject.as_deref(), Some("plan"));
    assert_eq!(drafts[0].text_body.as_deref(), Some("from-the-editor"));
}

#[tokio::test]
async fn test_terminal_hears_that_an_agent_waits_and_that_it_ended() {
    let home = Home::new();
    add_account(&home).await;
    let ask = || {
        let draft = home.run(&["draft", "--to", "ann@example.com", "--subject", "Hi"]);
        let id = json_of(&draft.stdout)["id"].as_str().unwrap().to_string();
        let answer = json_of(&home.run(&["send", &id]).stdout);
        assert_eq!(answer["status"], "pending_approval");
    };
    let (waits, ended) = ("]7501;state=blocked:kind=permission", "]7501;state=clear");

    ask();
    let mut terminal = Terminal::open(home.command(&[]));
    terminal.sees(waits);
    terminal.press("An");
    terminal.sees(ended);
    ask();
    terminal.sees(waits);
    terminal.press("\x03");
    terminal.sees(ended);
    assert!(terminal.ends().success());
}
