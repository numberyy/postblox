//! The task that owns the server connection of one account.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::folder::{self, FolderPass};
use super::{FolderReport, SyncError};
use crate::auth::MailCredential;
use crate::db;
use crate::guard::guard;
use crate::imap::{IdleOutcome, ImapConnector, ImapError, ImapSession};
use crate::ipc::{Hub, Topic};
use crate::models::{
    AccountId, Folder, FolderId, FolderRole, MessageFlags, MessageId, MessageSummary, SyncStatus,
};
use crate::net::MailServer;

/// Where a [`Command`] sends its result.
pub type Reply<T> = oneshot::Sender<Result<T, SyncError>>;

/// Work for the task of an account.
#[derive(Debug)]
pub enum Command {
    /// Compare every folder with the server now.
    Sync {
        /// Receives what changed.
        reply: Reply<FolderReport>,
    },
    /// Add and remove flags.
    SetFlags {
        /// Messages to change.
        ids: Vec<MessageId>,
        /// Flags to add.
        add: Vec<String>,
        /// Flags to remove.
        remove: Vec<String>,
        /// Receives the result.
        reply: Reply<()>,
    },
    /// Move messages to another folder.
    Move {
        /// Messages to move.
        ids: Vec<MessageId>,
        /// Destination.
        target: FolderId,
        /// Receives the result.
        reply: Reply<()>,
    },
    /// Delete messages without a way back.
    Expunge {
        /// Messages to delete.
        ids: Vec<MessageId>,
        /// Receives the result.
        reply: Reply<()>,
    },
    /// Put a sent message into the Sent folder.
    SaveSent {
        /// The message as it was sent.
        mime: Vec<u8>,
        /// Receives the result.
        reply: Reply<()>,
    },
    /// Download a message again.
    Fetch {
        /// The message.
        id: MessageId,
        /// Receives the message as it was sent.
        reply: Reply<Vec<u8>>,
    },
}

impl Command {
    fn is_abandoned(&self) -> bool {
        match self {
            Self::Sync { reply } => reply.is_closed(),
            Self::SetFlags { reply, .. }
            | Self::Move { reply, .. }
            | Self::Expunge { reply, .. }
            | Self::SaveSent { reply, .. } => reply.is_closed(),
            Self::Fetch { reply, .. } => reply.is_closed(),
        }
    }

    /// The caller may have given up, so a failed send is not an error.
    fn refuse(self, error: SyncError) {
        match self {
            Self::Sync { reply } => drop(reply.send(Err(error))),
            Self::SetFlags { reply, .. }
            | Self::Move { reply, .. }
            | Self::Expunge { reply, .. }
            | Self::SaveSent { reply, .. } => drop(reply.send(Err(error))),
            Self::Fetch { reply, .. } => drop(reply.send(Err(error))),
        }
    }
}

/// Times that control an account task.
#[derive(Debug, Clone, Copy)]
pub struct SyncConfig {
    /// Time between two passes over all folders. The inbox reports changes
    /// by itself and does not wait for this.
    pub full_pass_interval: Duration,
    /// Wait after the first failure. It doubles with each failure.
    pub first_retry: Duration,
    /// Longest wait between two attempts.
    pub last_retry: Duration,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            full_pass_interval: Duration::from_secs(5 * 60),
            first_retry: Duration::from_secs(5),
            last_retry: Duration::from_secs(5 * 60),
        }
    }
}

/// How far a connection came before it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reached {
    /// No login, because the server refused it or was not reached.
    Nothing,
    /// The server accepted the login.
    Login,
    /// The connection had nothing left to do.
    Idle,
}

/// Supplies the credential for each new connection, so that a token can be
/// renewed and a changed password is used.
#[async_trait::async_trait]
pub trait CredentialSource: Send + Sync {
    /// Return a credential that is valid now.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::MissingCredentials`] when nothing is stored, and
    /// [`SyncError::Credential`] when the store or the token server fails.
    async fn credential(&self, account: AccountId) -> Result<MailCredential, SyncError>;
}

