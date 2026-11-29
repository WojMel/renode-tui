use std::collections::HashMap;
use std::num::NonZeroU16;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::DefaultTerminal;
use ratatui::layout::{Direction, Rect};
use renode_tui_wm::{CloseOutcome, NavDir, PaneId, WindowManager};
use renode_ws_api_rs::{RawSocket, WsApiClient, open_stream};
use tokio::sync::mpsc;

use crate::event::{AppEvent, Event, EventHandler};

/// Default server root offered in the connection prompt.
const DEFAULT_URL: &str = "ws://localhost:21234";
/// Lines of scrollback kept per terminal backend.
const SCROLLBACK: usize = 2000;
/// Parser size before the first layout pass measures the panes.
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
/// Lines scrolled per mouse wheel notch.
const WHEEL_LINES: usize = 3;
/// Border move per resize key press, as a fraction of the split.
const RESIZE_STEP: f32 = 0.05;

/// Kind of terminal pane. Panes are views onto a shared backend of the same
/// kind; new kinds (UART, CAN, sensors, …) plug in here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneKind {
    Monitor,
    Logs,
}

impl PaneKind {
    /// Streaming endpoint serving this kind.
    fn endpoint(self) -> &'static str {
        match self {
            PaneKind::Monitor => "/monitor",
            PaneKind::Logs => "/logs",
        }
    }

    /// Pane title shown in its border.
    pub(crate) fn title(self) -> &'static str {
        match self {
            PaneKind::Monitor => " Monitor ",
            PaneKind::Logs => " Renode Logs ",
        }
    }

    /// Short name for the status bar.
    pub(crate) fn name(self) -> &'static str {
        match self {
            PaneKind::Monitor => "Monitor",
            PaneKind::Logs => "Logs",
        }
    }

    /// Whether keystrokes are forwarded to the remote end.
    pub(crate) fn is_interactive(self) -> bool {
        matches!(self, PaneKind::Monitor)
    }
}

/// Shared terminal backend: one connection and one parser per endpoint
/// kind. Panes are views onto a backend, so a newly split pane shows the
/// full history immediately. Each pane keeps its own viewport offset into
/// the shared scrollback (applied at render time).
pub(crate) struct Backend {
    pub(crate) parser: vt100::Parser,
    pub(crate) size: (u16, u16),
    pub(crate) tx: mpsc::UnboundedSender<String>,
}

impl Backend {
    fn new(tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            parser: vt100::Parser::new(nonzero(DEFAULT_ROWS), nonzero(DEFAULT_COLS), SCROLLBACK),
            size: (DEFAULT_COLS, DEFAULT_ROWS),
            tx,
        }
    }
}

/// One pane: a view onto a shared backend with its own scrollback offset.
/// `0` follows live output; anything else pins the view while new output
/// keeps accumulating behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaneView {
    pub(crate) kind: PaneKind,
    pub(crate) view_offset: usize,
}

