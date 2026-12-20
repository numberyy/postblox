//! Leaves a mailing list: with one request, or with a message to the list.

use serde_json::{json, Value};
use uuid::Uuid;

use super::drafts::{is_address, not_an_address};
use super::{actor, Daemon};
use crate::db::{self, drafts::DraftContent};
use crate::ipc::{Caller, ErrorCode, RpcError};
use crate::mail::unsubscribe::{self, Unsubscribe};
use crate::models::{MessageId, MessageSummary};
use crate::one_click::OneClickError;
use crate::ops::Preview;
use crate::sync::Command;

/// A list, and the way out of it.
pub(super) struct List {
    pub(super) message: MessageSummary,
    way: Unsubscribe,
    warnings: Vec<String>,
}

impl List {
    pub(super) fn preview(&self) -> Preview {
        Preview::Unsubscribe {
            from: self.message.from_addr.clone(),
            subject: self.message.subject.clone().unwrap_or_default(),
            way: self.way.clone(),
            warnings: self.warnings.clone(),
        }
    }

    /// A page with questions is for the person.
    pub(super) fn needs_a_browser(&self) -> bool {
        matches!(self.way, Unsubscribe::Page { .. })
    }
}

impl Daemon {
    /// Find out how to leave the list that sent a message. The headers are
    /// only on the server.
    pub(super) async fn list_of(&self, caller: &Caller, id: MessageId) -> Result<List, RpcError> {
        self.check_readable(caller, id).await?;
        let message = self.message(id).await?.head;
        let request = |reply| Command::Fetch { id, reply };
        let raw = self.sync.request(message.account_id, request).await?;
        let way = unsubscribe::find(&raw)
            .ok_or_else(|| RpcError::not_found("this message does not say how to unsubscribe"))?;
        if let Unsubscribe::Mail { to, .. } = &way {
            if !is_address(to) {
                return Err(not_an_address(to));
            }
        }
        let mut warnings = Vec::new();
        if self.new_sender(&message).await?.is_some() {
            let text = "this sender is new; block spam instead, because an answer to it shows \
                        that your address works";
            warnings.push(text.into());
        }
        Ok(List {
            message,
            way,
            warnings,
        })
    }

    /// Leave a list in the way that the person saw.
    pub(super) async fn unsubscribe(
        &self,
        id: MessageId,
        way: &Unsubscribe,
    ) -> Result<Value, RpcError> {
        let (to, subject, text) = match way {
            Unsubscribe::Request { url } => {
                self.one_click.leave(url).await?;
                return Ok(json!({"status": "done"}));
            }
            Unsubscribe::Mail { to, subject, text } => (to, subject, text),
            Unsubscribe::Page { .. } => return Err(needs_a_browser()),
        };
        let account = self.message(id).await?.head.account_id;
        let account = self.existing_account(account).await?;
        let content = DraftContent {
            to_addrs: vec![to.clone()].into(),
            subject: Some(subject.clone()),
            text_body: Some(text.clone()),
            ..DraftContent::default()
        };
        let domain = account.email.rsplit('@').next().unwrap_or("localhost");
        let message_id = format!("{}@{domain}", Uuid::new_v4());
        let author = actor(&Caller::Owner);
        let mut tx = db::write(&self.pool).await?;
        let draft = db::drafts::create(
            &mut *tx,
            account.id,
            &Default::default(),
            &content,
            &message_id,
            &author,
        )
        .await?;
        let claimed = db::drafts::claim_for_sending(&mut *tx, draft.id, false).await?;
        tx.commit().await.map_err(db::DbError::from)?;
        let claimed = claimed.ok_or_else(|| RpcError::internal("the draft is gone"))?;
        self.hold_and_send(claimed, None).await
    }
}

pub(super) fn needs_a_browser() -> RpcError {
    let text = "this list has only a web page; the person can open it with U in postblox";
    RpcError::new(ErrorCode::Refused, text)
}

impl From<OneClickError> for RpcError {
    fn from(error: OneClickError) -> Self {
        let code = match &error {
            OneClickError::Http(_) => ErrorCode::Offline,
            OneClickError::Address | OneClickError::Status(_) => ErrorCode::Refused,
        };
        Self::new(code, error.to_string())
    }
}
