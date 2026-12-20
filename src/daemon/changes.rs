//! Everything that changes mail on the server: marking, moving, deleting and
//! sending. An agent may need an approval first.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use super::drafts::{is_address, is_being_sent, not_an_address};
use super::unsubscribe::{needs_a_browser, List};
use super::{actor, policy, Daemon};
use crate::db::{self, approvals::NewApproval, audit::NewAuditEntry, DbError};
use crate::guard::guard;
use crate::ipc::{Caller, ErrorCode, RpcError, Topic};
use crate::mail::builder::{self, MimeAttachment, OutgoingMessage};
use crate::mail::links::{self, Link};
use crate::models::{
    Account, AccountId, Action, Approval, ApprovalState, Draft, Effect, Folder, FolderId,
    FolderRole, MessageId, MessageSummary, SendState,
};
use crate::net::MailServer;
use crate::ops::{Change, DraftView, Preview};
use crate::smtp::{SmtpError, Submission};
use crate::sync::{Command, CredentialSource};

/// Most messages in one change.
const MAX_MESSAGES: usize = 500;

/// Most messages in one change of an agent. The person sees each of them in
/// the request.
const MAX_AGENT_MESSAGES: usize = 100;

/// Requests that can wait for the person.
pub(super) const MAX_PENDING: i64 = 50;

/// Time until a request ends without a decision.
const APPROVAL_HOURS: i64 = 24;

/// Characters of a draft that the person sees in a request.
const PREVIEW_CHARS: usize = 10_000;

/// Characters of a web address that the person sees in a request.
const LINK_CHARS: usize = 300;

/// Web addresses that the person sees in a request.
const PREVIEW_LINKS: usize = 20;

/// Characters of an address or a subject in a request with many messages.
const PREVIEW_ROW_CHARS: usize = 100;

/// Status of a send that the person stopped.
const STOPPED: &str = "stopped";

const STOPPED_NEXT: &str =
    "The person stopped this message and has the draft. Do not send it again; ask them.";

/// A change whose target exists and that the caller can see.
enum Target {
    Messages(Vec<MessageSummary>),
    Draft(Box<DraftView>),
    List(Box<List>),
}

impl Daemon {
    /// Change mail, or store a request when the person must decide first.
    pub(super) async fn request_change(
        &self,
        caller: &Caller,
        change: &Change,
    ) -> Result<Value, RpcError> {
        let target = self.target(caller, change).await?;
        let admission = self.admission.lock().await;
        if let Caller::Agent(agent) = caller {
            match self.effect(agent, change, &target).await? {
                (Effect::Allow, _) => {}
                (Effect::Ask, reason) => return self.ask(agent, change, &target, reason).await,
                (Effect::Deny, _) => {
                    return Err(RpcError::denied(format!(
                        "a rule does not let {agent} do this"
                    )))
                }
            }
        }
        let preview = self.preview(change, &target, None).await?;
        let entry = audit_entry(caller, change, json!({"what": preview.title()}));
        let mut tx = db::write(&self.pool).await?;
        let claimed = match &target {
            Target::Draft(view) => Some(claim(&mut tx, &view.draft).await?),
            Target::Messages(_) | Target::List(_) => None,
        };
        db::audit::record(&mut *tx, &entry).await?;
        tx.commit().await.map_err(DbError::from)?;
        drop(admission);
        self.apply(change, claimed, &preview).await
    }

