//! Reading for agents: short rows, only visible accounts, and text in parts.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::sight::Sight;
use super::{changes, policy, reply, Daemon};
use crate::db::search::{Query, SearchHit, FIRST_CHECKED, MAX_HITS};
use crate::db::{self, sql_query};
use crate::ipc::{Caller, RpcError, Topic};
use crate::mail::links::{self, Link};
use crate::mail::reply_extract::extract_reply;
use crate::models::{
    Account, AccountId, Action, ApprovalState, Attachment, DraftId, Effect, FolderRole, Message,
    MessageId, MessageSummary, SendState, SyncStatus, ThreadId,
};
use crate::ops::{DraftView, Op};

/// Most rows of one search.
const MAX_ROWS: i64 = 100;

/// The person sees who the sender looks like. That can be somebody whose mail
/// a rule hides, so an agent does not.
const FALSE_SENDER: &str = "this sender looks like somebody whom the person knows, but it has \
    another address; tell the person before you trust it or answer";

/// Most messages of one read.
const MAX_MESSAGES: usize = 50;

/// Longest wait for a decision. The bridge must answer before its client
/// gives up.
const MAX_WAIT: Duration = Duration::from_secs(50);

/// Characters of each draft in a list.
const LISTED_CHARS: usize = 200;

/// Text instead of the mail of somebody who waits in the screener.
const SCREENED: &str = "the person has not accepted this sender yet";

#[derive(Serialize)]
struct AccountRow {
    email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    sync: SyncStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_error: Option<String>,
    permissions: HashMap<Action, Effect>,
    folders: Vec<FolderRow>,
}

#[derive(Serialize)]
struct FolderRow {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<FolderRole>,
    total: i64,
    unread: i64,
}

#[derive(Serialize)]
struct SearchRow {
    id: MessageId,
    thread: Option<ThreadId>,
    date: DateTime<Utc>,
    from: String,
    /// Only for mail that the person sent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    to: Vec<String>,
    subject: String,
    snippet: String,
    folder: String,
    /// Only when there is more than one account.
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unread: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    starred: bool,
    #[serde(skip_serializing_if = "is_zero")]
    attachments: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    new_sender: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_warning: Option<&'static str>,
}

#[derive(Serialize)]
struct MessageRow {
    id: MessageId,
    thread: Option<ThreadId>,
    account: String,
    folder: String,
    date: DateTime<Utc>,
    from: String,
    to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cc: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    subject: String,
    text: String,
    /// Where the next part of the text starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    quotes_removed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unread: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<AttachmentRow>,
    /// Links whose address is not in the text, when the agent asked for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    links: Vec<Link>,
    /// Number of these links, when the agent did not ask.
    #[serde(skip_serializing_if = "is_zero")]
    links_not_shown: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    new_sender: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_warning: Option<&'static str>,
}

#[derive(Serialize)]
struct DraftRow {
    id: DraftId,
    account: String,
    to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cc: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bcc: Vec<String>,
    subject: String,
    text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    text_is_cut: bool,
    /// The message that it answers or forwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    original: Option<MessageId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<AttachmentRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sending: Option<SendState>,
    created_by: String,
}

#[derive(Serialize)]
struct AttachmentRow {
    id: Uuid,
    filename: String,
    content_type: String,
    size: i64,
}

fn is_zero(number: &usize) -> bool {
    *number == 0
}

