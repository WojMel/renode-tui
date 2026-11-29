use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::DefaultTerminal;
use renode_ws_api_rs::{RawSocket, WsApiClient, open_logs, open_monitor};
use tokio::sync::mpsc;

use crate::event::{AppEvent, Event, EventHandler};

/// Default server root offered in the connection prompt.
const DEFAULT_URL: &str = "ws://localhost:21234";
/// Maximum buffered lines per pane.
const MAX_LINES: usize = 2000;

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
    /// Buffered `/monitor` output lines.
    pub monitor_lines: VecDeque<String>,
    /// Buffered `/logs` output lines.
    pub logs_lines: VecDeque<String>,
    /// Lines scrolled up from the bottom; `0` follows new output.
    pub monitor_scroll: usize,
    /// Lines scrolled up from the bottom; `0` follows new output.
    pub logs_scroll: usize,
    /// Focused pane.
    pub focus: Pane,
    /// Unsent monitor input.
    pub monitor_input: String,
    /// Sends keystrokes to the `/monitor` pump task.
    pub monitor_tx: Option<mpsc::UnboundedSender<String>>,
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
            monitor_lines: VecDeque::new(),
            logs_lines: VecDeque::new(),
            monitor_scroll: 0,
            logs_scroll: 0,
            focus: Pane::Monitor,
            monitor_input: String::new(),
            monitor_tx: None,
            client: None,
            events: EventHandler::new(),
        }
    }
}

