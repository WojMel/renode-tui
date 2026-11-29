use crossterm::event::{DisableMouseCapture, EnableMouseCapture};

use crate::app::App;

pub mod app;
pub mod event;
pub mod palette;
pub mod ui;

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;
    let terminal = ratatui::init();
    crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
    let result = App::new().run(terminal).await;
    crossterm::execute!(std::io::stdout(), DisableMouseCapture)?;
    ratatui::restore();
    result
}