pub(super) struct AccountTask {
    pub(super) pool: SqlitePool,
    pub(super) hub: Hub,
    pub(super) connector: Arc<dyn ImapConnector>,
    pub(super) credentials: Arc<dyn CredentialSource>,
    pub(super) account: AccountId,
    pub(super) config: SyncConfig,
    pub(super) commands: mpsc::Receiver<Command>,
    pub(super) work: Work,
}

/// What the task still has to do.
#[derive(Default)]
pub(super) struct Work {
    commands: VecDeque<Command>,
    /// Folders to compare with the server. A folder leaves the list when its
    /// comparison starts, so a later change puts it back.
    folders: VecDeque<FolderId>,
    /// Get the folder list, then compare every folder.
    all_folders: bool,
    /// Who waits until no folder is left.
    callers: Vec<Reply<FolderReport>>,
    /// What changed since the last time that no folder was left.
    report: FolderReport,
}

impl Work {
    fn add_folder(&mut self, folder: FolderId) {
        if !self.folders.contains(&folder) {
            self.folders.push_back(folder);
        }
    }

    fn has_folders(&self) -> bool {
        self.all_folders || !self.folders.is_empty()
    }

    fn is_waited_for(&self) -> bool {
        !self.commands.is_empty() || !self.callers.is_empty()
    }

    fn refuse(&mut self, reason: &str) {
        let callers = self.callers.drain(..).map(|reply| Command::Sync { reply });
        for command in self.commands.drain(..).chain(callers) {
            command.refuse(SyncError::NotConnected(reason.to_string()));
        }
    }
}

