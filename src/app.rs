use std::collections::HashMap;
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::DefaultTerminal;
use ratatui::layout::{Direction, Rect};
use renode_tui_wm::{CloseOutcome, Focus, NavDir, PaneId, WindowManager};
use renode_ws_api_rs::{EventMessage, RawSocket, WsApiClient, open_stream};
use tokio::sync::mpsc;

use crate::event::{AppEvent, Event, EventHandler};
use crate::palette::{Command, PaletteState, match_commands};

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
/// kind; new kinds (CAN, sensors, …) plug in here.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PaneKind {
    Monitor,
    Logs,
    Uart { machine: String, peripheral: String },
}

impl PaneKind {
    /// Streaming endpoint serving this kind.
    fn endpoint(&self) -> String {
        match self {
            PaneKind::Monitor => "/monitor".to_owned(),
            PaneKind::Logs => "/logs".to_owned(),
            PaneKind::Uart {
                machine,
                peripheral,
            } => renode_ws_api_rs::uart_endpoint(machine, peripheral),
        }
    }

    /// Pane title shown in its border.
    pub(crate) fn title(&self) -> String {
        match self {
            PaneKind::Monitor => " Monitor ".to_owned(),
            PaneKind::Logs => " Renode Logs ".to_owned(),
            PaneKind::Uart {
                machine,
                peripheral,
            } => {
                format!(" {machine}/{peripheral} ")
            }
        }
    }

    /// Short name for the status bar.
    pub(crate) fn name(&self) -> String {
        match self {
            PaneKind::Monitor => "Monitor".to_owned(),
            PaneKind::Logs => "Logs".to_owned(),
            PaneKind::Uart { peripheral, .. } => peripheral.clone(),
        }
    }

    /// Whether keystrokes are forwarded to the remote end.
    pub(crate) fn is_interactive(&self) -> bool {
        !matches!(self, PaneKind::Logs)
    }
}

/// Connection state of a backend's stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendState {
    /// Stream open, pump running.
    Live,
    /// Opening in the background (initial connect or picker flow).
    Connecting,
    /// Stream dropped (e.g. the server disposes UART connections on
    /// `clear`); history is kept and a reconnect is scheduled with backoff.
    Down {
        /// Consecutive failures; drives the backoff.
        failures: u32,
        /// When the next attempt may start.
        retry_at: std::time::Instant,
    },
}

/// Shared terminal backend: one parser and scrollback history per endpoint
/// kind. Panes are views onto a backend, so a newly split pane shows the
/// full history immediately. Each pane keeps its own viewport offset into
/// the shared scrollback (applied at render time).
pub(crate) struct Backend {
    pub(crate) parser: vt100::Parser,
    pub(crate) size: (u16, u16),
    /// Sends keystrokes to the pump task; `None` while not connected.
    /// Keystrokes for a disconnected backend are dropped.
    pub(crate) tx: Option<mpsc::UnboundedSender<String>>,
    pub(crate) state: BackendState,
}

impl Backend {
    fn new() -> Self {
        Self {
            parser: vt100::Parser::new(nonzero(DEFAULT_ROWS), nonzero(DEFAULT_COLS), SCROLLBACK),
            size: (DEFAULT_COLS, DEFAULT_ROWS),
            tx: None,
            state: BackendState::Connecting,
        }
    }

    /// Backoff before the next reconnect attempt: 1s doubling to 30s.
    fn backoff_delay(failures: u32) -> std::time::Duration {
        std::time::Duration::from_secs((1u64 << failures.min(5)).min(30))
    }
}

/// One pane: a view onto a shared backend with its own scrollback offset.
/// `0` follows live output; anything else pins the view while new output
/// keeps accumulating behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneView {
    pub(crate) kind: PaneKind,
    pub(crate) view_offset: usize,
}

/// What the picker is currently selecting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerFlow {
    /// First step: pick a machine.
    Machine,
    /// Second step: pick a UART of the machine.
    Uart { machine: String },
}

/// A simple popup list to pick one item (machine, UART, …).
#[derive(Debug, Clone)]
pub struct Picker {
    pub title: String,
    pub items: Vec<String>,
    pub selected: usize,
    /// Whether the options finished loading (`false` shows a spinner).
    /// An empty loaded list means "nothing to pick" rather than loading.
    pub loaded: bool,
}

/// How long plain arrows keep moving focus after a `Ctrl-B` + arrow
/// (tmux-style repeat window) before normal operation resumes.
/// Generous enough for discrete human-paced keypresses; each chained arrow
/// refreshes the window, so continuous navigation never times out mid-flow.
const FOCUS_CHAIN_WINDOW: Duration = Duration::from_millis(1000);

/// Sticky follow-up mode after a `Ctrl-B` navigation command.
///
/// - `Focus`: plain arrows keep moving focus until the deadline passes.
/// - `Move`: `Shift`+arrows keep moving until a non-Shift arrow arrives.
/// - `Resize`: `Ctrl`+arrows keep resizing until a non-Ctrl arrow arrives.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Sticky {
    Focus { until: Instant },
    Move,
    Resize,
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
    /// Popup picker (machine/UART selection); captures keys while open.
    pub picker: Option<Picker>,
    /// What the picker is selecting; `None` when closed.
    pub(crate) picker_flow: Option<PickerFlow>,
    /// Command palette; captures keys while open.
    pub palette: Option<PaletteState>,
    /// `Ctrl-B` prefix armed: the next key selects a tmux-style command.
    pub prefix_pending: bool,
    /// Sticky follow-up mode for chained movement/resizing (see [`Sticky`]).
    pub(crate) sticky: Option<Sticky>,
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
            picker: None,
            picker_flow: None,
            palette: None,
            prefix_pending: false,
            sticky: None,
            last_area: Rect::default(),
            client: None,
            events: EventHandler::new(),
        }
    }
}