/// Top-level UI state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// URL prompt.
    Prompt,
    /// Connection attempt in flight.
    Connecting,
    /// Tiled terminal panes.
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
    /// Tabs, splits, focus, and geometry.
    pub wm: WindowManager,
    /// Pane views by id; each points at a shared backend by kind.
    pub(crate) panes: HashMap<PaneId, PaneView>,
    /// Shared backends by kind (one connection + scrollback each).
    pub(crate) backends: HashMap<PaneKind, Backend>,
    /// Counter for naming new tabs.
    pub tab_seq: u64,
    /// Keyboard scrollback mode (entered with `Ctrl-B PgUp`): navigation
    /// keys scroll the focused pane instead of reaching the terminal.
    pub scroll_mode: bool,
    /// `Ctrl-B` prefix armed: the next key selects a tmux-style command.
    pub prefix_pending: bool,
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
            wm: WindowManager::new(),
            panes: HashMap::new(),
            backends: HashMap::new(),
            tab_seq: 1,
            scroll_mode: false,
            prefix_pending: false,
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
                self.sync_backends(area);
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
            terminal.draw(|frame| frame.render_widget(&mut self, frame.area()))?;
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

    /// Sizes every backend to the largest visible pane showing it and
    /// forwards the new sizes to Renode. No-op for unchanged backends.
    fn sync_backends(&mut self, area: Rect) {
        if self.screen != Screen::Main {
            return;
        }
        let layout = crate::ui::main_layout(area);
        // Largest visible extent per backend kind.
        let mut extents: HashMap<PaneKind, (u16, u16)> = HashMap::new();
        for (id, rect) in self.wm.layout(layout.panes) {
            if let Some(kind) = self.panes.get(&id).map(|view| view.kind) {
                let size = crate::ui::inner_size(rect);
                extents
                    .entry(kind)
                    .and_modify(|max| {
                        max.0 = max.0.max(size.0);
                        max.1 = max.1.max(size.1);
                    })
                    .or_insert(size);
            }
        }
        // Clone first so the async task doesn't hold a borrow.
        let client = self.client.clone();
        for (kind, size) in extents {
            let Some(backend) = self.backends.get_mut(&kind) else {
                continue;
            };
            if backend.size == size {
                continue;
            }
            backend.size = size;
            backend.parser.set_size(nonzero(size.1), nonzero(size.0));
            if let Some(client) = client.clone() {
                let endpoint = kind.endpoint();
                tokio::spawn(async move {
                    let _ = client
                        .resize_terminal(endpoint, u32::from(size.0), u32::from(size.1))
                        .await;
                });
            }
        }
    }

    /// Handles events coming from the WS background tasks.
    fn handle_app_event(&mut self, app_event: AppEvent) {
        match app_event {
            AppEvent::Quit => self.quit(),
            AppEvent::TermData { backend, chunk } => {
                if let Some(state) = self.backends.get_mut(&backend) {
                    // Normalize the global position, process once, then hold
                    // every pinned view stable (new rows push offsets along).
                    state.parser.screen_mut().set_scrollback(0);
                    let before = state.parser.screen().scrollback_len();
                    state.parser.process(chunk.as_bytes());
                    let growth = state
                        .parser
                        .screen()
                        .scrollback_len()
                        .saturating_sub(before);
                    if growth > 0 {
                        for view in self.panes.values_mut() {
                            if view.kind == backend && view.view_offset > 0 {
                                view.view_offset += growth;
                            }
                        }
                    }
                }
            }
            AppEvent::Connected {
                generation,
                client,
                monitor_tx,
                logs_tx,
            } => {
                if generation != self.generation || self.screen != Screen::Connecting {
                    return;
                }
                self.client = Some(client);
                self.wm = WindowManager::new();
                self.panes.clear();
                self.backends.clear();
                self.prefix_pending = false;
                self.scroll_mode = false;
                self.tab_seq = 1;
                self.screen = Screen::Main;
                self.backends
                    .insert(PaneKind::Monitor, Backend::new(monitor_tx));
                self.backends.insert(PaneKind::Logs, Backend::new(logs_tx));
                let monitor = self.wm.focused();
                let logs = self.wm.split_focused(Direction::Horizontal);
                self.panes.insert(
                    monitor,
                    PaneView {
                        kind: PaneKind::Monitor,
                        view_offset: 0,
                    },
                );
                self.panes.insert(
                    logs,
                    PaneView {
                        kind: PaneKind::Logs,
                        view_offset: 0,
                    },
                );
            }
            AppEvent::ConnectionFailed(message) | AppEvent::Disconnected(message) => {
                if matches!(self.screen, Screen::Connecting | Screen::Main) {
                    self.error_message = message;
                    self.panes.clear();
                    self.backends.clear();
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

    /// Applies a window-manager close outcome, dropping pane views.
    /// Backends (and their history) survive; only views are removed.
    fn handle_close_outcome(&mut self, outcome: CloseOutcome) {
        match outcome {
            CloseOutcome::ClosedPane { closed } => {
                self.panes.remove(&closed);
            }
            CloseOutcome::ClosedTab { closed } => {
                for id in closed {
                    self.panes.remove(&id);
                }
            }
            CloseOutcome::ReplacedPane { closed, opened } => {
                self.panes.remove(&closed);
                self.panes.insert(
                    opened,
                    PaneView {
                        kind: PaneKind::Monitor,
                        view_offset: 0,
                    },
                );
            }
        }
    }

    /// Splits the focused pane, attaching a same-kind view with full history.
    fn split_focused(&mut self, axis: Direction) {
        let target = self.wm.focused();
        let kind = self
            .panes
            .get(&target)
            .map_or(PaneKind::Monitor, |view| view.kind);
        let id = self.wm.mint_id();
        if self.wm.split_leaf(target, axis, id) {
            self.panes.insert(
                id,
                PaneView {
                    kind,
                    view_offset: 0,
                },
            );
        }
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
        let focused = self.wm.focused();
        let interactive = self
            .panes
            .get(&focused)
            .is_some_and(|view| view.kind.is_interactive());
        if !interactive {
            self.handle_pane_scroll(key_event.code);
            return;
        }
        if let Some(sequence) = key_to_sequence(key_event)
            && let Some(view) = self.panes.get(&focused)
            && let Some(backend) = self.backends.get(&view.kind)
        {
            // A failed send means the pump task is gone; its disconnect
            // event will move us to the error screen.
            if backend.tx.send(sequence).is_ok() {
                // Typing returns this view to the live view.
                if let Some(view) = self.panes.get_mut(&focused) {
                    view.view_offset = 0;
                }
            }
        }
    }

    /// Handles the key after a `Ctrl-B` prefix (tmux-style window commands).
    fn handle_prefix_key(&mut self, key_event: KeyEvent) {
        // Ctrl+arrows move the nearest border in that direction.
        if key_event.modifiers.contains(KeyModifiers::CONTROL) {
            let dir = match key_event.code {
                KeyCode::Left => Some(NavDir::Left),
                KeyCode::Right => Some(NavDir::Right),
                KeyCode::Up => Some(NavDir::Up),
                KeyCode::Down => Some(NavDir::Down),
                _ => None,
            };
            if let Some(dir) = dir {
                self.wm.resize_focused(dir, RESIZE_STEP);
                return;
            }
        }
        // Shift+arrows swap the focused pane with its neighbor.
        if key_event.modifiers.contains(KeyModifiers::SHIFT) {
            let dir = match key_event.code {
                KeyCode::Left => Some(NavDir::Left),
                KeyCode::Right => Some(NavDir::Right),
                KeyCode::Up => Some(NavDir::Up),
                KeyCode::Down => Some(NavDir::Down),
                _ => None,
            };
            if let Some(dir) = dir {
                self.wm.swap_focused(dir);
                return;
            }
        }
        match key_event.code {
            // A second Ctrl-B passes a literal ^B through to the terminal.
            KeyCode::Char('b') if self.is_focused_interactive() => {
                if let Some(view) = self.panes.get(&self.wm.focused()) {
                    let kind = view.kind;
                    if let Some(backend) = self.backends.get(&kind) {
                        let _ = backend.tx.send("\x02".to_owned());
                    }
                }
            }
            KeyCode::Left => {
                self.wm.focus_direction(NavDir::Left);
            }
            KeyCode::Right => {
                self.wm.focus_direction(NavDir::Right);
            }
            KeyCode::Up => {
                self.wm.focus_direction(NavDir::Up);
            }
            KeyCode::Down => {
                self.wm.focus_direction(NavDir::Down);
            }
            // Next pane, cycling through the active tab.
            KeyCode::Char('o') => {
                let panes = self.wm.active_tab().panes();
                if let Some(pos) = panes.iter().position(|id| *id == self.wm.focused()) {
                    self.wm.focus_pane(panes[(pos + 1) % panes.len()]);
                }
            }
            // Tabs 1–9.
            KeyCode::Char(c @ '1'..='9') => {
                self.wm.set_active_tab((c as usize) - ('1' as usize));
            }
            // New tab with a fresh Monitor view.
            KeyCode::Char('c') => {
                self.tab_seq += 1;
                let id = self.wm.new_tab(format!("tab{}", self.tab_seq));
                self.panes.insert(
                    id,
                    PaneView {
                        kind: PaneKind::Monitor,
                        view_offset: 0,
                    },
                );
            }
            // Close the active tab.
            KeyCode::Char('&') => {
                let outcome = self.wm.close_active_tab();
                self.handle_close_outcome(outcome);
            }
            // Next / previous tab.
            KeyCode::Char('n') => self.wm.next_tab(),
            KeyCode::Char('p') => self.wm.prev_tab(),
            // Split side by side (`%`) or stacked (`"`).
            KeyCode::Char('%') => self.split_focused(Direction::Horizontal),
            KeyCode::Char('"') => self.split_focused(Direction::Vertical),
            // Close the focused pane.
            KeyCode::Char('x') => {
                let outcome = self.wm.close_focused();
                self.handle_close_outcome(outcome);
            }
            // tmux-style: enter keyboard scrollback mode for the focused pane.
            KeyCode::PageUp => {
                self.scroll_mode = true;
                self.scroll_focused(self.page_step());
            }
            // Esc or anything else just cancels the prefix.
            _ => {}
        }
    }

    /// Whether the focused pane forwards keystrokes to its stream.
    fn is_focused_interactive(&self) -> bool {
        self.panes
            .get(&self.wm.focused())
            .is_some_and(|view| view.kind.is_interactive())
    }

    /// Handles keys while keyboard scrollback mode is active.
    ///
    /// Navigation scrolls the focused pane's backend; `q`/`Esc`/`Enter` snaps
    /// back to live output. `Ctrl-B` exits and immediately arms a new prefix.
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

    /// Leaves keyboard scrollback mode, snapping the focused view to live.
    fn exit_scroll_mode(&mut self) {
        self.scroll_mode = false;
        if let Some(view) = self.focused_view_mut() {
            view.view_offset = 0;
        }
    }

    /// Scrolls the focused view by `lines` (positive scrolls up).
    fn scroll_focused(&mut self, lines: i32) {
        let max = self
            .focused_view()
            .and_then(|view| self.backends.get(&view.kind))
            .map_or(0, |backend| backend.parser.screen().scrollback_len());
        if let Some(view) = self.focused_view_mut() {
            if lines >= 0 {
                view.view_offset = (view.view_offset + lines as usize).min(max);
            } else {
                view.view_offset = view
                    .view_offset
                    .saturating_sub(lines.unsigned_abs() as usize);
            }
        }
    }

    /// One page of scrollback for the focused pane.
    fn page_step(&self) -> i32 {
        let rows = self
            .focused_view()
            .and_then(|view| self.backends.get(&view.kind))
            .map_or(DEFAULT_ROWS, |backend| backend.size.1) as i32;
        rows.saturating_sub(1).max(1)
    }

    /// Read-only access to the focused pane's view, if it exists.
    fn focused_view(&self) -> Option<&PaneView> {
        let focused = self.wm.focused();
        self.panes.get(&focused)
    }

    /// Mutable access to the focused pane's view, if it exists.
    fn focused_view_mut(&mut self) -> Option<&mut PaneView> {
        let focused = self.wm.focused();
        self.panes.get_mut(&focused)
    }

    /// Handles mouse input: click focuses a pane, the wheel scrolls it.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.screen != Screen::Main {
            return;
        }
        let panes = crate::ui::main_layout(self.last_area).panes;
        let position = ratatui::layout::Position::new(mouse.column, mouse.row);
        // Ignore clicks outside the panes area (tab bar, status line).
        if !panes.contains(position) {
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(id) = self.wm.pane_at(position) {
                    self.focus_pane(id);
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(id) = self.wm.pane_at(position) {
                    self.focus_pane(id);
                    self.wheel_scroll(id, true);
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(id) = self.wm.pane_at(position) {
                    self.focus_pane(id);
                    self.wheel_scroll(id, false);
                }
            }
            _ => {}
        }
    }

    /// Focuses a pane; switching panes leaves keyboard scrollback mode.
    fn focus_pane(&mut self, pane: PaneId) {
        if self.wm.focused() != pane {
            self.wm.focus_pane(pane);
            self.scroll_mode = false;
        }
    }

    /// Scrolls a pane's view by a few lines without entering keyboard scroll mode.
    fn wheel_scroll(&mut self, pane: PaneId, up: bool) {
        let max = self
            .panes
            .get(&pane)
            .and_then(|view| self.backends.get(&view.kind))
            .map_or(0, |backend| backend.parser.screen().scrollback_len());
        if let Some(view) = self.panes.get_mut(&pane) {
            if up {
                view.view_offset = (view.view_offset + WHEEL_LINES).min(max);
            } else {
                view.view_offset = view.view_offset.saturating_sub(WHEEL_LINES);
            }
        }
    }

    /// Read-only panes: navigation scrolls the view instead of reaching a terminal.
    fn handle_pane_scroll(&mut self, code: KeyCode) {
        let focused = self.wm.focused();
        let Some(view) = self.panes.get(&focused) else {
            return;
        };
        let rows = self
            .backends
            .get(&view.kind)
            .map_or(DEFAULT_ROWS, |backend| backend.size.1) as usize;
        let max = self
            .backends
            .get(&view.kind)
            .map_or(0, |backend| backend.parser.screen().scrollback_len());
        let Some(view) = self.panes.get_mut(&focused) else {
            return;
        };
        match code {
            KeyCode::Up => view.view_offset = (view.view_offset + 1).min(max),
            KeyCode::Down => view.view_offset = view.view_offset.saturating_sub(1),
            KeyCode::PageUp => {
                view.view_offset = (view.view_offset + rows.saturating_sub(1).max(1)).min(max);
            }
            KeyCode::PageDown => {
                view.view_offset = view
                    .view_offset
                    .saturating_sub(rows.saturating_sub(1).max(1));
            }
            KeyCode::Home => view.view_offset = max,
            KeyCode::End => view.view_offset = 0,
            _ => {}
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

/// Background task: connects the proxy session plus both backend streams,
/// then pumps them into the main loop. Reports exactly one terminal event.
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
    let monitor = match open_stream(&url, PaneKind::Monitor.endpoint()).await {
        Ok(socket) => socket,
        Err(err) => {
            send(AppEvent::ConnectionFailed(format!(
                "open {url}/monitor: {err}"
            )));
            return;
        }
    };
    let logs = match open_stream(&url, PaneKind::Logs.endpoint()).await {
        Ok(socket) => socket,
        Err(err) => {
            send(AppEvent::ConnectionFailed(format!(
                "open {url}/logs: {err}"
            )));
            return;
        }
    };

    let (monitor_tx, monitor_rx) = mpsc::unbounded_channel();
    let (logs_tx, logs_rx) = mpsc::unbounded_channel();
    tokio::spawn(pump_stream(
        monitor,
        PaneKind::Monitor,
        monitor_rx,
        sender.clone(),
    ));
    tokio::spawn(pump_stream(logs, PaneKind::Logs, logs_rx, sender.clone()));
    send(AppEvent::Connected {
        generation,
        client,
        monitor_tx,
        logs_tx,
    });
}

/// Pumps one backend stream both ways: remote output into the main loop,
/// local keystrokes into the socket. Read-only backends simply never receive
/// input, and a dropped input channel (closed backend) exits quietly.
async fn pump_stream(
    mut socket: RawSocket,
    backend: PaneKind,
    mut input: mpsc::UnboundedReceiver<String>,
    sender: mpsc::UnboundedSender<Event>,
) {
    loop {
        tokio::select! {
            incoming = socket.next_text() => {
                match incoming {
                    Ok(Some(chunk)) => {
                        let _ = sender.send(Event::App(AppEvent::TermData { backend, chunk }));
                    }
                    _ => {
                        let _ = sender.send(Event::App(AppEvent::Disconnected(
                            "stream closed".to_owned(),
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
                                "stream closed".to_owned(),
                            )));
                            break;
                        }
                    }
                    // The backend was dropped; exit quietly.
                    None => break,
                }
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

    fn ctrl_b() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)
    }

    /// Test app on the Main screen with two live views (Monitor | Logs)
    /// sharing the session's backends.
    fn two_pane_app() -> (App, mpsc::UnboundedReceiver<String>) {
        let mut app = App {
            screen: Screen::Main,
            ..Default::default()
        };
        let (monitor_tx, monitor_rx) = mpsc::unbounded_channel();
        let (logs_tx, _logs_rx) = mpsc::unbounded_channel();
        app.backends
            .insert(PaneKind::Monitor, Backend::new(monitor_tx));
        app.backends.insert(PaneKind::Logs, Backend::new(logs_tx));
        let monitor = app.wm.focused();
        let logs = app.wm.split_focused(Direction::Horizontal);
        app.panes.insert(
            monitor,
            PaneView {
                kind: PaneKind::Monitor,
                view_offset: 0,
            },
        );
        app.panes.insert(
            logs,
            PaneView {
                kind: PaneKind::Logs,
                view_offset: 0,
            },
        );
        app.wm.focus_pane(monitor);
        // Populate the geometry cache directional focus needs.
        app.wm.layout(Rect::new(0, 0, 100, 40));
        (app, monitor_rx)
    }

    fn pane_of(app: &App, kind: PaneKind) -> PaneId {
        app.panes
            .iter()
            .find_map(|(id, view)| (view.kind == kind).then_some(*id))
            .unwrap()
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
    async fn prefix_moves_focus_and_sends_caret_b() {
        let (mut app, mut monitor_rx) = two_pane_app();
        let monitor = pane_of(&app, PaneKind::Monitor);
        let logs = pane_of(&app, PaneKind::Logs);
        assert_eq!(app.wm.focused(), monitor);

        // Ctrl-B arms the prefix…
        app.handle_key_events(ctrl_b());
        assert!(app.prefix_pending);
        // …Right moves to Logs, Left back to Monitor.
        app.handle_key_events(key(KeyCode::Right));
        assert!(!app.prefix_pending);
        assert_eq!(app.wm.focused(), logs);

        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Left));
        assert_eq!(app.wm.focused(), monitor);

        // `o` cycles panes, Esc cancels without effect.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('o')));
        assert_eq!(app.wm.focused(), logs);

        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Esc));
        assert_eq!(app.wm.focused(), logs);

        // A double Ctrl-B passes ^B through to the focused Monitor pane.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Left));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(ctrl_b());
        assert_eq!(monitor_rx.try_recv(), Ok("\x02".to_owned()));
    }

    #[tokio::test]
    async fn scroll_mode_navigates_and_exits_to_live() {
        let (mut app, _rx) = two_pane_app();
        let monitor = pane_of(&app, PaneKind::Monitor);
        // Feed enough output to build scrollback (default 80x24 viewport).
        let feed: String = (0..50).map(|i| format!("line {i}\n")).collect();
        app.handle_app_event(AppEvent::TermData {
            backend: PaneKind::Monitor,
            chunk: feed,
        });
        assert_eq!(app.panes[&monitor].view_offset, 0);
        assert!(
            app.backends[&PaneKind::Monitor]
                .parser
                .screen()
                .scrollback_len()
                > 0
        );

        // Ctrl-B PgUp enters scroll mode and pages up.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::PageUp));
        assert!(app.scroll_mode);
        assert!(app.panes[&monitor].view_offset > 0);

        // Navigation scrolls; q exits back to live.
        let offset = app.panes[&monitor].view_offset;
        app.handle_key_events(key(KeyCode::Up));
        assert_eq!(app.panes[&monitor].view_offset, offset + 1);
        app.handle_key_events(key(KeyCode::Char('q')));
        assert!(!app.scroll_mode);
        assert_eq!(app.panes[&monitor].view_offset, 0);
    }

    #[tokio::test]
    async fn mouse_click_focuses_and_wheel_scrolls() {
        use crossterm::event::{MouseButton, MouseEventKind};

        let (mut app, _rx) = two_pane_app();
        app.last_area = Rect::new(0, 0, 100, 40);
        let panes = crate::ui::main_layout(app.last_area).panes;
        app.wm.layout(panes);
        let feed: String = (0..50).map(|i| format!("log {i}\n")).collect();
        app.handle_app_event(AppEvent::TermData {
            backend: PaneKind::Logs,
            chunk: feed,
        });

        // Click on the right half focuses Logs.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 80,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });
        let logs = pane_of(&app, PaneKind::Logs);
        assert_eq!(app.wm.focused(), logs);

        // Wheel scrolls the backend under the cursor.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 80,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(app.panes[&logs].view_offset, 3);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 80,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(app.panes[&logs].view_offset, 0);
    }

    #[tokio::test]
    async fn split_pane_shares_backend_history() {
        let (mut app, _rx) = two_pane_app();
        let feed: String = (0..50).map(|i| format!("line {i}\n")).collect();
        app.handle_app_event(AppEvent::TermData {
            backend: PaneKind::Monitor,
            chunk: feed,
        });
        let history = app.backends[&PaneKind::Monitor]
            .parser
            .screen()
            .scrollback_len();
        assert!(history > 0);

        // Splitting needs no stream: the new view shares the backend.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('%')));
        let monitor_views = app
            .panes
            .values()
            .filter(|view| view.kind == PaneKind::Monitor)
            .count();
        assert_eq!(monitor_views, 2);
        // No extra connection was opened: still exactly two backends.
        assert_eq!(app.backends.len(), 2);
        // Same parser, same history behind both views.
        assert_eq!(
            app.backends[&PaneKind::Monitor]
                .parser
                .screen()
                .scrollback_len(),
            history
        );
    }

    #[tokio::test]
    async fn panes_render_independent_views_of_shared_scrollback() {
        use crossterm::event::MouseEventKind;
        use ratatui::{buffer::Buffer, widgets::Widget};

        let (mut app, _rx) = two_pane_app();
        app.last_area = Rect::new(0, 0, 100, 40);
        let panes = crate::ui::main_layout(app.last_area).panes;
        app.wm.layout(panes);
        // Feed enough output to build scrollback (default 80x24 viewport).
        // NOTE: lines need CR LF, otherwise the terminal staircases.
        let feed: String = (0..50).map(|i| format!("line {i}\r\n")).collect();
        app.handle_app_event(AppEvent::TermData {
            backend: PaneKind::Monitor,
            chunk: feed,
        });

        // Split the Monitor: the new right-hand view shares the backend.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('%')));
        let panes = crate::ui::main_layout(app.last_area).panes;
        app.wm.layout(panes);

        // Scroll only the middle view up; the left view stays live.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 30,
            row: 10,
            modifiers: KeyModifiers::empty(),
        });

        let mut buf = Buffer::empty(app.last_area);
        let area = app.last_area;
        (&mut app).render(area, &mut buf);
        // Panes area starts at row 1; inner content at row 2.
        // The scrolled view shows the same history three rows older.
        let left: String = (1..20).map(|x| buf[(x, 2)].symbol()).collect();
        let middle: String = (26..45).map(|x| buf[(x, 2)].symbol()).collect();
        assert_eq!(
            line_number(&left) - line_number(&middle),
            3,
            "{left:?} vs {middle:?}"
        );
    }

    fn line_number(cells: &str) -> usize {
        cells
            .split_whitespace()
            .nth(1)
            .expect("row like 'line NN'")
            .parse()
            .expect("line number")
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
