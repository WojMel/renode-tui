use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Flex, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph, Widget, Wrap},
};

use crate::app::{App, BackendState, Screen};

/// Braille spinner frames for the connecting screen.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

impl Widget for &mut App {
    fn render(self, area: Rect, buf: &mut Buffer) {
        match self.screen {
            Screen::Prompt => render_prompt(self, area, buf),
            Screen::Connecting => render_connecting(self, area, buf),
            Screen::Main => render_main(self, area, buf),
            Screen::Error => render_error(self, area, buf),
        }
    }
}

/// Outer areas of the Main screen: tab bar, panes, and status line.
pub struct MainLayout {
    pub tabs: Rect,
    pub panes: Rect,
    pub status: Rect,
}

/// Splits the terminal area into tab bar, panes, and status line.
pub fn main_layout(area: Rect) -> MainLayout {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);
    MainLayout {
        tabs: rows[0],
        panes: rows[1],
        status: rows[2],
    }
}

/// Usable terminal size (cols, rows) inside a bordered pane area.
pub fn inner_size(area: Rect) -> (u16, u16) {
    (
        area.width.saturating_sub(2).max(1),
        area.height.saturating_sub(2).max(1),
    )
}

fn render_prompt(app: &mut App, area: Rect, buf: &mut Buffer) {
    let popup = centered(area, 70, 7);
    Clear.render(popup, buf);
    let block = Block::bordered()
        .title(" Connect to Renode ")
        .title_alignment(Alignment::Center)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    block.render(popup, buf);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(inner);

    let before: String = app.url_input.chars().take(app.cursor).collect();
    let cursor_char: String = app
        .url_input
        .chars()
        .nth(app.cursor)
        .map_or_else(|| " ".to_owned(), |c| c.to_string());
    let after: String = app.url_input.chars().skip(app.cursor + 1).collect();
    let input = Paragraph::new(Line::from(vec![
        Span::raw(before),
        Span::styled(
            cursor_char,
            Style::default().add_modifier(Modifier::REVERSED),
        ),
        Span::raw(after),
    ]))
    .block(
        Block::bordered()
            .title(" Server URL ")
            .border_type(BorderType::Rounded),
    );
    input.render(chunks[0], buf);

    let help = Paragraph::new("Enter: connect   Esc: quit")
        .alignment(Alignment::Center)
        .style(Style::default().fg(Color::DarkGray));
    help.render(chunks[1], buf);
}

fn render_connecting(app: &mut App, area: Rect, buf: &mut Buffer) {
    let popup = centered(area, 70, 5);
    Clear.render(popup, buf);
    let frame = SPINNER[app.spinner % SPINNER.len()];
    let block = Block::bordered()
        .title(" Connecting ")
        .title_alignment(Alignment::Center)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(popup);
    block.render(popup, buf);

    let text = Paragraph::new(vec![
        Line::from(format!("{frame} {}", app.pending_url)),
        Line::from(""),
        Line::from(Span::styled(
            "Esc: cancel",
            Style::default().fg(Color::DarkGray),
        )),
    ])
    .alignment(Alignment::Center);
    text.render(inner, buf);
}

fn render_error(app: &mut App, area: Rect, buf: &mut Buffer) {
    let popup = centered(area, 70, 9);
    Clear.render(popup, buf);
    let block = Block::bordered()
        .title(" Connection failed ")
        .title_alignment(Alignment::Center)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Red));
    let inner = block.inner(popup);
    block.render(popup, buf);

    let text = Paragraph::new(vec![
        Line::from(app.error_message.as_str()),
        Line::from(""),
        Line::from(Span::styled(
            "Enter: retry   Esc: edit URL",
            Style::default().fg(Color::DarkGray),
        )),
    ])
    .alignment(Alignment::Center)
    .wrap(Wrap { trim: true });
    text.render(inner, buf);
}

