//! The daemon's side of the socket.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::hub::{Hub, HubEvent, Topic};
use super::protocol::{encode, read_frame, ErrorCode, Request, Response, RpcError, WireError};

/// Each agent and each window has one connection.
const MAX_CONNECTIONS: usize = 256;

/// Requests of one connection that run at the same time.
const MAX_REQUESTS: usize = 32;

/// Frames that wait for a slow client.
const MAX_WAITING_FRAMES: usize = 128;

/// Who is on the other end of a connection. Set once, by the first request.
pub type Session = OnceLock<Caller>;

/// Who makes a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// The person at the keyboard.
    Owner,
    /// A program, with the name that it gave.
    Agent(String),
}

/// Handles the requests.
#[async_trait::async_trait]
pub trait Dispatcher: Send + Sync + 'static {
    /// Run one operation.
    ///
    /// # Errors
    ///
    /// The [`RpcError`] goes to the client.
    async fn dispatch(
        self: Arc<Self>,
        session: &Session,
        op: String,
        args: Value,
    ) -> Result<Value, RpcError>;

    /// Whether this caller may hear about `topic` at all. `data` is null at
    /// the subscription, and then it is the event.
    async fn may_hear(&self, session: &Session, topic: Topic, data: &Value) -> bool;
}

/// Why the daemon can not listen.
#[derive(Debug, Error)]
pub enum ServerError {
    /// The socket can not be created.
    #[error("socket {}: {source}", path.display())]
    Io {
        /// Path of the socket.
        path: PathBuf,
        /// What failed.
        source: std::io::Error,
    },
    /// Another daemon answers on this socket.
    #[error("a daemon already runs on {}", .0.display())]
    AlreadyRunning(PathBuf),
}

/// A daemon that listens.
pub struct Server {
    path: PathBuf,
    cancel: CancellationToken,
    accept: JoinHandle<()>,
}

impl Server {
    /// Close all connections and remove the socket.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        if let Err(error) = self.accept.await {
            tracing::error!(%error, "socket task failed");
        }
        if let Err(error) = std::fs::remove_file(&self.path) {
            tracing::warn!(%error, "could not remove the socket");
        }
    }
}

/// Listen on `path`. Only the user who runs the daemon can connect.
///
/// # Errors
///
/// Returns [`ServerError::AlreadyRunning`] when another daemon answers, and
/// [`ServerError::Io`] when the socket can not be created.
pub async fn listen<D: Dispatcher>(
    path: &Path,
    dispatcher: Arc<D>,
    hub: Hub,
) -> Result<Server, ServerError> {
    if UnixStream::connect(path).await.is_ok() {
        return Err(ServerError::AlreadyRunning(path.into()));
    }
    let listener = bind(path).map_err(|source| ServerError::Io {
        path: path.into(),
        source,
    })?;
    let cancel = CancellationToken::new();
    let accept = tokio::spawn(accept(listener, dispatcher, hub, cancel.clone()));
    Ok(Server {
        path: path.into(),
        cancel,
        accept,
    })
}

fn bind(path: &Path) -> std::io::Result<UnixListener> {
    crate::paths::create_parent(path)?;
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn accept<D: Dispatcher>(
    listener: UnixListener,
    dispatcher: Arc<D>,
    hub: Hub,
    cancel: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        let stream = tokio::select! {
            _ = cancel.cancelled() => break,
            Some(_) = connections.join_next() => continue,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::error!(%error, "accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        if !is_same_user(&stream) {
            tracing::warn!("refused a connection of another user");
            continue;
        }
        if connections.len() >= MAX_CONNECTIONS {
            tracing::warn!("refused a connection: {MAX_CONNECTIONS} are open");
            continue;
        }
        let connection = serve(stream, dispatcher.clone(), hub.subscribe());
        connections.spawn(async move {
            if let Err(error) = connection.await {
                tracing::warn!(%error, "connection ended");
            }
        });
    }
    connections.shutdown().await;
}

/// File permissions already keep other users out, except where a socket
/// ignores them.
fn is_same_user(stream: &UnixStream) -> bool {
    stream
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == rustix::process::geteuid().as_raw())
}

#[derive(Deserialize)]
struct Subscribe {
    topics: Vec<Topic>,
}

