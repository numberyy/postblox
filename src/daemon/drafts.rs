//! Drafts and their files.

use std::path::{Path, PathBuf};

use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::{actor, policy, Daemon};
use crate::attachments::guess_content_type_for_path;
use crate::db::{
    self,
    draft_attachments::{NewDraftAttachment, MAX_DRAFT_ATTACHMENT_BYTES},
    drafts::{DraftContent, ReplyTo},
    DbError,
};
use crate::ipc::{Caller, RpcError, Topic};
use crate::mail::text::{clean, clean_line};
use crate::models::{
    Account, Action, AddressList, Draft, DraftAttachment, DraftId, Effect, SenderState,
};
use crate::ops::{AttachmentSource, DraftPatch, DraftView, ReplySource};

/// Largest text of a draft.
const MAX_TEXT_BYTES: usize = 1024 * 1024;

/// Most recipients of one message.
const MAX_RECIPIENTS: usize = 100;

const MAX_MB: u64 = MAX_DRAFT_ATTACHMENT_BYTES / 1024 / 1024;

/// Drafts of agents at one time.
const MAX_AGENT_DRAFTS: i64 = 100;

/// Files to add to a draft, and files that stay.
#[derive(Default)]
struct Files {
    new: Vec<NewDraftAttachment>,
    keep: Vec<Uuid>,
}

impl Daemon {
    pub(super) async fn create_draft(
        &self,
        caller: &Caller,
        account: Option<&str>,
        source: Option<ReplySource>,
        mut patch: DraftPatch,
    ) -> Result<DraftView, RpcError> {
        let account = self.sending_account(caller, account, source).await?;
        self.check_draft_rule(caller, &account).await?;
        if matches!(caller, Caller::Agent(_))
            && db::drafts::count_of_agents(&self.pool).await? >= MAX_AGENT_DRAFTS
        {
            return Err(RpcError::denied(format!(
                "agents already have {MAX_AGENT_DRAFTS} drafts; delete or send some"
            )));
        }

        let mut reply_to = ReplyTo::default();
        if let Some(source) = source {
            let prepared = self.prepare(source.message_id, source.kind).await?;
            let prefill = prepared.prefill;
            patch.to.get_or_insert(prefill.to);
            patch.cc.get_or_insert(prefill.cc);
            patch.subject.get_or_insert(prefill.subject);
            if source.include_original {
                let text = patch.text.unwrap_or_default();
                patch.text = Some(format!("{}\n\n{}", text.trim_end(), prefill.quote));
                patch.attachments.get_or_insert_with(|| {
                    let files = prepared.attachments.iter();
                    files.map(|file| AttachmentSource::Id(file.id.0)).collect()
                });
            }
            reply_to = ReplyTo {
                message: Some(source.message_id),
                in_reply_to: prefill.in_reply_to,
                references: prefill.references,
            };
        }

        let files = self
            .read_files(caller, &[], patch.attachments.take())
            .await?;
        let files = files.unwrap_or_default();
        let content = apply(caller, DraftContent::default(), patch)?;
        let domain = account.email.rsplit('@').next().unwrap_or("localhost");
        let message_id = format!("{}@{domain}", Uuid::new_v4());

        let mut tx = db::write(&self.pool).await?;
        let draft = db::drafts::create(
            &mut *tx,
            account.id,
            &reply_to,
            &content,
            &message_id,
            &actor(caller),
        )
        .await?;
        for file in &files.new {
            db::draft_attachments::create(&mut *tx, draft.id, file).await?;
        }
        tx.commit().await.map_err(DbError::from)?;
        self.finish_draft(draft).await
    }