    async fn target(&self, caller: &Caller, change: &Change) -> Result<Target, RpcError> {
        let is_agent = matches!(caller, Caller::Agent(_));
        let ids = match change {
            Change::Send {
                draft_id,
                resend,
                seen,
            } => {
                if is_agent && *resend {
                    return Err(RpcError::denied("only the person can send a draft again"));
                }
                let draft = self.visible_draft(caller, *draft_id).await?;
                if seen.is_some_and(|seen| seen != draft.updated_at) {
                    return Err(changed());
                }
                if draft.recipients().next().is_none() {
                    return Err(RpcError::bad_args("the draft has no recipient"));
                }
                if let Some(text) = draft.recipients().find(|text| !is_address(text)) {
                    return Err(not_an_address(text));
                }
                if draft.send_state.is_some() && !resend {
                    return Err(is_being_sent());
                }
                return Ok(Target::Draft(Box::new(self.draft_view(draft).await?)));
            }
            Change::Unsubscribe { id } => {
                let list = self.list_of(caller, *id).await?;
                return match list.needs_a_browser() {
                    true => Err(needs_a_browser()),
                    false => Ok(Target::List(Box::new(list))),
                };
            }
            Change::Purge { .. } if is_agent => {
                return Err(RpcError::denied(
                    "only the person can delete mail for good; move it to the trash",
                ));
            }
            Change::Mark {
                read: None,
                starred: None,
                ..
            } => return Err(RpcError::bad_args("say what to mark: read or starred")),
            Change::Mark { ids, .. }
            | Change::Archive { ids }
            | Change::Move { ids, .. }
            | Change::Trash { ids }
            | Change::Purge { ids } => ids,
        };
        let most = if is_agent {
            MAX_AGENT_MESSAGES
        } else {
            MAX_MESSAGES
        };
        if ids.is_empty() || ids.len() > most {
            return Err(RpcError::bad_args(format!("name 1 to {most} messages")));
        }
        let messages = db::messages::summaries(&self.pool, ids).await?;
        let sight = self.sight(caller).await?;
        for id in ids {
            let found = messages.iter().find(|message| message.id == *id);
            if !found.is_some_and(|message| sight.sees(message)) {
                return Err(RpcError::not_found(format!("message {id} does not exist")));
            }
        }
        Ok(Target::Messages(messages))
    }

    /// What the rules say, and a reason that the person should see.
    async fn effect(
        &self,
        agent: &str,
        change: &Change,
        target: &Target,
    ) -> Result<(Effect, Option<String>), RpcError> {
        let rules = db::rules::list(&self.pool).await?;
        match target {
            Target::Draft(view) => {
                let recipients: Vec<String> = view.draft.recipients().cloned().collect();
                let account = view.draft.account_id;
                let effect = policy::decide(&rules, agent, Action::Send, account, &recipients);
                if effect != Effect::Allow {
                    return Ok((effect, None));
                }
                let since = Utc::now() - Duration::days(1);
                let sent = db::audit::count_agent_sends(&self.pool, since).await?;
                let has_local_file = view.attachments.iter().any(|f| f.source_path.is_some());
                let reason = if sent >= i64::from(self.agents.sends_per_day) {
                    format!("agents already sent {sent} messages in 24 hours")
                } else if has_local_file {
                    "it sends a file of this computer".into()
                } else if view.draft.created_by == actor(&Caller::Owner) {
                    "you wrote this draft".into()
                } else {
                    return Ok((Effect::Allow, None));
                };
                Ok((Effect::Ask, Some(reason)))
            }
            // The address of the request comes from a stranger, so no rule
            // allows it without a look.
            Target::List(list) => {
                let account = list.message.account_id;
                let effect = policy::decide(&rules, agent, Action::Change, account, &[]);
                Ok((policy::strictest(vec![effect, Effect::Ask]), None))
            }
            Target::Messages(messages) => {
                let mut effects = Vec::new();
                for account in accounts_of(messages) {
                    let action = self.action(change, account).await?;
                    effects.push(policy::decide(&rules, agent, action, account, &[]));
                }
                Ok((policy::strictest(effects), None))
            }
        }
    }

