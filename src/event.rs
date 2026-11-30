use color_eyre::eyre::OptionExt;
use crossterm::event::Event as CrosstermEvent;
use futures::{FutureExt, StreamExt};
use renode_ws_api_rs::EventMessage;
use std::time::Duration;
use tokio::sync::mpsc;

/// The frequency at which tick events are emitted.
const TICK_FPS: f64 = 30.0;

/// Representation of all possible events.
#[derive(Clone, Debug)]
pub enum Event {
    /// An event that is emitted on a regular schedule.
    ///
    /// Use this event to run any code which has to run outside of being a direct response to a user
    /// event. e.g. polling exernal systems, updating animations, or rendering the UI based on a
    /// fixed frame rate.
    Tick,
    /// Crossterm events.
    ///
    /// These events are emitted by the terminal.
    Crossterm(CrosstermEvent),
    /// Application events.
    ///
    /// Use this event to emit custom events that are specific to your application.
    App(AppEvent),
}

use crate::app::PaneKind;

/// Application events.
#[derive(Clone, Debug)]
pub enum AppEvent {
    /// Quit the application.
    Quit,
    /// One chunk of raw output from a shared terminal backend.
    TermData {
        /// Backend the output belongs to.
        backend: PaneKind,
        /// Raw bytes as text (terminal escape sequences included).
        chunk: String,
    },
    /// The proxy session is ready; backend streams open next.
    Connected {
        /// Connect generation; stale attempts are ignored.
        generation: u64,
        /// Live `/proxy` session.
        client: renode_ws_api_rs::WsApiClient,
    },
    /// Options for the open picker (machines, UARTs, …).
    PickerItems(Vec<String>),
    /// A lazily opened backend stream is ready.
    BackendReady {
        /// Backend the stream belongs to.
        kind: PaneKind,
        /// Sends keystrokes to the backend's pump task.
        tx: mpsc::UnboundedSender<String>,
    },
    /// A backend stream dropped (server closed it, e.g. `clear` disposes
    /// UART connections). The backend keeps its history; a reconnect is
    /// scheduled with backoff instead of dropping to the error screen.
    BackendDown {
        /// Backend that lost its stream.
        kind: PaneKind,
    },
    /// A server-sent event (`uart-opened`, …) from the `/proxy` bus.
    BusEvent(EventMessage),
    /// Connecting failed; carries a human-readable message.
    ConnectionFailed(String),
    /// An established stream closed; carries a human-readable message.
    Disconnected(String),
}

/// Terminal event handler.
#[derive(Debug)]
pub struct EventHandler {
    /// Event sender channel.
    sender: mpsc::UnboundedSender<Event>,
    /// Event receiver channel.
    receiver: mpsc::UnboundedReceiver<Event>,
}

impl EventHandler {
    /// Constructs a new instance of [`EventHandler`] and spawns a new thread to handle events.
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let actor = EventTask::new(sender.clone());
        tokio::spawn(async { actor.run().await });
        Self { sender, receiver }
    }

    /// Receives an event from the sender.
    ///
    /// This function blocks until an event is received.
    ///
    /// # Errors
    ///
    /// This function returns an error if the sender channel is disconnected. This can happen if an
    /// error occurs in the event thread. In practice, this should not happen unless there is a
    /// problem with the underlying terminal.
    pub async fn next(&mut self) -> color_eyre::Result<Event> {
        self.receiver
            .recv()
            .await
            .ok_or_eyre("Failed to receive event")
    }

    /// Receives an event without blocking, or `None` if the queue is empty.
    ///
    /// Used to drain bursts (e.g. a flood of terminal output) so they render
    /// in a single frame instead of one frame per chunk.
    pub fn try_next(&mut self) -> Option<Event> {
        self.receiver.try_recv().ok()
    }

    /// Queue an app event to be sent to the event receiver.
    ///
    /// This is useful for sending events to the event handler which will be processed by the next
    /// iteration of the application's event loop.
    pub fn send(&mut self, app_event: AppEvent) {
        // Ignore the result as the reciever cannot be dropped while this struct still has a
        // reference to it
        let _ = self.sender.send(Event::App(app_event));
    }

    /// Clones the event sender for background tasks.
    ///
    /// WS reader tasks use this to push [`AppEvent`]s into the main loop.
    pub fn sender(&self) -> mpsc::UnboundedSender<Event> {
        self.sender.clone()
    }
}

impl Default for EventHandler {
    fn default() -> Self {
        Self::new()
    }
}

/// A thread that handles reading crossterm events and emitting tick events on a regular schedule.
struct EventTask {
    /// Event sender channel.
    sender: mpsc::UnboundedSender<Event>,
}

impl EventTask {
    /// Constructs a new instance of [`EventThread`].
    fn new(sender: mpsc::UnboundedSender<Event>) -> Self {
        Self { sender }
    }

    /// Runs the event thread.
    ///
    /// This function emits tick events at a fixed rate and polls for crossterm events in between.
    async fn run(self) -> color_eyre::Result<()> {
        let tick_rate = Duration::from_secs_f64(1.0 / TICK_FPS);
        let mut reader = crossterm::event::EventStream::new();
        let mut tick = tokio::time::interval(tick_rate);
        loop {
            let tick_delay = tick.tick();
            let crossterm_event = reader.next().fuse();
            tokio::select! {
              _ = self.sender.closed() => {
                break;
              }
              _ = tick_delay => {
                self.send(Event::Tick);
              }
              Some(Ok(evt)) = crossterm_event => {
                self.send(Event::Crossterm(evt));
              }
            };
        }
        Ok(())
    }

    /// Sends an event to the receiver.
    fn send(&self, event: Event) {
        // Ignores the result because shutting down the app drops the receiver, which causes the send
        // operation to fail. This is expected behavior and should not panic.
        let _ = self.sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn try_next_drains_queued_events_without_blocking() {
        let mut handler = EventHandler::new();
        assert!(handler.try_next().is_none());
        handler.send(AppEvent::Quit);
        handler.send(AppEvent::Quit);
        assert!(handler.try_next().is_some());
        assert!(handler.try_next().is_some());
        assert!(handler.try_next().is_none());
    }
}
