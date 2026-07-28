use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind},
    layout::{Constraint, Layout},
    widgets::Paragraph,
};

#[derive(Default)]
pub struct App {
    mode: Mode,
    command: String,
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
        let sections =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
                .split(frame.area());

        let text = Paragraph::new(if matches!(self.mode, Mode::Command) {
            format!(":{}", self.command)
        } else {
            String::new()
        });

        frame.render_widget(text, sections[1]);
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
                KeyCode::Char(c) => Some(Action::CommandPushChar(c)),
                KeyCode::Backspace => Some(Action::CommandBackspace),
                KeyCode::Esc => Some(Action::SetMode(Mode::Normal)),
                _ => None,
            },
        }
    }

    fn do_action(&mut self, action: Action) {
        match action {
            Action::SetMode(mode) => self.mode = mode,
            Action::CommandPushChar(c) => self.command.push(c),
            Action::Quit => self.should_quit = true,
            Action::CommandBackspace => {
                if self.command.is_empty() {
                    self.mode = Mode::Normal;
                } else {
                    self.command.pop();
                }
            }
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
    CommandPushChar(char),
    CommandBackspace,
    Quit,
}