    async fn action(&self, change: &Change, account: AccountId) -> Result<Action, RpcError> {
        let destination = match change {
            Change::Move { folder, .. } => self.folder(account, folder).await?.role,
            Change::Trash { .. } | Change::Purge { .. } => FolderRole::Trash,
            _ => FolderRole::Custom,
        };
        Ok(match destination {
            FolderRole::Trash | FolderRole::Spam => Action::Delete,
            _ => Action::Change,
        })
    }

    /// Store a request for the person.
    async fn ask(
        &self,
        agent: &str,
        change: &Change,
        target: &Target,
        reason: Option<String>,
    ) -> Result<Value, RpcError> {
        let stored = serde_json::to_value(change).map_err(RpcError::internal)?;
        let state = Some(ApprovalState::Pending);
        let pending = db::approvals::list(&self.pool, state, MAX_PENDING).await?;
        let same = |approval: &&Approval| approval.agent == agent && approval.change == stored;
        if let Some(approval) = pending.iter().find(same) {
            return Ok(answer(approval));
        }
        if pending.len() as i64 >= MAX_PENDING {
            return Err(RpcError::denied(format!(
                "{MAX_PENDING} requests already wait for the person"
            )));
        }

        let preview = serde_json::to_value(self.preview(change, target, reason).await?);
        let draft_id = match target {
            Target::Draft(view) => Some(view.draft.id),
            Target::Messages(_) | Target::List(_) => None,
        };
        let approval = db::approvals::create(
            &self.pool,
            &NewApproval {
                agent,
                change: &stored,
                preview: &preview.map_err(RpcError::internal)?,
                draft_id,
                expires_at: Utc::now() + Duration::hours(APPROVAL_HOURS),
            },
        )
        .await?;
        if let Target::Draft(shown) = target {
            // From here on, a trigger cancels the request when the draft
            // changes. This finds a change during the lines above.
            let now = db::drafts::get(&self.pool, shown.draft.id).await?;
            let files = db::draft_attachments::list_for_draft(&self.pool, shown.draft.id).await?;
            if now.as_ref() != Some(&shown.draft) || files != shown.attachments {
                db::approvals::decide(&self.pool, approval.id, ApprovalState::Cancelled).await?;
                return Err(changed());
            }
        }
        self.hub
            .publish(Topic::ApprovalRequested, json!({"id": approval.id}));
        Ok(answer(&approval))
    }

    async fn preview(
        &self,
        change: &Change,
        target: &Target,
        reason: Option<String>,
    ) -> Result<Preview, RpcError> {
        let messages = match target {
            Target::Draft(view) => {
                let account = self.existing_account(view.draft.account_id).await?;
                return Ok(send_preview(&account, view, reason));
            }
            Target::List(list) => return Ok(list.preview()),
            Target::Messages(messages) => messages,
        };
        let what = match change {
            Change::Mark { read, starred, .. } => {
                let read = read.map(|on| if on { "read" } else { "unread" });
                let starred = starred.map(|on| if on { "starred" } else { "not starred" });
                let marks: Vec<&str> = read.into_iter().chain(starred).collect();
                format!("mark as {}", marks.join(" and "))
            }
            Change::Archive { .. } => "move to the archive".into(),
            Change::Move { folder, .. } => {
                let folder = self.folder(messages[0].account_id, folder).await?;
                format!("move to {}", folder.name)
            }
            Change::Trash { .. } => "move to the trash".into(),
            Change::Purge { .. } => "delete for good".into(),
            Change::Send { .. } | Change::Unsubscribe { .. } => {
                return Err(RpcError::internal("this is not a change of messages"))
            }
        };
        let mut action = Action::Change;
        for account in accounts_of(messages) {
            if self.action(change, account).await? == Action::Delete {
                action = Action::Delete;
            }
        }
        let start = |text: &str| text.chars().take(PREVIEW_ROW_CHARS).collect();
        let shown = messages.iter().map(|message| {
            let subject = message.subject.as_deref().unwrap_or_default();
            (start(&message.from_addr), start(subject))
        });
        Ok(Preview::Messages {
            what,
            action,
            messages: shown.collect(),
        })
    }

