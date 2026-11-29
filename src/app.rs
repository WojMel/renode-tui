use std::num::NonZeroU16;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use renode_ws_api_rs::{RawSocket, WsApiClient, open_logs, open_monitor};
use tokio::sync::mpsc;

use crate::event::{AppEvent, Event, EventHandler};

/// Default server root offered in the connection prompt.
const DEFAULT_URL: &str = "ws://localhost:21234";
/// Lines of scrollback kept per terminal.
const SCROLLBACK: usize = 2000;
/// Parser size before the first layout pass measures the panes.
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

/// Which pane receives keystrokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Monitor,
    Logs,
}

/// Top-level UI state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// URL prompt.
    Prompt,
    /// Connection attempt in flight.
    Connecting,
    /// Monitor + Logs panes.
    Main,
    /// Connection/stream failure with retry.
    Error,
}

/// Application.
pub struct App {
    /// Is the application running?
    pub running: bool,
    /// Current screen.
    pub screen: Screen,
    /// Event handler.
    pub events: EventHandler,
    /// URL being edited in the prompt.
    pub url_input: String,
    /// Cursor position in [`App::url_input`], in characters.
    pub cursor: usize,
    /// URL of the in-flight or last attempt.
    pub pending_url: String,
    /// Connect generation; stale background attempts are ignored.
    pub generation: u64,
    /// Last failure message, shown on [`Screen::Error`].
    pub error_message: String,
    /// Spinner frame for [`Screen::Connecting`].
    pub spinner: usize,
    /// Monitor terminal state, fed from the `/monitor` stream.
    pub monitor: vt100::Parser,
    /// Logs terminal state, fed from the `/logs` stream (read-only).
    pub logs: vt100::Parser,
    /// Last applied `/monitor` pane size (cols, rows).
    pub monitor_size: (u16, u16),
    /// Last applied `/logs` pane size (cols, rows).
    pub logs_size: (u16, u16),
    /// Focused pane.
    pub focus: Pane,
    /// Keyboard scrollback mode (entered with `Ctrl-B PgUp`): navigation
    /// keys scroll the focused pane instead of reaching the terminal.
    pub scroll_mode: bool,
    /// `Ctrl-B` prefix armed: the next key selects a tmux-style command.
    pub prefix_pending: bool,
    /// Scrollback offset for the Monitor pane (`0` follows live output).
    pub monitor_scrollback: usize,
    /// Scrollback offset for the Logs pane (`0` follows live output).
    pub logs_scrollback: usize,
    /// Sends keystrokes to the `/monitor` pump task.
    pub monitor_tx: Option<mpsc::UnboundedSender<String>>,
    /// Last rendered terminal area, used for mouse hit-testing.
    pub last_area: Rect,
    /// Live `/proxy` session (kept alive + used for terminal resizes).
    pub client: Option<WsApiClient>,
}

impl Default for App {
    fn default() -> Self {
        let url_input = DEFAULT_URL.to_owned();
        let cursor = url_input.chars().count();
        Self {
            running: true,
            screen: Screen::Prompt,
            url_input,
            cursor,
            pending_url: String::new(),
            generation: 0,
            error_message: String::new(),
            spinner: 0,
            monitor: vt100::Parser::new(nonzero(DEFAULT_ROWS), nonzero(DEFAULT_COLS), SCROLLBACK),
            logs: vt100::Parser::new(nonzero(DEFAULT_ROWS), nonzero(DEFAULT_COLS), SCROLLBACK),
            monitor_size: (DEFAULT_COLS, DEFAULT_ROWS),
            logs_size: (DEFAULT_COLS, DEFAULT_ROWS),
            focus: Pane::Monitor,
            scroll_mode: false,
            prefix_pending: false,
            monitor_scrollback: 0,
            logs_scrollback: 0,
            monitor_tx: None,
            last_area: Rect::default(),
            client: None,
            events: EventHandler::new(),
        }
    }
}

fn nonzero(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value.max(1)).expect("clamped to at least 1")
}