    pub(super) async fn update_draft(
        &self,
        caller: &Caller,
        id: DraftId,
        mut patch: DraftPatch,
    ) -> Result<DraftView, RpcError> {
        self.own_draft(caller, id).await?;
        let known = db::draft_attachments::list_for_draft(&self.pool, id).await?;
        let files = patch.attachments.take();
        let files = self.read_files(caller, &known, files).await?;

        let mut tx = db::write(&self.pool).await?;
        let draft = db::drafts::get(&mut *tx, id).await?.ok_or_else(gone)?;
        let content = DraftContent {
            to_addrs: draft.to_addrs,
            cc_addrs: draft.cc_addrs,
            bcc_addrs: draft.bcc_addrs,
            subject: draft.subject,
            text_body: draft.text_body,
        };
        let content = apply(caller, content, patch)?;
        let draft = db::drafts::update(&mut *tx, id, &content, &actor(caller))
            .await?
            .ok_or_else(is_being_sent)?;
        if let Some(files) = files {
            db::draft_attachments::retain(&mut tx, id, &files.keep).await?;
            for file in &files.new {
                db::draft_attachments::create(&mut *tx, id, file).await?;
            }
            let all = db::draft_attachments::list_for_draft(&mut *tx, id).await?;
            check_size(all.iter().map(|file| file.size_bytes as u64).sum())?;
        }
        tx.commit().await.map_err(DbError::from)?;
        self.finish_draft(draft).await
    }

    async fn finish_draft(&self, draft: Draft) -> Result<DraftView, RpcError> {
        self.announce_draft(draft.id);
        self.draft_view(draft).await
    }

    /// Tell windows that show drafts.
    pub(super) fn announce_draft(&self, id: DraftId) {
        let data = serde_json::json!({"draft_id": id});
        self.hub.publish(Topic::DraftUpdated, data);
    }

    pub(super) async fn delete_draft(&self, caller: &Caller, id: DraftId) -> Result<(), RpcError> {
        self.own_draft(caller, id).await?;
        if !db::drafts::delete(&self.pool, id).await? {
            return Err(is_being_sent());
        }
        self.announce_draft(id);
        Ok(())
    }

    pub(super) async fn drafts(
        &self,
        caller: &Caller,
        account: Option<&str>,
    ) -> Result<Vec<DraftView>, RpcError> {
        let mut views = Vec::new();
        let sight = self.sight(caller).await?;
        for account in self.accounts(caller, account).await? {
            let drafts = db::drafts::list_by_account(&self.pool, account.id).await?;
            for draft in drafts.into_iter().filter(|draft| sight.sees_draft(draft)) {
                views.push(self.draft_view(draft).await?);
            }
        }
        views.sort_by_key(|view| std::cmp::Reverse(view.draft.updated_at));
        Ok(views)
    }

    pub(super) async fn draft(&self, caller: &Caller, id: DraftId) -> Result<DraftView, RpcError> {
        let draft = self.visible_draft(caller, id).await?;
        self.draft_view(draft).await
    }

    pub(super) async fn visible_draft(
        &self,
        caller: &Caller,
        id: DraftId,
    ) -> Result<Draft, RpcError> {
        let draft = db::drafts::get(&self.pool, id).await?.ok_or_else(gone)?;
        match self.sight(caller).await?.sees_draft(&draft) {
            true => Ok(draft),
            false => Err(gone()),
        }
    }

    /// Agents do not change what the person wrote.
    async fn own_draft(&self, caller: &Caller, id: DraftId) -> Result<(), RpcError> {
        let draft = self.visible_draft(caller, id).await?;
        let account = self.existing_account(draft.account_id).await?;
        self.check_draft_rule(caller, &account).await?;
        if matches!(caller, Caller::Agent(_)) && draft.created_by == actor(&Caller::Owner) {
            return Err(RpcError::denied(
                "the person wrote this draft; create a new one instead",
            ));
        }
        Ok(())
    }

    async fn check_draft_rule(&self, caller: &Caller, account: &Account) -> Result<(), RpcError> {
        let Caller::Agent(agent) = caller else {
            return Ok(());
        };
        let rules = db::rules::list(&self.pool).await?;
        match policy::decide(&rules, agent, Action::Draft, account.id, &[]) {
            Effect::Allow => Ok(()),
            Effect::Ask | Effect::Deny => Err(RpcError::denied(format!(
                "a rule does not let {agent} write drafts for {}",
                account.email
            ))),
        }
    }

