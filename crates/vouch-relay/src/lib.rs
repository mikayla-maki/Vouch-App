//! The Vouch relay: a mailbox server that stores blobs it cannot read.
//!
//! - [`store`] holds the SQLite rows.
//! - [`relay`] holds the rules, as a function from messages to messages.
//! - [`server`] holds the WebSockets.

pub mod relay;
pub mod server;
pub mod store;