impl App {
    /// Constructs a new instance of [`App`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Run the application's main loop.
    pub async fn run(mut self, mut terminal: DefaultTerminal) -> color_eyre::Result<()> {
        while self.running {
            if let Ok(size) = terminal.size() {
                let area = Rect::new(0, 0, size.width, size.height);
                self.last_area = area;
                self.sync_terminal_sizes(area);
            }
            // Wait for at least one event, then drain everything already
            // queued so a burst of terminal output paints in one frame.
            let event = self.events.next().await?;
            self.handle_event(event);
            while self.running {
                match self.events.try_next() {
                    Some(event) => self.handle_event(event),
                    None => break,
                }
            }
            terminal.draw(|frame| frame.render_widget(&self, frame.area()))?;
        }
        Ok(())
    }

    /// Handles a single event from any source.
    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Tick => self.tick(),
            Event::Crossterm(event) => match event {
                crossterm::event::Event::Key(key_event)
                    if key_event.kind == crossterm::event::KeyEventKind::Press =>
                {
                    self.handle_key_events(key_event);
                }
                crossterm::event::Event::Mouse(mouse) => self.handle_mouse(mouse),
                _ => {}
            },
            Event::App(app_event) => self.handle_app_event(app_event),
        }
    }

    /// Handles the tick event of the terminal.
    pub fn tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
    }

    /// Handles the key events and updates the state of [`App`].
    pub fn handle_key_events(&mut self, key_event: KeyEvent) {
        // Ctrl-C quits from anywhere.
        if key_event.code == KeyCode::Char('c')
            && key_event.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.quit();
            return;
        }
        match self.screen {
            Screen::Prompt => self.handle_prompt_key(key_event),
            Screen::Connecting => {
                if key_event.code == KeyCode::Esc {
                    // Invalidate the in-flight attempt; its result is ignored.
                    self.generation = self.generation.wrapping_add(1);
                    self.screen = Screen::Prompt;
                }
            }
            Screen::Main => self.handle_main_key(key_event),
            Screen::Error => match key_event.code {
                KeyCode::Enter => self.start_connect(self.pending_url.clone()),
                KeyCode::Esc => self.screen = Screen::Prompt,
                _ => {}
            },
        }
    }

    /// Resizes both terminal parsers to their current pane areas and forwards
    /// the new sizes to Renode. No-op unless something changed.
    fn sync_terminal_sizes(&mut self, area: Rect) {
        if self.screen != Screen::Main {
            return;
        }
        let (monitor_area, logs_area) = crate::ui::pane_areas(area);
        // Clone first so the async task doesn't hold a borrow.
        let client = self.client.clone();
        Self::sync_pane(
            &mut self.monitor,
            &mut self.monitor_size,
            crate::ui::inner_size(monitor_area),
            "/monitor",
            client.clone(),
        );
        Self::sync_pane(
            &mut self.logs,
            &mut self.logs_size,
            crate::ui::inner_size(logs_area),
            "/logs",
            client,
        );
    }

    /// Applies `size` to one parser and notifies the server on change.
    fn sync_pane(
        parser: &mut vt100::Parser,
        applied: &mut (u16, u16),
        size: (u16, u16),
        endpoint: &str,
        client: Option<WsApiClient>,
    ) {
        if *applied == size {
            return;
        }
        *applied = size;
        parser.set_size(nonzero(size.1), nonzero(size.0));
        if let Some(client) = client {
            let endpoint = endpoint.to_owned();
            tokio::spawn(async move {
                let _ = client
                    .resize_terminal(&endpoint, u32::from(size.0), u32::from(size.1))
                    .await;
            });
        }
    }

    /// Handles events coming from the WS background tasks.
    fn handle_app_event(&mut self, app_event: AppEvent) {
        match app_event {
            AppEvent::Quit => self.quit(),
            AppEvent::MonitorData(chunk) => {
                feed(
                    &mut self.monitor,
                    &mut self.monitor_scrollback,
                    chunk.as_bytes(),
                );
            }
            AppEvent::LogsData(chunk) => {
                feed(&mut self.logs, &mut self.logs_scrollback, chunk.as_bytes());
            }
            AppEvent::Connected {
                generation,
                client,
                monitor_tx,
            } => {
                if generation != self.generation || self.screen != Screen::Connecting {
                    return;
                }
                self.client = Some(client);
                self.monitor_tx = Some(monitor_tx);
                self.prefix_pending = false;
                self.scroll_mode = false;
                self.screen = Screen::Main;
            }
            AppEvent::ConnectionFailed(message) | AppEvent::Disconnected(message) => {
                if matches!(self.screen, Screen::Connecting | Screen::Main) {
                    self.error_message = message;
                    self.monitor_tx = None;
                    self.prefix_pending = false;
                    self.scroll_mode = false;
                    self.screen = Screen::Error;
                }
            }
        }
    }

    /// Starts a connection attempt to `url` in a background task.
    fn start_connect(&mut self, url: String) {
        let url = url.trim().to_owned();
        self.pending_url = url.clone();
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.screen = Screen::Connecting;
        let sender = self.events.sender();
        tokio::spawn(async move {
            connect_task(sender, url, generation).await;
        });
    }

    /// Set running to false to quit the application.
    pub fn quit(&mut self) {
        self.running = false;
    }

    fn handle_prompt_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Enter => self.start_connect(self.url_input.clone()),
            KeyCode::Esc => self.events.send(AppEvent::Quit),
            KeyCode::Char(c)
                if !key_event.modifiers.contains(KeyModifiers::CONTROL)
                    && !key_event.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.insert_char(c)
            }
            KeyCode::Backspace => self.delete_char_before(),
            KeyCode::Delete => self.delete_char_at(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.url_input.chars().count());
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.url_input.chars().count(),
            _ => {}
        }
    }

    fn handle_main_key(&mut self, key_event: KeyEvent) {
        // tmux-style prefix: Ctrl-B arms pane commands so terminal panes
        // never lose keys (Tab included) to the app shell.
        if self.scroll_mode {
            self.handle_scroll_mode_key(key_event);
            return;
        }
        if self.prefix_pending {
            self.prefix_pending = false;
            self.handle_prefix_key(key_event);
            return;
        }
        if key_event.code == KeyCode::Char('b')
            && key_event.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.prefix_pending = true;
            return;
        }
        if self.focus != Pane::Monitor {
            self.handle_logs_scroll(key_event.code);
            return;
        }
        if let Some(sequence) = key_to_sequence(key_event)
            && let Some(tx) = &self.monitor_tx
        {
            // A failed send means the pump task is gone; its disconnect
            // event will move us to the error screen.
            if tx.send(sequence).is_ok() {
                // Typing returns to the live view.
                self.monitor_scrollback = 0;
                self.monitor.screen_mut().set_scrollback(0);
            }
        }
    }

    /// Handles the key after a `Ctrl-B` prefix (tmux-style pane commands).
    fn handle_prefix_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            // A second Ctrl-B passes a literal ^B through to the terminal.
            KeyCode::Char('b')
                if key_event.modifiers.contains(KeyModifiers::CONTROL)
                    && self.focus == Pane::Monitor
                    && let Some(tx) = &self.monitor_tx =>
            {
                let _ = tx.send("\x02".to_owned());
            }
            KeyCode::Left => self.focus = Pane::Monitor,
            KeyCode::Right => self.focus = Pane::Logs,
            KeyCode::Char('o') | KeyCode::Char(';') => {
                self.focus = match self.focus {
                    Pane::Monitor => Pane::Logs,
                    Pane::Logs => Pane::Monitor,
                };
            }
            KeyCode::Char('1') => self.focus = Pane::Monitor,
            KeyCode::Char('2') => self.focus = Pane::Logs,
            // tmux-style: enter keyboard scrollback mode for the focused pane.
            KeyCode::PageUp => {
                self.scroll_mode = true;
                self.scroll_focused(self.page_step());
            }
            // Esc or anything else just cancels the prefix.
            _ => {}
        }
    }

    /// Handles keys while keyboard scrollback mode is active.
    ///
    /// Navigation scrolls the focused pane; `q`/`Esc`/`Enter` snaps back to
    /// live output. `Ctrl-B` exits and immediately arms a new prefix.
    fn handle_scroll_mode_key(&mut self, key_event: KeyEvent) {
        if key_event.code == KeyCode::Char('b')
            && key_event.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.exit_scroll_mode();
            self.prefix_pending = true;
            return;
        }
        match key_event.code {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => {
                self.exit_scroll_mode();
            }
            KeyCode::Up => self.scroll_focused(1),
            KeyCode::Down => self.scroll_focused(-1),
            KeyCode::PageUp => self.scroll_focused(self.page_step()),
            KeyCode::PageDown => self.scroll_focused(-self.page_step()),
            KeyCode::Home => self.scroll_focused(i32::MAX),
            KeyCode::End => self.exit_scroll_mode(),
            _ => {}
        }
    }

    /// Leaves keyboard scrollback mode, snapping the focused pane to live.
    fn exit_scroll_mode(&mut self) {
        self.scroll_mode = false;
        let (parser, offset) = match self.focus {
            Pane::Monitor => (&mut self.monitor, &mut self.monitor_scrollback),
            Pane::Logs => (&mut self.logs, &mut self.logs_scrollback),
        };
        *offset = 0;
        parser.screen_mut().set_scrollback(0);
    }

    /// Scrolls the focused pane by `lines` (positive scrolls up).
    fn scroll_focused(&mut self, lines: i32) {
        let (parser, offset) = match self.focus {
            Pane::Monitor => (&mut self.monitor, &mut self.monitor_scrollback),
            Pane::Logs => (&mut self.logs, &mut self.logs_scrollback),
        };
        if lines >= 0 {
            *offset = offset.saturating_add(lines as usize);
        } else {
            *offset = offset.saturating_sub(lines.unsigned_abs() as usize);
        }
        clamp_scrollback(parser, offset);
    }

    /// One page of scrollback for the focused pane.
    fn page_step(&self) -> i32 {
        let rows = match self.focus {
            Pane::Monitor => self.monitor_size.1,
            Pane::Logs => self.logs_size.1,
        } as i32;
        rows.saturating_sub(1).max(1)
    }

    /// Handles mouse input: click focuses a pane, the wheel scrolls it.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.screen != Screen::Main {
            return;
        }
        let (monitor_area, logs_area) = crate::ui::pane_areas(self.last_area);
        let position = ratatui::layout::Position::new(mouse.column, mouse.row);
        let pane = if monitor_area.contains(position) {
            Some(Pane::Monitor)
        } else if logs_area.contains(position) {
            Some(Pane::Logs)
        } else {
            None
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(pane) = pane {
                    self.focus_pane(pane);
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(pane) = pane {
                    self.focus_pane(pane);
                    self.wheel_scroll(pane, true);
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(pane) = pane {
                    self.focus_pane(pane);
                    self.wheel_scroll(pane, false);
                }
            }
            _ => {}
        }
    }

    /// Focuses a pane; switching panes leaves keyboard scrollback mode.
    fn focus_pane(&mut self, pane: Pane) {
        if self.focus != pane {
            self.focus = pane;
            self.scroll_mode = false;
        }
    }

    /// Scrolls `pane` by a few lines without entering keyboard scroll mode.
    fn wheel_scroll(&mut self, pane: Pane, up: bool) {
        let (parser, offset) = match pane {
            Pane::Monitor => (&mut self.monitor, &mut self.monitor_scrollback),
            Pane::Logs => (&mut self.logs, &mut self.logs_scrollback),
        };
        if up {
            *offset = offset.saturating_add(3);
        } else {
            *offset = offset.saturating_sub(3);
        }
        clamp_scrollback(parser, offset);
    }

    /// The Logs pane is read-only: all navigation scrolls the viewport.
    fn handle_logs_scroll(&mut self, code: KeyCode) {
        let rows = self.logs_size.1 as usize;
        let offset = &mut self.logs_scrollback;
        match code {
            KeyCode::Up => *offset += 1,
            KeyCode::Down => *offset = offset.saturating_sub(1),
            KeyCode::PageUp => *offset += rows.saturating_sub(1).max(1),
            KeyCode::PageDown => {
                *offset = offset.saturating_sub(rows.saturating_sub(1).max(1));
            }
            KeyCode::Home => *offset = usize::MAX,
            KeyCode::End => *offset = 0,
            _ => return,
        }
        clamp_scrollback(&mut self.logs, offset);
    }

    fn byte_index(&self) -> usize {
        self.url_input
            .char_indices()
            .nth(self.cursor)
            .map_or(self.url_input.len(), |(index, _)| index)
    }

    fn insert_char(&mut self, c: char) {
        let index = self.byte_index();
        self.url_input.insert(index, c);
        self.cursor += 1;
    }

    fn delete_char_before(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index();
        let start = self.url_input[..end]
            .char_indices()
            .last()
            .map_or(0, |(index, _)| index);
        self.url_input.drain(start..end);
        self.cursor -= 1;
    }

    fn delete_char_at(&mut self) {
        let start = self.byte_index();
        if start >= self.url_input.len() {
            return;
        }
        let end = self.url_input[start..]
            .char_indices()
            .nth(1)
            .map_or(self.url_input.len(), |(index, _)| start + index);
        self.url_input.drain(start..end);
    }
}

