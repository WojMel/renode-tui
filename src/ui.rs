use std::collections::VecDeque;

use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Flex, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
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
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(area);

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(outer[0]);

    render_monitor(app, panes[0], buf);
    render_logs(app, panes[1], buf);
    render_status(app, outer[1], buf);
}

fn render_monitor(app: &App, area: Rect, buf: &mut Buffer) {
    let focused = app.focus == Pane::Monitor;
    let border = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(3)])
        .split(area);

    let output_height = chunks[0].height.saturating_sub(2) as usize;
    let output = Paragraph::new(Text::from(visible(
        &app.monitor_lines,
        app.monitor_scroll,
        output_height,
    )))
    .block(
        Block::bordered()
            .title(" Monitor ")
            .border_type(BorderType::Rounded)
            .border_style(border),
    )
    .wrap(Wrap { trim: false });
    output.render(chunks[0], buf);

    let input = Paragraph::new(app.monitor_input.as_str()).block(
        Block::bordered()
            .title(if focused {
                " Input (Enter to send) "
            } else {
                " Input "
            })
            .border_type(BorderType::Rounded)
            .border_style(border),
    );
    input.render(chunks[1], buf);
}

fn render_logs(app: &App, area: Rect, buf: &mut Buffer) {
    let focused = app.focus == Pane::Logs;
    let border = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let output_height = area.height.saturating_sub(2) as usize;
    let output = Paragraph::new(Text::from(visible(
        &app.logs_lines,
        app.logs_scroll,
        output_height,
    )))
    .block(
        Block::bordered()
            .title(" Renode Logs ")
            .border_type(BorderType::Rounded)
            .border_style(border),
    )
    .wrap(Wrap { trim: false });
    output.render(area, buf);
}

fn render_status(app: &App, area: Rect, buf: &mut Buffer) {
    let focus = match app.focus {
        Pane::Monitor => "Monitor",
        Pane::Logs => "Logs",
    };
    let status = Paragraph::new(format!(
        " {} │ focus: {focus} │ Tab: switch pane │ ↑↓/PgUp/PgDn: scroll │ Enter: send │ Ctrl-C: quit ",
        app.pending_url
    ))
    .style(Style::default().fg(Color::DarkGray));
    status.render(area, buf);
}

/// Returns the lines visible in a pane of `height` rows with `scroll` lines
/// of backscroll (`0` follows the newest output).
fn visible(lines: &VecDeque<String>, scroll: usize, height: usize) -> Vec<Line<'_>> {
    if height == 0 || lines.is_empty() {
        return Vec::new();
    }
    let scroll = scroll.min(lines.len());
    let bottom = lines.len() - scroll;
    let top = bottom.saturating_sub(height);
    lines
        .range(top..bottom)
        .map(String::as_str)
        .map(Line::from)
        .collect()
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
