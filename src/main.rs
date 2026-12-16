mod config;
mod desktop;
mod pipeline;
mod preview;
mod review;
mod ui;
mod workspace;

use std::io;

use ratatui::crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
};

fn main() -> io::Result<()> {
    let directory = std::env::current_dir()?;
    let mut terminal = ratatui::try_init()?;
    let result = execute!(io::stdout(), EnableBracketedPaste)
        .and_then(|()| ui::run(&mut terminal, &directory));
    let paste = execute!(io::stdout(), DisableBracketedPaste);
    result.and(paste).and(ratatui::try_restore())
}