impl Daemon {
    pub(super) async fn run_for_agent(
        self: &Arc<Self>,
        agent: &str,
        op: Op,
    ) -> Result<Value, RpcError> {
        let caller = &Caller::Agent(agent.to_string());
        match op {
            Op::MailAccounts {} => self.accounts_for_agent(caller, agent).await,
            Op::MailSearch {
                query,
                account,
                limit,
                offset,
            } => {
                self.search_for_agent(caller, &query, account.as_deref(), limit, offset)
                    .await
            }
            Op::MailRead {
                ids,
                thread,
                offset,
                limit,
                links,
            } => {
                self.read_for_agent(caller, ids, thread, offset, limit, links)
                    .await
            }
            Op::AttachmentGet { id } => reply(self.attachment(caller, id).await?),
            Op::AccountSync { account } => {
                let accounts = self.accounts(caller, account.as_deref()).await?;
                reply(self.sync_now(&accounts).await?)
            }
            Op::DraftCreate {
                account,
                reply: source,
                content,
            } => {
                let account = account.as_deref();
                let draft = self.create_draft(caller, account, source, content).await?;
                self.draft_row(draft, usize::MAX).await
            }
            Op::DraftUpdate { id, content } => {
                let draft = self.update_draft(caller, id, content).await?;
                self.draft_row(draft, usize::MAX).await
            }
            Op::DraftDelete { id } => reply(self.delete_draft(caller, id).await?),
            Op::DraftList { account } => {
                let mut rows = Vec::new();
                for draft in self.drafts(caller, account.as_deref()).await? {
                    rows.push(self.draft_row(draft, LISTED_CHARS).await?);
                }
                Ok(json!({"items": rows}))
            }
            Op::DraftGet { id } => {
                let draft = self.draft(caller, id).await?;
                self.draft_row(draft, usize::MAX).await
            }
            Op::Change(change) => self.request_change(caller, &change).await,
            Op::ApprovalGet { id, wait_seconds } => {
                self.wait_for_approval(agent, id, wait_seconds).await
            }
            Op::SqlQuery { sql, limit } => {
                self.check_sql(caller).await?;
                let limit = limit.unwrap_or(sql_query::DEFAULT_ROWS);
                let rows = sql_query::query(&self.read_pool, &sql, limit).await;
                let rows = rows.map_err(|error| RpcError::bad_args(error.to_string()))?;
                Ok(json!({"items": rows}))
            }
            Op::SqlSchema {} => {
                self.check_sql(caller).await?;
                let rows = sql_query::schema(&self.read_pool).await;
                Ok(json!({"items": rows.map_err(RpcError::internal)?}))
            }
            _ => Err(RpcError::denied("only the person can do this, in postblox")),
        }
    }

    async fn accounts_for_agent(&self, caller: &Caller, agent: &str) -> Result<Value, RpcError> {
        let rules = db::rules::list(&self.pool).await?;
        let mut rows = Vec::new();
        for account in self.accounts(caller, None).await? {
            let folders = self
                .folders(std::slice::from_ref(&account))
                .await?
                .into_iter();
            let permissions = [
                Action::Read,
                Action::Draft,
                Action::Change,
                Action::Delete,
                Action::Send,
            ]
            .map(|action| {
                let effect = policy::decide(&rules, agent, action, account.id, &[]);
                (action, effect)
            });
            rows.push(AccountRow {
                email: account.email,
                name: account.display_name,
                sync: account.sync_status,
                sync_error: account.sync_error,
                permissions: HashMap::from(permissions),
                folders: folders
                    .filter(|view| view.folder.selectable)
                    .map(|view| FolderRow {
                        name: view.folder.name,
                        role: Some(view.folder.role).filter(|role| *role != FolderRole::Custom),
                        total: view.counts.total,
                        unread: view.counts.unread,
                    })
                    .collect(),
            });
        }
        Ok(json!({"items": rows}))
    }

    /// A draft with at most `limit` characters of its text.
    async fn draft_row(&self, view: DraftView, limit: usize) -> Result<Value, RpcError> {
        let draft = view.draft;
        let account = self.existing_account(draft.account_id).await?;
        let (text, next) = part(&draft.text_body.unwrap_or_default(), 0, limit);
        let files = view.attachments.into_iter().map(|file| AttachmentRow {
            id: file.id,
            filename: file.filename,
            content_type: file.content_type,
            size: file.size_bytes,
        });
        reply(DraftRow {
            id: draft.id,
            account: account.email,
            to: draft.to_addrs.into(),
            cc: draft.cc_addrs.into(),
            bcc: draft.bcc_addrs.into(),
            subject: draft.subject.unwrap_or_default(),
            text,
            text_is_cut: next.is_some(),
            original: draft.in_reply_to_msg,
            attachments: files.collect(),
            warnings: view.warnings,
            sending: draft.send_state,
            created_by: draft.created_by,
        })
    }