/// Feeds terminal output into a parser, holding the scrollback view stable
/// when the user scrolled up (new rows push the offset along).
fn feed(parser: &mut vt100::Parser, offset: &mut usize, bytes: &[u8]) {
    let before = parser.screen().scrollback_len();
    parser.process(bytes);
    let after = parser.screen().scrollback_len();
    if *offset > 0 {
        *offset = (*offset + after.saturating_sub(before)).min(after);
    }
    parser.screen_mut().set_scrollback(*offset);
}

/// Clamps a scrollback offset into the available history and applies it.
fn clamp_scrollback(parser: &mut vt100::Parser, offset: &mut usize) {
    *offset = (*offset).min(parser.screen().scrollback_len());
    parser.screen_mut().set_scrollback(*offset);
}

/// Translates a key press into the byte sequence a terminal would send.
///
/// Returns `None` for keys owned by the app shell (`Ctrl-B` prefix,
/// `Ctrl-C` quit). Mirrors xterm.js defaults: `Enter` → CR, `Backspace` →
/// DEL, arrows/Home/End and friends → CSI/SS3 sequences, `Ctrl+<letter>` →
/// control codes.
fn key_to_sequence(key_event: KeyEvent) -> Option<String> {
    match key_event.code {
        KeyCode::Enter => Some("\r".to_owned()),
        KeyCode::Tab => Some("\t".to_owned()),
        KeyCode::BackTab => Some("\x1b[Z".to_owned()),
        KeyCode::Backspace => Some("\x7f".to_owned()),
        KeyCode::Esc => Some("\x1b".to_owned()),
        KeyCode::Left => Some("\x1b[D".to_owned()),
        KeyCode::Right => Some("\x1b[C".to_owned()),
        KeyCode::Up => Some("\x1b[A".to_owned()),
        KeyCode::Down => Some("\x1b[B".to_owned()),
        KeyCode::Home => Some("\x1b[H".to_owned()),
        KeyCode::End => Some("\x1b[F".to_owned()),
        KeyCode::PageUp => Some("\x1b[5~".to_owned()),
        KeyCode::PageDown => Some("\x1b[6~".to_owned()),
        KeyCode::Delete => Some("\x1b[3~".to_owned()),
        KeyCode::Insert => Some("\x1b[2~".to_owned()),
        KeyCode::F(number) => function_key(number),
        KeyCode::Char(c) => {
            if key_event.modifiers.contains(KeyModifiers::CONTROL) {
                control_code(c)
            } else if key_event.modifiers.contains(KeyModifiers::ALT) {
                Some(format!("\x1b{c}"))
            } else {
                Some(c.to_string())
            }
        }
        _ => None,
    }
}

