//! Keeps the local copy equal to the mail server.
//!
//! One [`account`] task per account owns the only connection to the server.
//! It downloads mail, waits for changes, and executes the commands that
//! change mail ([`Command`]), one after the other. The local copy changes
//! only after the server accepted the change, so the two can not disagree
//! about where a message is.

mod account;
mod error;
mod folder;
mod manager;

pub use account::{Command, CredentialSource, SyncConfig};
pub use error::SyncError;
pub use folder::FolderReport;
pub use manager::SyncManager;

#[cfg(test)]
mod tests;
