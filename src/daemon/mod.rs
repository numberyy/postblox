//! The daemon: it owns the database and the mail connections, and answers
//! the requests of the TUI, the command line and the MCP bridge.
//!
//! - [`accounts`] — sign in, credentials, the screener.
//! - [`mail`] — reading for the person, [`agent`] — reading for agents.
//! - [`drafts`] — drafts and their files.
//! - [`changes`] — everything that changes mail on the server, and the
//!   approvals for it. [`policy`] decides what needs an approval, and
//!   [`hold`] gives the person time to stop a message. [`sight`] knows what
//!   the rules hide. [`unsubscribe`] leaves mailing lists.

mod accounts;
mod agent;
mod changes;
mod drafts;
mod hold;
mod mail;
mod policy;
mod sight;
#[cfg(test)]
mod tests;
mod unsubscribe;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::AgentsConfig;
use crate::db::{
    self,
    audit::NewAuditEntry,
    search::{Query, MAX_LIMIT},
    DbError,
};
use crate::imap::ImapConnector;
use crate::ipc::{Caller, Dispatcher, ErrorCode, Hub, RpcError, Session, Topic};
use crate::models::{Account, DraftId, MessageId};
use crate::net::NetError;
use crate::oauth::google::GoogleOAuth;
use crate::one_click::OneClick;
use crate::ops::{Op, Role, Welcome};
use crate::secrets::SecretStore;
use crate::smtp::{SmtpError, SmtpSubmitter};
use crate::sync::{SyncConfig, SyncError, SyncManager};

use accounts::Credentials;
use hold::Held;

/// How long [`Daemon::stop`] waits for requests, such as a message that is
/// being sent.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Decided requests that the person sees below the waiting ones.
const DECIDED_SHOWN: i64 = 20;

/// What the daemon works with. Tests replace the network parts.
pub struct Services {
    /// Database.
    pub pool: SqlitePool,
    /// The same database, opened read-only for the SQL of agents.
    pub read_pool: SqlitePool,
    /// Events.
    pub hub: Hub,
    /// Passwords and tokens.
    pub secrets: Arc<dyn SecretStore>,
    /// Google sign-in.
    pub oauth: Arc<dyn GoogleOAuth>,
    /// Reading and changing mail.
    pub imap: Arc<dyn ImapConnector>,
    /// Sending mail.
    pub smtp: Arc<dyn SmtpSubmitter>,
    /// Times of the sync.
    pub sync: SyncConfig,
    /// Requests to mailing lists.
    pub one_click: Arc<dyn OneClick>,
    /// Time in which the person can stop a message before it goes out.
    pub undo_time: Duration,
    /// Limits for agents.
    pub agents: AgentsConfig,
}

/// The running daemon.
pub struct Daemon {
    pool: SqlitePool,
    read_pool: SqlitePool,
    hub: Hub,
    credentials: Arc<Credentials>,
    imap: Arc<dyn ImapConnector>,
    smtp: Arc<dyn SmtpSubmitter>,
    sync: SyncManager,
    one_click: Arc<dyn OneClick>,
    undo_time: Duration,
    agents: AgentsConfig,
    /// Requests and approved changes that run.
    running: TaskTracker,
    /// Held while a request of an agent is compared with the limits.
    admission: Mutex<()>,
    /// Messages that go out soon. Whoever removes one decides about it.
    held: Mutex<HashMap<DraftId, Held>>,
    /// The daemon ends, so nothing is held any more.
    closing: CancellationToken,
}

impl Daemon {
    /// Clean up after the last run and start the sync of all accounts.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Db`] if the database can not be read.
    pub async fn start(services: Services) -> Result<Arc<Self>, SyncError> {
        let credentials = Arc::new(Credentials::new(
            services.pool.clone(),
            services.secrets,
            services.oauth,
        ));
        let sync = SyncManager::new(
            services.pool.clone(),
            services.hub.clone(),
            services.imap.clone(),
            credentials.clone(),
            services.sync,
        );
        db::drafts::release_interrupted(&services.pool).await?;
        db::approvals::fail_interrupted(&services.pool).await?;
        sync.start_all().await?;
        Ok(Arc::new(Self {
            pool: services.pool,
            read_pool: services.read_pool,
            hub: services.hub,
            credentials,
            imap: services.imap,
            smtp: services.smtp,
            sync,
            one_click: services.one_click,
            undo_time: services.undo_time,
            agents: services.agents,
            running: TaskTracker::new(),
            admission: Mutex::new(()),
            held: Mutex::default(),
            closing: CancellationToken::new(),
        }))
    }

    /// Wait for running requests, then close the mail connections. A message
    /// that the person could still stop goes out now.
    pub async fn stop(&self) {
        self.closing.cancel();
        self.running.close();
        if tokio::time::timeout(STOP_TIMEOUT, self.running.wait())
            .await
            .is_err()
        {
            tracing::warn!("stopped before all requests ended");
        }
        self.sync.stop_all().await;
    }

