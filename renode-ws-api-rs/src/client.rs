//! [`WsApiClient`]: Rust port of `RenodeProxySession`.
//!
//! Covers the `/proxy` session surface needed by the Monitor and Renode Logs
//! panels: connecting, `exec-monitor`, and `term-resize`. Other actions can
//! go through [`WsApiClient::request`] until typed wrappers are added.

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::error::{Error, Result};
use crate::protocol::{EventMessage, Incoming, Request, Response, decode_incoming};
use crate::version::{CLIENT_VERSION, is_server_compatible};

/// Default request timeout, mirroring `RenodeProxySession` (60 s).
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Timeout used for `exec-monitor`, mirroring the TS client (10 s).
pub const EXEC_MONITOR_TIMEOUT_MS: u64 = 10_000;

/// Connected `/proxy` session.
///
/// Cheap to clone: all clones share the same socket and pending-request map.
#[derive(Debug, Clone)]
pub struct WsApiClient {
    /// Base WS URL without trailing slash, e.g. `ws://localhost:21234`.
    base_url: String,
    write_tx: mpsc::UnboundedSender<Message>,
    pending: Arc<tokio::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Response>>>>>,
    next_id: Arc<AtomicU64>,
    events: broadcast::Sender<EventMessage>,
    connected: Arc<AtomicBool>,
}

impl WsApiClient {
    /// Connects to `ws://<host>:<port>/proxy/<workspace>`.
    ///
    /// `base_url` is the server root (e.g. `ws://localhost:21234`);
    /// `workspace` becomes the server-side working directory. Pass `""` to
    /// match the official UI (`mount.ts:registerWSProxy`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Transport`] when the handshake fails or
    /// [`Error::InvalidUrl`] when the joined URL is malformed.
    pub async fn connect(base_url: &str, workspace: &str) -> Result<Self> {
        let base_url = base_url.trim_end_matches('/').to_owned();
        let url = format!("{base_url}/proxy/{workspace}");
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

        let (write_tx, write_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(256);
        let pending: Arc<tokio::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Response>>>>> =
            Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let connected = Arc::new(AtomicBool::new(true));

        let (sink, stream) = stream.split();
        spawn_write_loop(sink, write_rx);
        spawn_read_loop(
            stream,
            write_tx.clone(),
            pending.clone(),
            event_tx.clone(),
            connected.clone(),
        );

        Ok(Self {
            base_url,
            write_tx,
            pending,
            next_id: Arc::new(AtomicU64::new(1)),
            events: event_tx,
            connected,
        })
    }

    /// Returns `true` while the underlying socket is open.
    ///
    /// Mirrors `RenodeProxySession.socketReady`.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst) && !self.write_tx.is_closed()
    }

    /// Server root this client was built from, e.g. `ws://localhost:21234`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Subscribes to unsolicited `{ event, data }` messages.
    ///
    /// Each receiver gets every event; slow receivers lag (bounded buffer of
    /// 256, oldest messages are dropped for that receiver).
    pub fn subscribe_events(&self) -> broadcast::Receiver<EventMessage> {
        self.events.subscribe()
    }

    /// Sends a raw `action` and returns the decoded `data` field.
    ///
    /// This is the typed-wrapper escape hatch: `exec_monitor` and
    /// `resize_terminal` delegate to it.
    ///
    /// # Errors
    ///
    /// - [`Error::NotConnected`] when the socket is closed.
    /// - [`Error::Timeout`] when no response arrives in `timeout_ms`.
    /// - [`Error::ServerFailure`] when `status != "success"`.
    /// - [`Error::IncompatibleVersion`] when the server version fails the
    ///   semver rule.
    pub async fn request(&self, action: &str, payload: Value, timeout_ms: u64) -> Result<Value> {
        if !self.is_connected() {
            return Err(Error::NotConnected);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let request = Request {
            action: action.to_owned(),
            payload,
            version: CLIENT_VERSION.to_owned(),
            id,
        };
        let text = serde_json::to_string(&request)?;

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        self.write_tx
            .send(Message::Text(text.into()))
            .map_err(|_| Error::ChannelClosed)?;

        let response = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async {
            rx.await.map_err(|_| Error::Closed)
        })
        .await
        .map_err(|_| Error::Timeout {
            action: action.to_owned(),
            timeout_ms,
        })???;

        if !response.is_success() {
            return Err(Error::ServerFailure {
                action: action.to_owned(),
                message: response.error_message(),
            });
        }
        if !is_server_compatible(&response.version) {
            return Err(Error::IncompatibleVersion {
                server: response.version.clone(),
                client: CLIENT_VERSION.to_owned(),
            });
        }
        Ok(response.data.unwrap_or(Value::Null))
    }

