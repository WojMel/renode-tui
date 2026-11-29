//! `renode-ws-api-rs` — Rust port of Renode's `ws-api` TypeScript client.
//!
//! Mirrors `renode/ws-api/ts/src/index.ts` (`RenodeProxySession`) but scoped to
//! what the Monitor and Renode Logs panels need:
//!
//! - [`WsApiClient`]: connects to `ws://<host>:<port>/proxy/<workspace>`,
//!   sends `{ action, payload, version, id }` requests, matches them with
//!   `{ status, id, data }` responses, and fans out `{ event, data }`
//!   notifications.
//! - [`streaming`]: opens the raw text endpoints `ws://<host>:<port>/monitor`
//!   and `ws://<host>:<port>/logs`.
//!
//! The crate is developed inside the `renode-tui` workspace but is kept
//! dependency-light (no TUI deps) so it can later move to its own repository.

pub mod client;
pub mod error;
pub mod protocol;
pub mod streaming;
pub mod version;

pub use client::WsApiClient;
pub use error::{Error, Result};
pub use protocol::EventMessage;
pub use streaming::{RawSocket, open_logs, open_monitor, open_stream, uart_endpoint};
pub use version::{CLIENT_VERSION, PROTOCOL_VERSION, is_server_compatible};