    /// Store a decision of the person. An approved change runs in the
    /// background, because the mail server can be slow.
    pub(super) async fn decide_approval(
        self: &Arc<Self>,
        id: Uuid,
        approve: bool,
    ) -> Result<Approval, RpcError> {
        let state = match approve {
            true => ApprovalState::Running,
            false => ApprovalState::Denied,
        };
        let mut tx = db::write(&self.pool).await?;
        let approval = db::approvals::decide(&mut *tx, id, state)
            .await?
            .ok_or_else(|| RpcError::conflict("the request does not wait any more"))?;
        if !approve {
            tx.commit().await.map_err(DbError::from)?;
            self.announce_decision(id);
            return Ok(approval);
        }

        // The draft is claimed together with the decision, so that what is
        // sent is what the person saw.
        let change = Change::deserialize(&approval.change).map_err(RpcError::internal)?;
        let preview = Preview::deserialize(&approval.preview).map_err(RpcError::internal)?;
        let claimed = match &change {
            Change::Send { draft_id, .. } => Some(
                db::drafts::claim_for_sending(&mut *tx, *draft_id, false)
                    .await?
                    .ok_or_else(is_being_sent)?,
            ),
            _ => None,
        };
        let details = json!({
            "what": preview.title(),
            "approval": id,
            "requested_by": actor(&Caller::Agent(approval.agent.clone())),
        });
        let entry = audit_entry(&Caller::Owner, &change, details);
        db::audit::record(&mut *tx, &entry).await?;
        tx.commit().await.map_err(DbError::from)?;
        self.announce_decision(id);

        let daemon = self.clone();
        self.running.spawn(async move {
            let result = guard(daemon.apply(&change, claimed, &preview))
                .await
                .unwrap_or_else(|defect| Err(RpcError::internal(defect)));
            let (state, result) = match result {
                Ok(result) if result["status"] == STOPPED => (ApprovalState::Denied, result),
                Ok(result) => (ApprovalState::Done, result),
                Err(error) => (ApprovalState::Failed, json!(error)),
            };
            if let Err(error) = db::approvals::finish(&daemon.pool, id, state, &result).await {
                tracing::error!(%error, approval = %id, "could not store the result");
            }
            daemon.announce_decision(id);
        });
        Ok(approval)
    }

    fn announce_decision(&self, id: Uuid) {
        self.hub.publish(Topic::ApprovalDecided, json!({"id": id}));
    }

    async fn apply(
        &self,
        change: &Change,
        claimed: Option<Draft>,
        seen: &Preview,
    ) -> Result<Value, RpcError> {
        let ids = match (change, claimed) {
            (Change::Send { resend, .. }, Some(draft)) => {
                let before = resend.then_some(SendState::Unknown);
                return self.hold_and_send(draft, before).await;
            }
            (Change::Send { .. }, None) => return Err(is_being_sent()),
            (Change::Unsubscribe { id }, _) => {
                let Preview::Unsubscribe { way, .. } = seen else {
                    return Err(RpcError::internal("the request does not say how"));
                };
                return self.unsubscribe(*id, way).await;
            }
            (Change::Mark { ids, .. }, _)
            | (Change::Archive { ids }, _)
            | (Change::Move { ids, .. }, _)
            | (Change::Trash { ids }, _)
            | (Change::Purge { ids }, _) => ids,
        };
        let messages = db::messages::summaries(&self.pool, ids).await?;
        if messages.is_empty() {
            return Err(RpcError::not_found("the messages do not exist any more"));
        }
        let mut by_account: BTreeMap<AccountId, Vec<MessageId>> = BTreeMap::new();
        for message in &messages {
            let list = by_account.entry(message.account_id).or_default();
            list.push(message.id);
        }
        let mut changed = 0;
        for (account, ids) in by_account {
            let count = ids.len();
            let result = self.change_messages(account, ids, change).await;
            result.map_err(|error| match changed {
                0 => error,
                _ => RpcError::new(
                    error.code,
                    format!("{changed} messages were changed, then: {}", error.message),
                ),
            })?;
            changed += count;
        }
        Ok(json!({"status": "done", "changed": changed}))
    }

