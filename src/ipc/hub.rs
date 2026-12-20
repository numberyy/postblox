//! Tells everyone who listens what happened in the daemon.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

/// Events that a slow listener can fall behind.
const CAPACITY: usize = 1024;

/// Kinds of events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Topic {
    /// Somebody wrote: a message arrived in the inbox, or a filter of the
    /// server put it into another folder.
    #[serde(rename = "mail.new")]
    MailNew,
    /// Messages left a folder or got other flags.
    #[serde(rename = "mail.updated")]
    MailUpdated,
    /// A part of a folder was downloaded.
    #[serde(rename = "account.synced")]
    AccountSynced,
    /// An account connected, failed, or is up to date.
    #[serde(rename = "sync.state")]
    SyncState,
    /// A draft was written, changed, deleted or sent.
    #[serde(rename = "draft.updated")]
    DraftUpdated,
    /// An agent asks for an approval.
    #[serde(rename = "approval.requested")]
    ApprovalRequested,
    /// A request of an agent was decided, or ended.
    #[serde(rename = "approval.decided")]
    ApprovalDecided,
    /// A message goes out soon, and the person can still stop it.
    #[serde(rename = "send.held")]
    SendHeld,
    /// The listener was too slow and missed events. It must load everything
    /// again.
    #[serde(rename = "lagged")]
    Lagged,
}

/// An event inside the daemon.
pub type HubEvent = (Topic, Arc<Value>);

/// The place where events are published.
#[derive(Debug, Clone)]
pub struct Hub {
    events: broadcast::Sender<HubEvent>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    /// A hub without listeners.
    pub fn new() -> Self {
        Self {
            events: broadcast::channel(CAPACITY).0,
        }
    }

    /// Tell all listeners.
    pub fn publish(&self, topic: Topic, data: Value) {
        // An error means that nobody listens.
        let _ = self.events.send((topic, Arc::new(data)));
    }

    /// Hear all events from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_publish_reaches_everyone_who_listens() {
        let hub = Hub::new();
        hub.publish(Topic::MailNew, json!(0));
        let (mut a, mut b) = (hub.subscribe(), hub.clone().subscribe());
        hub.publish(Topic::MailNew, json!(1));
        for listener in [&mut a, &mut b] {
            let (topic, data) = listener.recv().await.unwrap();
            assert_eq!((topic, &*data), (Topic::MailNew, &json!(1)));
        }
    }

    #[test]
    fn test_topic_names_on_the_wire() {
        assert_eq!(json!(Topic::MailNew), json!("mail.new"));
        assert_eq!(json!(Topic::ApprovalDecided), json!("approval.decided"));
    }
}
