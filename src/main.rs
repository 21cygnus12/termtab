use anyhow::Result;

use crate::app::App;

mod app;
mod box_drawing;

fn main() -> Result<()> {
    ratatui::run(|terminal| App::default().run(terminal))
}