/// SS3 for F1–F4, CSI `~` sequences for F5–F12.
fn function_key(number: u8) -> Option<String> {
    match number {
        1 => Some("\x1bOP".to_owned()),
        2 => Some("\x1bOQ".to_owned()),
        3 => Some("\x1bOR".to_owned()),
        4 => Some("\x1bOS".to_owned()),
        5 => Some("\x1b[15~".to_owned()),
        6 => Some("\x1b[17~".to_owned()),
        7 => Some("\x1b[18~".to_owned()),
        8 => Some("\x1b[19~".to_owned()),
        9 => Some("\x1b[20~".to_owned()),
        10 => Some("\x1b[21~".to_owned()),
        11 => Some("\x1b[23~".to_owned()),
        12 => Some("\x1b[24~".to_owned()),
        _ => None,
    }
}

/// `Ctrl+<letter>` → ASCII control code (`Ctrl+D` → EOT, …).
fn control_code(c: char) -> Option<String> {
    if c.is_ascii_alphabetic() {
        Some(((c.to_ascii_uppercase() as u8 - b'@') as char).to_string())
    } else {
        None
    }
}

/// Background task: connects the proxy session plus both streams, then pumps
/// them into the main loop. Reports exactly one terminal event.
async fn connect_task(sender: mpsc::UnboundedSender<Event>, url: String, generation: u64) {
    let send = |event: AppEvent| {
        let _ = sender.send(Event::App(event));
    };
    let client = match WsApiClient::connect(&url, "").await {
        Ok(client) => client,
        Err(err) => {
            send(AppEvent::ConnectionFailed(format!("connect {url}: {err}")));
            return;
        }
    };
    let monitor = match open_monitor(&url).await {
        Ok(socket) => socket,
        Err(err) => {
            send(AppEvent::ConnectionFailed(format!(
                "open {url}/monitor: {err}"
            )));
            return;
        }
    };
    let logs = match open_logs(&url).await {
        Ok(socket) => socket,
        Err(err) => {
            send(AppEvent::ConnectionFailed(format!(
                "open {url}/logs: {err}"
            )));
            return;
        }
    };

    let (monitor_tx, monitor_rx) = mpsc::unbounded_channel();
    tokio::spawn(pump_monitor(monitor, monitor_rx, sender.clone()));
    tokio::spawn(pump_logs(logs, sender.clone()));
    send(AppEvent::Connected {
        generation,
        client,
        monitor_tx,
    });
}

