//! A mail server in memory, for tests and for the demo.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::Notify;

use super::{
    FetchedMessage, FolderInfo, FolderState, IdleOutcome, ImapConnector, ImapError, ImapSession,
    ListedMessage, NewUids,
};
use crate::auth::MailCredential;
use crate::models::{FolderRole, MessageFlags};
use crate::net::{MailServer, NetError};

/// What the server holds and how it behaves. Tests change it directly.
pub struct State {
    pub folders: BTreeMap<String, FakeFolder>,
    pub password: String,
    /// What the server says to a wrong password. It is read as the live
    /// server reads it: a busy server is not a wrong password.
    pub login_refusal: &'static str,
    /// Number of logins so far.
    pub logins: u32,
    /// Number of `FETCH` commands so far.
    pub fetches: u32,
    /// Number of `SELECT` commands so far.
    pub selects: u32,
    /// Number of waits for changes so far. A wait costs a live server three
    /// round trips: `NOOP`, `IDLE` and `DONE`.
    pub idles: u32,
    /// A message that arrives in the same folder during the next `FETCH`.
    /// Sessions that wait do not hear of it.
    pub arrives_during_fetch: Option<Vec<u8>>,
    /// UIDs that the server lists but does not deliver.
    pub undelivered: HashSet<u32>,
    /// Answer `NO` to every command that changes mail.
    pub refuses_changes: bool,
    /// Close the connection at the next command.
    pub drops_connection: bool,
    /// Support for `CONDSTORE`.
    pub has_modseq: bool,
    /// Support for `COPYUID`.
    pub reports_new_uids: bool,
    modseq: u64,
}

pub struct FakeFolder {
    pub role: FolderRole,
    pub uid_validity: u32,
    pub uid_next: u32,
    pub messages: Vec<FakeMessage>,
}

#[derive(Clone)]
pub struct FakeMessage {
    pub uid: u32,
    pub flags: Vec<String>,
    pub raw: Vec<u8>,
    date: DateTime<Utc>,
    modseq: u64,
}

impl State {
    /// Deliver a message. Returns its UID.
    pub fn deliver(&mut self, folder: &str, raw: impl Into<Vec<u8>>) -> u32 {
        self.deliver_at(folder, raw, Utc::now())
    }

    /// Deliver a message that arrived at `date`. Returns its UID.
    pub fn deliver_at(
        &mut self,
        folder: &str,
        raw: impl Into<Vec<u8>>,
        date: DateTime<Utc>,
    ) -> u32 {
        self.modseq += 1;
        let modseq = self.modseq;
        let folder = self.folders.get_mut(folder).expect("BUG: unknown folder");
        let uid = folder.uid_next;
        folder.uid_next += 1;
        folder.messages.push(FakeMessage {
            uid,
            flags: Vec::new(),
            raw: raw.into(),
            date,
            modseq,
        });
        uid
    }

    pub fn flag(&mut self, folder: &str, uid: u32, flags: &[&str]) {
        self.modseq += 1;
        let modseq = self.modseq;
        let message = self.message(folder, uid);
        message.flags = flags.iter().map(|flag| flag.to_string()).collect();
        message.modseq = modseq;
    }

    pub fn message(&mut self, folder: &str, uid: u32) -> &mut FakeMessage {
        self.folder(folder)
            .messages
            .iter_mut()
            .find(|message| message.uid == uid)
            .expect("BUG: unknown uid")
    }

    pub fn remove(&mut self, folder: &str, uid: u32) {
        self.folder(folder).messages.retain(|m| m.uid != uid);
    }

    pub fn folder(&mut self, name: &str) -> &mut FakeFolder {
        self.folders.get_mut(name).expect("BUG: unknown folder")
    }
}

/// The server. Clones share one state.
#[derive(Clone)]
pub struct FakeServer {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}

impl Default for FakeServer {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeServer {
    /// A server with the usual folders and the password `pass`.
    pub fn new() -> Self {
        let folders = [
            ("INBOX", FolderRole::Inbox),
            ("Sent", FolderRole::Sent),
            ("Archive", FolderRole::Archive),
            ("Trash", FolderRole::Trash),
            ("Work", FolderRole::Custom),
        ];
        let folders = folders.map(|(name, role)| {
            let folder = FakeFolder {
                role,
                uid_validity: 1,
                uid_next: 1,
                messages: Vec::new(),
            };
            (name.to_string(), folder)
        });
        Self {
            state: Arc::new(Mutex::new(State {
                folders: folders.into(),
                password: "pass".into(),
                login_refusal: "[AUTHENTICATIONFAILED] wrong password",
                logins: 0,
                fetches: 0,
                selects: 0,
                idles: 0,
                arrives_during_fetch: None,
                undelivered: HashSet::new(),
                refuses_changes: false,
                drops_connection: false,
                has_modseq: true,
                reports_new_uids: true,
                modseq: 1,
            })),
            changed: Arc::new(Notify::new()),
        }
    }

    /// Look at the state without waking sessions that wait.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("BUG: fake server lock")
    }

    /// Change the state and tell sessions that wait.
    pub fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let result = change(&mut self.state());
        self.changed.notify_one();
        result
    }
}

#[async_trait::async_trait]
impl ImapConnector for FakeServer {
    async fn open(
        &self,
        _server: &MailServer,
        _username: &str,
        credential: &MailCredential,
    ) -> Result<Box<dyn ImapSession>, ImapError> {
        let mut state = self.state();
        state.logins += 1;
        if credential.secret() != state.password {
            let refusal = ImapError::Refused(state.login_refusal.into());
            return Err(refusal.of_login());
        }
        Ok(Box::new(Session {
            server: self.clone(),
            selected: String::new(),
        }))
    }
}