    /// Runs monitor commands and returns one output line per command.
    ///
    /// Mirrors `RenodeProxySession.execMonitor` (`action: "exec-monitor"`,
    /// 10 s timeout).
    pub async fn exec_monitor(&self, commands: &[String]) -> Result<Vec<String>> {
        let data = self
            .request(
                "exec-monitor",
                json!({ "commands": commands }),
                EXEC_MONITOR_TIMEOUT_MS,
            )
            .await?;
        serde_json::from_value(data).map_err(Error::Json)
    }

    /// Lists emulation machines.
    ///
    /// Mirrors `RenodeProxySession.getMachines` (`exec-renode` with
    /// `command: "machines"`).
    pub async fn get_machines(&self) -> Result<Vec<String>> {
        let data = self
            .request(
                "exec-renode",
                json!({ "command": "machines" }),
                DEFAULT_TIMEOUT_MS,
            )
            .await?;
        serde_json::from_value(data).map_err(Error::Json)
    }

    /// Lists UARTs of a machine.
    ///
    /// Mirrors `RenodeProxySession.getUarts` (`exec-renode` with
    /// `command: "uarts"`).
    pub async fn get_uarts(&self, machine: &str) -> Result<Vec<String>> {
        let data = self
            .request(
                "exec-renode",
                json!({ "command": "uarts", "args": { "machine": machine } }),
                DEFAULT_TIMEOUT_MS,
            )
            .await?;
        serde_json::from_value(data).map_err(Error::Json)
    }

    /// Notifies the server of a terminal size change.
    ///
    /// Mirrors `RenodeProxySession.resizeTerminal`
    /// (`action: "term-resize"`, expects `"ok"`).
    pub async fn resize_terminal(&self, endpoint: &str, width: u32, height: u32) -> Result<()> {
        let data = self
            .request(
                "term-resize",
                json!({ "endpoint": endpoint, "width": width, "height": height }),
                DEFAULT_TIMEOUT_MS,
            )
            .await?;
        if data == Value::String("ok".to_owned()) {
            Ok(())
        } else {
            Err(Error::ServerFailure {
                action: "term-resize".to_owned(),
                message: format!("expected \"ok\", got {data}"),
            })
        }
    }

    /// Closes the session and fails all in-flight requests with [`Error::Closed`].
    pub fn close(&self) {
        let _ = self.write_tx.send(Message::Close(None));
    }
}

fn spawn_write_loop(
    mut sink: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    mut write_rx: mpsc::UnboundedReceiver<Message>,
) {
    tokio::spawn(async move {
        while let Some(message) = write_rx.recv().await {
            let is_close = message.is_close();
            if sink.send(message).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
        let _ = sink.close().await;
    });
}

fn spawn_read_loop(
    mut stream: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    write_tx: mpsc::UnboundedSender<Message>,
    pending: Arc<tokio::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Response>>>>>,
    events: broadcast::Sender<EventMessage>,
    connected: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        while let Some(next) = stream.next().await {
            let text = match next {
                Ok(Message::Text(text)) => text.to_string(),
                Ok(Message::Binary(bytes)) => {
                    // `/proxy` speaks text frames; be lenient like the TS
                    // client (which also accepts Blob/ArrayBuffer).
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => continue,
                Err(_) => break,
            };
            let incoming = match decode_incoming(&text) {
                Ok(incoming) => incoming,
                Err(_) => continue,
            };
            match incoming {
                Incoming::Response(response) => {
                    let sender = pending.lock().await.remove(&response.id);
                    if let Some(sender) = sender {
                        let _ = sender.send(Ok(response));
                    }
                }
                Incoming::Event(event) => {
                    let _ = events.send(event);
                }
            }
        }
        connected.store(false, Ordering::SeqCst);
        // Fail every in-flight request, mirroring `onClose` in TS.
        let mut pending = pending.lock().await;
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(Error::Closed));
        }
        let _ = write_tx.send(Message::Close(None));
    });
}