async fn serve<D: Dispatcher>(
    stream: UnixStream,
    dispatcher: Arc<D>,
    events: broadcast::Receiver<HubEvent>,
) -> Result<(), WireError> {
    let (mut reader, mut writer) = stream.into_split();
    let (frames, mut waiting) = mpsc::channel::<Vec<u8>>(MAX_WAITING_FRAMES);
    let session = Arc::new(Session::new());
    let slots = Arc::new(Semaphore::new(MAX_REQUESTS));
    let mut events = Some(events);

    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        while let Some(frame) = waiting.recv().await {
            if writer.write_all(&frame).await.is_err() {
                break;
            }
        }
    });

    let mut buffer = Vec::new();
    loop {
        let request: Request = match read_frame(&mut reader, &mut buffer).await {
            Err(error) if error.is_closed() => return Ok(()),
            other => other?,
        };
        while tasks.try_join_next().is_some() {}

        if request.op == "subscribe" {
            let topics = subscription(&*dispatcher, &session, request.args).await;
            let topics = match (topics, events.take()) {
                (Ok(topics), Some(events)) => {
                    let (dispatcher, session) = (dispatcher.clone(), session.clone());
                    tasks.spawn(forward(dispatcher, session, events, topics, frames.clone()));
                    Ok(Value::Null)
                }
                (Ok(_), None) => Err(RpcError::bad_args("already subscribed")),
                (Err(error), unused) => {
                    events = unused;
                    Err(error)
                }
            };
            if frames.send(answer(request.id, topics)).await.is_err() {
                return Ok(());
            }
            continue;
        }

        let Ok(slot) = slots.clone().acquire_owned().await else {
            return Ok(());
        };
        let (dispatcher, session) = (dispatcher.clone(), session.clone());
        let frames = frames.clone();
        tasks.spawn(async move {
            let result = dispatcher
                .dispatch(&session, request.op, request.args)
                .await;
            // An error means that the client is gone.
            let _ = frames.send(answer(request.id, result)).await;
            drop(slot);
        });
    }
}

async fn subscription<D: Dispatcher>(
    dispatcher: &D,
    session: &Session,
    args: Value,
) -> Result<Vec<Topic>, RpcError> {
    let Subscribe { topics } =
        serde_json::from_value(args).map_err(|error| RpcError::bad_args(error.to_string()))?;
    for topic in &topics {
        if !dispatcher.may_hear(session, *topic, &Value::Null).await {
            return Err(RpcError::denied("an agent can only hear about new mail"));
        }
    }
    Ok(topics)
}

/// Send events until the client is gone.
async fn forward<D: Dispatcher>(
    dispatcher: Arc<D>,
    session: Arc<Session>,
    mut events: broadcast::Receiver<HubEvent>,
    topics: Vec<Topic>,
    frames: mpsc::Sender<Vec<u8>>,
) {
    loop {
        let (topic, data) = match events.recv().await {
            Ok((topic, data))
                if topics.contains(&topic) && dispatcher.may_hear(&session, topic, &data).await =>
            {
                (topic, data)
            }
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => (Topic::Lagged, Arc::default()),
            Err(broadcast::error::RecvError::Closed) => return,
        };
        match encode(&serde_json::json!({"topic": topic, "data": *data})) {
            Ok(frame) => {
                if frames.send(frame).await.is_err() {
                    return;
                }
            }
            Err(error) => tracing::error!(%error, ?topic, "could not send an event"),
        }
    }
}