/// Pumps the `/monitor` stream both ways: remote output into the main loop,
/// local keystrokes into the socket.
async fn pump_monitor(
    mut socket: RawSocket,
    mut input: mpsc::UnboundedReceiver<String>,
    sender: mpsc::UnboundedSender<Event>,
) {
    loop {
        tokio::select! {
            incoming = socket.next_text() => {
                match incoming {
                    Ok(Some(chunk)) => {
                        let _ = sender.send(Event::App(AppEvent::MonitorData(chunk)));
                    }
                    _ => {
                        let _ = sender.send(Event::App(AppEvent::Disconnected(
                            "monitor stream closed".to_owned(),
                        )));
                        break;
                    }
                }
            }
            outgoing = input.recv() => {
                match outgoing {
                    Some(text) => {
                        if socket.send_text(&text).await.is_err() {
                            let _ = sender.send(Event::App(AppEvent::Disconnected(
                                "monitor stream closed".to_owned(),
                            )));
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }
}

/// Pumps the read-only `/logs` stream into the main loop.
async fn pump_logs(mut socket: RawSocket, sender: mpsc::UnboundedSender<Event>) {
    loop {
        match socket.next_text().await {
            Ok(Some(chunk)) => {
                let _ = sender.send(Event::App(AppEvent::LogsData(chunk)));
            }
            _ => {
                let _ = sender.send(Event::App(AppEvent::Disconnected(
                    "logs stream closed".to_owned(),
                )));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    #[test]
    fn terminal_control_sequences() {
        assert_eq!(key_to_sequence(key(KeyCode::Enter)), Some("\r".to_owned()));
        assert_eq!(
            key_to_sequence(key(KeyCode::Backspace)),
            Some("\x7f".to_owned())
        );
        assert_eq!(key_to_sequence(key(KeyCode::Up)), Some("\x1b[A".to_owned()));
        assert_eq!(
            key_to_sequence(key(KeyCode::PageDown)),
            Some("\x1b[6~".to_owned())
        );
        assert_eq!(
            key_to_sequence(key(KeyCode::F(5))),
            Some("\x1b[15~".to_owned())
        );
        // Tab reaches the terminal; pane switching uses the Ctrl-B prefix.
        assert_eq!(key_to_sequence(key(KeyCode::Tab)), Some("\t".to_owned()));
        assert_eq!(
            key_to_sequence(key(KeyCode::BackTab)),
            Some("\x1b[Z".to_owned())
        );
    }

    #[test]
    fn printable_and_modified_keys() {
        assert_eq!(
            key_to_sequence(key(KeyCode::Char('a'))),
            Some("a".to_owned())
        );
        assert_eq!(
            key_to_sequence(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some("\x04".to_owned())
        );
        assert_eq!(
            key_to_sequence(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            Some("\x1bx".to_owned())
        );
    }

    #[tokio::test]
    async fn prefix_switches_panes_tmux_style() {
        let mut app = App {
            screen: Screen::Main,
            ..Default::default()
        };
        assert_eq!(app.focus, Pane::Monitor);

        // Ctrl-B arms the prefix…
        app.handle_key_events(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(app.prefix_pending);
        // …Right moves to Logs, Left back to Monitor.
        app.handle_key_events(key(KeyCode::Right));
        assert!(!app.prefix_pending);
        assert_eq!(app.focus, Pane::Logs);

        app.handle_key_events(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        app.handle_key_events(key(KeyCode::Left));
        assert_eq!(app.focus, Pane::Monitor);

        // `o` toggles, Esc cancels without effect.
        app.handle_key_events(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        app.handle_key_events(key(KeyCode::Char('o')));
        assert_eq!(app.focus, Pane::Logs);

        app.handle_key_events(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        app.handle_key_events(key(KeyCode::Esc));
        assert_eq!(app.focus, Pane::Logs);
    }

    #[tokio::test]
    async fn scroll_mode_navigates_and_exits_to_live() {
        let mut app = App {
            screen: Screen::Main,
            ..Default::default()
        };
        // Feed enough output to build scrollback (default 80x24 viewport).
        let feed: String = (0..50).map(|i| format!("line {i}\n")).collect();
        app.monitor.process(feed.as_bytes());
        assert!(app.monitor.screen().scrollback_len() > 0);

        // Ctrl-B PgUp enters scroll mode and pages up.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::PageUp));
        assert!(app.scroll_mode);
        assert!(app.monitor_scrollback > 0);

        // Navigation scrolls; q exits back to live.
        let offset = app.monitor_scrollback;
        app.handle_key_events(key(KeyCode::Up));
        assert_eq!(app.monitor_scrollback, offset + 1);
        app.handle_key_events(key(KeyCode::Char('q')));
        assert!(!app.scroll_mode);
        assert_eq!(app.monitor_scrollback, 0);
    }

    #[tokio::test]
    async fn mouse_click_focuses_and_wheel_scrolls() {
        use crossterm::event::{MouseButton, MouseEventKind};

        let mut app = App {
            screen: Screen::Main,
            last_area: Rect::new(0, 0, 100, 40),
            ..Default::default()
        };
        let feed: String = (0..50).map(|i| format!("log {i}\n")).collect();
        app.logs.process(feed.as_bytes());

        // Click on the right half focuses Logs.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 80,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(app.focus, Pane::Logs);

        // Wheel scrolls the pane under the cursor.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 80,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(app.logs_scrollback, 3);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 80,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(app.logs_scrollback, 0);
    }

    fn ctrl_b() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)
    }

    #[tokio::test]
    async fn prompt_editing_round_trip() {
        let mut app = App::default();
        app.url_input.clear();
        app.cursor = 0;
        for c in "ws://x".chars() {
            app.insert_char(c);
        }
        assert_eq!(app.url_input, "ws://x");
        app.cursor = 2;
        app.delete_char_at();
        assert_eq!(app.url_input, "ws//x");
        app.delete_char_before();
        assert_eq!(app.url_input, "w//x");
    }
}
