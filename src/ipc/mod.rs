//! The socket between the daemon and its clients.
//!
//! No mail logic lives here. [`server`] hands each request to a
//! [`Dispatcher`], and [`hub`] carries events the other way.

pub mod client;
pub mod hub;
pub mod protocol;
pub mod server;

pub use client::{Client, ClientError};
pub use hub::{Hub, Topic};
pub use protocol::{ErrorCode, Event, RpcError};
pub use server::{listen, Caller, Dispatcher, Server, ServerError, Session};
