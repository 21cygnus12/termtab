use std::path::Path;

use anyhow::Result;

use crate::{app::App, editor::Editor, tab::Tab};

mod app;
mod box_drawing;
mod editor;
mod format;
mod render;
mod tab;

/// Usage: `termtab [file.ttab]`
fn main() -> Result<()> {
    let editor = match std::env::args_os().nth(1) {
        Some(path) => Editor::open(Path::new(&path))?,
        None => Editor::new(Tab::default(), None),
    };
    ratatui::run(|terminal| App::new(editor).run(terminal))
}
