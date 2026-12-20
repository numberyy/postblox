//! Connects to the daemon, and starts it when it does not run.

use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::ipc::{Client, ClientError, ErrorCode, Event};
use crate::ops::Role;
use crate::paths::{self, NoHome};

/// Longest wait for a new daemon.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// Wait between two attempts to connect to a new daemon.
const RETRY: Duration = Duration::from_millis(20);
/// Above this size a new daemon starts a new log and keeps one old log.
const LOG_LIMIT: u64 = 5 * 1024 * 1024;

/// Why there is no connection to a daemon.
#[derive(Debug, Error)]
pub enum LaunchError {
    /// The daemon refused, or the connection failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// There is no place for the files of postblox.
    #[error(transparent)]
    NoHome(#[from] NoHome),
    /// The daemon could not be started.
    #[error("the daemon did not start: {0}")]
    Start(String),
}

impl LaunchError {
    /// The error as JSON, for agents.
    pub fn describe(&self) -> Value {
        let code = match self {
            Self::Client(ClientError::Rpc(error)) => json!(error.code),
            Self::Client(ClientError::Closed) => json!("daemon_stopped"),
            Self::Client(_) | Self::NoHome(_) | Self::Start(_) => json!("no_daemon"),
        };
        json!({"error": {"code": code, "message": self.to_string()}})
    }

    /// The code of the daemon, if it answered.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Client(ClientError::Rpc(error)) => Some(error.code),
            _ => None,
        }
    }
}

/// Connect to the daemon of this user. Start it first when it does not run.
///
/// # Errors
///
/// Returns [`LaunchError::Start`] with the last line of the log when the
/// daemon does not come up.
pub async fn connect_or_start(
    role: Role,
    name: &str,
) -> Result<(Client, mpsc::Receiver<Event>), LaunchError> {
    let socket = paths::socket()?;
    match Client::connect(&socket, role, name).await {
        Err(ClientError::NoDaemon(_)) => {}
        other => return Ok(other?),
    }
    let log = paths::log(&paths::database()?);
    let failed = |error: std::io::Error| LaunchError::Start(error.to_string());
    let mut daemon = start(&log).map_err(failed)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let exited = daemon.try_wait().map_err(failed)?;
        match Client::connect(&socket, role, name).await {
            Err(ClientError::NoDaemon(_)) => {}
            other => return Ok(other?),
        }
        let has_failed = exited.is_some_and(|status| !status.success());
        if has_failed || Instant::now() > deadline {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let last = text.lines().last().unwrap_or("no reason is known");
            let log = log.display();
            return Err(LaunchError::Start(format!("{last} (log: {log})")));
        }
        tokio::time::sleep(RETRY).await;
        // It gave way to a daemon that starts or stops at this moment.
        if exited.is_some() {
            daemon = start(&log).map_err(failed)?;
        }
    }
}

fn start(log: &Path) -> std::io::Result<Child> {
    paths::create_parent(log)?;
    if std::fs::metadata(log).is_ok_and(|metadata| metadata.len() > LOG_LIMIT) {
        std::fs::rename(log, log.with_extension("old.log"))?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)?;
    Command::new(std::env::current_exe()?)
        .args(["daemon", "--background"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
}
