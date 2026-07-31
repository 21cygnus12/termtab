use ratatui::{
    layout::{Constraint, Layout},
    prelude::{Buffer, Rect},
    text::Line,
    widgets::Widget,
};

#[derive(Default)]
pub struct Tab {
    title: String,
    measures: Vec<Measure>,
}

impl Tab {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_title(title: &str) -> Self {
        Self {
            title: title.to_string(),
            ..Default::default()
        }
    }
}

struct Measure {
    time_signature: TimeSignature,
    content: Vec<MusicEvent>,
}

struct TimeSignature {
    count: u8,
    unit: u8,
}

impl TimeSignature {
    const DIGITS: [[&str; 3]; 10] = [
        // 0
        // ┏━┓
        // ┃ ┃
        // ┗━┛
        ["┏━┓", "┃ ┃", "┗━┛"],
        // 1
        // ━┓
        //  ┃
        // ━┻━
        ["━┓ ", " ┃ ", "━┻━"],
        // 2
        // ━━┓
        // ┏━┛
        // ┗━━
        ["━━┓", "┏━┛", "┗━━"],
        // 3
        // ━━┓
        // ━━┫
        // ━━┛
        ["━━┓", "━━┫", "━━┛"],
        // 4
        // ┳ ┳
        // ┗━┫
        //   ┻
        ["┳ ┳", "┗━┫", "  ┻"],
        // 5
        // ┏━━
        // ┗━┓
        // ━━┛
        ["┏━━", "┗━┓", "━━┛"],
        // 6
        // ┏━┓
        // ┣━┓
        // ┗━┛
        ["┏━┓", "┣━┓", "┗━┛"],
        // 7
        // ┏━┓
        //   ┃
        //   ┻
        ["┏━┓", "  ┃", "  ┻"],
        // 8
        // ┏━┓
        // ┣━┫
        // ┗━┛
        ["┏━┓", "┣━┫", "┗━┛"],
        // 9
        // ┏━┓
        // ┗━┫
        // ┗━┛
        ["┏━┓", "┗━┫", "┗━┛"],
    ];
}
enum MusicEvent {
    Rest {
        duration: Duration,
    },
    Notes {
        duration: Duration,
        notes: Vec<Note>,
    },
}

enum Duration {
    Whole,
    Half,
    Quarter,
    Eighth,
    Sixteenth,
}

struct Note {
    string: u8,
    fret: u8,
}

impl Widget for &Tab {
    fn render(self, area: Rect, buf: &mut Buffer)
    where
        Self: Sized,
    {
        let sections =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)])
                .split(area);

        Line::from(self.title.as_str())
            .centered()
            .render(sections[0], buf);
    }
}

impl Widget for &TimeSignature {
    fn render(self, area: Rect, buf: &mut Buffer)
    where
        Self: Sized,
    {
    }
}
