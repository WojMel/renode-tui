//! Raw streaming endpoints (`/monitor`, `/logs`).
//!
//! Unlike `/proxy`, these are plain WebSockets with no envelope: the server
//! pushes text (terminal bytes / log lines) and the client writes keystrokes.
//! Reference: `renode/src/UI/frontend/src/lib/utils.ts:typeToEndpoint` and
//! `store.svelte.ts` (`openSocket`, `binaryType = 'arraybuffer'`).

use futures_util::{SinkExt, StreamExt};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use crate::error::{Error, Result};

/// Well-known streaming endpoints served next to `/proxy`.
pub const MONITOR_ENDPOINT: &str = "/monitor";
/// Renode log stream.
pub const LOGS_ENDPOINT: &str = "/logs";

/// Percent-encoding for single URL path segments, matching JavaScript's
/// `encodeURIComponent` (which the official UI applies to machine and
/// peripheral names): everything except `A-Z a-z 0-9 - _ . ! ~ * ' ( )`
/// is `%XX`-escaped.
const SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// Builds a `/uart/{machine}/{peripheral}` endpoint with both segments
/// percent-encoded like the official UI does (`utils.ts:typeToEndpoint`).
pub fn uart_endpoint(machine: &str, peripheral: &str) -> String {
    format!(
        "/uart/{}/{}",
        utf8_percent_encode(machine, SEGMENT_ENCODE_SET),
        utf8_percent_encode(peripheral, SEGMENT_ENCODE_SET)
    )
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A raw text WebSocket such as `/monitor` or `/logs`.
///
/// Thin wrapper around the tungstenite stream that tolerates binary frames
/// by decoding them as UTF-8 (lossy), matching the TS client which accepts
/// both string and `ArrayBuffer` payloads.
#[derive(Debug)]
pub struct RawSocket {
    stream: WsStream,
    /// Server root this socket was opened from, e.g. `ws://localhost:21234`.
    pub base_url: String,
    /// Endpoint path, e.g. `/monitor`.
    pub endpoint: String,
}

impl RawSocket {
    /// Sends a line/keystrokes to the remote end (used by the monitor input).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Transport`] when the write fails.
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.stream
            .send(Message::Text(text.to_owned().into()))
            .await
            .map_err(Error::from)
    }

    /// Receives the next text message, or `None` when the socket closed.
    ///
    /// Binary frames are decoded lossy as UTF-8. Ping/pong frames are
    /// skipped. Close frames terminate the stream (`None`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Transport`] on protocol errors.
    pub async fn next_text(&mut self) -> Result<Option<String>> {
        loop {
            match self.stream.next().await {
                None => return Ok(None),
                Some(Ok(Message::Text(text))) => return Ok(Some(text.to_string())),
                Some(Ok(Message::Binary(bytes))) => {
                    return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
                Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Ok(_)) => continue,
                Some(Err(err)) => return Err(Error::from(err)),
            }
        }
    }

    /// Closes the socket.
    pub async fn close(mut self) -> Result<()> {
        self.stream
            .send(Message::Close(None))
            .await
            .map_err(Error::from)
    }
}

/// Opens `ws://<host>:<port><endpoint>` (e.g. `/monitor`, `/logs`).
///
/// `base_url` is the server root without trailing slash.
///
/// # Errors
///
/// Returns [`Error::Transport`] when the handshake fails or
/// [`Error::InvalidUrl`] when the joined URL is malformed.
pub async fn open_stream(base_url: &str, endpoint: &str) -> Result<RawSocket> {
    let base_url = base_url.trim_end_matches('/').to_owned();
    let url = format!("{base_url}{endpoint}");
    let (stream, _) = connect_async(&url).await.map_err(|err| {
        if url::Url::parse(&url).is_err() {
            Error::InvalidUrl {
                url: url.clone(),
                reason: err.to_string(),
            }
        } else {
            Error::from(err)
        }
    })?;
    Ok(RawSocket {
        stream,
        base_url,
        endpoint: endpoint.to_owned(),
    })
}

/// Opens the Renode monitor console stream (`/monitor`).
///
/// # Errors
///
/// See [`open_stream`].
pub async fn open_monitor(base_url: &str) -> Result<RawSocket> {
    open_stream(base_url, MONITOR_ENDPOINT).await
}

/// Opens the Renode logs stream (`/logs`).
///
/// # Errors
///
/// See [`open_stream`].
pub async fn open_logs(base_url: &str) -> Result<RawSocket> {
    open_stream(base_url, LOGS_ENDPOINT).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uart_endpoint_leaves_simple_names_untouched() {
        assert_eq!(uart_endpoint("machine-0", "uart0"), "/uart/machine-0/uart0");
    }

    #[test]
    fn uart_endpoint_escapes_like_encode_uri_component() {
        // Spaces, slashes and other reserved characters are escaped;
        // encodeURIComponent survivors (-_.!~*'()) are left alone.
        assert_eq!(
            uart_endpoint("my machine", "uart 0/1"),
            "/uart/my%20machine/uart%200%2F1"
        );
        assert_eq!(uart_endpoint("m-0", "a-_.!~*'()b"), "/uart/m-0/a-_.!~*'()b");
    }
}
