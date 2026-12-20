//! Starts one task per account and sends commands to it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::account::{AccountTask, Command, CredentialSource, Reply, SyncConfig, Work};
use super::SyncError;
use crate::db;
use crate::imap::ImapConnector;
use crate::ipc::Hub;
use crate::models::AccountId;

/// Commands that can wait for one account.
const QUEUE: usize = 64;

/// Longest wait for the answer to a command.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(90);

/// The running account tasks.
pub struct SyncManager {
    pool: SqlitePool,
    hub: Hub,
    connector: Arc<dyn ImapConnector>,
    credentials: Arc<dyn CredentialSource>,
    config: SyncConfig,
    tasks: Mutex<HashMap<AccountId, Task>>,
}

struct Task {
    commands: mpsc::Sender<Command>,
    cancel: CancellationToken,
    join: JoinHandle<()>,
}

impl Task {
    async fn stop(self) {
        self.cancel.cancel();
        if let Err(error) = self.join.await {
            tracing::error!(%error, "account task failed");
        }
    }
}

impl SyncManager {
    /// Create a manager without tasks.
    pub fn new(
        pool: SqlitePool,
        hub: Hub,
        connector: Arc<dyn ImapConnector>,
        credentials: Arc<dyn CredentialSource>,
        config: SyncConfig,
    ) -> Self {
        Self {
            pool,
            hub,
            connector,
            credentials,
            config,
            tasks: Mutex::new(HashMap::new()),
        }
    }

    /// Start the task of every account that has a stored secret.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Db`] if the accounts can not be read.
    pub async fn start_all(&self) -> Result<(), SyncError> {
        for account in db::accounts::list(&self.pool).await? {
            if account.secret_ref.is_some() {
                self.start(account.id).await;
            }
        }
        Ok(())
    }

    /// Start the task of an account. A running task is replaced, so that a
    /// new password or server takes effect.
    pub async fn start(&self, account: AccountId) {
        let mut tasks = self.tasks.lock().await;
        if let Some(old) = tasks.remove(&account) {
            old.stop().await;
        }
        let (commands, receiver) = mpsc::channel(QUEUE);
        let cancel = CancellationToken::new();
        let task = AccountTask {
            pool: self.pool.clone(),
            hub: self.hub.clone(),
            connector: self.connector.clone(),
            credentials: self.credentials.clone(),
            account,
            config: self.config,
            commands: receiver,
            work: Work::default(),
        };
        let join = tokio::spawn(task.run(cancel.clone()));
        tasks.insert(
            account,
            Task {
                commands,
                cancel,
                join,
            },
        );
    }

    /// Stop the task of an account.
    pub async fn stop(&self, account: AccountId) {
        if let Some(task) = self.tasks.lock().await.remove(&account) {
            task.stop().await;
        }
    }

    /// Stop all tasks.
    pub async fn stop_all(&self) {
        let tasks: Vec<Task> = self
            .tasks
            .lock()
            .await
            .drain()
            .map(|(_, task)| task)
            .collect();
        futures::future::join_all(tasks.into_iter().map(Task::stop)).await;
    }

    /// Send a command to the task of an account and wait for the answer.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::MissingCredentials`] when the account has no task,
    /// [`SyncError::NotConnected`] when its server can not be reached,
    /// [`SyncError::Busy`] when too many commands wait,
    /// [`SyncError::TimedOut`] when there is no answer in time, and the error
    /// of the command itself.
    pub async fn request<T>(
        &self,
        account: AccountId,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, SyncError> {
        let commands = self
            .tasks
            .lock()
            .await
            .get(&account)
            .map(|task| task.commands.clone())
            .ok_or(SyncError::MissingCredentials)?;
        let (reply, answer) = oneshot::channel();
        commands
            .try_send(command(reply))
            .map_err(|_| SyncError::Busy)?;
        match tokio::time::timeout(ANSWER_TIMEOUT, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(SyncError::NotConnected("sync stopped".into())),
            Err(_) => Err(SyncError::TimedOut),
        }
    }
}
