//! Wire envelope types for the `/proxy` endpoint.
//!
//! Reference: `renode/src/Renode/WebSockets/WebSocketAPI.cs`
//! (`APIRequest` / `APIResponse` / `APIEvent`) and
//! `renode/ws-api/ts/src/schema.ts`.
//!
//! ```json
//! // request (client -> server)
//! { "action": "<name>", "payload": { "...": "..." }, "version": "1.11.0", "id": 1 }
//! // response (server -> client)
//! { "version": "1.11.0", "status": "success", "id": 1, "data": {} }
//! // event (server -> client, no `id`)
//! { "version": "1.11.0", "event": "<name>", "data": {} }
//! ```

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Outgoing request envelope.
#[derive(Debug, Clone, Serialize)]
pub struct Request {
    /// Handler name, e.g. `"exec-monitor"`.
    pub action: String,
    /// Handler arguments; keys map 1:1 to C# method params by name.
    pub payload: Value,
    /// Always [`crate::PROTOCOL_VERSION`].
    pub version: String,
    /// Incrementing id used to match responses.
    pub id: u64,
}

/// Successful or failed response envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct Response {
    /// Server protocol version.
    pub version: String,
    /// `"success"` or `"failure"`.
    pub status: String,
    /// Matches [`Request::id`].
    pub id: u64,
    /// Payload on success. Absent on failure.
    #[serde(default)]
    pub data: Option<Value>,
    /// Error message on failure. Absent on success.
    #[serde(default)]
    pub error: Option<String>,
}

impl Response {
    /// Returns `true` when `status == "success"`.
    pub fn is_success(&self) -> bool {
        self.status == "success"
    }

    /// Error text for failure responses, with a fallback.
    pub fn error_message(&self) -> String {
        self.error.clone().unwrap_or_else(|| "Unknown error".into())
    }
}

/// Push notification envelope (no `id`).
#[derive(Debug, Clone, Deserialize)]
pub struct EventMessage {
    /// Server protocol version.
    pub version: String,
    /// Event name, e.g. `"uart-opened"`.
    pub event: String,
    /// Event payload; `{}` when the server sends nothing.
    #[serde(default = "empty_object")]
    pub data: Value,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

/// A decoded inbound packet: either a [`Response`] (has numeric `id`) or an
/// [`EventMessage`] (has string `event`).
///
/// Mirrors `RenodeProxySession.onData`, which branches on the presence of
/// `id` vs `event` instead of using a tagged enum.
#[derive(Debug, Clone)]
pub enum Incoming {
    /// Response to a previous [`Request`].
    Response(Response),
    /// Unsolicited event.
    Event(EventMessage),
}

/// Splits a raw text frame into a [`Response`] or [`EventMessage`].
///
/// # Errors
///
/// Returns [`crate::Error::Malformed`] when the text is not JSON or contains
/// neither a numeric `id` nor a string `event` key.
pub fn decode_incoming(text: &str) -> crate::Result<Incoming> {
    let value: Value = serde_json::from_str(text)?;
    if value.get("id").is_some_and(|id| id.is_number()) {
        let response: Response = serde_json::from_value(value)?;
        return Ok(Incoming::Response(response));
    }
    if value.get("event").is_some_and(|event| event.is_string()) {
        let event: EventMessage = serde_json::from_value(value)?;
        return Ok(Incoming::Event(event));
    }
    Err(crate::Error::Malformed(text.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_success_response() {
        let incoming = decode_incoming(
            r#"{"version":"1.11.0","status":"success","id":1,"data":["(monitor) "]}"#,
        )
        .unwrap();
        match incoming {
            Incoming::Response(response) => {
                assert!(response.is_success());
                assert_eq!(response.id, 1);
            }
            Incoming::Event(_) => panic!("expected response"),
        }
    }

    #[test]
    fn decodes_failure_response() {
        let incoming =
            decode_incoming(r#"{"version":"1.11.0","status":"failure","id":2,"error":"boom"}"#)
                .unwrap();
        match incoming {
            Incoming::Response(response) => {
                assert!(!response.is_success());
                assert_eq!(response.error_message(), "boom");
            }
            Incoming::Event(_) => panic!("expected response"),
        }
    }

    #[test]
    fn decodes_event() {
        let incoming = decode_incoming(
            r#"{"version":"1.11.0","event":"uart-opened","data":{"name":"uart0","machineName":"m"}}"#,
        )
        .unwrap();
        match incoming {
            Incoming::Event(event) => assert_eq!(event.event, "uart-opened"),
            Incoming::Response(_) => panic!("expected event"),
        }
    }

    #[test]
    fn rejects_malformed_packet() {
        assert!(decode_incoming(r#"{"version":"1.11.0"}"#).is_err());
        assert!(decode_incoming("not json").is_err());
    }
}
