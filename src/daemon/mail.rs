//! Reading mail.

use std::path::{Path, PathBuf};

use super::Daemon;
use crate::attachments::{self, AttachmentError, TextPreview};
use crate::db::{self, search::SearchHit, senders::Sender};
use crate::ipc::{Caller, ErrorCode, RpcError};
use crate::mail::links::{self, Link};
use crate::mail::{prefill, Original, ReplyKind};
use crate::models::{
    Account, Attachment, AttachmentDisposition, AttachmentId, FolderId, Message, MessageId,
    MessageSummary, SenderState, ThreadId,
};
use crate::ops::{AttachmentView, FolderView, MessageView, Prepared};
use crate::sync::Command;

/// Most text in one answer, so that it always fits into a frame.
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

impl Daemon {
    pub(super) async fn folders(&self, accounts: &[Account]) -> Result<Vec<FolderView>, RpcError> {
        let mut views = Vec::new();
        for account in accounts {
            for folder in db::folders::list_by_account(&self.pool, account.id).await? {
                let counts = db::folders::counts(&self.pool, folder.id).await?;
                views.push(FolderView { folder, counts });
            }
        }
        Ok(views)
    }

    pub(super) async fn conversations(
        &self,
        folder: Option<FolderId>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<SearchHit>, RpcError> {
        let mut hits = db::search::conversations(&self.pool, folder, limit, offset).await?;
        for hit in &mut hits {
            // Each message of a long conversation names all the others. The
            // list does not need that, and the answer must fit into a frame.
            hit.message.references_header = None;
        }
        Ok(hits)
    }

    pub(super) async fn message(&self, id: MessageId) -> Result<Message, RpcError> {
        db::messages::get(&self.pool, id)
            .await?
            .ok_or_else(|| RpcError::not_found("the message does not exist"))
    }

    pub(super) async fn message_view(&self, id: MessageId) -> Result<MessageView, RpcError> {
        let message = self.message(id).await?;
        self.view(message, MAX_TEXT_BYTES).await
    }

    /// The links of a message with this text.
    pub(super) async fn links(
        &self,
        id: MessageId,
        text: Option<&str>,
    ) -> Result<Vec<Link>, RpcError> {
        let html = db::messages::html(&self.pool, id).await?;
        Ok(links::of_message(html.as_deref(), text.unwrap_or_default()))
    }

    pub(super) async fn thread(&self, id: ThreadId) -> Result<Vec<MessageView>, RpcError> {
        let messages = db::messages::list_by_thread(&self.pool, id).await?;
        let share = MAX_TEXT_BYTES / messages.len().max(1);
        let mut views = Vec::with_capacity(messages.len());
        for message in messages {
            views.push(self.view(message, share).await?);
        }
        Ok(views)
    }

    async fn view(&self, mut message: Message, limit: usize) -> Result<MessageView, RpcError> {
        let mut attachments =
            db::attachments::list_for_message(&self.pool, message.head.id).await?;
        // The pictures of a signature are not what a person looks for.
        attachments.sort_by_key(|file| file.disposition == AttachmentDisposition::Inline);
        let new_sender = self.new_sender(&message.head).await?;
        let links = self.links(message.head.id, message.text_body.as_deref());
        let link_count = links.await?.len();
        let mut is_cut = false;
        if let Some(text) = &mut message.text_body {
            is_cut = text.len() > limit;
            text.truncate(text.floor_char_boundary(limit));
        }
        Ok(MessageView {
            message,
            is_cut,
            attachments,
            link_count,
            is_new_sender: new_sender.is_some(),
            sender_warning: new_sender.and_then(|sender| sender.warning),
        })
    }

    /// The sender of a message, if they wait in the screener.
    pub(super) async fn new_sender(
        &self,
        message: &MessageSummary,
    ) -> Result<Option<Sender>, RpcError> {
        let sender = db::senders::get(&self.pool, &message.from_addr).await?;
        Ok(sender.filter(|sender| sender.state == SenderState::New))
    }

    pub(super) async fn prepare(
        &self,
        id: MessageId,
        kind: ReplyKind,
    ) -> Result<Prepared, RpcError> {
        let message = self.message(id).await?;
        let account = self.existing_account(message.head.account_id).await?;
        let head = &message.head;
        let original = Original {
            from: &head.from_addr,
            from_name: head.from_name.as_deref(),
            reply_to: head.reply_to.as_deref(),
            to: head.to_addrs.as_slice(),
            cc: head.cc_addrs.as_slice(),
            subject: head.subject.as_deref(),
            text: message.text_body.as_deref(),
            message_id: head.message_id_header.as_deref(),
            references: head.references_header.as_deref(),
            date: head
                .sent_at
                .unwrap_or(head.internal_date)
                .with_timezone(&chrono::Local)
                .fixed_offset(),
        };
        let attachments = match kind {
            ReplyKind::Forward => db::attachments::list_for_message(&self.pool, id).await?,
            ReplyKind::Reply | ReplyKind::ReplyAll => Vec::new(),
        };
        Ok(Prepared {
            prefill: prefill(&original, kind, &account.email),
            attachments,
        })
    }

    pub(super) async fn attachment(
        &self,
        caller: &Caller,
        id: AttachmentId,
    ) -> Result<AttachmentView, RpcError> {
        let attachment = self.attachment_file(caller, id).await?;
        let preview = attachments::read_text(&attachment).await;
        let preview = preview.map_err(AttachmentError::from)?;
        let (text, is_cut) = match preview {
            Some(TextPreview { text, is_cut }) => (Some(text), is_cut),
            None => (None, false),
        };
        Ok(AttachmentView {
            attachment,
            text,
            is_cut,
        })
    }

    /// An attachment whose file is there, with the full path of it. A missing
    /// file is downloaded again.
    pub(super) async fn attachment_file(
        &self,
        caller: &Caller,
        id: AttachmentId,
    ) -> Result<Attachment, RpcError> {
        let mut attachment = db::attachments::get(&self.pool, id)
            .await?
            .ok_or_else(|| RpcError::not_found("the attachment does not exist"))?;
        self.check_readable(caller, attachment.message_id).await?;
        let root = attachments::attachment_root(&self.pool).await?;
        // A path from version 0.1 is already complete; `join` keeps it.
        let path = root.join(&attachment.storage_path);
        let exists = tokio::fs::try_exists(&path).await;
        if !exists.map_err(AttachmentError::from)? {
            let bytes = self.download_again(&attachment).await?;
            let written = attachments::write(&path, &bytes).await;
            written.map_err(AttachmentError::from)?;
        }
        attachment.storage_path = path.display().to_string();
        Ok(attachment)
    }

    async fn download_again(&self, attachment: &Attachment) -> Result<Vec<u8>, RpcError> {
        let id = attachment.message_id;
        let message = self.message(id).await?;
        let request = |reply| Command::Fetch { id, reply };
        let raw = self.sync.request(message.head.account_id, request).await?;
        let mut email = crate::mail::parser::parse(&raw).map_err(RpcError::internal)?;
        let files = db::attachments::list_for_message(&self.pool, id).await?;
        files
            .iter()
            .position(|file| file.id == attachment.id)
            .filter(|index| *index < email.attachments.len())
            .map(|index| email.attachments.swap_remove(index).data)
            .ok_or_else(|| RpcError::not_found("the message on the server has no such file"))
    }

    pub(super) async fn export_attachment(
        &self,
        id: AttachmentId,
        destination: &Path,
    ) -> Result<(), RpcError> {
        if !destination.is_absolute() {
            return Err(RpcError::bad_args("the destination must be a full path"));
        }
        let attachment = self.attachment_file(&Caller::Owner, id).await?;
        attachments::export(&attachment, destination)
            .await
            .map_err(|error| RpcError::bad_args(format!("{}: {error}", destination.display())))
    }

    pub(super) async fn export_attachments(
        &self,
        id: MessageId,
        directory: &Path,
    ) -> Result<Vec<PathBuf>, RpcError> {
        if !directory.is_absolute() {
            return Err(RpcError::bad_args("the directory must be a full path"));
        }
        let mut saved = Vec::new();
        for file in db::attachments::list_for_message(&self.pool, id).await? {
            let file = self.attachment_file(&Caller::Owner, file.id).await?;
            let path = attachments::export_into(&file, directory).await;
            saved.push(path.map_err(|error| {
                let place = directory.join(&file.filename);
                RpcError::bad_args(format!("{}: {error}", place.display()))
            })?);
        }
        Ok(saved)
    }
}

impl From<AttachmentError> for RpcError {
    fn from(error: AttachmentError) -> Self {
        Self::new(ErrorCode::Internal, format!("attachment: {error}"))
    }
}
