//! Connects to the daemon, and starts it when it does not run.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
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
    let database = paths::database()?;
    let log = paths::log(&database);
    let failed = |error: std::io::Error| LaunchError::Start(error.to_string());
    let mut daemon = start(&log).map_err(failed)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let exited = daemon.try_wait().map_err(failed)?;
        match Client::connect(&socket, role, name).await {
            Err(ClientError::NoDaemon(_)) => {}
            other => {
                let owner = std::fs::read_to_string(paths::lock(&database));
                end_unless_owner(daemon, &owner.map_err(failed)?)
                    .await
                    .map_err(failed)?;
                return Ok(other?);
            }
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

/// End a new process when another one, the `owner` of the lock, became the
/// daemon. A slow one would take the lock after `postblox stop`.
async fn end_unless_owner(mut process: Child, owner: &str) -> std::io::Result<()> {
    match process.id() {
        Some(id) if id.to_string() != owner => process.kill().await,
        _ => Ok(()),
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
    Command::new(in_place(std::env::current_exe()?))
        .args(["daemon", "--background"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
}

/// The file that is now at the place of this program. Linux marks the path
/// when an update replaced the file of a program that runs.
fn in_place(program: PathBuf) -> PathBuf {
    match program.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(path) => OsStr::from_bytes(path).into(),
        None => program,
    }
}

#[cfg(test)]
mod tests {
    use rustix::process::{kill_process, test_kill_process, Pid, Signal};

    use super::*;

    #[tokio::test]
    async fn test_new_process_ends_only_when_another_one_is_the_daemon() {
        for is_owner in [true, false] {
            let process = Command::new("sleep").arg("60").spawn().unwrap();
            let id = process.id().unwrap();
            let owner = if is_owner { id } else { id + 1 };
            end_unless_owner(process, &owner.to_string()).await.unwrap();
            let id = Pid::from_raw(id as i32).unwrap();
            assert_eq!(test_kill_process(id).is_ok(), is_owner);
            if is_owner {
                kill_process(id, Signal::KILL).unwrap();
            }
        }
    }
}
