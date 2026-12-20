//! Holds each message for some seconds before it goes out, so that the
//! person can stop it.

use serde_json::json;
use tokio::sync::oneshot;

use super::{Caller, Daemon};
use crate::db;
use crate::ipc::{RpcError, Topic};
use crate::models::{Draft, DraftId, SendState};
use crate::ops::send_title;

/// A message that did not go out yet.
pub(super) struct Held {
    title: String,
    /// State of the draft if the person stops it.
    before: Option<SendState>,
    /// The sending waits for the end of this.
    _wait: oneshot::Sender<()>,
}

impl Daemon {
    /// Give the person time to stop a claimed draft. Returns whether the
    /// message can go out.
    pub(super) async fn hold(&self, draft: &Draft, before: Option<SendState>) -> bool {
        if self.undo_time.is_zero() {
            return true;
        }
        let subject = draft.subject.as_deref().unwrap_or_default();
        let (wait, stopped) = oneshot::channel();
        let held = Held {
            title: send_title(draft.to_addrs.as_slice(), subject),
            before,
            _wait: wait,
        };
        let event = json!({
            "draft_id": draft.id,
            "title": held.title,
            "milliseconds": self.undo_time.as_millis() as u64,
        });
        self.held.lock().await.insert(draft.id, held);
        self.hub.publish(Topic::SendHeld, event);
        tokio::select! {
            () = tokio::time::sleep(self.undo_time) => {}
            () = self.closing.cancelled() => {}
            _ = stopped => {}
        }
        self.held.lock().await.remove(&draft.id).is_some()
    }

    /// Make a draft of a message again that did not go out yet. It belongs to
    /// the person from now on, so an agent must ask before it sends it.
    pub(super) async fn stop_sending(&self, id: DraftId) -> Result<(), RpcError> {
        let mut all = self.held.lock().await;
        let held = all
            .get(&id)
            .ok_or_else(|| RpcError::conflict("the message is already on its way"))?;
        db::drafts::give_back(&self.pool, id, held.before).await?;
        let what = format!("stop: {}", held.title);
        all.remove(&id);
        drop(all);
        self.announce_draft(id);
        let target = Some(id.to_string());
        self.audit(
            &Caller::Owner,
            "message.stop",
            target,
            json!({"what": what}),
        )
        .await;
        Ok(())
    }
}