impl App {
    /// Constructs a new instance of [`App`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Run the application's main loop.
    pub async fn run(mut self, mut terminal: DefaultTerminal) -> color_eyre::Result<()> {
        while self.running {
            terminal.draw(|frame| frame.render_widget(&self, frame.area()))?;
            match self.events.next().await? {
                Event::Tick => self.tick(),
                Event::Crossterm(event) => match event {
                    crossterm::event::Event::Key(key_event)
                        if key_event.kind == crossterm::event::KeyEventKind::Press =>
                    {
                        self.handle_key_events(key_event);
                    }
                    crossterm::event::Event::Resize(cols, rows) => {
                        self.handle_resize(cols, rows);
                    }
                    _ => {}
                },
                Event::App(app_event) => self.handle_app_event(app_event),
            }
        }
        Ok(())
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

    /// Handles terminal resizes by forwarding the new size to Renode.
    fn handle_resize(&self, cols: u16, rows: u16) {
        if self.screen != Screen::Main {
            return;
        }
        if let Some(client) = self.client.clone() {
            tokio::spawn(async move {
                let width = u32::from(cols);
                let height = u32::from(rows);
                let _ = client.resize_terminal("/monitor", width, height).await;
                let _ = client.resize_terminal("/logs", width, height).await;
            });
        }
    }

    /// Handles events coming from the WS background tasks.
    fn handle_app_event(&mut self, app_event: AppEvent) {
        match app_event {
            AppEvent::Quit => self.quit(),
            AppEvent::MonitorLine(line) => {
                push_capped(&mut self.monitor_lines, &mut self.monitor_scroll, line);
            }
            AppEvent::LogsLine(line) => {
                push_capped(&mut self.logs_lines, &mut self.logs_scroll, line);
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
                self.screen = Screen::Main;
            }
            AppEvent::ConnectionFailed(message) | AppEvent::Disconnected(message) => {
                if matches!(self.screen, Screen::Connecting | Screen::Main) {
                    self.error_message = message;
                    self.monitor_tx = None;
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
            KeyCode::Char(c) => self.insert_char(c),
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
        match key_event.code {
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Pane::Monitor => Pane::Logs,
                    Pane::Logs => Pane::Monitor,
                };
            }
            _ if self.focus == Pane::Monitor => self.handle_monitor_key(key_event),
            _ => self.handle_logs_key(key_event),
        }
    }

    fn handle_monitor_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Enter => self.send_monitor_input(),
            KeyCode::Backspace => {
                self.monitor_input.pop();
            }
            KeyCode::Esc => self.monitor_input.clear(),
            KeyCode::Up => self.scroll_up(Pane::Monitor, 1),
            KeyCode::Down => self.scroll_down(Pane::Monitor, 1),
            KeyCode::PageUp => self.scroll_up(Pane::Monitor, 10),
            KeyCode::PageDown => self.scroll_down(Pane::Monitor, 10),
            KeyCode::Home => {
                self.monitor_scroll = self.monitor_lines.len();
            }
            KeyCode::End => self.monitor_scroll = 0,
            KeyCode::Char(c)
                if !key_event.modifiers.contains(KeyModifiers::CONTROL)
                    && !key_event.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.monitor_input.push(c);
            }
            _ => {}
        }
    }

    fn handle_logs_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Up => self.scroll_up(Pane::Logs, 1),
            KeyCode::Down => self.scroll_down(Pane::Logs, 1),
            KeyCode::PageUp => self.scroll_up(Pane::Logs, 10),
            KeyCode::PageDown => self.scroll_down(Pane::Logs, 10),
            KeyCode::Home => {
                self.logs_scroll = self.logs_lines.len();
            }
            KeyCode::End => self.logs_scroll = 0,
            _ => {}
        }
    }

    fn scroll_up(&mut self, pane: Pane, amount: usize) {
        match pane {
            Pane::Monitor => {
                self.monitor_scroll = (self.monitor_scroll + amount).min(self.monitor_lines.len());
            }
            Pane::Logs => {
                self.logs_scroll = (self.logs_scroll + amount).min(self.logs_lines.len());
            }
        }
    }

    fn scroll_down(&mut self, pane: Pane, amount: usize) {
        match pane {
            Pane::Monitor => {
                self.monitor_scroll = self.monitor_scroll.saturating_sub(amount);
            }
            Pane::Logs => {
                self.logs_scroll = self.logs_scroll.saturating_sub(amount);
            }
        }
    }

    /// Sends the current input line to the `/monitor` stream.
    fn send_monitor_input(&mut self) {
        if self.monitor_input.is_empty() {
            return;
        }
        if let Some(tx) = &self.monitor_tx {
            let mut line = std::mem::take(&mut self.monitor_input);
            line.push('\n');
            // A failed send means the pump task is gone; its disconnect
            // event will move us to the error screen.
            let _ = tx.send(line);
        }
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

/// Pushes a line, evicting the oldest while keeping the scroll offset stable.
fn push_capped(lines: &mut VecDeque<String>, scroll: &mut usize, line: String) {
    lines.push_back(line);
    if lines.len() > MAX_LINES {
        let overflow = lines.len() - MAX_LINES;
        for _ in 0..overflow {
            lines.pop_front();
        }
        *scroll = scroll.saturating_sub(overflow);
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
    let mut buffer = String::new();
    loop {
        tokio::select! {
            incoming = socket.next_text() => {
                match incoming {
                    Ok(Some(chunk)) => {
                        buffer.push_str(&chunk);
                        flush_lines(&mut buffer, &sender, AppEvent::MonitorLine);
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
    let mut buffer = String::new();
    loop {
        match socket.next_text().await {
            Ok(Some(chunk)) => {
                buffer.push_str(&chunk);
                flush_lines(&mut buffer, &sender, AppEvent::LogsLine);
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

/// Splits complete `\n`-terminated lines out of `buffer`, cleaning each one.
fn flush_lines(
    buffer: &mut String,
    sender: &mpsc::UnboundedSender<Event>,
    wrap: fn(String) -> AppEvent,
) {
    while let Some(pos) = buffer.find('\n') {
        let raw: String = buffer.drain(..=pos).collect();
        let _ = sender.send(Event::App(wrap(clean_line(&raw))));
    }
}

/// Strips carriage returns and ANSI escape sequences for plain rendering.
fn clean_line(raw: &str) -> String {
    strip_ansi(&raw.replace('\r', ""))
}

/// Removes ANSI escape sequences (CSI `ESC[...X`, OSC `ESC]...BEL`, and
/// single-character escapes) from `input`.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                // CSI: parameter bytes (0x30-0x3F) + intermediates (0x20-0x2F),
                // terminated by a final byte (0x40-0x7E).
                for final_byte in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&final_byte) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: terminated by BEL or ESC backslash.
                loop {
                    match chars.next() {
                        None | Some('\x07') => break,
                        Some('\x1b') => {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                                break;
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
            Some(_) => {
                // Single-character escape (e.g. `ESC=`, `ESCM`).
                chars.next();
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_sgr_colors() {
        assert_eq!(strip_ansi("\x1b[32mgreen\x1b[0m"), "green");
    }

    #[test]
    fn strips_cursor_sequences() {
        assert_eq!(strip_ansi("\x1b[2K\x1b[1Gprompt> "), "prompt> ");
        assert_eq!(strip_ansi("\x1b[?25lhidden"), "hidden");
    }

    #[test]
    fn strips_osc_and_lone_escapes() {
        assert_eq!(strip_ansi("\x1b]0;title\x07text"), "text");
        assert_eq!(strip_ansi("\x1b=text"), "text");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn clean_line_drops_carriage_returns() {
        assert_eq!(clean_line("(monitor) \r\n"), "(monitor) \n");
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
