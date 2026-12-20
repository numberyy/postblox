//! Mail without a network or a database: parse, clean, reply, build.
//!
//! - [`parser`] — the bytes of a message in, [`ParsedEmail`] out.
//! - [`html`] — the text that a reader of HTML mail sees.
//! - [`imposter`] — finds senders that look like somebody else.
//! - [`links`] — the links of a message, with their addresses.
//! - [`text`] — removes characters that a reader can not see.
//! - [`reply`] — starts a reply or a forward.
//! - [`reply_extract`] — the new text of a reply, without quotes.
//! - [`unsubscribe`] — how to leave a mailing list.
//! - [`builder`] — the bytes of an outgoing message.

#![deny(clippy::correctness)]
#![warn(clippy::suspicious, clippy::style, clippy::complexity, clippy::perf)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![warn(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod builder;
pub mod html;
pub mod imposter;
pub mod links;
pub mod parser;
pub mod reply;
pub mod reply_extract;
pub mod text;
pub mod unsubscribe;

pub use parser::{parse_addresses, Disposition, ParsedAttachment, ParsedEmail};
pub use reply::{prefill, Original, Prefill, ReplyKind};