impl AccountTask {
    /// Run until `cancel` fires.
    pub(super) async fn run(mut self, cancel: CancellationToken) {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = self.reconnect_forever() => {}
        }
    }

    async fn reconnect_forever(&mut self) {
        let mut wait = self.config.first_retry;
        // The time of the retry, when a command started the attempt before it.
        let mut planned_retry: Option<Instant> = None;
        loop {
            let planned = planned_retry.take();
            self.report(SyncStatus::Syncing, None).await;
            let started = Instant::now();
            let mut reached = Reached::Nothing;
            let error = guard(self.serve(&mut reached))
                .await
                .unwrap_or_else(Into::into);
            tracing::warn!(account = %self.account, %error, "sync stopped");
            if reached == Reached::Idle && self.work.is_waited_for() {
                // The first command after a sleep of the computer finds a dead
                // connection. It did not run yet, so it gets a new one.
                continue;
            }
            let text = error.to_string();
            self.report(SyncStatus::Error, Some(text.clone())).await;
            self.work.refuse(&text);

            if error.needs_sign_in() {
                while let Some(command) = self.commands.recv().await {
                    command.refuse(SyncError::NotConnected(text.clone()));
                }
                return;
            }
            if started.elapsed() > self.config.last_retry {
                wait = self.config.first_retry;
            }
            if matches!(error, SyncError::Imap(ImapError::Auth(_))) {
                // Servers lock an account after many wrong passwords.
                wait = self.config.last_retry;
            }
            // A command starts an attempt at once, so that a server that is
            // ready again is used. A server that refused the login, for a
            // password or because it is busy, gets only one such login in each
            // wait. Then the commands are refused until the wait is over.
            let is_refused = reached == Reached::Nothing
                && matches!(
                    error,
                    SyncError::Imap(ImapError::Auth(_) | ImapError::Refused(_))
                );
            let (retry_at, can_start_early) = match planned {
                Some(retry_at) if is_refused => (retry_at, false),
                _ => (Instant::now() + wait, true),
            };
            let retry = tokio::time::sleep_until(retry_at);
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    command = self.commands.recv() => match command {
                        Some(command) if can_start_early => {
                            self.work.commands.push_back(command);
                            planned_retry = Some(retry_at);
                            break;
                        }
                        Some(command) => {
                            command.refuse(SyncError::NotConnected(text.clone()));
                        }
                        None => return,
                    },
                    () = &mut retry => {
                        wait = (wait * 2).min(self.config.last_retry);
                        break;
                    }
                }
            }
        }
    }

    async fn connect(&self) -> Result<Box<dyn ImapSession>, SyncError> {
        let account = db::accounts::get(&self.pool, self.account)
            .await?
            .ok_or(SyncError::UnknownAccount)?;
        let credential = self.credentials.credential(self.account).await?;
        let server = MailServer::imap(&account).map_err(ImapError::from)?;
        Ok(self
            .connector
            .open(&server, account.login_name(), &credential)
            .await?)
    }

    /// Connect and work until that fails. `reached` tells how far the
    /// connection came.
    async fn serve(&mut self, reached: &mut Reached) -> SyncError {
        match self.serve_inner(reached).await {
            Err(error) => error,
            Ok(never) => match never {},
        }
    }

    async fn serve_inner(
        &mut self,
        reached: &mut Reached,
    ) -> Result<std::convert::Infallible, SyncError> {
        let mut session = self.connect().await?;
        *reached = Reached::Login;
        let session = &mut *session;
        let mut inbox = self.refresh_folders(session).await?;
        let mut next_full_pass = None;
        loop {
            if self.work.all_folders {
                inbox = self.refresh_folders(session).await?;
                next_full_pass = None;
            }
            self.run_commands(session).await?;
            if let Some(folder) = self.work.folders.pop_front() {
                self.sync_folder(session, folder).await?;
                continue;
            }
            // The inbox is last, because the server reports only changes of the
            // folder that was selected last. Mail that arrives during a
            // download is found by one more comparison.
            let has_changes = self.sync_folder(session, inbox).await?
                || self.move_blocked_mail(session, inbox).await?;
            if has_changes || self.work.has_folders() {
                continue;
            }
            *reached = Reached::Idle;
            self.report(SyncStatus::Idle, None).await;
            let report = std::mem::take(&mut self.work.report);
            for reply in self.work.callers.drain(..) {
                // The caller may have given up; the work is done in any case.
                let _ = reply.send(Ok(report));
            }

            let next_full_pass = *next_full_pass
                .get_or_insert_with(|| Instant::now() + self.config.full_pass_interval);
            // A command that came during the comparison of the inbox runs
            // first. The inbox is compared again after it.
            let mut command = self.commands.try_recv().ok();
            let outcome = if command.is_some() {
                Ok(IdleOutcome::Woken)
            } else {
                let timeout = next_full_pass.saturating_duration_since(Instant::now());
                let wake = async { command = self.commands.recv().await };
                tokio::pin!(wake);
                session.idle(timeout, wake).await
            };
            self.work.commands.extend(command);
            self.work.all_folders |= Instant::now() >= next_full_pass;
            if outcome? == IdleOutcome::Changed {
                self.report(SyncStatus::Syncing, None).await;
            }
        }
    }

    /// Update the folder list, and plan to compare every folder, in the order
    /// in which a person misses them. Returns the inbox.
    async fn refresh_folders(
        &mut self,
        session: &mut dyn ImapSession,
    ) -> Result<FolderId, SyncError> {
        let on_server = session.folders().await?;
        // A list without an inbox is wrong, and nothing is deleted for it.
        if !on_server
            .iter()
            .any(|folder| folder.role == FolderRole::Inbox)
        {
            return Err(SyncError::NotFound("the server lists no inbox".into()));
        }
        for folder in &on_server {
            db::folders::upsert(
                &self.pool,
                &db::folders::NewFolder {
                    account_id: self.account,
                    name: folder.name.clone(),
                    delimiter: folder.delimiter.clone(),
                    role: folder.role,
                    selectable: folder.selectable,
                },
            )
            .await?;
        }
        let mut local = db::folders::list_by_account(&self.pool, self.account).await?;
        for folder in &local {
            if !on_server.iter().any(|known| known.name == folder.name) {
                let messages = db::messages::stored_uids(&self.pool, folder.id).await?;
                let ids: Vec<MessageId> = messages.iter().map(|message| message.id).collect();
                folder::remove(&self.pool, &ids).await?;
                db::folders::delete(&self.pool, folder.id).await?;
            }
        }
        local.retain(|folder| {
            folder.selectable && on_server.iter().any(|known| known.name == folder.name)
        });
        local.sort_by_key(|folder| match folder.role {
            FolderRole::Inbox => 0,
            FolderRole::Sent => 1,
            FolderRole::Drafts => 2,
            FolderRole::Custom => 3,
            FolderRole::Archive => 4,
            FolderRole::All => 5,
            FolderRole::Trash => 6,
            FolderRole::Spam => 7,
        });
        self.work.folders = local.iter().map(|folder| folder.id).collect();
        self.work.all_folders = false;
        local
            .iter()
            .find(|folder| folder.role == FolderRole::Inbox)
            .map(|folder| folder.id)
            .ok_or_else(|| SyncError::NotFound("the inbox can not be opened".into()))
    }

    /// Sync one folder. Commands that arrive during a long download run
    /// between its steps. Returns whether the folder changed.
    async fn sync_folder(
        &mut self,
        session: &mut dyn ImapSession,
        folder: FolderId,
    ) -> Result<bool, SyncError> {
        let pass = FolderPass::begin(&self.pool, &self.hub, session, folder).await;
        let Some(mut pass) = (match pass {
            Err(SyncError::Imap(error)) if error.keeps_connection() => {
                tracing::warn!(account = %self.account, %folder, %error, "folder skipped");
                return Ok(false);
            }
            other => other?,
        }) else {
            return Ok(false);
        };
        while pass.step(&self.pool, &self.hub, session).await? {
            if self.run_commands(session).await? {
                pass.select(session).await?;
            }
        }
        let report = pass.finish(&self.pool).await?;
        self.work.report += report;
        Ok(report.has_changes())
    }

    /// Mail of blocked senders goes to spam, so that it is also gone in the
    /// other mail programs of the person. Returns whether something moved.
    async fn move_blocked_mail(
        &mut self,
        session: &mut dyn ImapSession,
        inbox: FolderId,
    ) -> Result<bool, SyncError> {
        let messages = db::senders::blocked_messages(&self.pool, inbox).await?;
        if messages.is_empty() {
            return Ok(false);
        }
        let folders = db::folders::list_by_account(&self.pool, self.account).await?;
        let with_role = |role| folders.iter().find(|folder| folder.role == role);
        let Some(target) = with_role(FolderRole::Spam).or(with_role(FolderRole::Trash)) else {
            return Ok(false);
        };
        match self.move_to(session, &messages, target.id).await {
            Err(error) if error.keeps_connection() => {
                tracing::warn!(account = %self.account, %error, "blocked mail stays in the inbox");
                Ok(false)
            }
            result => result.map(|()| true),
        }
    }

    /// Returns whether a command started. It can have selected another
    /// folder, also when it failed.
    async fn run_commands(&mut self, session: &mut dyn ImapSession) -> Result<bool, SyncError> {
        let mut has_started = false;
        loop {
            while let Ok(command) = self.commands.try_recv() {
                self.work.commands.push_back(command);
            }
            let Some(command) = self.work.commands.pop_front() else {
                return Ok(has_started);
            };
            if !command.is_abandoned() {
                has_started = true;
                self.execute(session, command).await?;
            }
        }
    }

    /// Run one command and answer its caller. An error that breaks the
    /// connection is also returned here, so that the task connects again.
    async fn execute(
        &mut self,
        session: &mut dyn ImapSession,
        command: Command,
    ) -> Result<(), SyncError> {
        match command {
            Command::Sync { reply } => {
                self.work.callers.push(reply);
                self.work.all_folders = true;
                Ok(())
            }
            Command::SetFlags {
                ids,
                add,
                remove,
                reply,
            } => {
                let result = self.set_flags(session, &ids, &add, &remove).await;
                answer(reply, result)
            }
            Command::Move { ids, target, reply } => {
                let result = self.move_to(session, &ids, target).await;
                answer(reply, result)
            }
            Command::Expunge { ids, reply } => {
                let result = self.expunge(session, &ids).await;
                answer(reply, result)
            }
            Command::SaveSent { mime, reply } => {
                let result = self.save_sent(session, &mime).await;
                answer(reply, result)
            }
            Command::Fetch { id, reply } => {
                let result = self.fetch(session, id).await;
                answer(reply, result)
            }
        }
    }

    async fn set_flags(
        &self,
        session: &mut dyn ImapSession,
        ids: &[MessageId],
        add: &[String],
        remove: &[String],
    ) -> Result<(), SyncError> {
        for (folder, messages) in self.by_folder(ids).await? {
            let uids = self.select(session, &folder, &messages).await?;
            session.store_flags(&uids, add, remove).await?;
            let mut changed = Vec::new();
            let mut tx = db::write(&self.pool).await?;
            for message in &messages {
                let mut flags = message.flags.to_vec();
                flags.retain(|flag| !remove.contains(flag) && !add.contains(flag));
                flags.extend_from_slice(add);
                let flags = MessageFlags::from(flags);
                db::messages::set_flags(&mut *tx, message.id, &flags).await?;
                changed.push(json!({"id": message.id, "flags": flags}));
            }
            tx.commit().await?;
            self.publish_change(folder.id, json!([]), json!(changed));
        }
        Ok(())
    }

    async fn move_to(
        &mut self,
        session: &mut dyn ImapSession,
        ids: &[MessageId],
        target: FolderId,
    ) -> Result<(), SyncError> {
        let mut target = db::folders::get(&self.pool, target)
            .await?
            .filter(|folder| folder.account_id == self.account)
            .ok_or_else(|| SyncError::NotFound("the destination folder is gone".into()))?;
        for (folder, messages) in self.by_folder(ids).await? {
            if folder.id == target.id {
                continue;
            }
            let ids = ids_of(&messages);
            let copies = db::messages::folders_with_copies(&self.pool, &ids).await?;
            let uids = self.select(session, &folder, &messages).await?;
            let moved = session.move_to(&uids, &target.name).await?;

            if let (None, Some(new)) = (target.uid_validity, &moved) {
                db::folders::begin_sync(&self.pool, target.id, new.uid_validity).await?;
                target.uid_validity = Some(new.uid_validity.into());
            }
            // UIDs of another numbering say nothing about the stored ones.
            let moved = moved.filter(|new| target.uid_validity == Some(new.uid_validity.into()));
            let places: Vec<(MessageId, u32)> = messages
                .iter()
                .zip(&uids)
                .filter_map(|(message, uid)| Some((message.id, *moved.as_ref()?.uids.get(uid)?)))
                .collect();
            let lost: Vec<MessageId> = ids
                .iter()
                .filter(|id| !places.iter().any(|(placed, _)| placed == *id))
                .copied()
                .collect();
            self.place(target.id, &places).await?;
            folder::remove(&self.pool, &lost).await?;

            for folder in copies {
                self.work.add_folder(folder);
            }
            if !lost.is_empty() {
                self.work.add_folder(target.id);
            }
            self.publish_change(folder.id, json!(ids), json!([]));
            self.publish_change(target.id, json!([]), json!([]));
        }
        Ok(())
    }

    /// Store the new folder and UIDs of messages that the server moved.
    async fn place(&self, target: FolderId, places: &[(MessageId, u32)]) -> Result<(), SyncError> {
        // A server with labels can give a UID that is stored already.
        let uids: Vec<u32> = places.iter().map(|(_, uid)| *uid).collect();
        let taken = db::messages::with_uids(&self.pool, target, &uids).await?;
        let taken: Vec<MessageId> = taken.iter().map(|message| message.id).collect();
        folder::remove(&self.pool, &taken).await?;

        let mut tx = db::write(&self.pool).await?;
        for (id, uid) in places {
            db::messages::relocate(&mut *tx, *id, target, *uid).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn expunge(
        &mut self,
        session: &mut dyn ImapSession,
        ids: &[MessageId],
    ) -> Result<(), SyncError> {
        for (folder, messages) in self.by_folder(ids).await? {
            let ids = ids_of(&messages);
            let copies = db::messages::folders_with_copies(&self.pool, &ids).await?;
            let uids = self.select(session, &folder, &messages).await?;
            session.expunge(&uids).await?;
            folder::remove(&self.pool, &ids).await?;
            for folder in copies {
                self.work.add_folder(folder);
            }
            self.publish_change(folder.id, json!(ids), json!([]));
        }
        Ok(())
    }

    async fn save_sent(
        &mut self,
        session: &mut dyn ImapSession,
        mime: &[u8],
    ) -> Result<(), SyncError> {
        let sent = db::folders::list_by_account(&self.pool, self.account)
            .await?
            .into_iter()
            .find(|folder| folder.role == FolderRole::Sent)
            .ok_or_else(|| SyncError::NotFound("the account has no Sent folder".into()))?;
        session.append(&sent.name, mime).await?;
        self.work.add_folder(sent.id);
        Ok(())
    }

    async fn fetch(
        &self,
        session: &mut dyn ImapSession,
        id: MessageId,
    ) -> Result<Vec<u8>, SyncError> {
        let groups = self.by_folder(&[id]).await?;
        let (folder, messages) = groups.first().ok_or_else(gone)?;
        let uids = self.select(session, folder, messages).await?;
        session
            .fetch(&uids)
            .await?
            .pop()
            .map(|message| message.raw)
            .ok_or_else(gone)
    }

    /// Load messages and group them by folder. Refuses messages of other
    /// accounts and messages that are gone.
    async fn by_folder(
        &self,
        ids: &[MessageId],
    ) -> Result<Vec<(Folder, Vec<MessageSummary>)>, SyncError> {
        let messages = db::messages::summaries(&self.pool, ids).await?;
        let mut groups: BTreeMap<FolderId, Vec<MessageSummary>> = BTreeMap::new();
        for id in ids {
            let is_mine =
                |message: &&MessageSummary| message.id == *id && message.account_id == self.account;
            messages.iter().find(is_mine).ok_or_else(gone)?;
        }
        for message in messages {
            groups.entry(message.folder_id).or_default().push(message);
        }
        let mut result = Vec::with_capacity(groups.len());
        for (folder, messages) in groups {
            let folder = db::folders::get(&self.pool, folder)
                .await?
                .ok_or_else(gone)?;
            result.push((folder, messages));
        }
        Ok(result)
    }

    /// Select `folder` and return the UIDs of `messages`, unless the server
    /// gave these UIDs to other messages.
    async fn select(
        &self,
        session: &mut dyn ImapSession,
        folder: &Folder,
        messages: &[MessageSummary],
    ) -> Result<Vec<u32>, SyncError> {
        let state = session.select(&folder.name).await?;
        if folder.uid_validity != Some(i64::from(state.uid_validity)) {
            return Err(SyncError::FolderRebuilt(folder.name.clone()));
        }
        messages
            .iter()
            .map(|message| u32::try_from(message.uid).map_err(|_| gone()))
            .collect()
    }

    fn publish_change(
        &self,
        folder: FolderId,
        removed: serde_json::Value,
        flags: serde_json::Value,
    ) {
        self.hub.publish(
            Topic::MailUpdated,
            json!({
                "account_id": self.account,
                "folder_id": folder,
                "removed": removed,
                "flags": flags,
            }),
        );
    }

    async fn report(&self, status: SyncStatus, error: Option<String>) {
        let synced_at = (status == SyncStatus::Idle).then(Utc::now);
        if let Err(error) = db::accounts::update_sync(
            &self.pool,
            self.account,
            status,
            error.as_deref(),
            synced_at,
        )
        .await
        {
            tracing::warn!(account = %self.account, %error, "could not store the sync state");
        }
        self.hub.publish(
            Topic::SyncState,
            json!({"account_id": self.account, "status": status, "error": error}),
        );
    }
}

fn ids_of(messages: &[MessageSummary]) -> Vec<MessageId> {
    messages.iter().map(|message| message.id).collect()
}

fn gone() -> SyncError {
    SyncError::NotFound("the message is gone".into())
}

/// Give `result` to the caller. When the connection broke, also return an
/// error, so that the task connects again.
fn answer<T>(reply: Reply<T>, result: Result<T, SyncError>) -> Result<(), SyncError> {
    let broken = match &result {
        Err(error) if !error.keeps_connection() => Some(SyncError::Imap(ImapError::Protocol(
            format!("connection lost: {error}"),
        ))),
        _ => None,
    };
    // The caller may have given up; the work is done in any case.
    let _ = reply.send(result);
    broken.map_or(Ok(()), Err)
}
