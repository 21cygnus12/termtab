use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind},
    widgets::Paragraph,
};

#[derive(Default)]
pub struct App {
    mode: Mode,
    should_quit: bool,
}

impl App {
    pub fn run(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
    ) -> anyhow::Result<()> {
        while !self.should_quit {
            terminal.draw(|frame| self.render(frame))?;
            self.handle_events()?;
        }
        Ok(())
    }

    fn render(&self, frame: &mut Frame) {
        let text = Paragraph::new(format!("{:?}", self.mode));
        frame.render_widget(text, frame.area());
    }

    fn handle_events(&mut self) -> anyhow::Result<()> {
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if let Some(action) = self.key_to_action(key.code) {
                    self.do_action(action);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn key_to_action(&self, key: KeyCode) -> Option<Action> {
        match self.mode {
            Mode::Normal => match key {
                KeyCode::Char(':') => Some(Action::SetMode(Mode::Command)),
                KeyCode::Char('q') => Some(Action::Quit),
                _ => None,
            },
            Mode::Command => match key {
                KeyCode::Esc => Some(Action::SetMode(Mode::Normal)),
                _ => None,
            },
        }
    }

    fn do_action(&mut self, action: Action) {
        match action {
            Action::SetMode(mode) => self.mode = mode,
            Action::Quit => self.should_quit = true,
        }
    }
}

#[derive(Debug, Default)]
enum Mode {
    #[default]
    Normal,
    Command,
}

enum Action {
    SetMode(Mode),
    Quit,
}