    async fn change_messages(
        &self,
        account: AccountId,
        ids: Vec<MessageId>,
        change: &Change,
    ) -> Result<(), RpcError> {
        let target = match change {
            Change::Mark { read, starred, .. } => {
                let (mut add, mut remove) = (Vec::new(), Vec::new());
                for (flag, wanted) in [("\\Seen", read), ("\\Flagged", starred)] {
                    match wanted {
                        Some(true) => add.push(flag.to_string()),
                        Some(false) => remove.push(flag.to_string()),
                        None => {}
                    }
                }
                return self.set_flags(account, ids, add, remove).await;
            }
            Change::Purge { .. } => {
                let request = |reply| Command::Expunge { ids, reply };
                return Ok(self.sync.request(account, request).await?);
            }
            Change::Archive { .. } => self.archive(account).await?,
            Change::Trash { .. } => self.folder(account, "trash").await?.id,
            Change::Move { folder, .. } => self.folder(account, folder).await?.id,
            Change::Send { .. } | Change::Unsubscribe { .. } => {
                return Err(RpcError::internal("this is not a change of messages"))
            }
        };
        let request = |reply| Command::Move { ids, target, reply };
        Ok(self.sync.request(account, request).await?)
    }

    async fn set_flags(
        &self,
        account: AccountId,
        ids: Vec<MessageId>,
        add: Vec<String>,
        remove: Vec<String>,
    ) -> Result<(), RpcError> {
        let request = |reply| Command::SetFlags {
            ids,
            add,
            remove,
            reply,
        };
        Ok(self.sync.request(account, request).await?)
    }

    /// Find a folder by id, name or role.
    async fn folder(&self, account: AccountId, name: &str) -> Result<Folder, RpcError> {
        let folders = db::folders::list_by_account(&self.pool, account).await?;
        let exact = folders
            .iter()
            .find(|folder| folder.name == name || folder.id.to_string() == name);
        let found = exact
            .or_else(|| {
                let is_role = |role: FolderRole| {
                    role != FolderRole::Custom && role.as_str().eq_ignore_ascii_case(name)
                };
                folders.iter().find(|folder| is_role(folder.role))
            })
            .or_else(|| {
                let mut same = folders
                    .iter()
                    .filter(|folder| folder.name.eq_ignore_ascii_case(name));
                same.next().filter(|_| same.next().is_none())
            })
            .filter(|folder| folder.selectable);
        found
            .cloned()
            .ok_or_else(|| RpcError::not_found(format!("the account has no folder '{name}'")))
    }

    /// Gmail has no archive folder: mail that leaves the inbox stays in "All
    /// Mail".
    async fn archive(&self, account: AccountId) -> Result<FolderId, RpcError> {
        match self.folder(account, "archive").await {
            Ok(folder) => Ok(folder.id),
            Err(missing) => match self.folder(account, "all").await {
                Ok(folder) => Ok(folder.id),
                Err(_) => Err(missing),
            },
        }
    }

    /// Send a claimed draft, if the person does not stop it. `before` is the
    /// state of the draft before the claim.
    pub(super) async fn hold_and_send(
        &self,
        draft: Draft,
        before: Option<SendState>,
    ) -> Result<Value, RpcError> {
        match self.hold(&draft, before).await {
            true => self.send(draft).await,
            false => Ok(json!({"status": STOPPED, "next": STOPPED_NEXT})),
        }
    }