/// `uart-opened` event payload (`renode/ws-api/ts/src/events.ts`).
#[derive(Debug, serde::Deserialize)]
struct UartOpenedArgs {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "machineName")]
    machine_name: String,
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
        // Let an expired focus-chain window lapse so the status bar is honest.
        if let Some(Sticky::Focus { until }) = self.sticky
            && Instant::now() >= until
        {
            self.sticky = None;
        }
        if self.screen != Screen::Main {
            return;
        }
        // A dead proxy session cannot recover: surface the error screen.
        // (Live streams keep the app alive through backend reconnects.)
        let Some(client) = self.client.clone() else {
            return;
        };
        if !client.is_connected() {
            self.events
                .send(AppEvent::Disconnected("connection lost".to_owned()));
            return;
        }
        // Retry backends whose backoff elapsed.
        let now = Instant::now();
        let mut retry = Vec::new();
        for (kind, backend) in self.backends.iter_mut() {
            if let BackendState::Down { retry_at, .. } = backend.state
                && now >= retry_at
            {
                backend.state = BackendState::Connecting;
                retry.push(kind.clone());
            }
        }
        for kind in retry {
            self.spawn_open_task(kind);
        }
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
            if let Some(kind) = self.panes.get(&id).map(|view| view.kind.clone()) {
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
                        .resize_terminal(&endpoint, u32::from(size.0), u32::from(size.1))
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
            AppEvent::Connected { generation, client } => {
                if generation != self.generation || self.screen != Screen::Connecting {
                    return;
                }
                self.client = Some(client);
                self.wm = WindowManager::new();
                self.panes.clear();
                self.backends.clear();
                self.prefix_pending = false;
                self.scroll_mode = false;
                self.picker = None;
                self.picker_flow = None;
                self.palette = None;
                self.tab_seq = 1;
                self.screen = Screen::Main;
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
                // Open both backend streams; panes show them as they connect.
                self.ensure_backend(PaneKind::Monitor);
                self.ensure_backend(PaneKind::Logs);
            }
            AppEvent::ConnectionFailed(message) | AppEvent::Disconnected(message) => {
                if matches!(self.screen, Screen::Connecting | Screen::Main) {
                    self.error_message = message;
                    self.panes.clear();
                    self.backends.clear();
                    self.prefix_pending = false;
                    self.scroll_mode = false;
                    self.picker = None;
                    self.picker_flow = None;
                    self.palette = None;
                    self.screen = Screen::Error;
                }
            }
            AppEvent::PickerItems(items) => {
                if self.screen != Screen::Main || self.picker_flow.is_none() {
                    return;
                }
                let title = match &self.picker_flow {
                    Some(PickerFlow::Machine) => " Select machine ".to_owned(),
                    Some(PickerFlow::Uart { machine }) => {
                        format!(" Select UART on {machine} ")
                    }
                    None => return,
                };
                self.picker = Some(Picker {
                    title,
                    items,
                    selected: 0,
                    loaded: true,
                });
            }
            AppEvent::BackendReady { kind, tx } => {
                if self.screen != Screen::Main {
                    return;
                }
                if let Some(backend) = self.backends.get_mut(&kind) {
                    backend.tx = Some(tx);
                    backend.state = BackendState::Live;
                }
            }
            AppEvent::BackendDown { kind } => {
                if self.screen != Screen::Main {
                    return;
                }
                // Keep the parser and its scrollback; schedule a reconnect
                // with backoff instead of dropping to the error screen.
                if let Some(backend) = self.backends.get_mut(&kind) {
                    let failures = match backend.state {
                        BackendState::Down { failures, .. } => failures.saturating_add(1),
                        _ => 1,
                    };
                    backend.tx = None;
                    backend.state = BackendState::Down {
                        failures,
                        retry_at: Instant::now() + Backend::backoff_delay(failures),
                    };
                }
            }
            AppEvent::BusEvent(event) => self.handle_bus_event(event),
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
            CloseOutcome::ClosedGroup { closed } => {
                for id in closed {
                    self.panes.remove(&id);
                }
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

    /// Splits the current selection, attaching a same-kind view with full
    /// history. A selected group is wrapped as a whole.
    fn split_focused(&mut self, axis: Direction) {
        let kind = self
            .panes
            .get(&self.wm.focused())
            .map(|view| view.kind.clone())
            .unwrap_or(PaneKind::Monitor);
        self.split_with(axis, kind);
    }

    /// Splits the current selection, attaching a view of `kind` with full
    /// history. A selected group is wrapped as a whole.
    fn split_with(&mut self, axis: Direction, kind: PaneKind) {
        let id = self.wm.split_focused(axis);
        self.panes.insert(
            id,
            PaneView {
                kind,
                view_offset: 0,
            },
        );
    }

    /// Starts the two-step UART picker (machine, then UART).
    fn begin_uart_picker(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.picker_flow = Some(PickerFlow::Machine);
        self.picker = Some(Picker {
            title: " Select machine ".to_owned(),
            items: Vec::new(),
            selected: 0,
            loaded: false,
        });
        let sender = self.events.sender();
        tokio::spawn(async move {
            match client.get_machines().await {
                Ok(machines) => {
                    let _ = sender.send(Event::App(AppEvent::PickerItems(machines)));
                }
                Err(err) => {
                    let _ = sender.send(Event::App(AppEvent::ConnectionFailed(format!(
                        "list machines: {err}"
                    ))));
                }
            }
        });
    }

    /// Handles keys while the picker popup is open.
    fn handle_picker_key(&mut self, key_event: KeyEvent) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        match key_event.code {
            KeyCode::Esc => {
                self.picker = None;
                self.picker_flow = None;
            }
            KeyCode::Up => {
                if !picker.items.is_empty() {
                    picker.selected = picker
                        .selected
                        .checked_sub(1)
                        .unwrap_or(picker.items.len() - 1);
                }
            }
            KeyCode::Down => {
                if !picker.items.is_empty() {
                    picker.selected = (picker.selected + 1) % picker.items.len();
                }
            }
            KeyCode::Enter => self.confirm_picker(),
            _ => {}
        }
    }

    /// Confirms the picker selection, advancing machine → UART → new pane.
    /// Confirming an empty (but loaded) list backs out of the picker.
    fn confirm_picker(&mut self) {
        let (flow, item) = match (&self.picker_flow, &self.picker) {
            (Some(flow), Some(picker)) if picker.loaded && !picker.items.is_empty() => {
                (flow.clone(), picker.items[picker.selected].clone())
            }
            (Some(_), Some(picker)) if picker.loaded => {
                // Nothing to pick: back out instead of getting stuck.
                self.picker = None;
                self.picker_flow = None;
                return;
            }
            _ => return,
        };
        match flow {
            PickerFlow::Machine => {
                let Some(client) = self.client.clone() else {
                    return;
                };
                self.picker_flow = Some(PickerFlow::Uart {
                    machine: item.clone(),
                });
                self.picker = Some(Picker {
                    title: format!(" Select UART on {item} "),
                    items: Vec::new(),
                    selected: 0,
                    loaded: false,
                });
                let sender = self.events.sender();
                tokio::spawn(async move {
                    match client.get_uarts(&item).await {
                        Ok(uarts) => {
                            let _ = sender.send(Event::App(AppEvent::PickerItems(uarts)));
                        }
                        Err(err) => {
                            let _ = sender.send(Event::App(AppEvent::ConnectionFailed(format!(
                                "list UARTs: {err}"
                            ))));
                        }
                    }
                });
            }
            PickerFlow::Uart { machine } => {
                let peripheral = item;
                self.picker = None;
                self.picker_flow = None;
                self.open_uart_view(PaneKind::Uart {
                    machine,
                    peripheral,
                });
            }
        }
    }
    /// Handles server-sent events from the `/proxy` bus.
    ///
    /// `uart-opened` auto-opens a view onto the new UART (like the official
    /// UI does); `renode-quitted` drops to the error screen; everything else
    /// is ignored for now.
    fn handle_bus_event(&mut self, event: EventMessage) {
        if self.screen != Screen::Main {
            return;
        }
        match event.event.as_str() {
            "uart-opened" => {
                let args: UartOpenedArgs = match serde_json::from_value(event.data) {
                    Ok(args) => args,
                    Err(_) => return,
                };
                if args.name.is_empty() || args.machine_name.is_empty() {
                    return;
                }
                let kind = PaneKind::Uart {
                    machine: args.machine_name,
                    peripheral: args.name,
                };
                // Already connected (e.g. opened via the picker): nothing to do.
                if self.backends.contains_key(&kind) {
                    return;
                }
                self.open_uart_view(kind);
            }
            "renode-quitted" => {
                self.events
                    .send(AppEvent::Disconnected("Renode quit".to_owned()));
            }
            "clear-command" => self.clear_uarts(),
            _ => {}
        }
    }

    /// Closes all UART panes and drops their backends: after `clear` the
    /// emulation (and every UART in it) is gone, so reconnecting would be
    /// pointless. Fresh UARTs auto-open again via `uart-opened`.
    /// Monitor/logs backends are untouched — their streams survive `clear`.
    fn clear_uarts(&mut self) {
        let uart_panes: Vec<PaneId> = self
            .panes
            .iter()
            .filter_map(|(id, view)| matches!(&view.kind, PaneKind::Uart { .. }).then_some(*id))
            .collect();
        for id in uart_panes {
            if let Some(outcome) = self.wm.close_pane(id) {
                self.handle_close_outcome(outcome);
            }
        }
        self.backends
            .retain(|kind, _| !matches!(kind, PaneKind::Uart { .. }));
        // The machine/UART lists such a picker shows are stale now.
        self.picker = None;
        self.picker_flow = None;
    }

    /// Opens a view onto a UART, connecting its backend on first use.
    /// A second view onto an already-connected backend shares the backend
    /// (and its full history) immediately.
    fn open_uart_view(&mut self, kind: PaneKind) {
        self.ensure_backend(kind.clone());
        self.split_with(Direction::Horizontal, kind);
    }

    /// Ensures a backend exists and its stream is opening (idempotent).
    fn ensure_backend(&mut self, kind: PaneKind) {
        if self.backends.contains_key(&kind) {
            return;
        }
        self.backends.insert(kind.clone(), Backend::new());
        self.spawn_open_task(kind);
    }

    /// Opens a backend stream in the background; the backend (and its pump)
    /// lands via [`AppEvent::BackendReady`], failures via [`AppEvent::BackendDown`].
    fn spawn_open_task(&self, kind: PaneKind) {
        let sender = self.events.sender();
        let url = self.pending_url.clone();
        tokio::spawn(async move {
            match open_stream(&url, &kind.endpoint()).await {
                Ok(socket) => {
                    let (tx, rx) = mpsc::unbounded_channel();
                    tokio::spawn(pump_stream(socket, kind.clone(), rx, sender.clone()));
                    let _ = sender.send(Event::App(AppEvent::BackendReady { kind, tx }));
                }
                Err(_) => {
                    let _ = sender.send(Event::App(AppEvent::BackendDown { kind }));
                }
            }
        });
    }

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
        // An open palette captures all keys (except the global Ctrl-C).
        if self.palette.is_some() {
            // Ctrl-B aborts the palette and arms a fresh prefix instead.
            if key_event.code == KeyCode::Char('b')
                && key_event.modifiers.contains(KeyModifiers::CONTROL)
            {
                self.palette = None;
                self.prefix_pending = true;
                return;
            }
            self.handle_palette_key(key_event);
            return;
        }
        // An open picker captures all keys (except the global Ctrl-C).
        if self.picker_flow.is_some() {
            // Ctrl-B aborts the picker and arms a fresh prefix instead.
            if key_event.code == KeyCode::Char('b')
                && key_event.modifiers.contains(KeyModifiers::CONTROL)
            {
                self.picker = None;
                self.picker_flow = None;
                self.prefix_pending = true;
                return;
            }
            self.handle_picker_key(key_event);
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
            // Ctrl-B always wins: it cancels sticky modes and arms a prefix.
            // (When a prefix is already armed this branch is unreachable, so
            // a doubled Ctrl-B still dispatches as the literal ^B command.)
            self.sticky = None;
            self.prefix_pending = true;
            return;
        }
        // Sticky follow-up modes chain movement/resizing without re-arming.
        if self.handle_sticky_key(key_event) {
            return;
        }
        // A selected group captures everything except navigation: Esc
        // descends back into it; other keys are handled by the prefix map.
        if matches!(self.wm.selection(), Focus::Group(_)) {
            if key_event.code == KeyCode::Esc {
                self.wm.focus_child();
            }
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
            && let Some(tx) = &backend.tx
        {
            // A failed send means the pump task is gone; its BackendDown
            // event will schedule a reconnect.
            if tx.send(sequence).is_ok() {
                // Typing returns this view to the live view.
                if let Some(view) = self.panes.get_mut(&focused) {
                    view.view_offset = 0;
                }
            }
        }
    }

    /// Handles the key after a `Ctrl-B` prefix (tmux-style window commands).
    ///
    /// Navigation commands arm a sticky follow-up mode so the motion can be
    /// chained without re-arming the prefix (see [`Sticky`]).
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
                self.sticky = Some(Sticky::Resize);
                return;
            }
        }
        // Shift+arrows move the focused pane i3-style (swap with a
        // sibling, relocate into a nested split, or bubble out at edges).
        if key_event.modifiers.contains(KeyModifiers::SHIFT) {
            let dir = match key_event.code {
                KeyCode::Left => Some(NavDir::Left),
                KeyCode::Right => Some(NavDir::Right),
                KeyCode::Up => Some(NavDir::Up),
                KeyCode::Down => Some(NavDir::Down),
                _ => None,
            };
            if let Some(dir) = dir {
                self.wm.move_focused(dir);
                self.sticky = Some(Sticky::Move);
                return;
            }
        }
        match key_event.code {
            // A second Ctrl-B passes a literal ^B through to the terminal.
            KeyCode::Char('b') if self.is_focused_interactive() => {
                let focused = self.wm.focused();
                if let Some(view) = self.panes.get(&focused) {
                    let kind = view.kind.clone();
                    if let Some(backend) = self.backends.get(&kind)
                        && let Some(tx) = &backend.tx
                    {
                        let _ = tx.send("\x02".to_owned());
                    }
                }
            }
            KeyCode::Left => {
                self.wm.focus_direction(NavDir::Left);
                self.arm_focus_chain();
            }
            KeyCode::Right => {
                self.wm.focus_direction(NavDir::Right);
                self.arm_focus_chain();
            }
            KeyCode::Up => {
                self.wm.focus_direction(NavDir::Up);
                self.arm_focus_chain();
            }
            KeyCode::Down => {
                self.wm.focus_direction(NavDir::Down);
                self.arm_focus_chain();
            }
            // Next pane, cycling through the active tab.
            KeyCode::Char('o') => self.focus_next_pane(),
            // Select the parent group (i3-style); repeat to climb up.
            KeyCode::Char('a') => {
                self.wm.focus_parent();
            }
            // Descend back into the selected group.
            KeyCode::Char('z') => {
                self.wm.focus_child();
            }
            // Tabs 1–9.
            KeyCode::Char(c @ '1'..='9') => {
                self.wm.set_active_tab((c as usize) - ('1' as usize));
            }
            // New tab with a fresh Monitor view.
            KeyCode::Char('c') => self.new_monitor_tab(),
            // Close the active tab.
            KeyCode::Char('&') => {
                let outcome = self.wm.close_active_tab();
                self.handle_close_outcome(outcome);
            }
            // Next / previous tab (`P` is Shift+p).
            KeyCode::Char('n') => self.wm.next_tab(),
            KeyCode::Char('P') => self.wm.prev_tab(),
            // Split side by side (`%`) or stacked (`"`).
            KeyCode::Char('%') => self.split_focused(Direction::Horizontal),
            KeyCode::Char('"') => self.split_focused(Direction::Vertical),
            // Close the focused pane.
            KeyCode::Char('x') => {
                let outcome = self.wm.close_focused();
                self.handle_close_outcome(outcome);
            }
            // Open the command palette.
            KeyCode::Char('p') => {
                self.palette = Some(PaletteState::default());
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

    /// Arms the focus-chain window: plain arrows keep moving focus for
    /// [`FOCUS_CHAIN_WINDOW`] after this keypress.
    fn arm_focus_chain(&mut self) {
        self.sticky = Some(Sticky::Focus {
            until: Instant::now() + FOCUS_CHAIN_WINDOW,
        });
    }

    /// Handles a key while a sticky follow-up mode is armed.
    ///
    /// Returns `true` when the key was consumed by the mode. Anything else
    /// clears the mode so the key falls through to normal handling.
    fn handle_sticky_key(&mut self, key_event: KeyEvent) -> bool {
        match self.sticky {
            Some(Sticky::Focus { until }) => {
                if Instant::now() >= until {
                    self.sticky = None;
                    return false;
                }
                match arrow_kind(&key_event) {
                    ArrowKind::Plain(dir) => {
                        self.wm.focus_direction(dir);
                        self.arm_focus_chain();
                        true
                    }
                    ArrowKind::Shifted(dir) => {
                        self.sticky = Some(Sticky::Move);
                        self.wm.move_focused(dir);
                        true
                    }
                    ArrowKind::Controlled(dir) => {
                        self.sticky = Some(Sticky::Resize);
                        self.wm.resize_focused(dir, RESIZE_STEP);
                        true
                    }
                    ArrowKind::None => {
                        self.sticky = None;
                        false
                    }
                }
            }
            Some(Sticky::Move) => match arrow_kind(&key_event) {
                ArrowKind::Shifted(dir) => {
                    self.wm.move_focused(dir);
                    true
                }
                ArrowKind::Controlled(dir) => {
                    self.sticky = Some(Sticky::Resize);
                    self.wm.resize_focused(dir, RESIZE_STEP);
                    true
                }
                _ => {
                    self.sticky = None;
                    false
                }
            },
            Some(Sticky::Resize) => match arrow_kind(&key_event) {
                ArrowKind::Controlled(dir) => {
                    self.wm.resize_focused(dir, RESIZE_STEP);
                    true
                }
                ArrowKind::Shifted(dir) => {
                    self.sticky = Some(Sticky::Move);
                    self.wm.move_focused(dir);
                    true
                }
                _ => {
                    self.sticky = None;
                    false
                }
            },
            None => false,
        }
    }
    /// Focuses the next pane, cycling through the active tab.
    fn focus_next_pane(&mut self) {
        let panes = self.wm.active_tab().panes();
        if let Some(pos) = panes.iter().position(|id| *id == self.wm.focused()) {
            self.wm.focus_pane(panes[(pos + 1) % panes.len()]);
        }
    }

    /// Opens a new tab with a fresh Monitor view and focuses it.
    fn new_monitor_tab(&mut self) {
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

    /// Handles keys while the command palette is open.
    fn handle_palette_key(&mut self, key_event: KeyEvent) {
        let Some(palette) = self.palette.as_mut() else {
            return;
        };
        match key_event.code {
            KeyCode::Esc => self.palette = None,
            KeyCode::Enter => self.run_palette_selection(),
            KeyCode::Up => {
                let count = match_commands(&palette.query).len();
                if count > 0 {
                    palette.selected = palette.selected.checked_sub(1).unwrap_or(count - 1);
                }
            }
            KeyCode::Down => {
                let count = match_commands(&palette.query).len();
                if count > 0 {
                    palette.selected = (palette.selected + 1) % count;
                }
            }
            KeyCode::Backspace => {
                palette.query.pop();
                palette.selected = 0;
            }
            KeyCode::Char(c)
                if !key_event.modifiers.contains(KeyModifiers::CONTROL)
                    && !key_event.modifiers.contains(KeyModifiers::ALT) =>
            {
                palette.query.push(c);
                palette.selected = 0;
            }
            _ => {}
        }
    }

    /// Runs the selected palette command, if any.
    fn run_palette_selection(&mut self) {
        let command = self.palette.as_ref().and_then(|palette| {
            match_commands(&palette.query)
                .get(palette.selected)
                .map(|(command, _)| *command)
        });
        self.palette = None;
        if let Some(command) = command {
            self.run_command(command);
        }
    }

    /// Runs a palette command (also reachable through `Ctrl-B` shortcuts).
    fn run_command(&mut self, command: Command) {
        match command {
            Command::UartConnect => self.begin_uart_picker(),
            Command::SplitHorizontal => self.split_focused(Direction::Horizontal),
            Command::SplitVertical => self.split_focused(Direction::Vertical),
            Command::ClosePane => {
                let outcome = self.wm.close_focused();
                self.handle_close_outcome(outcome);
            }
            Command::FocusNext => self.focus_next_pane(),
            Command::NewTab => self.new_monitor_tab(),
            Command::CloseTab => {
                let outcome = self.wm.close_active_tab();
                self.handle_close_outcome(outcome);
            }
            Command::NextTab => self.wm.next_tab(),
            Command::PrevTab => self.wm.prev_tab(),
        }
    }

    /// Whether the focused pane forwards keystrokes to its stream.
    /// Only a directly selected interactive pane does; a selected group
    /// never captures typing.
    fn is_focused_interactive(&self) -> bool {
        matches!(self.wm.selection(), Focus::Pane(_))
            && self
                .panes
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
    /// Ignored while a popup (picker, palette) is open.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.screen != Screen::Main || self.picker_flow.is_some() || self.palette.is_some() {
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

    /// Focuses a pane; switching panes leaves keyboard scrollback mode
    /// and cancels sticky chaining.
    fn focus_pane(&mut self, pane: PaneId) {
        if self.wm.focused() != pane {
            self.wm.focus_pane(pane);
            self.scroll_mode = false;
            self.sticky = None;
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

/// Arrow-key classification for sticky chaining: plain arrows move focus,
/// `Shift`+arrows move panes, `Ctrl`+arrows resize. Anything else (including
/// `Alt` combinations) is not part of chaining.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArrowKind {
    Plain(NavDir),
    Shifted(NavDir),
    Controlled(NavDir),
    None,
}

fn arrow_kind(key_event: &KeyEvent) -> ArrowKind {
    let dir = match key_event.code {
        KeyCode::Left => NavDir::Left,
        KeyCode::Right => NavDir::Right,
        KeyCode::Up => NavDir::Up,
        KeyCode::Down => NavDir::Down,
        _ => return ArrowKind::None,
    };
    let mods = key_event.modifiers;
    if mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::SHIFT) {
        ArrowKind::Controlled(dir)
    } else if mods.contains(KeyModifiers::SHIFT) && !mods.contains(KeyModifiers::CONTROL) {
        ArrowKind::Shifted(dir)
    } else if mods.is_empty() {
        ArrowKind::Plain(dir)
    } else {
        ArrowKind::None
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

/// Background task: connects the proxy session and forwards server events
/// into the main loop. Backend streams open separately (see
/// [`App::spawn_open_task`]) so a dead stream never kills the session.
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
    // Forward server-sent events (e.g. `uart-opened`) into the main loop.
    let mut bus = client.subscribe_events();
    let bus_sender = sender.clone();
    tokio::spawn(async move {
        loop {
            match bus.recv().await {
                Ok(event) => {
                    let _ = bus_sender.send(Event::App(AppEvent::BusEvent(event)));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
    send(AppEvent::Connected { generation, client });
}

/// Pumps one backend stream both ways: remote output into the main loop,
/// local keystrokes into the socket. A closed socket reports
/// [`AppEvent::BackendDown`] so the app can reconnect instead of dying;
/// a dropped input channel (closed backend) exits quietly.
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
                        let _ = sender.send(Event::App(AppEvent::TermData {
                            backend: backend.clone(),
                            chunk,
                        }));
                    }
                    _ => {
                        let _ = sender.send(Event::App(AppEvent::BackendDown {
                            kind: backend.clone(),
                        }));
                        break;
                    }
                }
            }
            outgoing = input.recv() => {
                match outgoing {
                    Some(text) => {
                        if socket.send_text(&text).await.is_err() {
                            let _ = sender.send(Event::App(AppEvent::BackendDown {
                                kind: backend.clone(),
                            }));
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

    fn shift(key: KeyCode) -> KeyEvent {
        KeyEvent::new(key, KeyModifiers::SHIFT)
    }

    fn ctrl(key: KeyCode) -> KeyEvent {
        KeyEvent::new(key, KeyModifiers::CONTROL)
    }

    #[tokio::test]
    async fn sticky_focus_chains_within_timeout() {
        let (mut app, _rx) = two_pane_app();
        // Ctrl-B Right moves focus and arms the 0.2s chain window.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Right));
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Focus { .. })));
        // A plain arrow inside the window keeps moving focus...
        app.handle_key_events(key(KeyCode::Left));
        assert_eq!(
            app.wm.focused(),
            app.panes
                .iter()
                .find_map(|(id, view)| { (view.kind == PaneKind::Monitor).then_some(*id) })
                .unwrap()
        );
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Focus { .. })));
        // ...while Ctrl-B cancels the chain and arms a fresh prefix.
        app.handle_key_events(ctrl_b());
        assert!(app.sticky.is_none());
        assert!(app.prefix_pending);
    }

    #[tokio::test]
    async fn sticky_focus_expires_back_to_terminal() {
        let (mut app, mut monitor_rx) = two_pane_app();
        // Ctrl-B Left with no left neighbor keeps focus but arms the chain.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Left));
        assert!(app.sticky.is_some());
        // Simulate the timeout lapsing (avoids a real sleep in tests).
        app.sticky = Some(Sticky::Focus {
            until: Instant::now() - Duration::from_secs(1),
        });
        // Past the window, arrows go to the terminal again.
        app.handle_key_events(key(KeyCode::Left));
        assert!(app.sticky.is_none());
        assert_eq!(monitor_rx.try_recv(), Ok("\x1b[D".to_owned()));
    }

    #[tokio::test]
    async fn sticky_move_chains_while_shift_held() {
        let (mut app, _rx) = two_pane_app();
        let left = app.wm.focused();
        // Ctrl-B Shift+Right swaps and arms move mode.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(shift(KeyCode::Right));
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Move)));
        // Shift+Left swaps back; the mode stays armed.
        app.handle_key_events(shift(KeyCode::Left));
        assert_eq!(app.wm.focused(), left);
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Move)));
        // A plain arrow ends the chain (and goes to the terminal).
        app.handle_key_events(key(KeyCode::Left));
        assert!(app.sticky.is_none());
    }

    #[tokio::test]
    async fn sticky_modes_chain_into_each_other() {
        let (mut app, _rx) = two_pane_app();
        // Move mode…
        app.handle_key_events(ctrl_b());
        app.handle_key_events(shift(KeyCode::Right));
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Move)));
        // …Ctrl+arrows switch straight into resize mode…
        app.handle_key_events(ctrl(KeyCode::Right));
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Resize)));
        // …and Shift+arrows switch back to move mode.
        app.handle_key_events(shift(KeyCode::Left));
        assert!(matches!(app.sticky, Some(crate::app::Sticky::Move)));
    }

    /// Recomputes layout like the main loop does before every frame.
    fn relayout(app: &mut App) {
        let panes = crate::ui::main_layout(app.last_area).panes;
        app.wm.layout(panes);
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
        app.backends.insert(
            PaneKind::Monitor,
            Backend {
                tx: Some(monitor_tx),
                state: BackendState::Live,
                ..Backend::new()
            },
        );
        app.backends.insert(
            PaneKind::Logs,
            Backend {
                tx: Some(logs_tx),
                state: BackendState::Live,
                ..Backend::new()
            },
        );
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
    async fn picker_navigates_wraps_and_cancels() {
        let (mut app, _rx) = two_pane_app();
        app.picker_flow = Some(PickerFlow::Machine);
        app.picker = Some(Picker {
            title: " Select machine ".to_owned(),
            items: vec!["m1".to_owned(), "m2".to_owned()],
            selected: 0,
            loaded: true,
        });

        // Down wraps around the list.
        app.handle_key_events(key(KeyCode::Down));
        app.handle_key_events(key(KeyCode::Down));
        assert_eq!(app.picker.as_ref().unwrap().selected, 0);
        app.handle_key_events(key(KeyCode::Up));
        assert_eq!(app.picker.as_ref().unwrap().selected, 1);

        // Esc closes without side effects.
        app.handle_key_events(key(KeyCode::Esc));
        assert!(app.picker.is_none());
        assert!(app.picker_flow.is_none());
    }

    #[tokio::test]
    async fn palette_runs_split_and_uart_needs_a_client() {
        let (mut app, _rx) = two_pane_app();
        let panes_before = app.panes.len();

        // Ctrl-B p opens the palette; typing filters it.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('p')));
        assert!(app.palette.is_some());
        for c in "split".chars() {
            app.handle_key_events(key(KeyCode::Char(c)));
        }
        assert_eq!(app.palette.as_ref().unwrap().query, "split");

        // Enter runs the top match (split) without any network.
        app.handle_key_events(key(KeyCode::Enter));
        assert!(app.palette.is_none());
        assert_eq!(app.panes.len(), panes_before + 1);

        // The UART command without a client opens nothing.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('p')));
        for c in "uart".chars() {
            app.handle_key_events(key(KeyCode::Char(c)));
        }
        app.handle_key_events(key(KeyCode::Enter));
        assert!(app.palette.is_none());
        assert!(app.picker_flow.is_none());
    }

    #[tokio::test]
    async fn uart_confirm_reuses_existing_backend() {
        let (mut app, _rx) = two_pane_app();
        let (uart_tx, _uart_rx) = mpsc::unbounded_channel();
        let uart = PaneKind::Uart {
            machine: "m".to_owned(),
            peripheral: "uart0".to_owned(),
        };
        app.backends.insert(
            uart.clone(),
            Backend {
                tx: Some(uart_tx),
                state: BackendState::Live,
                ..Backend::new()
            },
        );
        let panes_before = app.panes.len();

        app.picker_flow = Some(PickerFlow::Uart {
            machine: "m".to_owned(),
        });
        app.picker = Some(Picker {
            title: " Select UART on m ".to_owned(),
            items: vec!["uart0".to_owned()],
            selected: 0,
            loaded: true,
        });
        app.handle_key_events(key(KeyCode::Enter));

        // Picker closed, no new connection, new view shares the backend.
        assert!(app.picker.is_none());
        assert_eq!(app.backends.len(), 3);
        assert_eq!(app.panes.len(), panes_before + 1);
        assert!(
            app.panes.values().any(|view| view.kind == uart),
            "new view shows the picked UART"
        );
    }

    #[tokio::test]
    async fn picker_enter_on_empty_list_backs_out() {
        let (mut app, _rx) = two_pane_app();
        // Loaded but empty (e.g. no machines on the server): Enter must
        // close the picker instead of leaving the user stuck.
        app.picker_flow = Some(PickerFlow::Machine);
        app.picker = Some(Picker {
            title: " Select machine ".to_owned(),
            items: Vec::new(),
            selected: 0,
            loaded: true,
        });
        app.handle_key_events(key(KeyCode::Enter));
        assert!(app.picker.is_none());
        assert!(app.picker_flow.is_none());

        // While still loading, Enter is a no-op.
        app.picker_flow = Some(PickerFlow::Machine);
        app.picker = Some(Picker {
            title: " Select machine ".to_owned(),
            items: Vec::new(),
            selected: 0,
            loaded: false,
        });
        app.handle_key_events(key(KeyCode::Enter));
        assert!(app.picker.is_some());
    }

    #[tokio::test]
    async fn uart_opened_event_auto_opens_view() {
        let (mut app, _rx) = two_pane_app();
        let panes_before = app.panes.len();
        app.handle_app_event(AppEvent::BusEvent(EventMessage {
            version: "1.11.0".to_owned(),
            event: "uart-opened".to_owned(),
            data: serde_json::json!({ "name": "uart0", "machineName": "m" }),
        }));
        // A new view appears immediately; the backend connects async.
        assert_eq!(app.panes.len(), panes_before + 1);
        assert!(
            app.panes.values().any(|view| view.kind
                == PaneKind::Uart {
                    machine: "m".to_owned(),
                    peripheral: "uart0".to_owned()
                }),
            "auto-opened UART view exists"
        );
    }

    #[tokio::test]
    async fn uart_opened_event_ignored_when_already_connected() {
        let (mut app, _rx) = two_pane_app();
        let (uart_tx, _uart_rx) = mpsc::unbounded_channel();
        app.backends.insert(
            PaneKind::Uart {
                machine: "m".to_owned(),
                peripheral: "uart0".to_owned(),
            },
            Backend {
                tx: Some(uart_tx),
                state: BackendState::Live,
                ..Backend::new()
            },
        );
        let panes_before = app.panes.len();
        app.handle_app_event(AppEvent::BusEvent(EventMessage {
            version: "1.11.0".to_owned(),
            event: "uart-opened".to_owned(),
            data: serde_json::json!({ "name": "uart0", "machineName": "m" }),
        }));
        assert_eq!(app.panes.len(), panes_before);
    }

    #[tokio::test]
    async fn uart_opened_event_ignores_garbage() {
        let (mut app, _rx) = two_pane_app();
        let panes_before = app.panes.len();
        // Unknown event.
        app.handle_app_event(AppEvent::BusEvent(EventMessage {
            version: "1.11.0".to_owned(),
            event: "something-else".to_owned(),
            data: serde_json::json!({}),
        }));
        // Missing fields.
        app.handle_app_event(AppEvent::BusEvent(EventMessage {
            version: "1.11.0".to_owned(),
            event: "uart-opened".to_owned(),
            data: serde_json::json!({ "name": "uart0" }),
        }));
        assert_eq!(app.panes.len(), panes_before);
    }

    #[tokio::test]
    async fn prefix_shift_arrow_moves_pane_i3_style() {
        let (mut app, _rx) = two_pane_app();
        let left = pane_of(&app, PaneKind::Monitor);
        // Shift+Right swaps with the direct sibling; focus follows content.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.wm.focused(), left);
        let panes = app.wm.active_tab().panes();
        assert_eq!(panes[1], left);
    }

    #[tokio::test]
    async fn group_select_split_close() {
        let (mut app, _rx) = two_pane_app();
        // Focus Logs, split it stacked: [Monitor | [Logs / Logs]].
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Right));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('"')));
        assert_eq!(app.panes.len(), 3);

        // Ctrl-B a selects the parent group (the right column).
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('a')));
        let members = match app.wm.selection() {
            Focus::Group(gid) => app.wm.active_tab().group_panes(gid),
            Focus::Pane(_) => panic!("expected a group selection"),
        };
        assert_eq!(members.len(), 2);

        // Esc descends back into a pane.
        app.handle_key_events(key(KeyCode::Esc));
        assert!(matches!(app.wm.selection(), Focus::Pane(_)));

        // Re-select and close the whole group at once.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('a')));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('x')));
        assert_eq!(app.panes.len(), 1);
        assert!(matches!(app.wm.selection(), Focus::Pane(_)));
    }

    #[tokio::test]
    async fn group_split_wraps_and_move_relocates() {
        let (mut app, _rx) = two_pane_app();
        app.last_area = Rect::new(0, 0, 100, 40);
        let monitor = app.wm.focused();
        // Focus Logs, split it stacked: [Monitor | [Logs / Logs2]].
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Right));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('"')));
        let logs2 = app.wm.focused();
        relayout(&mut app);
        // Select the right column, then wrap it side by side.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('a')));
        assert!(matches!(app.wm.selection(), Focus::Group(_)));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('%')));
        let wrapped = app.wm.focused();
        assert_eq!(app.panes.len(), 4);
        relayout(&mut app);

        // Select the column again (focus a member, then parent).
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Left));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('a')));
        let column = match app.wm.selection() {
            Focus::Group(gid) => gid,
            Focus::Pane(_) => panic!("expected a group"),
        };
        let members = app.wm.active_tab().group_panes(column);
        assert_eq!(members.len(), 2);
        assert!(members.contains(&logs2));

        // Move the column left, next to Monitor.
        app.handle_key_events(ctrl_b());
        app.handle_key_events(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert!(matches!(app.wm.selection(), Focus::Group(_)));

        let areas = app.wm.layout(Rect::new(0, 0, 100, 40));
        let rect_of = |id: PaneId| areas.iter().find(|(pid, _)| *pid == id).unwrap().1;
        // Column shifted left next to Monitor; wrapped pane stays right.
        assert_eq!(rect_of(members[0]), Rect::new(25, 0, 25, 20));
        assert_eq!(rect_of(members[1]), Rect::new(25, 20, 25, 20));
        assert_eq!(rect_of(monitor), Rect::new(0, 0, 25, 40));
        assert_eq!(rect_of(wrapped), Rect::new(50, 0, 50, 40));
    }

    #[tokio::test]
    async fn backend_down_keeps_history_and_schedules_retry() {
        let (mut app, _rx) = two_pane_app();
        let feed: String = (0..30).map(|i| format!("line {i}\r\n")).collect();
        app.handle_app_event(AppEvent::TermData {
            backend: PaneKind::Monitor,
            chunk: feed,
        });
        let history = app.backends[&PaneKind::Monitor]
            .parser
            .screen()
            .scrollback_len();
        assert!(history > 0);

        // Stream drops (e.g. `clear` on the server): history stays, retry scheduled.
        app.handle_app_event(AppEvent::BackendDown {
            kind: PaneKind::Monitor,
        });
        let backend = &app.backends[&PaneKind::Monitor];
        assert!(matches!(backend.state, BackendState::Down { .. }));
        assert!(backend.tx.is_none());
        assert_eq!(
            backend.parser.screen().scrollback_len(),
            history,
            "scrollback survives the disconnect"
        );

        // Tick before the backoff elapses does nothing.
        app.tick();
        assert!(matches!(
            app.backends[&PaneKind::Monitor].state,
            BackendState::Down { .. }
        ));
    }

    #[tokio::test]
    async fn backend_ready_restores_live_stream() {
        let (mut app, _rx) = two_pane_app();
        app.handle_app_event(AppEvent::BackendDown {
            kind: PaneKind::Monitor,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        app.handle_app_event(AppEvent::BackendReady {
            kind: PaneKind::Monitor,
            tx,
        });
        let backend = &app.backends[&PaneKind::Monitor];
        assert!(matches!(backend.state, BackendState::Live));
        assert!(backend.tx.is_some());
    }

    #[tokio::test]
    async fn tick_retries_expired_backends() {
        let (mut app, _rx) = two_pane_app();
        // Force the backoff to have elapsed already.
        app.handle_app_event(AppEvent::BackendDown {
            kind: PaneKind::Monitor,
        });
        if let Some(backend) = app.backends.get_mut(&PaneKind::Monitor) {
            backend.state = BackendState::Down {
                failures: 1,
                retry_at: std::time::Instant::now() - std::time::Duration::from_secs(1),
            };
        }
        // Needs a (connected-looking) client to attempt the retry.
        app.client = None;
        app.tick();
        // No client: no retry attempted, stays Down.
        assert!(matches!(
            app.backends[&PaneKind::Monitor].state,
            BackendState::Down { .. }
        ));
    }

    #[tokio::test]
    async fn clear_command_closes_uart_panes_and_backends() {
        let (mut app, _rx) = two_pane_app();
        // Open a UART view, then split it: two views, one shared backend.
        app.picker_flow = Some(PickerFlow::Uart {
            machine: "m".to_owned(),
        });
        app.picker = Some(Picker {
            title: " Select UART on m ".to_owned(),
            items: vec!["uart0".to_owned()],
            selected: 0,
            loaded: true,
        });
        app.handle_key_events(key(KeyCode::Enter));
        app.handle_key_events(ctrl_b());
        app.handle_key_events(key(KeyCode::Char('%')));
        let uart_views = app
            .panes
            .values()
            .filter(|view| matches!(view.kind, PaneKind::Uart { .. }))
            .count();
        assert_eq!(uart_views, 2);
        assert!(
            app.backends
                .keys()
                .any(|k| matches!(k, PaneKind::Uart { .. }))
        );

        // `clear` on the server: UART views go away, backends are dropped
        // (no pointless reconnect loop), monitor/logs survive untouched.
        app.handle_app_event(AppEvent::BusEvent(EventMessage {
            version: "1.11.0".to_owned(),
            event: "clear-command".to_owned(),
            data: serde_json::json!({}),
        }));
        assert!(
            app.panes
                .values()
                .all(|view| !matches!(view.kind, PaneKind::Uart { .. })),
            "no UART views left"
        );
        assert!(
            app.backends
                .keys()
                .all(|kind| !matches!(kind, PaneKind::Uart { .. })),
            "no UART backends left"
        );
        assert!(app.backends.contains_key(&PaneKind::Monitor));
        assert!(app.backends.contains_key(&PaneKind::Logs));
        assert_eq!(app.panes.len(), 2);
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
