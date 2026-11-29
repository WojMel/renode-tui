//! Error type for the ws-api client.
//!
//! Mirrors the failure modes of `RenodeProxySession`: connection failures,
//! request timeouts, server-reported `failure` statuses, version mismatches,
//! and malformed payloads.

use thiserror::Error;

/// Errors returned by [`crate::WsApiClient`] and [`crate::streaming`].
#[derive(Debug, Error)]
pub enum Error {
    /// The client is not connected (socket closed or never connected).
    #[error("not connected")]
    NotConnected,

    /// The underlying WebSocket transport failed.
    #[error("websocket error: {0}")]
    Transport(Box<tokio_tungstenite::tungstenite::Error>),

    /// A WebSocket operation failed because the channel peer went away.
    #[error("internal channel closed")]
    ChannelClosed,

    /// Serializing a request or deserializing a response failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// The server answered with `"status": "failure"`.
    #[error("server reported failure for action '{action}': {message}")]
    ServerFailure {
        /// The `action` of the request that failed.
        action: String,
        /// The server-provided `error` field (or a fallback).
        message: String,
    },

    /// The server version failed the [`crate::is_server_compatible`] check.
    #[error("incompatible server version '{server}' (client speaks '{client}')")]
    IncompatibleVersion {
        /// Version string sent by the server.
        server: String,
        /// Version string sent by this client.
        client: String,
    },

    /// No response arrived within the request timeout.
    #[error("request '{action}' timed out after {timeout_ms}ms")]
    Timeout {
        /// The `action` of the timed-out request.
        action: String,
        /// Timeout that was applied, in milliseconds.
        timeout_ms: u64,
    },

    /// The socket closed while requests were still in flight.
    #[error("connection closed")]
    Closed,

    /// A message arrived that is neither a response (`id`) nor an event (`event`).
    #[error("malformed packet: {0}")]
    Malformed(String),

    /// URL construction failed.
    #[error("invalid url '{url}': {reason}")]
    InvalidUrl {
        /// The URL that failed to parse or connect.
        url: String,
        /// Underlying reason.
        reason: String,
    },
}

/// Convenience alias used across the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl From<tokio_tungstenite::tungstenite::Error> for Error {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Transport(Box::new(err))
    }
}