    async fn sending_account(
        &self,
        caller: &Caller,
        name: Option<&str>,
        source: Option<ReplySource>,
    ) -> Result<Account, RpcError> {
        if let Some(source) = source {
            let home = self.check_readable(caller, source.message_id).await?;
            if name.is_none() {
                return Ok(home);
            }
        }
        let mut accounts = self.accounts(caller, name).await?;
        match (accounts.pop(), accounts.as_slice()) {
            (None, _) => Err(RpcError::not_found("there is no account to send from")),
            (Some(account), []) => Ok(account),
            (Some(last), others) => {
                let names: Vec<&str> = others
                    .iter()
                    .chain([&last])
                    .map(|account| account.email.as_str())
                    .collect();
                Err(RpcError::bad_args(format!(
                    "name the account to send from: {}",
                    names.join(", ")
                )))
            }
        }
    }

    async fn read_files(
        &self,
        caller: &Caller,
        known: &[DraftAttachment],
        sources: Option<Vec<AttachmentSource>>,
    ) -> Result<Option<Files>, RpcError> {
        let Some(sources) = sources else {
            return Ok(None);
        };
        let mut files = Files::default();
        let mut size = 0;
        for source in sources {
            let (path, filename, content_type, is_local) = match source {
                AttachmentSource::Id(id) if known.iter().any(|file| file.id == id) => {
                    files.keep.push(id);
                    continue;
                }
                AttachmentSource::Id(id) => {
                    let file = self.attachment_file(caller, id.into()).await?;
                    let path = PathBuf::from(file.storage_path);
                    (path, file.filename, file.content_type, false)
                }
                AttachmentSource::Path(path) => {
                    let name =
                        path.file_name()
                            .filter(|_| path.is_absolute())
                            .ok_or_else(|| {
                                RpcError::bad_args(format!("{} is not a full path", path.display()))
                            })?;
                    let name = clean_line(&name.to_string_lossy());
                    let content_type = guess_content_type_for_path(&path);
                    (path, name, content_type, true)
                }
            };
            let content = read_file(&path, MAX_DRAFT_ATTACHMENT_BYTES - size)
                .await
                .map_err(|error| RpcError::bad_args(format!("{}: {error}", path.display())))?;
            size += content.len() as u64;
            files.new.push(NewDraftAttachment {
                filename,
                content_type,
                content,
                source_path: is_local.then(|| clean_line(&path.to_string_lossy())),
            });
        }
        Ok(Some(files))
    }

    pub(super) async fn draft_view(&self, draft: Draft) -> Result<DraftView, RpcError> {
        let attachments = db::draft_attachments::list_for_draft(&self.pool, draft.id).await?;
        let mut warnings = Vec::new();
        let (mut new, mut blocked) = (Vec::new(), Vec::new());
        for address in draft.recipients() {
            if !is_address(address) {
                warnings.push(not_an_address(address).message);
                continue;
            }
            let sender = db::senders::get(&self.pool, address).await?;
            match sender.as_ref().map(|sender| sender.state) {
                Some(SenderState::Accepted) => {}
                Some(SenderState::Blocked) => blocked.push(address.as_str()),
                Some(SenderState::New) | None => new.push(address.as_str()),
            }
            if sender.is_some_and(|sender| sender.warning.is_some()) {
                warnings.push(format!("{address} looks like somebody else whom you know"));
            }
        }
        for (what, addresses) in [("you blocked", blocked), ("first message to", new)] {
            if !addresses.is_empty() {
                warnings.push(format!("{what} {}", addresses.join(", ")));
            }
        }
        let text = draft.text_body.as_deref().unwrap_or_default();
        if draft.recipients().next().is_none() {
            warnings.push("there is no recipient".into());
        }
        if draft.subject.as_deref().unwrap_or_default().is_empty() {
            warnings.push("the subject is empty".into());
        }
        let own_text = crate::mail::reply_extract::extract_reply(text);
        if own_text.is_empty() {
            warnings.push("the text is empty".into());
        }
        if attachments.is_empty() && mentions_attachment(&own_text) {
            warnings.push("the text mentions an attachment, but there is none".into());
        }
        Ok(DraftView {
            draft,
            attachments,
            warnings,
        })
    }
}

fn gone() -> RpcError {
    RpcError::not_found("the draft does not exist; it may have been sent")
}

pub(super) fn is_being_sent() -> RpcError {
    RpcError::conflict("the draft is being sent, or its last sending has an unknown result")
}