    async fn send(&self, draft: Draft) -> Result<Value, RpcError> {
        let copy = match self.submit(&draft).await {
            Ok(copy) => copy,
            Err(error) => {
                let is_unknown = error.code == ErrorCode::SendUnknown;
                self.end_sending(&draft, is_unknown.then_some(SendState::Unknown))
                    .await;
                return Err(error);
            }
        };

        // The message is out. From here on, nothing is a reason to say that it
        // was not sent.
        let mut answer = json!({"status": "done", "message_id": draft.message_id_header});
        let saved = match copy {
            Some(mime) => {
                let request = |reply| Command::SaveSent { mime, reply };
                self.sync.request(draft.account_id, request).await
            }
            None => Ok(()),
        };
        match saved {
            Ok(()) => {
                if let Err(error) = db::drafts::delete_sent(&self.pool, draft.id).await {
                    tracing::error!(%error, draft = %draft.id, "could not delete a sent draft");
                }
                self.announce_draft(draft.id);
            }
            Err(error) => {
                let text = format!("sent, but the server has no copy; it stays in Drafts: {error}");
                answer["warning"] = json!(text);
                self.end_sending(&draft, Some(SendState::Sent)).await;
            }
        }
        if let Err(error) = self.mark_original(&draft).await {
            tracing::warn!(error = error.message, "could not mark the original message");
        }
        Ok(answer)
    }

    async fn end_sending(&self, draft: &Draft, state: Option<SendState>) {
        if let Err(error) = db::drafts::set_send_state(&self.pool, draft.id, state).await {
            tracing::error!(%error, draft = %draft.id, "could not store the result of a send");
        }
        self.announce_draft(draft.id);
    }

    /// Mark the message that a draft answers or forwards.
    async fn mark_original(&self, draft: &Draft) -> Result<(), RpcError> {
        let Some(id) = draft.in_reply_to_msg else {
            return Ok(());
        };
        let Some(original) = db::messages::summaries(&self.pool, &[id]).await?.pop() else {
            return Ok(());
        };
        let flag = match draft.in_reply_to {
            Some(_) => "\\Answered",
            None => "$Forwarded",
        };
        self.set_flags(original.account_id, vec![id], vec![flag.into()], Vec::new())
            .await
    }

    /// Give the message to the mail server. Returns the copy for the Sent
    /// folder, if the server does not make one.
    async fn submit(&self, draft: &Draft) -> Result<Option<Vec<u8>>, RpcError> {
        let account = self.existing_account(draft.account_id).await?;
        let server = MailServer::smtp(&account).map_err(SmtpError::from)?;
        let credential = self.credentials.credential(account.id).await?;

        let mut attachments = Vec::new();
        for file in db::draft_attachments::list_for_draft(&self.pool, draft.id).await? {
            attachments.push(MimeAttachment {
                data: db::draft_attachments::content(&self.pool, file.id).await?,
                filename: file.filename,
                content_type: file.content_type,
            });
        }
        let message = OutgoingMessage {
            from: &account.email,
            from_name: account.display_name.as_deref(),
            to: draft.to_addrs.as_slice(),
            cc: draft.cc_addrs.as_slice(),
            bcc: &[],
            subject: draft.subject.as_deref().unwrap_or_default(),
            text: draft.text_body.as_deref().unwrap_or_default(),
            message_id: draft
                .message_id_header
                .as_deref()
                .ok_or_else(|| RpcError::internal("the draft has no message id"))?,
            in_reply_to: draft.in_reply_to.as_deref(),
            references: draft.references_header.as_deref(),
            date: Utc::now(),
            attachments: &attachments,
        };
        let submission = Submission {
            server,
            username: account.login_name().into(),
            credential,
            from: account.email.clone(),
            recipients: draft.recipients().cloned().collect(),
            mime: builder::build(&message),
        };
        self.smtp.submit(submission).await?;
        Ok((!account.server_saves_sent).then(|| {
            builder::build(&OutgoingMessage {
                bcc: draft.bcc_addrs.as_slice(),
                ..message
            })
        }))
    }
}

