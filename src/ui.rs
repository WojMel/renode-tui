use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Flex, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Widget, Wrap},
};

use crate::app::{App, Pane, Screen};

/// Braille spinner frames for the connecting screen.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

impl Widget for &App {
    fn render(self, area: Rect, buf: &mut Buffer) {
        match self.screen {
            Screen::Prompt => render_prompt(self, area, buf),
            Screen::Connecting => render_connecting(self, area, buf),
            Screen::Main => render_main(self, area, buf),
            Screen::Error => render_error(self, area, buf),
        }
    }
}

/// Outer areas of the Monitor (left) and Logs (right) panes.
pub fn pane_areas(area: Rect) -> (Rect, Rect) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(area);
    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(outer[0]);
    (panes[0], panes[1])
}

/// Usable terminal size (cols, rows) inside a bordered pane area.
pub fn inner_size(area: Rect) -> (u16, u16) {
    (
        area.width.saturating_sub(2).max(1),
        area.height.saturating_sub(2).max(1),
    )
}

fn render_prompt(app: &App, area: Rect, buf: &mut Buffer) {
    let popup = centered(area, 70, 7);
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

fn render_connecting(app: &App, area: Rect, buf: &mut Buffer) {
    let popup = centered(area, 70, 5);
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

fn render_error(app: &App, area: Rect, buf: &mut Buffer) {
    let popup = centered(area, 70, 9);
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

fn render_main(app: &App, area: Rect, buf: &mut Buffer) {
    let (monitor_area, logs_area) = pane_areas(area);
    let status_area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(area)[1];

    render_terminal(
        app.monitor.screen(),
        " Monitor ",
        app.focus == Pane::Monitor,
        true,
        monitor_area,
        buf,
    );
    render_terminal(
        app.logs.screen(),
        " Renode Logs ",
        app.focus == Pane::Logs,
        false,
        logs_area,
        buf,
    );

    let focus = match app.focus {
        Pane::Monitor => "Monitor",
        Pane::Logs => "Logs",
    };
    let hints = if app.scroll_mode {
        "SCROLL: ↑↓/PgUp/PgDn navigate, q/Esc/Enter exits ".to_owned()
    } else if app.prefix_pending {
        "PREFIX: ←/→/o/1/2 select pane, PgUp scrolls, Ctrl-B sends ^B, Esc cancels ".to_owned()
    } else {
        "Ctrl-B: prefix │ type: terminal │ Ctrl-C: quit ".to_owned()
    };
    let status = Paragraph::new(format!(" {} │ focus: {focus} │ {hints}", app.pending_url))
        .style(Style::default().fg(Color::DarkGray));
    status.render(status_area, buf);
}

/// Renders one terminal pane; `editable` panes show the cursor when focused.
fn render_terminal(
    screen: &vt100::Screen,
    title: &str,
    focused: bool,
    editable: bool,
    area: Rect,
    buf: &mut Buffer,
) {
    let border = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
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