fn answer(id: u64, result: Result<Value, RpcError>) -> Vec<u8> {
    let (data, error) = match result {
        Ok(data) => (data, None),
        Err(error) => (Value::Null, Some(error)),
    };
    encode(&Response { id, data, error }).unwrap_or_else(|error| {
        let error = RpcError::new(
            ErrorCode::TooLarge,
            format!("the answer is too large, ask for less: {error}"),
        );
        encode(&Response {
            id,
            data: Value::Null,
            error: Some(error),
        })
        .expect("BUG: an error message fits into a frame")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::protocol::{ServerFrame, MAX_FRAME_BYTES};
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::Notify;

    /// Answers "wait" only after `release`.
    #[derive(Default)]
    struct Echo {
        release: Notify,
    }

    #[async_trait::async_trait]
    impl Dispatcher for Echo {
        async fn dispatch(
            self: Arc<Self>,
            session: &Session,
            op: String,
            args: Value,
        ) -> Result<Value, RpcError> {
            match op.as_str() {
                "open" => {
                    session.set(Caller::Owner).unwrap();
                    Ok(json!("welcome"))
                }
                "wait" => {
                    self.release.notified().await;
                    Ok(args)
                }
                "big" => Ok(json!("x".repeat(MAX_FRAME_BYTES))),
                "echo" => Ok(args),
                _ => Err(RpcError::bad_args("unknown")),
            }
        }

        async fn may_hear(&self, session: &Session, _topic: Topic, _data: &Value) -> bool {
            session.get().is_some()
        }
    }

    struct Lab {
        dir: tempfile::TempDir,
        hub: Hub,
        echo: Arc<Echo>,
        server: Server,
    }

    impl Lab {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let hub = Hub::new();
            let path = dir.path().join("run/postblox.sock");
            let echo = Arc::new(Echo::default());
            let server = listen(&path, echo.clone(), hub.clone()).await.unwrap();
            Self {
                dir,
                hub,
                echo,
                server,
            }
        }

        async fn connect(&self) -> Wire {
            let path = self.dir.path().join("run/postblox.sock");
            Wire(UnixStream::connect(path).await.unwrap())
        }
    }

    struct Wire(UnixStream);

    impl Wire {
        async fn send(&mut self, id: u64, op: &str, args: Value) {
            let request = Request {
                id,
                op: op.into(),
                args,
            };
            self.0.write_all(&encode(&request).unwrap()).await.unwrap();
        }

        async fn read(&mut self) -> ServerFrame {
            let mut buffer = Vec::new();
            let read = read_frame(&mut self.0, &mut buffer);
            let read = tokio::time::timeout(Duration::from_secs(5), read).await;
            read.expect("an answer in time").unwrap()
        }

        async fn ask(&mut self, op: &str, args: Value) -> Result<Value, RpcError> {
            self.send(1, op, args).await;
            match self.read().await {
                ServerFrame::Response(response) => response.error.map_or(Ok(response.data), Err),
                ServerFrame::Event(event) => panic!("unexpected {event:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_slow_request_does_not_hold_up_the_next_one() {
        let lab = Lab::new().await;
        let mut wire = lab.connect().await;
        wire.send(1, "wait", json!("slow")).await;
        wire.send(2, "echo", json!("fast")).await;
        let mut answer_id = async || match wire.read().await {
            ServerFrame::Response(response) => response.id,
            ServerFrame::Event(event) => panic!("unexpected {event:?}"),
        };
        assert_eq!(answer_id().await, 2);
        lab.echo.release.notify_one();
        assert_eq!(answer_id().await, 1);
    }

    #[tokio::test]
    async fn test_answer_over_the_limit_is_an_error_and_keeps_the_connection() {
        let lab = Lab::new().await;
        let mut wire = lab.connect().await;
        let error = wire.ask("big", Value::Null).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::TooLarge);
        assert_eq!(wire.ask("echo", json!(1)).await.unwrap(), json!(1));
    }

    #[tokio::test]
    async fn test_events_need_permission_and_come_for_chosen_topics() {
        let lab = Lab::new().await;
        let mut wire = lab.connect().await;
        let topics = json!({"topics": ["mail.new"]});
        let error = wire.ask("subscribe", topics.clone()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        wire.ask("open", Value::Null).await.unwrap();
        wire.ask("subscribe", topics).await.unwrap();
        lab.hub.publish(Topic::SyncState, json!(1));
        lab.hub.publish(Topic::MailNew, json!(2));
        let ServerFrame::Event(event) = wire.read().await else {
            panic!("expected an event");
        };
        assert_eq!((event.topic, event.data), (Topic::MailNew, json!(2)));
    }

    #[tokio::test]
    async fn test_listen_refuses_a_socket_that_answers_and_replaces_a_dead_one() {
        let lab = Lab::new().await;
        let path = lab.dir.path().join("run/postblox.sock");
        let second = listen(&path, Arc::new(Echo::default()), Hub::new()).await;
        assert!(matches!(second, Err(ServerError::AlreadyRunning(_))));
        assert_eq!(
            lab.connect().await.ask("echo", json!(1)).await.unwrap(),
            json!(1)
        );

        lab.server.shutdown().await;
        assert!(!path.exists());
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let third = listen(&path, Arc::new(Echo::default()), Hub::new())
            .await
            .unwrap();
        third.shutdown().await;
    }

    #[tokio::test]
    async fn test_shutdown_closes_open_connections() {
        let lab = Lab::new().await;
        let mut wire = lab.connect().await;
        wire.send(1, "wait", Value::Null).await;
        lab.server.shutdown().await;
        let mut buffer = Vec::new();
        let end = read_frame::<ServerFrame>(&mut wire.0, &mut buffer).await;
        assert!(end.unwrap_err().is_closed());
    }
}