    async fn search_for_agent(
        &self,
        caller: &Caller,
        query: &str,
        account: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Value, RpcError> {
        let sight = self.sight(caller).await?;
        let accounts = sight.accounts_named(account)?;
        let has_many = accounts.len() > 1;
        let mut query = Query::parse(query).map_err(RpcError::bad_args)?;
        query.accounts = Some(accounts.iter().map(|account| account.id).collect());
        let limit = limit.clamp(1, MAX_ROWS);
        let (mut hits, is_complete) = match sight.has_gaps() {
            true => self.visible_hits(&sight, &query, limit + 1, offset).await?,
            false => {
                let hits = db::search::search(&self.pool, &query, limit + 1, offset).await?;
                (hits, true)
            }
        };
        let has_more = hits.len() as i64 > limit;
        hits.truncate(limit as usize);

        let emails = emails(&accounts);
        let rows: Vec<SearchRow> = hits
            .into_iter()
            .map(|hit| {
                let head = hit.message;
                let email = emails.get(&head.account_id).copied().unwrap_or_default();
                let is_mine = head.from_addr.eq_ignore_ascii_case(email);
                let is_hidden = hit.is_new_sender && self.agents.screen_new_senders;
                SearchRow {
                    id: head.id,
                    thread: head.thread_id,
                    date: head.internal_date,
                    from: sender(&head, is_hidden),
                    to: if is_mine {
                        head.to_addrs.to_vec()
                    } else {
                        vec![]
                    },
                    unread: !has_flag(&head, "\\Seen"),
                    starred: has_flag(&head, "\\Flagged"),
                    subject: visible(head.subject, is_hidden),
                    snippet: if is_hidden {
                        String::new()
                    } else {
                        head.snippet.unwrap_or_default()
                    },
                    folder: hit.folder_name,
                    account: has_many.then(|| email.to_string()),
                    attachments: hit.attachment_count as usize,
                    new_sender: hit.is_new_sender,
                    sender_warning: hit.sender_warning.map(|_| FALSE_SENDER),
                }
            })
            .collect();
        let mut answer = json!({"items": rows});
        if has_more {
            answer["next_offset"] = json!(offset.max(0) + limit);
        } else if !is_complete {
            answer["incomplete"] = json!("too much mail matches; use a narrower query");
        }
        Ok(answer)
    }

    /// Search where a rule hides some mail. Offsets count only what the agent
    /// sees. Otherwise a gap would tell it which words the hidden mail has.
    /// Returns also whether all mail was checked that matters.
    async fn visible_hits(
        &self,
        sight: &Sight,
        query: &Query,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<SearchHit>, bool), RpcError> {
        let wanted = offset.max(0).saturating_add(limit);
        let mut visible: Vec<MessageId> = Vec::new();
        let mut is_complete = false;
        // Mostly the first outlines are enough. Each pass sorts all matches,
        // so there are only two. The second one reads the first outlines
        // again, so that both come from one state of the mail.
        for count in [FIRST_CHECKED, FIRST_CHECKED + MAX_HITS] {
            let outlines = db::search::outlines(&self.pool, query, count).await?;
            is_complete = (outlines.len() as i64) < count;
            let seen = outlines
                .into_iter()
                .filter(|outline| sight.sees_outline(outline));
            visible = seen.map(|outline| outline.id).collect();
            is_complete |= visible.len() as i64 >= wanted;
            if is_complete {
                break;
            }
        }
        let shown = visible.into_iter().skip(offset.max(0) as usize);
        let shown: Vec<MessageId> = shown.take(limit as usize).collect();
        Ok((db::search::hits(&self.pool, &shown).await?, is_complete))
    }

    async fn read_for_agent(
        &self,
        caller: &Caller,
        ids: Vec<MessageId>,
        with_thread: bool,
        offset: usize,
        limit: usize,
        with_links: bool,
    ) -> Result<Value, RpcError> {
        if ids.is_empty() || ids.len() > MAX_MESSAGES {
            return Err(RpcError::bad_args(format!(
                "name 1 to {MAX_MESSAGES} messages"
            )));
        }
        let sight = self.sight(caller).await?;
        let emails = emails(&sight.accounts);
        let mut messages: Vec<(Message, bool)> = Vec::new();
        let mut left_out = 0;
        for id in ids {
            if messages.iter().any(|(known, _)| known.head.id == id) {
                continue;
            }
            let message = self.message(id).await?;
            if !sight.sees(&message.head) {
                return Err(RpcError::not_found("the message does not exist"));
            }
            match message.head.thread_id.filter(|_| with_thread) {
                Some(thread) => {
                    let mut thread = db::messages::list_by_thread(&self.pool, thread).await?;
                    thread.retain(|message| sight.sees(&message.head));
                    let asked = thread.iter().position(|message| message.head.id == id);
                    let newest = thread.len().saturating_sub(MAX_MESSAGES);
                    let start = newest.min(asked.unwrap_or(newest));
                    left_out += thread.len().saturating_sub(MAX_MESSAGES);
                    let part = thread.into_iter().skip(start).take(MAX_MESSAGES);
                    messages.extend(
                        part.enumerate()
                            .map(|(index, message)| (message, index > 0)),
                    );
                }
                None => messages.push((message, false)),
            }
        }

        let mut rows = Vec::new();
        for (message, repeats_the_thread) in messages {
            let head = message.head;
            let email = emails.get(&head.account_id).copied().unwrap_or_default();
            let folder = db::folders::get(&self.pool, head.folder_id).await?;
            let new_sender = self.new_sender(&head).await?;
            let is_hidden = new_sender.is_some() && self.agents.screen_new_senders;
            let (attachments, mut links) = match is_hidden {
                true => (Vec::new(), Vec::new()),
                false => (
                    db::attachments::list_for_message(&self.pool, head.id).await?,
                    self.links(head.id, message.text_body.as_deref()).await?,
                ),
            };
            let text = visible(message.text_body, is_hidden);
            let shown = links::in_text(&text);
            let shown: HashSet<&str> = shown.iter().map(|link| link.url.as_str()).collect();
            links.retain(|link| !shown.contains(link.url.as_str()));
            let links_not_shown = match with_links {
                true => 0,
                false => std::mem::take(&mut links).len(),
            };
            let own_text = repeats_the_thread
                .then(|| extract_reply(&text))
                .filter(|own| !own.is_empty() && own.len() < text.trim().len());
            let quotes_removed = own_text.is_some();
            let (text, next_offset) = part(own_text.as_deref().unwrap_or(&text), offset, limit);
            rows.push(MessageRow {
                id: head.id,
                thread: head.thread_id,
                account: email.to_string(),
                folder: folder.map(|folder| folder.name).unwrap_or_default(),
                date: head.sent_at.unwrap_or(head.internal_date),
                from: sender(&head, is_hidden),
                to: head.to_addrs.to_vec(),
                cc: head.cc_addrs.to_vec(),
                unread: !has_flag(&head, "\\Seen"),
                reply_to: head.reply_to,
                subject: visible(head.subject, is_hidden),
                text,
                next_offset,
                quotes_removed,
                attachments: attachments.into_iter().map(attachment_row).collect(),
                links,
                links_not_shown,
                new_sender: new_sender.is_some(),
                sender_warning: new_sender
                    .and_then(|sender| sender.warning)
                    .map(|_| FALSE_SENDER),
            });
        }
        let mut answer = json!({"items": rows});
        if left_out > 0 {
            answer["messages_left_out"] = json!(left_out);
        }
        Ok(answer)
    }

    /// Check that the caller can read all of a message. Returns its account.
    pub(super) async fn check_readable(
        &self,
        caller: &Caller,
        id: MessageId,
    ) -> Result<Account, RpcError> {
        let message = self.message(id).await?;
        let sight = self.sight(caller).await?;
        let is_visible = sight.sees(&message.head);
        let mut accounts = sight.accounts.into_iter().filter(|_| is_visible);
        let account = accounts
            .find(|account| account.id == message.head.account_id)
            .ok_or_else(|| RpcError::not_found("the message does not exist"))?;
        if matches!(caller, Caller::Agent(_))
            && self.agents.screen_new_senders
            && self.new_sender(&message.head).await?.is_some()
        {
            return Err(RpcError::denied(SCREENED));
        }
        Ok(account)
    }

    /// SQL sees all mail, so a rule that hides some of it closes it.
    async fn check_sql(&self, caller: &Caller) -> Result<(), RpcError> {
        if self.agents.screen_new_senders {
            return Err(RpcError::denied(
                "SQL is off because new senders are screened",
            ));
        }
        match self.sight(caller).await?.is_limited() {
            true => Err(RpcError::denied(
                "SQL is off because a rule hides some mail",
            )),
            false => Ok(()),
        }
    }

    async fn wait_for_approval(
        &self,
        agent: &str,
        id: Uuid,
        wait_seconds: u64,
    ) -> Result<Value, RpcError> {
        let mut events = self.hub.subscribe();
        let wait = Duration::from_secs(wait_seconds).min(MAX_WAIT);
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let approval = db::approvals::get(&self.pool, id)
                .await?
                .filter(|approval| approval.agent == agent)
                .ok_or_else(|| RpcError::not_found("there is no such request"))?;
            let is_open = matches!(
                approval.state,
                ApprovalState::Pending | ApprovalState::Running
            );
            if !is_open || tokio::time::Instant::now() >= deadline {
                return Ok(changes::answer(&approval));
            }
            let decided = async {
                loop {
                    match events.recv().await {
                        Ok((Topic::ApprovalDecided | Topic::DraftUpdated, _)) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            };
            // The time may also run out; the loop looks again in both cases.
            let _ = tokio::time::timeout_at(deadline, decided).await;
        }
    }
}

fn emails(accounts: &[Account]) -> HashMap<AccountId, &str> {
    accounts
        .iter()
        .map(|account| (account.id, account.email.as_str()))
        .collect()
}

fn sender(head: &MessageSummary, is_hidden: bool) -> String {
    match &head.from_name {
        Some(name) if !is_hidden => format!("{name} <{}>", head.from_addr),
        _ => head.from_addr.clone(),
    }
}

fn has_flag(head: &MessageSummary, flag: &str) -> bool {
    let flags = head.flags.as_slice();
    flags.iter().any(|known| known.eq_ignore_ascii_case(flag))
}

fn visible(text: Option<String>, is_hidden: bool) -> String {
    if is_hidden {
        SCREENED.into()
    } else {
        text.unwrap_or_default()
    }
}

fn attachment_row(attachment: Attachment) -> AttachmentRow {
    AttachmentRow {
        id: attachment.id.0,
        filename: attachment.filename,
        content_type: attachment.content_type,
        size: attachment.size_bytes,
    }
}

/// `limit` characters of a text, and where the next part starts.
fn part(text: &str, offset: usize, limit: usize) -> (String, Option<usize>) {
    let limit = limit.max(1);
    let mut rest = text.chars().skip(offset);
    let part: String = rest.by_ref().take(limit).collect();
    let next = rest.next().map(|_| offset + limit);
    (part, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_part_counts_characters_and_ends() {
        let part = |offset, limit| part("äbcde", offset, limit);
        assert_eq!(part(0, 2), ("äb".into(), Some(2)));
        assert_eq!(part(2, 2), ("cd".into(), Some(4)));
        assert_eq!(part(4, 2), ("e".into(), None));
        assert_eq!(part(0, 5), ("äbcde".into(), None));
        assert_eq!(part(9, 5), (String::new(), None));
        assert_eq!(part(0, 0), ("ä".into(), Some(1)));
    }
}