/// Read a whole file of at most `limit` bytes. The size of a file can change
/// while it is read, and a device has none.
async fn read_file(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(std::io::Error::other("this is not a file"));
    }
    let mut content = Vec::new();
    let file = tokio::fs::File::open(path).await?;
    file.take(limit + 1).read_to_end(&mut content).await?;
    if content.len() as u64 > limit {
        return Err(std::io::Error::other(format!(
            "the files are larger than {MAX_MB} MB together"
        )));
    }
    Ok(content)
}

fn check_size(bytes: u64) -> Result<(), RpcError> {
    if bytes > MAX_DRAFT_ATTACHMENT_BYTES {
        return Err(RpcError::bad_args(format!(
            "the files are larger than {MAX_MB} MB together"
        )));
    }
    Ok(())
}

fn apply(
    caller: &Caller,
    mut content: DraftContent,
    patch: DraftPatch,
) -> Result<DraftContent, RpcError> {
    for (list, change) in [
        (&mut content.to_addrs, patch.to),
        (&mut content.cc_addrs, patch.cc),
        (&mut content.bcc_addrs, patch.bcc),
    ] {
        if let Some(change) = change {
            *list = AddressList::from(match addresses(&change) {
                // A person can stop in the middle of an address and go on later.
                Err(_) if *caller == Caller::Owner => vec![clean_line(&change.join(", "))],
                read => read?,
            });
        }
    }
    if let Some(subject) = patch.subject {
        content.subject = Some(clean_line(&subject));
    }
    if let Some(text) = patch.text {
        if text.len() > MAX_TEXT_BYTES {
            return Err(RpcError::bad_args("the text is longer than 1 MB"));
        }
        content.text_body = Some(clean(&text));
    }
    Ok(content)
}

/// Read addresses as people write them, with or without names. Each address
/// is returned once.
pub(super) fn addresses(texts: &[String]) -> Result<Vec<String>, RpcError> {
    let mut all: Vec<String> = Vec::new();
    for text in texts.iter().filter(|text| !text.trim().is_empty()) {
        let found = crate::mail::parse_addresses(text)
            .filter(|found| found.iter().all(|address| is_address(address)))
            .ok_or_else(|| not_an_address(text))?;
        for address in found {
            if !all.iter().any(|known| known.eq_ignore_ascii_case(&address)) {
                all.push(address);
            }
        }
    }
    if all.len() > MAX_RECIPIENTS {
        return Err(RpcError::bad_args(format!(
            "there are more than {MAX_RECIPIENTS} addresses"
        )));
    }
    Ok(all)
}

pub(super) fn is_address(text: &str) -> bool {
    text.parse::<lettre::Address>().is_ok()
}

pub(super) fn not_an_address(text: &str) -> RpcError {
    let text = clean_line(text);
    RpcError::bad_args(format!("'{text}' is not an email address"))
}

fn mentions_attachment(text: &str) -> bool {
    let text = text.to_lowercase();
    ["attached", "attachment", "enclosed"]
        .iter()
        .any(|word| text.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(texts: &[&str]) -> Result<Vec<String>, RpcError> {
        let texts: Vec<String> = texts.iter().map(|text| text.to_string()).collect();
        addresses(&texts)
    }

    #[test]
    fn test_addresses_reads_names_lists_and_duplicates() {
        assert_eq!(read(&[]).unwrap(), Vec::<String>::new());
        assert_eq!(read(&["", "  "]).unwrap(), Vec::<String>::new());
        assert_eq!(
            read(&[
                "\"Smith, Al\" <al@example.com>, bob@example.com",
                "AL@example.com"
            ])
            .unwrap(),
            ["al@example.com", "bob@example.com"]
        );
    }

    #[test]
    fn test_addresses_refuses_what_is_not_an_address() {
        for bad in [
            "bob",
            "bob@",
            "@example.com",
            "a b@c d",
            "ok@example.com, bob",
        ] {
            assert!(read(&[bad]).is_err(), "{bad}");
        }
        let many: Vec<String> = (0..=MAX_RECIPIENTS)
            .map(|n| format!("{n}@example.com"))
            .collect();
        assert!(addresses(&many[1..]).is_ok());
        assert!(addresses(&many).is_err());
    }

    #[test]
    fn test_mentions_attachment_ignores_case() {
        assert!(mentions_attachment("See the Attached file"));
        assert!(!mentions_attachment("See you"));
    }
}
