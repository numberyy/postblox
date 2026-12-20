//! Email for you and your coding agents.
//!
//! One background process, the [`daemon`], has the accounts, the passwords, the
//! SQLite database and the connections to the mail servers. The mail program
//! ([`tui`]), the command line and the [`mcp`] server are its clients. They send
//! requests ([`ops`]) over a Unix socket ([`ipc`]).
//!
//! A client opens its session as the person or as an agent
//! ([`Role`](ops::Role)). The daemon checks the rules for every request of an
//! agent, so each client has the same limits.
//!
//! The way of a message:
//!
//! 1. [`sync`] gets it over [`imap`] and gives it to [`mail`], which makes clean
//!    text of it.
//! 2. [`db`] stores it, and [`ipc::Hub`] tells the clients.
//! 3. A draft goes to [`smtp`] after the person sent it or approved it.
//!
//! This crate is the inside of the program `postblox`. It has no stable
//! interface.

#![deny(clippy::correctness)]
#![warn(clippy::suspicious, clippy::style, clippy::complexity, clippy::perf)]
#![warn(clippy::undocumented_unsafe_blocks)]
#![warn(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]
// The documentation is for people who work on postblox.
#![allow(rustdoc::private_intra_doc_links)]

pub mod attachments;
pub mod auth;
pub mod config;
pub mod daemon;
pub mod db;
pub mod guard;
pub mod imap;
pub mod ipc;
pub use postblox_mail as mail;
pub mod launch;
pub mod mcp;
pub mod models;
pub mod net;
pub mod oauth;
pub mod one_click;
pub mod ops;
pub mod paths;
pub mod picture;
pub mod providers;
pub mod secrets;
pub mod smtp;
pub mod sync;
pub mod tools;
pub mod tui;