    async fn run(self: &Arc<Self>, caller: &Caller, op: Op) -> Result<Value, RpcError> {
        if let Caller::Agent(name) = caller {
            return self.run_for_agent(name, op).await;
        }
        match op {
            Op::AccountList {} => reply(db::accounts::list(&self.pool).await?),
            Op::AccountAdd {
                account,
                credential,
            } => reply(self.add_account(*account, credential).await?),
            Op::AccountSetCredential {
                account_id,
                credential,
            } => reply(self.set_credential(account_id, credential).await?),
            Op::AccountRemove { account_id } => reply(self.remove_account(account_id).await?),
            Op::AccountSync { account } => {
                let accounts = self.accounts(caller, account.as_deref()).await?;
                reply(self.sync_now(&accounts).await?)
            }
            Op::FolderList {} => {
                let accounts = db::accounts::list(&self.pool).await?;
                reply(self.folders(&accounts).await?)
            }
            Op::ConversationList {
                folder_id,
                limit,
                offset,
            } => reply(self.conversations(folder_id, limit, offset).await?),
            Op::MessageSearch {
                query,
                limit,
                offset,
            } => {
                let query = Query::parse(&query).map_err(RpcError::bad_args)?;
                let limit = limit.min(MAX_LIMIT);
                reply(db::search::search(&self.pool, &query, limit, offset).await?)
            }
            Op::MessageGet { id } => reply(self.message_view(id).await?),
            Op::ThreadGet { id } => reply(self.thread(id).await?),
            Op::MessagePrepare { id, kind } => reply(self.prepare(id, kind).await?),
            Op::MessageLinks { id } => {
                let message = self.message(id).await?;
                reply(self.links(id, message.text_body.as_deref()).await?)
            }
            Op::MessageList { id } => reply(self.list_of(caller, id).await?.preview()),
            Op::AttachmentGet { id } => reply(self.attachment(caller, id).await?),
            Op::AttachmentExport { id, destination } => {
                reply(self.export_attachment(id, &destination).await?)
            }
            Op::AttachmentExportAll {
                message_id,
                directory,
            } => reply(self.export_attachments(message_id, &directory).await?),
            Op::SenderList { state } => reply(db::senders::list(&self.pool, state).await?),
            Op::SenderDecide { address, state } => {
                reply(self.decide_sender(&address, state).await?)
            }
            Op::ApprovalList { state } => {
                let limit = changes::MAX_PENDING + DECIDED_SHOWN;
                reply(db::approvals::list(&self.pool, state, limit).await?)
            }
            Op::ApprovalDecide { id, approve } => reply(self.decide_approval(id, approve).await?),
            Op::RuleList {} => reply(db::rules::list(&self.pool).await?),
            Op::RuleCreate { rule } => {
                rule.check().map_err(RpcError::bad_args)?;
                reply(db::rules::create(&self.pool, &rule).await?)
            }
            Op::RuleDelete { id } => match db::rules::delete(&self.pool, id).await? {
                true => reply(()),
                false => Err(RpcError::not_found("the rule does not exist")),
            },
            Op::AuditList { limit } => reply(db::audit::list_recent(&self.pool, limit).await?),
            Op::DraftCreate {
                account,
                reply: source,
                content,
            } => {
                let draft = self
                    .create_draft(caller, account.as_deref(), source, content)
                    .await?;
                reply(draft)
            }
            Op::DraftUpdate { id, content } => reply(self.update_draft(caller, id, content).await?),
            Op::DraftDelete { id } => reply(self.delete_draft(caller, id).await?),
            Op::DraftList { account } => reply(self.drafts(caller, account.as_deref()).await?),
            Op::DraftGet { id } => reply(self.draft(caller, id).await?),
            Op::Change(change) => self.request_change(caller, &change).await,
            Op::SendStop { draft_id } => reply(self.stop_sending(draft_id).await?),
            Op::SessionOpen { .. } => Err(RpcError::bad_args("the session is already open")),
            Op::MailAccounts {}
            | Op::MailSearch { .. }
            | Op::MailRead { .. }
            | Op::ApprovalGet { .. }
            | Op::SqlQuery { .. }
            | Op::SqlSchema {} => Err(RpcError::denied("this operation is for agents")),
        }
    }

    /// The accounts that a caller can see, or the one that they name by id
    /// or address.
    async fn accounts(
        &self,
        caller: &Caller,
        name: Option<&str>,
    ) -> Result<Vec<Account>, RpcError> {
        let mut accounts = self.sight(caller).await?.accounts;
        if let Some(name) = name {
            accounts.retain(|account| {
                account.email.eq_ignore_ascii_case(name) || account.id.to_string() == name
            });
            if accounts.is_empty() {
                return Err(RpcError::not_found(format!("there is no account '{name}'")));
            }
        }
        Ok(accounts)
    }

    /// Whether the caller can see the new message of an event.
    async fn hears(&self, caller: &Caller, event: &Value) -> Result<bool, RpcError> {
        let id = MessageId::deserialize(&event["message_id"]).map_err(RpcError::internal)?;
        let sight = self.sight(caller).await?;
        let message = db::messages::summaries(&self.pool, &[id]).await?.pop();
        Ok(message.is_some_and(|message| sight.sees(&message)))
    }