/// Reserve a draft for sending. It must still be what was checked.
async fn claim(tx: &mut Transaction<'_, Sqlite>, checked: &Draft) -> Result<Draft, RpcError> {
    let resend = checked.send_state.is_some();
    let claimed = db::drafts::claim_for_sending(&mut **tx, checked.id, resend)
        .await?
        .ok_or_else(is_being_sent)?;
    if claimed.updated_at == checked.updated_at {
        Ok(claimed)
    } else {
        Err(changed())
    }
}

fn changed() -> RpcError {
    RpcError::conflict("the draft changed in the meantime; look at it again")
}

fn audit_entry(caller: &Caller, change: &Change, details: Value) -> NewAuditEntry {
    let (action, target) = match change {
        Change::Send { draft_id, .. } => ("message.send", draft_id.to_string()),
        Change::Mark { ids, .. } => ("message.mark", ids[0].to_string()),
        Change::Archive { ids } => ("message.archive", ids[0].to_string()),
        Change::Move { ids, .. } => ("message.move", ids[0].to_string()),
        Change::Trash { ids } => ("message.trash", ids[0].to_string()),
        Change::Purge { ids } => ("message.purge", ids[0].to_string()),
        Change::Unsubscribe { id } => ("message.unsubscribe", id.to_string()),
    };
    NewAuditEntry {
        actor: actor(caller),
        action: action.into(),
        target: Some(target),
        details,
    }
}

fn accounts_of(messages: &[MessageSummary]) -> Vec<AccountId> {
    let mut accounts: Vec<AccountId> = messages.iter().map(|message| message.account_id).collect();
    accounts.sort_unstable();
    accounts.dedup();
    accounts
}

/// What the agent learns about a request.
pub(super) fn answer(approval: &Approval) -> Value {
    let status = match approval.state {
        ApprovalState::Pending => "pending_approval",
        state => state.as_str(),
    };
    let mut answer = json!({"approval_id": approval.id});
    match &approval.result {
        Some(error) if approval.state == ApprovalState::Failed => answer["error"] = error.clone(),
        Some(result) => answer["result"] = result.clone(),
        None => {}
    }
    if approval.state == ApprovalState::Pending {
        answer["expires_at"] = json!(approval.expires_at);
        answer["next"] = json!(
            "The person must approve this in postblox. Do not ask again; check it with this id."
        );
    }
    answer["status"] = json!(status);
    answer
}

fn send_preview(account: &Account, view: &DraftView, reason: Option<String>) -> Preview {
    let draft = &view.draft;
    let text = draft.text_body.as_deref().unwrap_or_default();
    let mut warnings = view.warnings.clone();
    warnings.extend(reason);
    let shown: String = text.chars().take(PREVIEW_CHARS).collect();
    if shown.len() < text.len() {
        warnings.push(format!(
            "the text has {} characters; you see the first {PREVIEW_CHARS}",
            text.chars().count()
        ));
    }
    let mut links = links::in_text(text);
    if links.len() > PREVIEW_LINKS {
        warnings.push(format!(
            "the text has {} web addresses; you see the first {PREVIEW_LINKS}",
            links.len()
        ));
        links.truncate(PREVIEW_LINKS);
    }
    let short = |link: Link| link.url.chars().take(LINK_CHARS).collect();
    Preview::Send {
        from: account.email.clone(),
        to: draft.to_addrs.to_vec(),
        cc: draft.cc_addrs.to_vec(),
        bcc: draft.bcc_addrs.to_vec(),
        subject: draft.subject.clone().unwrap_or_default(),
        text: shown,
        links: links.into_iter().map(short).collect(),
        attachments: view
            .attachments
            .iter()
            .map(|file| {
                let name = file.source_path.as_ref().unwrap_or(&file.filename);
                (name.clone(), file.size_bytes)
            })
            .collect(),
        warnings,
    }
}