fn render_main(app: &mut App, area: Rect, buf: &mut Buffer) {
    let layout = main_layout(area);
    render_tab_bar(app, layout.tabs, buf);
    // Panes of the selected group get a distinct border.
    let grouped: std::collections::HashSet<renode_tui_wm::PaneId> = match app.wm.selection() {
        renode_tui_wm::Focus::Group(gid) => {
            app.wm.active_tab().group_panes(gid).into_iter().collect()
        }
        renode_tui_wm::Focus::Pane(_) => std::collections::HashSet::new(),
    };
    for (id, rect) in app.wm.cached_layout() {
        let view = app.panes.get(&id).cloned();
        let Some(view) = view else {
            // View without content yet: reserve the space.
            render_placeholder(rect, buf);
            continue;
        };
        let Some(backend) = app.backends.get_mut(&view.kind) else {
            render_placeholder(rect, buf);
            continue;
        };
        // Each pane shows the shared backend at its own scrollback offset.
        let max = backend.parser.screen().scrollback_len();
        backend
            .parser
            .screen_mut()
            .set_scrollback(view.view_offset.min(max));
        let show_cursor = view.view_offset == 0 && app.wm.focused() == id;
        let border = if app.wm.focused() == id {
            Style::default().fg(Color::Cyan)
        } else if grouped.contains(&id) {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let title = match backend.state {
            BackendState::Live => view.kind.title(),
            _ => format!("{} (reconnecting…)", view.kind.title().trim()),
        };
        render_terminal(
            backend.parser.screen(),
            &title,
            app.wm.focused() == id,
            view.kind.is_interactive() && show_cursor,
            rect,
            buf,
            border,
        );
    }
    render_status(app, layout.status, buf);
    if app.picker.is_some() {
        render_picker(app, area, buf);
    }
    if app.palette.is_some() {
        render_palette(app, area, buf);
    }
}

fn render_tab_bar(app: &mut App, area: Rect, buf: &mut Buffer) {
    Clear.render(area, buf);
    let mut spans = Vec::new();
    for (index, tab) in app.wm.tabs().iter().enumerate() {
        let label = format!(" {}:{} ", index + 1, tab.name);
        if index == app.wm.active_index() {
            spans.push(Span::styled(
                label,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ));
        } else {
            spans.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
        }
    }
    spans.push(Span::styled(
        "  Ctrl-B c: new tab".to_owned(),
        Style::default().fg(Color::DarkGray),
    ));
    Paragraph::new(Line::from(spans)).render(area, buf);
}

fn render_picker(app: &mut App, area: Rect, buf: &mut Buffer) {
    let Some(picker) = app.picker.clone() else {
        return;
    };
    let height =
        (picker.items.len().max(1) + 4).min(area.height.saturating_sub(4).max(5) as usize) as u16;
    let popup = centered(area, 60, height);
    Clear.render(popup, buf);
    let block = Block::bordered()
        .title(picker.title.as_str())
        .title_alignment(Alignment::Center)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    block.render(popup, buf);

    if picker.items.is_empty() {
        let message = if picker.loaded {
            "nothing here — Enter/Esc to go back"
        } else {
            "loading…"
        };
        Paragraph::new(message)
            .alignment(Alignment::Center)
            .style(Style::default().fg(Color::DarkGray))
            .render(inner, buf);
        return;
    }
    let lines: Vec<Line> = picker
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            if index == picker.selected {
                Line::from(Span::styled(
                    format!("> {item}"),
                    Style::default().add_modifier(Modifier::REVERSED),
                ))
            } else {
                Line::from(format!("  {item}"))
            }
        })
        .collect();
    Paragraph::new(lines).render(inner, buf);
}

fn render_palette(app: &mut App, area: Rect, buf: &mut Buffer) {
    use crate::palette::match_commands;

    let Some(palette) = app.palette.clone() else {
        return;
    };
    let matches = match_commands(&palette.query);
    let shown = matches.len().min(8);
    let height = (shown + 4).clamp(5, 12) as u16;
    let popup = centered(area, 70, height);
    Clear.render(popup, buf);
    let block = Block::bordered()
        .title(" Command Palette ")
        .title_alignment(Alignment::Center)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);
    block.render(popup, buf);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(inner);
    let input = Line::from(vec![
        Span::raw(format!("> {}", palette.query)),
        Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
    ]);
    Paragraph::new(input).render(chunks[0], buf);

    let lines: Vec<Line> = matches
        .into_iter()
        .take(8)
        .enumerate()
        .map(|(index, (command, _))| {
            let row = format!("  {}  {}", command.title(), command.hint());
            if index == palette.selected {
                Line::from(Span::styled(
                    row,
                    Style::default().add_modifier(Modifier::REVERSED),
                ))
            } else {
                Line::from(Span::styled(row, Style::default().fg(Color::DarkGray)))
            }
        })
        .collect();
    Paragraph::new(lines).render(chunks[1], buf);
}