    async fn audit(&self, caller: &Caller, action: &str, target: Option<String>, details: Value) {
        let entry = NewAuditEntry {
            actor: actor(caller),
            action: action.into(),
            target,
            details,
        };
        if let Err(error) = db::audit::record(&self.pool, &entry).await {
            tracing::error!(%error, action, "could not write the audit log");
        }
    }
}

/// Name of a caller in the audit log and in drafts.
fn actor(caller: &Caller) -> String {
    match caller {
        Caller::Owner => "user".into(),
        Caller::Agent(name) => format!("agent:{name}"),
    }
}

fn reply(data: impl Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(data).map_err(RpcError::internal)
}

#[async_trait::async_trait]
impl Dispatcher for Daemon {
    async fn dispatch(
        self: Arc<Self>,
        session: &Session,
        op: String,
        args: Value,
    ) -> Result<Value, RpcError> {
        let op: Op = serde_json::from_value(json!({"op": op, "args": args}))
            .map_err(|error| RpcError::bad_args(error.to_string()))?;
        if let Op::SessionOpen {
            role,
            name,
            version,
        } = op
        {
            let caller = match role {
                Role::Owner => Caller::Owner,
                Role::Agent => Caller::Agent(agent_name(&name)),
            };
            tracing::debug!(?caller, version, "session");
            return match session.set(caller) {
                Ok(()) => reply(Welcome {
                    version: env!("CARGO_PKG_VERSION").into(),
                }),
                Err(_) => Err(RpcError::bad_args("the session is already open")),
            };
        }
        let caller = session
            .get()
            .cloned()
            .ok_or_else(|| RpcError::bad_args("the first request must be session.open"))?;
        if matches!(op, Op::ApprovalGet { .. }) {
            // It only waits, so it must not hold up the end of the daemon.
            return self.run(&caller, op).await;
        }
        // A request runs to its end, also when the client goes away. Half a
        // change is worse than an answer that nobody reads.
        let daemon = self.clone();
        let request = async move { daemon.run(&caller, op).await };
        let answer = self.running.spawn(request).await;
        answer.map_err(RpcError::internal)?
    }

    async fn may_hear(&self, session: &Session, topic: Topic, data: &Value) -> bool {
        let caller = match session.get() {
            Some(Caller::Owner) => return true,
            Some(agent) if topic == Topic::MailNew => agent,
            _ => return false,
        };
        if data.is_null() {
            return true;
        }
        match self.hears(caller, data).await {
            Ok(is_visible) => is_visible,
            Err(error) => {
                tracing::error!(error = error.message, "could not check an event");
                false
            }
        }
    }
}

/// A name that is safe to show and to compare. It is one word, so that a rule
/// can name it.
fn agent_name(name: &str) -> String {
    let name = crate::mail::text::clean_line(name).to_lowercase();
    let words: Vec<&str> = name.split_whitespace().collect();
    let name: String = words.join("-").chars().take(64).collect();
    if name.is_empty() {
        "unknown".into()
    } else {
        name
    }
}

impl From<DbError> for RpcError {
    fn from(error: DbError) -> Self {
        tracing::error!(%error, "database");
        Self::internal(error)
    }
}

impl From<SyncError> for RpcError {
    fn from(error: SyncError) -> Self {
        use crate::imap::ImapError;
        let code = match &error {
            SyncError::UnknownAccount | SyncError::NotFound(_) => ErrorCode::NotFound,
            SyncError::MissingCredentials | SyncError::Imap(ImapError::Auth(_)) => {
                ErrorCode::AuthFailed
            }
            SyncError::NotConnected(_)
            | SyncError::Busy
            | SyncError::TimedOut
            | SyncError::Imap(ImapError::Net(_)) => ErrorCode::Offline,
            SyncError::FolderRebuilt(_) => ErrorCode::Conflict,
            SyncError::Imap(ImapError::Refused(_) | ImapError::Unsupported(_)) => {
                ErrorCode::Refused
            }
            SyncError::Imap(ImapError::InvalidRequest(_)) => ErrorCode::BadArgs,
            SyncError::Imap(ImapError::Protocol(_))
            | SyncError::Credential(_)
            | SyncError::Attachment(_)
            | SyncError::Defect(_)
            | SyncError::Db(_) => ErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<NetError> for RpcError {
    fn from(error: NetError) -> Self {
        SmtpError::from(error).into()
    }
}

impl From<SmtpError> for RpcError {
    fn from(error: SmtpError) -> Self {
        let code = match &error {
            SmtpError::Auth(_) => ErrorCode::AuthFailed,
            SmtpError::InvalidRequest(_) | SmtpError::InvalidConfig(_) => ErrorCode::BadArgs,
            SmtpError::Transient(_) => ErrorCode::Offline,
            SmtpError::Rejected(_) => ErrorCode::Refused,
            SmtpError::Unknown(_) => ErrorCode::SendUnknown,
        };
        Self::new(code, error.to_string())
    }
}
