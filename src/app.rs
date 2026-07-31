use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind},
    layout::{Constraint, Layout},
    widgets::Paragraph,
};

use crate::tab::Tab;

#[derive(Default)]
pub struct App {
    mode: Mode,
    command: String,
    should_quit: bool,
    tab: Tab,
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

        let tab = &Tab::with_title("test title");
        frame.render_widget(tab, sections[0]);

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
                _ => None,
            },
            Mode::Command => match key {
                KeyCode::Char(c) => Some(Action::CommandPushChar(c)),
                KeyCode::Backspace => {
                    if self.command.is_empty() {
                        Some(Action::SetMode(Mode::Normal))
                    } else {
                        Some(Action::CommandBackspace)
                    }
                }
                KeyCode::Esc => Some(Action::SetMode(Mode::Normal)),
                KeyCode::Enter => Some(Action::CommandExecute),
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
                self.command.pop();
            }
            Action::CommandExecute => {
                if let Some(action) = self.parse_command() {
                    self.do_action(action);
                }
                self.mode = Mode::Normal;
                self.command.clear();
            }
        }
    }

    fn parse_command(&self) -> Option<Action> {
        match self.command.as_str() {
            "q" => Some(Action::Quit),
            _ => None,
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
    CommandExecute,
    CommandBackspace,
    Quit,
}