fn render_placeholder(area: Rect, buf: &mut Buffer) {
    Clear.render(area, buf);
    let block = Block::bordered()
        .title(" ○ opening… ")
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    block.render(area, buf);
    Paragraph::new("connecting…")
        .alignment(Alignment::Center)
        .style(Style::default().fg(Color::DarkGray))
        .render(inner, buf);
}

fn render_status(app: &mut App, area: Rect, buf: &mut Buffer) {
    Clear.render(area, buf);
    let focus = match app.wm.selection() {
        renode_tui_wm::Focus::Pane(_) => app
            .panes
            .get(&app.wm.focused())
            .map(|view| view.kind.name())
            .unwrap_or_else(|| "…".to_owned()),
        renode_tui_wm::Focus::Group(gid) => {
            format!(
                "Group ({} panes)",
                app.wm.active_tab().group_panes(gid).len()
            )
        }
    };
    let hints = if app.scroll_mode {
        "SCROLL: ↑↓/PgUp/PgDn navigate, q/Esc/Enter exits ".to_owned()
    } else if app.prefix_pending {
        "PREFIX: ←→↑↓ focus, a/z group, %/\" split, x close, c tab, p commands, PgUp scroll, Esc cancels".to_owned()
    } else if let Some(sticky) = &app.sticky {
        let mode = match sticky {
            crate::app::Sticky::Focus { .. } => "FOCUS (arrows)",
            crate::app::Sticky::Move => "MOVE (Shift+arrows)",
            crate::app::Sticky::Resize => "RESIZE (Ctrl+arrows)",
        };
        format!("{mode} │ Ctrl-B: prefix │ type: terminal │ Ctrl-C: quit ")
    } else {
        "Ctrl-B: prefix │ type: terminal │ Ctrl-C: quit ".to_owned()
    };
    let status = Paragraph::new(format!(" {} │ {focus} │ {hints}", app.pending_url))
        .style(Style::default().fg(Color::DarkGray));
    status.render(area, buf);
}

/// Renders one terminal pane; `editable` panes show the cursor when focused.
fn render_terminal(
    screen: &vt100::Screen,
    title: &str,
    focused: bool,
    editable: bool,
    area: Rect,
    buf: &mut Buffer,
    border: Style,
) {
    let block = Block::bordered()
        .title(title)
        .border_type(BorderType::Rounded)
        .border_style(border);
    let inner = block.inner(area);
    block.render(area, buf);

    for row in 0..inner.height {
        for col in 0..inner.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            // Wide characters occupy two cells; the continuation carries no content.
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = Style::default()
                .fg(vt_color(cell.fgcolor()))
                .bg(vt_color(cell.bgcolor()));
            if cell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if cell.dim() {
                style = style.add_modifier(Modifier::DIM);
            }
            if cell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            if cell.inverse() {
                style = style.add_modifier(Modifier::REVERSED);
            }
            let symbol = if cell.has_contents() {
                cell.contents()
            } else {
                " "
            };
            buf[(inner.x + col, inner.y + row)]
                .set_symbol(symbol)
                .set_style(style);
        }
    }

    if editable && focused && !screen.hide_cursor() {
        let (cursor_row, cursor_col) = screen.cursor_position();
        if cursor_row < inner.height && cursor_col < inner.width {
            let cell = &mut buf[(inner.x + cursor_col, inner.y + cursor_row)];
            cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
        }
    }
}

/// Maps terminal palette colors onto ratatui colors.
fn vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
    }
}

/// Centers a popup of `width` columns by `height` rows.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width.saturating_sub(2)).max(10);
    let height = height.min(area.height.saturating_sub(2)).max(3);
    let horizontal = Layout::horizontal([Constraint::Length(width)]).flex(Flex::Center);
    let vertical = Layout::vertical([Constraint::Length(height)]).flex(Flex::Center);
    let [popup] = vertical.areas(area);
    let [popup] = horizontal.areas(popup);
    popup
}
