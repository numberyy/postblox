//! The messages on the socket.
//!
//! A frame is a length (`u32`, big endian) and that many bytes of JSON. A
//! client sends [`Request`] frames. The daemon answers each with a
//! [`Response`], in any order, and sends [`Event`] frames in between.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::hub::Topic;

/// Largest frame. A bigger answer becomes [`ErrorCode::TooLarge`].
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// A request of a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Number that the answer repeats.
    pub id: u64,
    /// Name of the operation.
    pub op: String,
    /// Arguments of the operation.
    #[serde(default)]
    pub args: Value,
}

/// The answer to one request: `error`, or else `data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Number of the request.
    pub id: u64,
    /// Result of the operation.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
    /// Why the operation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// Something that happened in the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// What happened.
    pub topic: Topic,
    /// Details.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

/// A frame from the daemon.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub(super) enum ServerFrame {
    Event(Event),
    Response(Response),
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{message}")]
pub struct RpcError {
    /// The kind of failure, for programs.
    pub code: ErrorCode,
    /// What happened and what to do, for people.
    pub message: String,
}

/// Kinds of failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The request is wrong.
    BadArgs,
    /// The thing does not exist.
    NotFound,
    /// The caller may not do this.
    Denied,
    /// The mail server does not accept the password or the sign-in.
    AuthFailed,
    /// The mail server can not be reached now.
    Offline,
    /// The mail server said no.
    Refused,
    /// The thing changed in the meantime.
    Conflict,
    /// Nobody knows whether the message was sent.
    SendUnknown,
    /// The answer is too big for one frame.
    TooLarge,
    /// A fault in the daemon.
    #[serde(other)]
    Internal,
}

impl RpcError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The request has a wrong argument.
    pub fn bad_args(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadArgs, message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub(crate) fn denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Denied, message)
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub(crate) fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(ErrorCode::Internal, error.to_string())
    }
}

/// Why a frame could not be read or written.
#[derive(Debug, Error)]
pub enum WireError {
    /// The socket failed or was closed.
    #[error("connection: {0}")]
    Io(#[from] std::io::Error),
    /// The frame is bigger than [`MAX_FRAME_BYTES`].
    #[error("frame of {0} bytes is too large")]
    TooLarge(usize),
    /// The frame is not the expected JSON.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

impl WireError {
    /// Whether the other side closed the connection.
    pub(super) fn is_closed(&self) -> bool {
        use std::io::ErrorKind::{ConnectionReset, UnexpectedEof};
        matches!(self, Self::Io(error) if matches!(error.kind(), UnexpectedEof | ConnectionReset))
    }
}

/// Render a frame with its length.
pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>, WireError> {
    let mut frame = vec![0; 4];
    serde_json::to_writer(&mut frame, value)?;
    let length = frame.len() - 4;
    if length > MAX_FRAME_BYTES {
        return Err(WireError::TooLarge(length));
    }
    frame[..4].copy_from_slice(&(length as u32).to_be_bytes());
    Ok(frame)
}

/// Read one frame. `buffer` is reused between calls.
pub(super) async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    buffer: &mut Vec<u8>,
) -> Result<T, WireError> {
    let length = reader.read_u32().await? as usize;
    if length > MAX_FRAME_BYTES {
        return Err(WireError::TooLarge(length));
    }
    buffer.resize(length, 0);
    reader.read_exact(buffer).await?;
    Ok(serde_json::from_slice(buffer)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_frames_round_trip_and_end_at_the_close() {
        let request = Request {
            id: 7,
            op: "x".into(),
            args: json!({"text": "Grüße"}),
        };
        let mut bytes = encode(&request).unwrap();
        bytes.extend(encode(&request).unwrap());
        let mut reader = bytes.as_slice();
        let mut buffer = Vec::new();
        for _ in 0..2 {
            let read: Request = read_frame(&mut reader, &mut buffer).await.unwrap();
            assert_eq!(read, request);
        }
        let end = read_frame::<Request>(&mut reader, &mut buffer).await;
        assert!(end.unwrap_err().is_closed());
    }

    #[tokio::test]
    async fn test_read_frame_refuses_a_huge_length_and_bad_json() {
        let mut buffer = Vec::new();
        let mut huge: &[u8] = &[0xff, 0xff, 0xff, 0xff];
        let error = read_frame::<Request>(&mut huge, &mut buffer).await;
        assert!(matches!(error, Err(WireError::TooLarge(_))));
        for mut bad in [&b"\0\0\0\0"[..], &b"\0\0\0\x02[]"[..]] {
            let error = read_frame::<Request>(&mut bad, &mut buffer).await;
            assert!(matches!(error, Err(WireError::Json(_))));
        }
    }

    #[test]
    fn test_encode_refuses_a_frame_over_the_limit() {
        let text = "x".repeat(MAX_FRAME_BYTES);
        assert!(matches!(encode(&text), Err(WireError::TooLarge(_))));
    }

    #[test]
    fn test_server_frames_are_told_apart() {
        let read = |json: Value| serde_json::from_value::<ServerFrame>(json).unwrap();
        let event = read(json!({"topic": "mail.new", "data": {}}));
        assert!(matches!(event, ServerFrame::Event(_)));
        let response = read(json!({"id": 1, "data": {"topic": "mail.new"}}));
        assert!(matches!(response, ServerFrame::Response(_)));
        assert!(matches!(read(json!({"id": 1})), ServerFrame::Response(_)));
    }

    #[test]
    fn test_unknown_error_code_of_a_newer_daemon_is_internal() {
        let error: RpcError =
            serde_json::from_value(json!({"code": "brand_new", "message": "m"})).unwrap();
        assert_eq!(error.code, ErrorCode::Internal);
    }
}