struct Session {
    server: FakeServer,
    selected: String,
}

impl Session {
    fn read(&self) -> Result<MutexGuard<'_, State>, ImapError> {
        let mut state = self.server.state();
        if std::mem::take(&mut state.drops_connection) {
            return Err(NetError::Io(std::io::ErrorKind::ConnectionReset.into()).into());
        }
        Ok(state)
    }

    fn write(&self) -> Result<MutexGuard<'_, State>, ImapError> {
        let state = self.read()?;
        if state.refuses_changes {
            return Err(ImapError::Refused("read-only".into()));
        }
        Ok(state)
    }
}

#[async_trait::async_trait]
impl ImapSession for Session {
    async fn folders(&mut self) -> Result<Vec<FolderInfo>, ImapError> {
        let state = self.read()?;
        let info = |(name, folder): (&String, &FakeFolder)| FolderInfo {
            name: name.clone(),
            delimiter: "/".into(),
            role: folder.role,
            selectable: true,
        };
        Ok(state.folders.iter().map(info).collect())
    }

    async fn select(&mut self, folder: &str) -> Result<FolderState, ImapError> {
        self.selected = folder.to_string();
        let mut state = self.read()?;
        state.selects += 1;
        let Some(folder) = state.folders.get(folder) else {
            return Err(ImapError::Refused("no such folder".into()));
        };
        Ok(FolderState {
            uid_validity: folder.uid_validity,
            uid_next: Some(folder.uid_next),
            exists: folder.messages.len() as u32,
            highest_modseq: state.has_modseq.then_some(state.modseq),
        })
    }

    async fn list(&mut self, changed_since: Option<u64>) -> Result<Vec<ListedMessage>, ImapError> {
        let mut state = self.read()?;
        let messages = &state.folder(&self.selected).messages;
        Ok(messages
            .iter()
            .filter(|message| changed_since.is_none_or(|since| message.modseq > since))
            .map(|message| ListedMessage {
                uid: message.uid,
                flags: MessageFlags::from(message.flags.clone()),
                size: Some(message.raw.len() as u32),
            })
            .collect())
    }

    async fn uids(&mut self) -> Result<Vec<u32>, ImapError> {
        let mut state = self.read()?;
        let messages = &state.folder(&self.selected).messages;
        Ok(messages.iter().map(|message| message.uid).collect())
    }

    async fn fetch(&mut self, uids: &[u32]) -> Result<Vec<FetchedMessage>, ImapError> {
        tokio::task::yield_now().await;
        let mut state = self.read()?;
        state.fetches += 1;
        let wanted: HashSet<u32> = uids.iter().copied().collect();
        let State {
            folders,
            undelivered,
            ..
        } = &*state;
        let folder = folders.get(&self.selected).expect("BUG: unknown folder");
        let found = folder
            .messages
            .iter()
            .filter(|message| wanted.contains(&message.uid) && !undelivered.contains(&message.uid))
            .map(|message| FetchedMessage {
                uid: message.uid,
                flags: MessageFlags::from(message.flags.clone()),
                internal_date: Some(message.date),
                raw: message.raw.clone(),
            })
            .collect();
        if let Some(raw) = state.arrives_during_fetch.take() {
            state.deliver(&self.selected, raw);
        }
        Ok(found)
    }

    async fn store_flags(
        &mut self,
        uids: &[u32],
        add: &[String],
        remove: &[String],
    ) -> Result<(), ImapError> {
        let mut state = self.write()?;
        for uid in uids {
            let mut flags = state.message(&self.selected, *uid).flags.clone();
            flags.retain(|flag| !add.contains(flag) && !remove.contains(flag));
            flags.extend_from_slice(add);
            let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
            state.flag(&self.selected, *uid, &flags);
        }
        Ok(())
    }

    async fn move_to(&mut self, uids: &[u32], folder: &str) -> Result<Option<NewUids>, ImapError> {
        let mut state = self.write()?;
        let mut moved = HashMap::new();
        for uid in uids {
            let message = state.message(&self.selected, *uid).clone();
            state.remove(&self.selected, *uid);
            let new = state.deliver_at(folder, message.raw, message.date);
            state.message(folder, new).flags = message.flags;
            moved.insert(*uid, new);
        }
        let uid_validity = state.folder(folder).uid_validity;
        Ok(state.reports_new_uids.then_some(NewUids {
            uid_validity,
            uids: moved,
        }))
    }

    async fn expunge(&mut self, uids: &[u32]) -> Result<(), ImapError> {
        let mut state = self.write()?;
        for uid in uids {
            state.remove(&self.selected, *uid);
        }
        Ok(())
    }

    async fn append(&mut self, folder: &str, message: &[u8]) -> Result<(), ImapError> {
        let mut state = self.write()?;
        let uid = state.deliver(folder, message);
        state.flag(folder, uid, &["\\Seen"]);
        Ok(())
    }

    async fn idle(
        &mut self,
        timeout: Duration,
        wake: Pin<&mut (dyn Future<Output = ()> + Send)>,
    ) -> Result<IdleOutcome, ImapError> {
        // A real server reports only changes of the selected folder.
        assert_eq!(self.selected, "INBOX", "BUG: idle with another folder");
        self.server.state().idles += 1;
        let outcome = tokio::select! {
            biased;
            _ = wake => IdleOutcome::Woken,
            _ = self.server.changed.notified() => IdleOutcome::Changed,
            _ = tokio::time::sleep(timeout) => IdleOutcome::Timeout,
        };
        drop(self.read()?);
        Ok(outcome)
    }

    async fn logout(&mut self) {}
}
