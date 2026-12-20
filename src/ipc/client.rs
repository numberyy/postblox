//! The client's side of the socket.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use super::hub::Topic;
use super::protocol::{
    encode, read_frame, Event, Request, Response, RpcError, ServerFrame, WireError,
};
use crate::ops::{Op, Role, Welcome};

/// Events that wait for a slow reader.
const MAX_WAITING_EVENTS: usize = 256;

/// Frames that wait for the socket.
const MAX_WAITING_FRAMES: usize = 64;

/// Why a call failed.
#[derive(Debug, Error)]
pub enum ClientError {
    /// No daemon answers on the socket.
    #[error("no daemon: {0}")]
    NoDaemon(std::io::Error),
    /// The daemon closed the connection.
    #[error("the daemon closed the connection")]
    Closed,
    /// The daemon answered with an error.
    #[error(transparent)]
    Rpc(#[from] RpcError),
    /// The request or the answer can not be read. The daemon may have
    /// another version.
    #[error("protocol: {0}")]
    Wire(#[from] WireError),
}

/// `None` after the connection closed.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Response>>>>>;

/// A connection to the daemon. Clones share it, and calls can run at the
/// same time. It closes with the last clone.
#[derive(Debug, Clone)]
pub struct Client(Arc<Connection>);

#[derive(Debug)]
struct Connection {
    frames: mpsc::Sender<Vec<u8>>,
    pending: Pending,
    next_id: AtomicU64,
    tasks: [AbortHandle; 2],
    daemon_version: String,
}

impl Drop for Connection {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Client {
    /// Connect and say who is calling. The receiver gets the events of
    /// [`Client::subscribe`] and ends with the connection.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::NoDaemon`] when nobody answers on the socket.
    pub async fn connect(
        path: &Path,
        role: Role,
        name: &str,
    ) -> Result<(Self, mpsc::Receiver<Event>), ClientError> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(ClientError::NoDaemon)?;
        let (mut reader, mut writer) = stream.into_split();
        let (frames, mut waiting) = mpsc::channel::<Vec<u8>>(MAX_WAITING_FRAMES);
        let (event_sender, events) = mpsc::channel(MAX_WAITING_EVENTS);
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));

        let write = tokio::spawn(async move {
            while let Some(frame) = waiting.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });
        let answers = pending.clone();
        let read = tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut is_behind = false;
            loop {
                match read_frame(&mut reader, &mut buffer).await {
                    Ok(ServerFrame::Response(response)) => {
                        let waiting = lock(&answers)
                            .as_mut()
                            .and_then(|map| map.remove(&response.id));
                        if let Some(waiting) = waiting {
                            // An error means that the caller gave up.
                            let _ = waiting.send(response);
                        }
                    }
                    Ok(ServerFrame::Event(event)) => {
                        let event = if is_behind { lagged() } else { event };
                        is_behind = matches!(
                            event_sender.try_send(event),
                            Err(mpsc::error::TrySendError::Full(_))
                        );
                    }
                    Err(error) => {
                        if !error.is_closed() {
                            tracing::warn!(%error, "connection to the daemon failed");
                        }
                        break;
                    }
                }
            }
            lock(&answers).take();
        });

        let mut connection = Connection {
            frames,
            pending,
            next_id: AtomicU64::new(1),
            tasks: [write.abort_handle(), read.abort_handle()],
            daemon_version: String::new(),
        };
        let welcome: Welcome = connection
            .call(&Op::SessionOpen {
                role,
                name: name.into(),
                version: env!("CARGO_PKG_VERSION").into(),
            })
            .await?;
        connection.daemon_version = welcome.version;
        Ok((Self(Arc::new(connection)), events))
    }

    /// Whether the daemon is still there.
    pub fn is_open(&self) -> bool {
        lock(&self.0.pending).is_some()
    }

    /// Version of the daemon, when it is not the version of this client.
    pub fn other_version(&self) -> Option<&str> {
        let version = self.0.daemon_version.as_str();
        (version != env!("CARGO_PKG_VERSION")).then_some(version)
    }

    /// Run an operation and read its answer.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] when the daemon refuses, and
    /// [`ClientError::Closed`] when the connection ends first.
    pub async fn call<T: DeserializeOwned>(&self, op: &Op) -> Result<T, ClientError> {
        self.0.call(op).await
    }

    /// Hear about `topics` through the receiver of [`Client::connect`].
    /// Works once for each connection.
    ///
    /// # Errors
    ///
    /// The same as for [`Client::call`].
    pub async fn subscribe(&self, topics: &[Topic]) -> Result<(), ClientError> {
        let request = json!({"op": "subscribe", "args": {"topics": topics}});
        self.0.request(request).await.map(drop)
    }
}

impl Connection {
    async fn call<T: DeserializeOwned>(&self, op: &Op) -> Result<T, ClientError> {
        let op = serde_json::to_value(op).map_err(WireError::from)?;
        let data = self.request(op).await?;
        Ok(serde_json::from_value(data).map_err(WireError::from)?)
    }

    async fn request(&self, mut op: Value) -> Result<Value, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = encode(&Request {
            id,
            op: serde_json::from_value(op["op"].take()).map_err(WireError::from)?,
            args: op["args"].take(),
        })?;
        let (sender, answer) = oneshot::channel();
        match lock(&self.pending).as_mut() {
            Some(pending) => pending.insert(id, sender),
            None => return Err(ClientError::Closed),
        };
        self.frames
            .send(frame)
            .await
            .map_err(|_| ClientError::Closed)?;
        let response = answer.await.map_err(|_| ClientError::Closed)?;
        match response.error {
            Some(error) => Err(error.into()),
            None => Ok(response.data),
        }
    }
}

fn lagged() -> Event {
    Event {
        topic: Topic::Lagged,
        data: Value::Null,
    }
}

fn lock(
    pending: &Pending,
) -> std::sync::MutexGuard<'_, Option<HashMap<u64, oneshot::Sender<Response>>>> {
    pending.lock().expect("BUG: a map operation panicked")
}
