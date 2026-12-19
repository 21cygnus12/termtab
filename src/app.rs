//! Modes, key handling and `:` commands. Edits go through [`Editor`].

use std::{io, ops::Range, path::Path};

use anyhow::{Context, Result, bail};
use ratatui::{
    Frame,
    crossterm::{
        cursor::SetCursorStyle,
        event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
        execute,
    },
    layout::{Constraint, Layout as Split, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::{
    editor::{Change, Cursor, Editor, Length, Reach, Spot},
    format,
    render::{HEADER_HEIGHT, Layout, Selection, TabView},
    tab::{STRINGS, Slide},
};

const MAX_COUNT: usize = 9999;

pub struct App {
    editor: Editor,
    mode: Mode,
    command: String,
    message: Option<Message>,
    /// Count typed so far in Normal mode (the `3` in `3w`).
    count: Option<usize>,
    /// Keys so far of a command that takes more than one: an operator
    /// waiting for its motion (`d`, `y`), a `g`, or both (`dg`).
    pending: String,
    /// The count typed before those keys (the `2` in `2d3w`).
    pending_count: Option<usize>,
    /// Where the text cursor is in Insert mode: how many of the digits of
    /// the fret under the cursor come before it (0 is in front of them).
    text: usize,
    /// After `s` or `S` in Insert mode: a slur waiting for the fret typed
    /// on this beat.
    slur_pending: Option<PendingSlur>,
    /// In Insert mode after `I` / `A` / `c` / `r` on a Ctrl+V block: typing
    /// into all its notes at once.
    block: Option<BlockEdit>,
    /// The last `f` / `t` / `F` / `T` and the digit after it, for `;` and
    /// `,`.
    last_find: Option<(char, char)>,
    /// In Visual mode, the end of the selection that stays put while the
    /// cursor moves the other.
    anchor: Cursor,
    /// How many of `keys` there were after the last key in Visual mode
    /// that didn't fail, which is what `.` replays if a change does.
    visual_keys: usize,
    /// Keys of the command in progress, including a whole insert session.
    keys: Vec<KeyEvent>,
    /// Keys of the last change, which `.` replays.
    last_change: Vec<KeyEvent>,
    scroll: usize,
    /// Whether every part is drawn, one under the other, or just the
    /// cursor's (`:stack`).
    stacked: bool,
    /// Which measures are on each line of the screen, as of the last draw.
    /// Line motions (`0`, `^`, `$`) use it, since wrapping depends on the
    /// terminal width.
    lines: Vec<Range<usize>>,
    should_quit: bool,
}

struct Message {
    text: String,
    error: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    #[default]
    Normal,
    Insert,
    Command,
    Visual(Visual),
}

/// What Visual mode selects, from the anchor to the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visual {
    /// `v`: the beats, on every string.
    Beats,
    /// `V`: whole measures.
    Measures,
    /// Ctrl+V: the beats, on the strings from the anchor's to the
    /// cursor's.
    Block,
}

/// What a Normal mode command did, which decides undo grouping and whether
/// `.` can repeat it.
/// What a motion covers, for an operator like `d` or `y`.
enum Motion {
    /// From the cursor to where it ended up, with or without that beat.
    Beats { inclusive: bool },
    /// Whole measures.
    Measures,
    /// Whole measures, up to but not including the one the cursor ended up
    /// in (`]]`, which lands on the start of the next section).
    MeasuresBefore,
    /// Nothing an operator can act on: `j` / `k` (another string), and
    /// `gj` / `gk`, which would only repeat `$` and `0`.
    NoRange,
}

/// Typing into every note of a Ctrl+V block at once, like vim's block `I`.
struct BlockEdit {
    /// `I`: digits in front of each note's fret; `A`: after them; `c`: one
    /// fret on every spot; `r`: one fret on every note.
    kind: char,
    /// The spots it types into, as `(measure, beat, string)`, and the fret
    /// each had to begin with.
    spots: Vec<(Spot, Option<u8>)>,
    typed: String,
}

impl BlockEdit {
    /// The frets with `typed` typed, or `None` if one wouldn't be a fret:
    /// more than two digits, or a leading 0.
    fn frets(&self, typed: &str) -> Option<Vec<Option<u8>>> {
        (self.spots.iter())
            .map(|&(_, old)| {
                let old = old.map(|fret| fret.to_string()).unwrap_or_default();
                let digits = match self.kind {
                    'I' => format!("{typed}{old}"),
                    'A' => format!("{old}{typed}"),
                    _ => typed.to_string(),
                };
                let fits = digits.len() <= 2
                    && !(digits.len() == 2 && digits.starts_with('0'));
                fits.then(|| digits.parse().ok())
            })
            .collect()
    }
}

/// Which note a slur waiting in Insert mode joins the fret typed next to.
#[derive(Clone, Copy)]
enum PendingSlur {
    /// `s`: the note typed here is slurred from the one before.
    FromPrevious,
    /// `S`: the note typed here slurs into the one after.
    IntoNext,
}

enum Outcome {
    /// Motions, yanks, undo, ...: not repeatable.
    Other,
    Change,
    /// Entered Insert mode; the change ends when Insert mode does.
    Insert,
    /// Entered Visual mode; the change is whatever ends it.
    Visual(Visual),
}

impl App {
    pub fn new(editor: Editor) -> Self {
        Self {
            editor,
            mode: Mode::Normal,
            command: String::new(),
            message: None,
            count: None,
            pending: String::new(),
            pending_count: None,
            text: 0,
            slur_pending: None,
            block: None,
            last_find: None,
            anchor: Cursor::default(),
            visual_keys: 0,
            keys: Vec::new(),
            last_change: Vec::new(),
            scroll: 0,
            stacked: false,
            lines: Vec::new(),
            should_quit: false,
        }
    }

    pub fn run(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
    ) -> Result<()> {
        // A bar cursor, like Neovim's in Insert mode. It only shows when
        // the terminal's cursor is: in Insert mode and on the `:` line.
        execute!(io::stdout(), SetCursorStyle::SteadyBar)?;
        while !self.should_quit {
            terminal.draw(|frame| self.render(frame))?;
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.handle_key(key);
            }
        }
        execute!(io::stdout(), SetCursorStyle::DefaultUserShape)?;
        Ok(())
    }

    // ---- drawing ----

    fn render(&mut self, frame: &mut Frame) {
        let [tab_area, status_area, command_area] = Split::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let parts = if self.stacked {
            (0..self.editor.tab.parts.len()).collect()
        } else {
            vec![self.editor.cursor.part]
        };
        let layout = Layout::new(&self.editor.tab, parts, tab_area.width);
        self.lines = layout.lines();
        self.scroll_to_cursor(&layout, tab_area.height);
        frame.render_widget(
            TabView {
                tab: &self.editor.tab,
                layout: &layout,
                cursor: Some(self.editor.cursor),
                insert: self.mode == Mode::Insert,
                selection: self.selection(),
                scroll: self.scroll,
            },
            tab_area,
        );

        // In Insert mode, the terminal's cursor shows where the next digit
        // goes, as a bar between characters (see `run`).
        if self.mode == Mode::Insert
            && let Some((x, y)) = layout.position(
                self.editor.cursor,
                self.scroll,
                tab_area.height,
            )
        {
            let x = (x + self.text as u16).min(tab_area.width - 1);
            frame.set_cursor_position(Position::new(
                tab_area.x + x,
                tab_area.y + y,
            ));
        }

        self.render_status(frame, status_area);
        self.render_command_line(frame, command_area);
    }

    /// What's selected in Visual mode, from the anchor to the cursor.
    fn selection(&self) -> Option<Selection> {
        let Mode::Visual(visual) = self.mode else {
            return None;
        };
        let (anchor, cursor) = (self.anchor, self.editor.cursor);
        let a = (anchor.measure, anchor.beat);
        let b = (cursor.measure, cursor.beat);
        let (mut first, mut last) = (a.min(b), a.max(b));
        let mut strings = 0..STRINGS;
        match visual {
            Visual::Beats => {}
            Visual::Measures => {
                first.1 = 0;
                last.1 = self.editor.measures()[last.0].beats.len() - 1;
            }
            Visual::Block => {
                let (a, b) = (anchor.string, cursor.string);
                strings = a.min(b)..a.max(b) + 1;
            }
        }
        Some(Selection {
            first,
            last,
            strings,
        })
    }

    fn scroll_to_cursor(&mut self, layout: &Layout, height: u16) {
        let visible = (height.saturating_sub(HEADER_HEIGHT)
            / layout.system_height())
        .max(1);
        let system = layout.system_of(self.editor.cursor.measure);
        if system < self.scroll {
            self.scroll = system;
        } else if system >= self.scroll + visible as usize {
            self.scroll = system + 1 - visible as usize;
        }
    }

    fn render_status(&self, frame: &mut Frame, area: Rect) {
        let editor = &self.editor;
        let base = Style::new().bg(Color::DarkGray).fg(Color::White);

        let (mode, mode_color) = match self.mode {
            Mode::Normal => (" NORMAL ", Color::Blue),
            Mode::Insert => (" INSERT ", Color::Green),
            Mode::Command => (" COMMAND ", Color::Yellow),
            Mode::Visual(Visual::Beats) => (" VISUAL ", Color::Magenta),
            Mode::Visual(Visual::Measures) => {
                (" VISUAL MEASURE ", Color::Magenta)
            }
            Mode::Visual(Visual::Block) => (" VISUAL BLOCK ", Color::Magenta),
        };
        let name = editor.path.as_ref().map_or_else(
            || "[No Name]".to_string(),
            |path| path.display().to_string(),
        );
        let modified = if editor.is_modified() { " [+]" } else { "" };
        let left = Line::from(vec![
            Span::styled(
                mode,
                Style::new()
                    .bg(mode_color)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" {name}{modified}")),
            Span::styled(self.part_label(), Style::new().fg(Color::Cyan)),
        ]);

        let measure = editor.measure();
        let beat = editor.beat();
        let cursor = editor.cursor;
        let ts = measure.time_signature;
        let to_beats = |ticks: u32| ticks as f64 / ts.unit_ticks() as f64;
        let fill =
            format!("{}/{}", to_beats(measure.ticks()), to_beats(ts.ticks()));
        let fill_style = if measure.is_complete() {
            Style::new()
        } else {
            Style::new().fg(Color::LightRed)
        };
        let duration = format!(
            "{}{}{}",
            if beat.tied { "tied " } else { "" },
            if beat.duration.dotted { "dotted " } else { "" },
            beat.duration.value.name()
        );
        let right = Line::from(vec![
            Span::raw(format!("{duration}  ")),
            Span::styled(format!("{fill} beats"), fill_style),
            Span::raw(format!(
                "  bar {}/{}  beat {}/{}  string {} ",
                cursor.measure + 1,
                editor.measures().len(),
                cursor.beat + 1,
                measure.beats.len(),
                cursor.string + 1,
            )),
        ]);

        // The left side wins where they meet on a narrow screen.
        frame.render_widget(Paragraph::new(right).right_aligned(), area);
        frame.render_widget(Paragraph::new(left).style(base), area);
    }

    /// The cursor's part, if there's more than one: `  Lead 2/3`.
    fn part_label(&self) -> String {
        let parts = &self.editor.tab.parts;
        if parts.len() == 1 {
            return String::new();
        }
        let part = self.editor.cursor.part;
        format!("  {} {}/{}", parts[part].name, part + 1, parts.len())
    }

    fn render_command_line(&self, frame: &mut Frame, area: Rect) {
        if self.mode == Mode::Command {
            frame.render_widget(
                Paragraph::new(format!(":{}", self.command)),
                area,
            );
            frame.set_cursor_position(Position::new(
                area.x + 1 + self.command.chars().count() as u16,
                area.y,
            ));
            return;
        }

        if let Some(message) = &self.message {
            let style = if message.error {
                Style::new().fg(Color::Red)
            } else {
                Style::new()
            };
            frame.render_widget(
                Paragraph::new(message.text.as_str()).style(style),
                area,
            );
        } else {
            let shown = match self.mode {
                Mode::Insert => "-- INSERT --",
                Mode::Visual(Visual::Beats) => "-- VISUAL --",
                Mode::Visual(Visual::Measures) => "-- VISUAL MEASURE --",
                Mode::Visual(Visual::Block) => "-- VISUAL BLOCK --",
                _ => "",
            };
            frame.render_widget(
                Paragraph::new(shown)
                    .style(Style::new().add_modifier(Modifier::BOLD)),
                area,
            );
        }

        // Like vim's 'showcmd': the count and operator typed so far.
        let count = |n: Option<usize>| n.map(|n| n.to_string());
        let pending = [
            count(self.pending_count),
            Some(self.pending.clone()),
            count(self.count),
        ];
        let pending = pending.into_iter().flatten().collect::<String>();
        frame.render_widget(Paragraph::new(pending).right_aligned(), area);
    }

    // ---- keys ----

    fn handle_key(&mut self, key: KeyEvent) {
        match self.mode {
            Mode::Normal => self.normal_key(key),
            Mode::Insert => self.insert_key(key),
            Mode::Command => self.command_key(key),
            Mode::Visual(visual) => self.visual_key(key, visual),
        }
    }

    fn normal_key(&mut self, key: KeyEvent) {
        self.message = None;
        self.keys.push(key);

        if key.code == KeyCode::Esc {
            self.forget_pending();
            self.keys.clear();
            return;
        }
        let Some((pending, count)) = self.gather(key, true) else {
            return;
        };

        self.editor.begin_group();
        let outcome = match pending.as_str() {
            "" => self.normal_command(key, count),
            "g" if let KeyCode::Char(c @ ('s' | 'S' | 't')) = key.code => {
                self.g_change(c, count.unwrap_or(1))
            }
            // `g.`: dot what sounds at the cursor, or take the dot away.
            "g" if key.code == KeyCode::Char('.') => {
                self.change_duration('.', count.unwrap_or(1));
                Outcome::Change
            }
            "g" | "]" | "[" | "f" | "t" | "F" | "T" => {
                self.motion(key, pending.chars().next(), count);
                Outcome::Other
            }
            operator => self.operator(operator, key, count),
        };
        match outcome {
            Outcome::Insert => {
                self.mode = Mode::Insert;
                self.slur_pending = None;
            }
            Outcome::Change => {
                self.editor.end_group();
                self.last_change = std::mem::take(&mut self.keys);
            }
            Outcome::Other => {
                self.editor.end_group();
                self.keys.clear();
            }
            // The keys so far stay, for `.` to replay the selection too.
            Outcome::Visual(visual) => {
                self.editor.end_group();
                self.mode = Mode::Visual(visual);
                self.anchor = self.editor.cursor;
                self.visual_keys = self.keys.len();
            }
        }
        self.show_problem();
    }

    /// Counts, and keys that wait for more: an operator for its motion (if
    /// `operators`), and the first key of `gg`, `]]`, `f3` and the like
    /// (but not Ctrl+D). Returns the keys waiting before `key` and the
    /// count, or `None` if `key` was one of those.
    fn gather(
        &mut self,
        key: KeyEvent,
        operators: bool,
    ) -> Option<(String, Option<usize>)> {
        // A lone `0` is "first beat", like vim. After `f` and the like, a
        // digit is the fret to look for instead.
        let finding = self.pending.ends_with(['f', 't', 'F', 'T']);
        if let KeyCode::Char(c @ '0'..='9') = key.code
            && (c != '0' || self.count.is_some())
            && !finding
        {
            let digit = c as usize - '0' as usize;
            let count = self.count.unwrap_or(0) * 10 + digit;
            self.count = Some(count.min(MAX_COUNT));
            return None;
        }

        if let KeyCode::Char(c) = key.code
            && !key.modifiers.contains(KeyModifiers::CONTROL)
        {
            let waits = match (self.pending.as_str(), c) {
                ("", 'g' | ']' | '[' | 'f' | 't' | 'F' | 'T') => true,
                ("", 'd' | 'y') => operators,
                ("d" | "y", 'g' | ']' | '[' | 'f' | 't' | 'F' | 'T') => true,
                _ => false,
            };
            if waits {
                if self.pending.is_empty() {
                    self.pending_count = self.count.take();
                }
                self.pending.push(c);
                return None;
            }
        }

        // `2d3w` is `d6w`.
        let pending = std::mem::take(&mut self.pending);
        let count = match (self.pending_count.take(), self.count.take()) {
            (None, None) => None,
            (a, b) => Some((a.unwrap_or(1) * b.unwrap_or(1)).min(MAX_COUNT)),
        };
        Some((pending, count))
    }

    fn forget_pending(&mut self) {
        self.count = None;
        self.pending.clear();
        self.pending_count = None;
    }

    fn visual_key(&mut self, key: KeyEvent, visual: Visual) {
        self.message = None;
        self.keys.push(key);
        if key.code == KeyCode::Esc {
            self.forget_pending();
            self.mode = Mode::Normal;
            self.keys.clear();
            return;
        }
        let Some((pending, count)) = self.gather(key, false) else {
            return;
        };
        let dot = pending == "g" && key.code == KeyCode::Char('.');
        // Motions move the cursor, and the selection with it.
        if !dot
            && (self.motion(key, pending.chars().next(), count).is_some()
                || !pending.is_empty())
        {
            self.visual_keys = self.keys.len();
            return;
        }

        let n = count.unwrap_or(1);
        let to = self.anchor;
        let reach = match visual {
            Visual::Beats => Reach::Inclusive,
            Visual::Measures => Reach::Measures,
            Visual::Block => Reach::Block,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let change = match key.code {
            KeyCode::Char('.') if dot => Change::Lengths {
                to,
                reach,
                length: Length::ToggleDot,
                times: n,
            },
            // Typing into every note in the block at once, like vim's
            // block `I` and `A`. `s` is `c`, as in vim.
            KeyCode::Char(c @ ('I' | 'A' | 'c' | 's' | 'r'))
                if visual == Visual::Block =>
            {
                let kind = if c == 's' { 'c' } else { c };
                self.start_block_edit(kind, reach);
                return;
            }
            // Every note selected on one fret, as typed.
            KeyCode::Char('r') => {
                self.start_block_edit('r', reach);
                return;
            }
            // Like vim's `c`: the selection turns to rests (yanked), and
            // typing starts on its first beat. `V` keeps the measures.
            KeyCode::Char('c' | 's') => {
                let at = |cursor: Cursor| (cursor.measure, cursor.beat);
                let (anchor, cursor) = (self.anchor, self.editor.cursor);
                let (mut first, mut last) =
                    (at(anchor).min(at(cursor)), at(anchor).max(at(cursor)));
                if visual == Visual::Measures {
                    first.1 = 0;
                    last.1 = self.editor.measures()[last.0].beats.len() - 1;
                }
                let editor = &mut self.editor;
                (editor.cursor.measure, editor.cursor.beat) = first;
                let to = Cursor {
                    measure: last.0,
                    beat: last.1,
                    ..editor.cursor
                };
                editor.begin_group();
                editor.change(Change::DeleteTo {
                    to,
                    reach: Reach::Inclusive,
                });
                self.mode = Mode::Insert;
                self.slur_pending = None;
                self.text = 0;
                return;
            }
            // To the other end of the selection.
            KeyCode::Char('o') => {
                std::mem::swap(&mut self.anchor, &mut self.editor.cursor);
                self.visual_keys = self.keys.len();
                return;
            }
            // Another kind of selection, or the same one again to stop.
            KeyCode::Char(c @ ('v' | 'V')) => {
                let other = match c {
                    'V' => Visual::Measures,
                    _ if ctrl => Visual::Block,
                    _ => Visual::Beats,
                };
                self.mode = if other == visual {
                    self.keys.clear();
                    Mode::Normal
                } else {
                    Mode::Visual(other)
                };
                self.visual_keys = self.keys.len();
                return;
            }
            KeyCode::Char('y') => {
                let top = self.anchor.string.min(self.editor.cursor.string);
                self.editor.yank_to(to, reach);
                if visual == Visual::Block {
                    self.editor.cursor.string = top;
                }
                self.mode = Mode::Normal;
                self.keys.clear();
                return;
            }
            // Ctrl+A / Ctrl+X: every fret up / down, by the count.
            KeyCode::Char(c @ ('a' | 'x')) if ctrl => Change::Transpose {
                to,
                reach,
                by: if c == 'a' { n as i16 } else { -(n as i16) },
            },
            KeyCode::Char('d' | 'x') | KeyCode::Delete => {
                Change::DeleteTo { to, reach }
            }
            // `p` yanks what it pastes over; `P` keeps what was yanked.
            KeyCode::Char(c @ ('p' | 'P')) => Change::Replace {
                to,
                reach,
                keep: c == 'P',
                times: n,
            },
            KeyCode::Char(c @ ('+' | '=' | '-')) => Change::Lengths {
                to,
                reach,
                length: if c == '-' {
                    Length::Shorter
                } else {
                    Length::Longer
                },
                times: n,
            },
            _ => {
                self.keys.truncate(self.visual_keys);
                return;
            }
        };

        let (anchor, cursor) = (self.anchor, self.editor.cursor);
        self.editor.begin_group();
        self.editor.change(change);
        self.editor.end_group();
        // A change that can't be made leaves the selection, to try again.
        if self.editor.problem.is_some() {
            self.keys.truncate(self.visual_keys);
            self.show_problem();
            return;
        }
        match change {
            // These keep the selection, to change it again: over the same
            // notes, wherever they now end.
            Change::Transpose { .. } | Change::Lengths { .. } => {
                let at = |cursor: Cursor| (cursor.measure, cursor.beat);
                let start = at(anchor).min(at(cursor));
                let end = match change {
                    Change::Lengths { .. } => at(self.editor.cursor),
                    _ => at(anchor).max(at(cursor)),
                };
                let (a, c) = if at(cursor) >= at(anchor) {
                    (start, end)
                } else {
                    (end, start)
                };
                (self.anchor.measure, self.anchor.beat) = a;
                self.editor.cursor = Cursor {
                    part: cursor.part,
                    measure: c.0,
                    beat: c.1,
                    string: cursor.string,
                };
                self.last_change = self.keys.clone();
                self.visual_keys = self.keys.len();
            }
            _ => {
                self.mode = Mode::Normal;
                self.last_change = std::mem::take(&mut self.keys);
            }
        }
    }

    /// Moves the cursor if `key` is a motion (`g` says it follows a `g`),
    /// and says what an operator should take it to cover.
    fn motion(
        &mut self,
        key: KeyEvent,
        prefix: Option<char>,
        count: Option<usize>,
    ) -> Option<Motion> {
        let g = prefix == Some('g');
        let n = count.unwrap_or(1);
        let editor = &mut self.editor;
        // Takes `n` steps, and says whether all of them got somewhere.
        let steps = |editor: &mut Editor, step: &dyn Fn(&mut Editor)| {
            (0..n).all(|_| {
                let before = editor.cursor;
                step(editor);
                editor.cursor != before
            })
        };
        let (exclusive, inclusive) = (
            Motion::Beats { inclusive: false },
            Motion::Beats { inclusive: true },
        );

        let motion = match key.code {
            // `gg` goes to the first measure, `12gg` to measure 12.
            KeyCode::Char('g') if g => {
                editor.goto_measure(count.map_or(0, |n| n - 1));
                Motion::Measures
            }
            // `gj` / `gk` (or Ctrl+D / Ctrl+U): to the start of the line of
            // measures below / above, like vim's `gj` in wrapped text.
            KeyCode::Char(c @ ('j' | 'k')) if g => self.goto_line(c == 'j', n),
            KeyCode::Char('e') if g => {
                steps(editor, &|e| e.move_measure_end_back());
                inclusive
            }
            KeyCode::Char(c @ ('d' | 'u'))
                if prefix.is_none()
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.goto_line(c == 'd', n)
            }
            // `]]` / `[[`: the start of the next section, or of this one (or
            // the one before, from its start). With no section to go to,
            // the very end or start of the tab.
            KeyCode::Char(']') if prefix == Some(']') => {
                let last = editor.measures().len() - 1;
                let after = editor.cursor.measure + 1;
                let next = (editor.measures()[after.min(last + 1)..].iter())
                    .zip(after..)
                    .filter(|(measure, _)| measure.section.is_some())
                    .nth(n - 1);
                match next {
                    Some((_, m)) => {
                        editor.goto_measure(m);
                        Motion::MeasuresBefore
                    }
                    None => {
                        editor.goto_measure(last);
                        editor.move_measure_end();
                        Motion::Measures
                    }
                }
            }
            KeyCode::Char('[') if prefix == Some('[') => {
                let cursor = editor.cursor;
                let end = cursor.measure + usize::from(cursor.beat > 0);
                let previous = (editor.measures()[..end].iter())
                    .enumerate()
                    .rev()
                    .filter(|(_, measure)| measure.section.is_some())
                    .nth(n - 1);
                editor.goto_measure(previous.map_or(0, |(m, _)| m));
                Motion::Measures
            }
            // `f3`: to the next note on this string, on this line, whose
            // fret starts with 3. `t3` stops a beat short, and `F` / `T`
            // look back.
            KeyCode::Char(digit @ '0'..='9')
                if let Some(kind @ ('f' | 't' | 'F' | 'T')) = prefix =>
            {
                self.last_find = Some((kind, digit));
                return self.find(kind, digit, n, false);
            }
            _ if prefix.is_some() => return None,
            // `;` / `,`: the last of those again, the same way / the other.
            KeyCode::Char(c @ (';' | ',')) => {
                let (kind, digit) = self.last_find?;
                let kind = if c == ';' {
                    kind
                } else if kind.is_lowercase() {
                    kind.to_ascii_uppercase()
                } else {
                    kind.to_ascii_lowercase()
                };
                return self.find(kind, digit, n, true);
            }
            KeyCode::Char('h') | KeyCode::Left => {
                steps(editor, &|e| e.move_beat(false));
                exclusive
            }
            // At the very end there's no beat to stop short of, so like
            // vim's `l` and `w` at the end of a line, it's covered too.
            KeyCode::Char('l') | KeyCode::Right => {
                let moved = steps(editor, &|e| e.move_beat(true));
                Motion::Beats { inclusive: !moved }
            }
            KeyCode::Char('w') => {
                let measures = editor.measures().len();
                let past_the_end = editor.cursor.measure + n >= measures;
                steps(editor, &|e| e.move_measure(true));
                Motion::Beats {
                    inclusive: past_the_end,
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                (0..n).for_each(|_| self.move_string(true));
                Motion::NoRange
            }
            KeyCode::Char('k') | KeyCode::Up => {
                (0..n).for_each(|_| self.move_string(false));
                Motion::NoRange
            }
            KeyCode::Char('b') => {
                steps(editor, &|e| e.move_measure(false));
                exclusive
            }
            KeyCode::Char('e') => {
                steps(editor, &|e| e.move_measure_end());
                inclusive
            }
            KeyCode::Char('0') | KeyCode::Home => {
                let line = self.line(0);
                self.editor.goto_line_start(line);
                exclusive
            }
            KeyCode::Char('^') => {
                let line = self.line(0);
                self.editor.goto_first_note(line);
                exclusive
            }
            // `2$` is the end of the next line, like vim.
            KeyCode::Char('$') | KeyCode::End => {
                let line = self.line(n as isize - 1);
                self.editor.goto_line_end(line);
                inclusive
            }
            // `G` goes to the last measure, `12G` to measure 12.
            KeyCode::Char('G') => {
                editor.goto_measure(count.map_or(usize::MAX, |n| n - 1));
                Motion::Measures
            }
            _ => return None,
        };
        Some(motion)
    }

    /// `d` or `y` (with a `g` after it, for `dgg`) and the key after it:
    /// either the doubled and measure forms (`dd`, `dm`, `yy`, `ym`), or a
    /// motion to delete or yank up to.
    fn operator(
        &mut self,
        operator: &str,
        key: KeyEvent,
        count: Option<usize>,
    ) -> Outcome {
        let n = count.unwrap_or(1);
        let delete = operator.starts_with('d');
        let prefix = operator.chars().nth(1);
        if prefix.is_none() {
            match (delete, key.code) {
                (true, KeyCode::Char('d')) => {
                    self.editor.change(Change::DeleteBeats(n));
                    return Outcome::Change;
                }
                (true, KeyCode::Char('m')) => {
                    self.editor.change(Change::DeleteMeasures(n));
                    return Outcome::Change;
                }
                (false, KeyCode::Char('y')) => {
                    self.editor.yank_beats(n);
                    return Outcome::Other;
                }
                (false, KeyCode::Char('m')) => {
                    self.editor.yank_measures(n);
                    return Outcome::Other;
                }
                _ => {}
            }
        }

        // See where the motion goes, then come back and act on the range.
        let from = self.editor.cursor;
        let motion = self.motion(key, prefix, count);
        let mut to = std::mem::replace(&mut self.editor.cursor, from);
        let reach = match motion {
            Some(Motion::Beats { inclusive: true }) => Reach::Inclusive,
            Some(Motion::Beats { inclusive: false }) => Reach::Exclusive,
            Some(Motion::Measures) => Reach::Measures,
            Some(Motion::MeasuresBefore) => {
                to.measure -= 1;
                Reach::Measures
            }
            Some(Motion::NoRange) | None => return Outcome::Other,
        };
        if delete {
            self.editor.change(Change::DeleteTo { to, reach });
            Outcome::Change
        } else {
            self.editor.yank_to(to, reach);
            Outcome::Other
        }
    }

    fn normal_command(
        &mut self,
        key: KeyEvent,
        count: Option<usize>,
    ) -> Outcome {
        if self.motion(key, None, count).is_some() {
            return Outcome::Other;
        }
        let n = count.unwrap_or(1);
        let editor = &mut self.editor;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let repeat = |f: &mut dyn FnMut()| (0..n).for_each(|_| f());

        match key.code {
            // ---- undo ----
            KeyCode::Char('r') if ctrl => {
                for _ in 0..n {
                    if !editor.redo() {
                        self.info("Already at newest change");
                        break;
                    }
                }
            }
            KeyCode::Char('u') => {
                for _ in 0..n {
                    if !editor.undo() {
                        self.info("Already at oldest change");
                        break;
                    }
                }
            }
            KeyCode::Char('.') => self.repeat_last_change(count),

            // Ctrl+A / Ctrl+X: the note on the cursor's string up / down a
            // fret, or by the count (all of it, if it's held).
            KeyCode::Char(c @ ('a' | 'x')) if ctrl => {
                editor.change(Change::Transpose {
                    to: editor.cursor,
                    reach: Reach::Block,
                    by: if c == 'a' { n as i16 } else { -(n as i16) },
                });
                return Outcome::Change;
            }

            // ---- into Insert mode ----
            // Typing into the fret on the cursor's string: `a` after its
            // digits, `i` in front of them, `s` (or `r`) in place of them.
            KeyCode::Char('a') => {
                self.text = self.digits().len();
                return Outcome::Insert;
            }
            KeyCode::Char('i') => {
                self.text = 0;
                return Outcome::Insert;
            }
            KeyCode::Char('s' | 'r') => {
                editor.change(Change::ClearNotes(1));
                self.text = 0;
                return Outcome::Insert;
            }

            // ---- into Visual mode ----
            KeyCode::Char('v') if ctrl => {
                return Outcome::Visual(Visual::Block);
            }
            KeyCode::Char('v') => return Outcome::Visual(Visual::Beats),
            KeyCode::Char('V') => return Outcome::Visual(Visual::Measures),

            // ---- changes ----
            // New beats and bars. These stay in Normal mode, with the cursor
            // on what was added: `A` / `I` split this beat, leaving a rest
            // after / before it, and `o` / `O` add a bar after / before this
            // one.
            KeyCode::Char(c @ ('A' | 'I' | 'o' | 'O')) => {
                let change = match c {
                    'A' => Change::SplitBeat { after: true },
                    'I' => Change::SplitBeat { after: false },
                    'o' => Change::InsertMeasure { after: true },
                    _ => Change::InsertMeasure { after: false },
                };
                repeat(&mut || {
                    editor.change(change);
                });
                return Outcome::Change;
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                editor.change(Change::ClearNotes(n));
                return Outcome::Change;
            }
            KeyCode::Char(c @ ('+' | '=' | '-')) => {
                self.change_duration(c, n);
                return Outcome::Change;
            }
            // Tie this beat to the one before it (or untie it).
            KeyCode::Char(' ') if ctrl => {
                editor.change(Change::ToggleTie);
                return Outcome::Change;
            }
            // How the note on the cursor's string is played into or slid
            // out of (or picked again).
            KeyCode::Char(c @ ('/' | '\\' | '?' | '|')) => {
                editor.change(technique(c));
                return Outcome::Change;
            }
            KeyCode::Char(c @ ('p' | 'P')) => {
                // `p` writes beats over what's there; `P` puts them in and
                // pushes the rest of the tab later. `3p` is three copies.
                editor.change(Change::Paste {
                    insert: c == 'P',
                    times: n,
                });
                return Outcome::Change;
            }

            KeyCode::Char(':') => {
                self.mode = Mode::Command;
                self.command.clear();
            }
            _ => {}
        }
        Outcome::Other
    }

    /// `gs`: slur from the cursor's note into the next one, moving there,
    /// `n` times along. `gS`: the same backwards, into the cursor's note
    /// from the one before. `gt`: tap the cursor's note.
    fn g_change(&mut self, key: char, n: usize) -> Outcome {
        let change = match key {
            's' => Change::SlurToNext,
            'S' => Change::SlurFromPrevious,
            _ => Change::ToggleTap,
        };
        for _ in 0..n {
            if !self.editor.change(change) || key == 't' {
                break;
            }
        }
        Outcome::Change
    }

    /// `f` / `t` / `F` / `T` and a digit, `n` times: see [`App::motion`].
    /// Moves the cursor and says what an operator covers, or does nothing
    /// if there aren't that many matches. Repeated (`;`), `t` / `T` skip a
    /// match right next to the cursor, or they'd never get past it.
    fn find(
        &mut self,
        kind: char,
        digit: char,
        n: usize,
        repeat: bool,
    ) -> Option<Motion> {
        let measures = self.editor.measures();
        let cursor = self.editor.cursor;
        let beats: Vec<(usize, usize)> = (self.line(0))
            .flat_map(|m| (0..measures[m].beats.len()).map(move |b| (m, b)))
            .collect();
        let here = beats
            .iter()
            .position(|&at| at == (cursor.measure, cursor.beat))?;
        let found = |&(m, b): &(usize, usize)| {
            let fret = measures[m].beats[b].frets[cursor.string];
            fret.is_some_and(|fret| fret.to_string().starts_with(digit))
        };
        let (forward, till) = (kind.is_lowercase(), matches!(kind, 't' | 'T'));
        let skip = usize::from(till && repeat);
        let target = if forward {
            let from = here + 1 + skip;
            let i = (from..beats.len())
                .filter(|&i| found(&beats[i]))
                .nth(n - 1)?;
            if till { i - 1 } else { i }
        } else {
            let to = here.checked_sub(skip)?;
            let i = (0..to).rev().filter(|&i| found(&beats[i])).nth(n - 1)?;
            if till { i + 1 } else { i }
        };
        (self.editor.cursor.measure, self.editor.cursor.beat) = beats[target];
        // Like vim, forwards takes in the note found; backwards leaves out
        // the cursor's.
        Some(Motion::Beats { inclusive: forward })
    }

    /// Down / up a string. With every part shown, past the last string is
    /// the next part (except in Visual mode, which stays in one).
    fn move_string(&mut self, down: bool) {
        let editor = &mut self.editor;
        let cursor = editor.cursor;
        let edge = if down { STRINGS - 1 } else { 0 };
        let next = if down {
            Some(cursor.part + 1).filter(|&p| p < editor.tab.parts.len())
        } else {
            cursor.part.checked_sub(1)
        };
        let visual = matches!(self.mode, Mode::Visual(_));
        match next {
            Some(part) if self.stacked && !visual && cursor.string == edge => {
                editor.goto_part(part);
                editor.cursor.string = STRINGS - 1 - edge;
            }
            _ => editor.move_string(down),
        }
    }

    /// `gj` / `gk`: to the start of the line `n` lines down or up.
    fn goto_line(&mut self, down: bool, n: usize) -> Motion {
        let n = n as isize;
        let line = self.line(if down { n } else { -n });
        self.editor.goto_line_start(line);
        Motion::NoRange
    }

    /// The measures on the cursor's line, or `offset` lines below it
    /// (above, if negative), stopping at the first or last line.
    fn line(&self, offset: isize) -> Range<usize> {
        let measure = self.editor.cursor.measure;
        let Some(current) =
            self.lines.iter().position(|line| line.contains(&measure))
        else {
            // Not drawn yet (or stale): treat the measure as its own line.
            return measure..measure + 1;
        };
        let target = current
            .saturating_add_signed(offset)
            .min(self.lines.len() - 1);
        let line = self.lines[target].clone();
        // The tab may have shrunk since the last draw.
        let len = self.editor.measures().len();
        line.start.min(len - 1)..line.end.min(len)
    }

    /// `.`: replays the keys of the last change. A count replaces the
    /// original one, as in vim.
    fn repeat_last_change(&mut self, count: Option<usize>) {
        let mut keys = self.last_change.clone();
        if let Some(count) = count {
            let digits = keys
                .iter()
                .take_while(|k| matches!(k.code, KeyCode::Char('0'..='9')))
                .count();
            keys.splice(
                ..digits,
                count.to_string().chars().map(|c| KeyCode::Char(c).into()),
            );
        }
        // Replaying records the keys again, so they become the last change.
        self.keys.clear();
        for key in keys {
            self.handle_key(key);
        }
    }

    /// `I` / `A` / `c` / `r` on a Ctrl+V block: into Insert mode, typing
    /// into its notes (every spot of it, for `c`), with the cursor at its
    /// top left. `c` and `r` clear them to start with.
    ///
    /// `r` on a `v` or `V` selection does the same over every string, with
    /// the cursor on the first note.
    fn start_block_edit(&mut self, kind: char, reach: Reach) {
        let (anchor, cursor) = (self.anchor, self.editor.cursor);
        let mut spots = self.editor.notes_in(anchor, reach);
        if kind != 'c' {
            spots.retain(|(_, fret)| fret.is_some());
        }
        let Some(&((m, b, s), _)) = spots.first() else {
            self.info("No notes in the selection");
            self.keys.truncate(self.visual_keys);
            return;
        };
        let at = |cursor: Cursor| (cursor.measure, cursor.beat);
        let first = at(anchor).min(at(cursor));
        self.editor.cursor = match reach {
            Reach::Block => Cursor {
                measure: first.0,
                beat: first.1,
                string: anchor.string.min(cursor.string),
                ..cursor
            },
            _ => Cursor {
                measure: m,
                beat: b,
                string: s,
                ..cursor
            },
        };
        self.editor.begin_group();
        self.mode = Mode::Insert;
        self.block = Some(BlockEdit {
            kind,
            spots,
            typed: String::new(),
        });
        if matches!(kind, 'c' | 'r') {
            self.type_into_block(String::new());
        }
        self.text = match kind {
            'A' => self.digits().len(),
            _ => 0,
        };
    }

    /// Insert mode keys while typing into a block: digits, Backspace, and
    /// Esc to finish.
    fn block_key(&mut self, key: KeyEvent) {
        let Some(block) = &self.block else { return };
        let typed = match key.code {
            KeyCode::Esc => {
                self.block = None;
                self.mode = Mode::Normal;
                self.editor.end_group();
                self.last_change = std::mem::take(&mut self.keys);
                return;
            }
            KeyCode::Char(digit @ '0'..='9') => {
                format!("{}{digit}", block.typed)
            }
            KeyCode::Backspace if !block.typed.is_empty() => {
                let mut typed = block.typed.clone();
                typed.pop();
                typed
            }
            _ => return,
        };
        self.type_into_block(typed);
    }

    /// Makes `typed` what's been typed into the block, if every note can
    /// take it.
    fn type_into_block(&mut self, typed: String) {
        let Some(block) = &mut self.block else { return };
        let Some(frets) = block.frets(&typed) else {
            return;
        };
        let notes: Vec<_> = (block.spots.iter())
            .zip(frets)
            .map(|(&(spot, _), fret)| (spot, fret))
            .collect();
        let (kind, len) = (block.kind, typed.len());
        block.typed = typed;
        self.editor.set_notes(&notes);
        // The text cursor follows what's typed in the top left note.
        self.text = if kind == 'A' {
            self.digits().len()
        } else {
            len
        };
    }

    fn insert_key(&mut self, key: KeyEvent) {
        self.message = None;
        self.keys.push(key);
        if self.block.is_some() {
            self.block_key(key);
            return;
        }
        let mut digits = self.digits();
        let text = self.text.min(digits.len());
        let editor = &mut self.editor;

        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.slur_pending = None;
                editor.end_group();
                self.last_change = std::mem::take(&mut self.keys);
            }
            // Typed in at the text cursor, if there's room: a fret is two
            // digits at most, and doesn't start with a 0 (but can be one).
            KeyCode::Char(c @ '0'..='9') => {
                digits.insert(text, c);
                if digits.len() <= 2
                    && !(digits.len() == 2 && digits.starts_with('0'))
                {
                    self.set_digits(&digits);
                    self.text = text + 1;
                }
            }
            KeyCode::Backspace if text > 0 => {
                digits.remove(text - 1);
                self.set_digits(&digits);
                self.text = text - 1;
            }
            KeyCode::Delete if text < digits.len() => {
                digits.remove(text);
                self.set_digits(&digits);
            }
            KeyCode::Left => self.text = text.saturating_sub(1),
            KeyCode::Right => self.text = (text + 1).min(digits.len()),
            // Tie this beat to the one before it (or untie it).
            KeyCode::Char(' ')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                editor.change(Change::ToggleTie);
            }
            // Slur from this note into the next beat: the note typed there
            // is hammered on or pulled off from this one.
            KeyCode::Char('s') if digits.is_empty() => {
                self.info("No note here to slur from");
                return;
            }
            KeyCode::Char('s') => {
                self.next_beat();
                if self.digits().is_empty() {
                    self.slur_pending = Some(PendingSlur::FromPrevious);
                } else {
                    self.editor.change(Change::Slur);
                }
            }
            // The same backwards: slur into this note from the beat before,
            // going there.
            KeyCode::Char('S') if digits.is_empty() => {
                self.info("No note here to slur to");
                return;
            }
            KeyCode::Char('S')
                if editor.cursor.measure == 0 && editor.cursor.beat == 0 =>
            {
                self.info("No beat before this one to slur from");
                return;
            }
            KeyCode::Char('S') => {
                editor.move_beat(false);
                self.text = self.digits().len();
                if self.digits().is_empty() {
                    self.slur_pending = Some(PendingSlur::IntoNext);
                } else {
                    self.editor.change(Change::SlurNext);
                }
            }
            KeyCode::Char('t') => {
                editor.change(Change::ToggleTap);
            }
            KeyCode::Char(c @ ('/' | '\\' | '?' | '|')) => {
                editor.change(technique(c));
            }
            // Next beat, after its digits; at the very end, start a new
            // measure.
            KeyCode::Char(' ') | KeyCode::Tab => self.next_beat(),
            KeyCode::BackTab => {
                editor.move_beat(false);
                self.slur_pending = None;
                self.text = self.digits().len();
            }
            // Another string, keeping the text cursor where it is if the
            // fret there is long enough.
            KeyCode::Down | KeyCode::Up => {
                self.move_string(key.code == KeyCode::Down);
                self.slur_pending = None;
                self.text = text.min(self.digits().len());
            }
            // `.` dots it, since there's no `.` to repeat in Insert mode.
            KeyCode::Char(c @ ('+' | '=' | '-' | '.')) => {
                self.change_duration(c, 1);
            }
            _ => {}
        }
        self.show_problem();
    }

    /// Insert mode's Space: the next beat, after its digits. At the very
    /// end, a new measure.
    fn next_beat(&mut self) {
        let editor = &mut self.editor;
        if editor.at_end() {
            editor.change(Change::InsertMeasure { after: true });
        } else {
            editor.move_beat(true);
        }
        self.slur_pending = None;
        self.text = self.digits().len();
    }

    /// The digits of the fret on the cursor's string, empty if it has none.
    fn digits(&self) -> String {
        let fret = self.editor.beat().frets[self.editor.cursor.string];
        fret.map(|fret| fret.to_string()).unwrap_or_default()
    }

    /// Makes the fret on the cursor's string `digits`, or clears it if
    /// there are none.
    fn set_digits(&mut self, digits: &str) {
        let change = match digits.parse() {
            Ok(fret) => Change::SetFret(fret),
            Err(_) => Change::ClearNotes(1),
        };
        self.editor.change(change);
        // Slurred from the note before, once it's on another fret: typing
        // `1` on the way to 12 after a 1 doesn't count.
        if let Some(pending) = self.slur_pending
            && !digits.is_empty()
        {
            self.editor.change(match pending {
                PendingSlur::FromPrevious => Change::Slur,
                PendingSlur::IntoNext => Change::SlurNext,
            });
            self.editor.problem = None;
        }
    }

    /// `+` / `-` / `g.` (`.` in Insert mode), `n` times: longer,
    /// shorter, dotted.
    fn change_duration(&mut self, key: char, n: usize) {
        let change = match key {
            '-' => Change::Shorter,
            '.' => Change::ToggleDot,
            _ => Change::Longer,
        };
        for _ in 0..n {
            if !self.editor.change(change) {
                break;
            }
        }
    }

    /// Shows why the editor refused the last change, if it did.
    fn show_problem(&mut self) {
        if let Some(problem) = self.editor.problem.take() {
            self.info(problem);
        }
    }

    fn command_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => self.command.push(c),
            KeyCode::Backspace => {
                if self.command.pop().is_none() {
                    self.mode = Mode::Normal;
                }
            }
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                let command = std::mem::take(&mut self.command);
                match self.run_command(command.trim()) {
                    Ok(()) => self.show_problem(),
                    Err(err) => {
                        self.message = Some(Message {
                            text: format!("{err:#}"),
                            error: true,
                        })
                    }
                }
            }
            _ => {}
        }
    }

    // ---- `:` commands ----

    fn run_command(&mut self, command: &str) -> Result<()> {
        let (name, arg) = match command.split_once(char::is_whitespace) {
            Some((name, arg)) => (name, arg.trim()),
            None => (command, ""),
        };
        let path = (!arg.is_empty()).then(|| Path::new(arg));

        match name {
            "" => {}
            "q" | "quit" => {
                self.ensure_saved()?;
                self.should_quit = true;
            }
            "q!" | "quit!" => self.should_quit = true,
            "w" | "write" => self.write(path)?,
            "wq" | "x" => {
                self.write(path)?;
                self.should_quit = true;
            }
            "e" | "edit" => {
                self.ensure_saved()?;
                self.open(path)?;
            }
            "e!" | "edit!" => self.open(path)?,
            "title" => self.editor.set_title(arg),
            // Lowest string first, like the file: `:tuning D A D G B E`.
            // On its own, it shows the tuning.
            "tuning" | "tun" if arg.is_empty() => {
                let tuning = format::tuning_names(self.editor.part());
                self.info(&format!("tuning: {tuning}"));
            }
            "tuning" | "tun" => {
                self.editor.set_tuning(format::parse_tuning(arg)?)
            }
            "section" | "sec" => self.editor.set_section(arg),

            // ---- parts ----
            // `:part Lead` goes to the part called Lead, or adds it after
            // this one; `:part 2` goes to the second part. On its own, it
            // says which part this is.
            "part" if arg.is_empty() => {
                let names: Vec<&str> = (self.editor.tab.parts.iter())
                    .map(|part| part.name.as_str())
                    .collect();
                let part = self.editor.cursor.part;
                self.info(&format!(
                    "part {} of {}: {} ({})",
                    part + 1,
                    names.len(),
                    names[part],
                    names.join(", ")
                ));
            }
            "part" => {
                let count = self.editor.tab.parts.len();
                if let Some(part) = self.editor.find_part(arg) {
                    self.editor.goto_part(part);
                } else if let Ok(n) = arg.parse::<usize>() {
                    if !(1..=count).contains(&n) {
                        bail!("There's no part {n}: there are {count}");
                    }
                    self.editor.goto_part(n - 1);
                } else {
                    self.editor.add_part(arg);
                }
            }
            "part!" if arg.is_empty() => bail!("Give the part a name"),
            "part!" => {
                self.editor.rename_part(arg);
            }
            "delpart" => {
                self.editor.delete_part();
            }
            // Next / previous part, round to the first / last.
            "pn" | "pnext" | "pp" | "pprev" => {
                let count = self.editor.tab.parts.len();
                let part = self.editor.cursor.part;
                let next = if name.starts_with("pn") {
                    (part + 1) % count
                } else {
                    (part + count - 1) % count
                };
                self.editor.goto_part(next);
            }
            // Every part one under the other, or just the cursor's.
            "stack" => {
                self.stacked = !self.stacked;
                let shown = if self.stacked {
                    "every part"
                } else {
                    "one part"
                };
                self.info(&format!("Showing {shown}"));
            }
            "ts" | "time" => self.editor.set_time_signature(arg.parse()?),
            _ => bail!("Not an editor command: {command}"),
        }
        Ok(())
    }

    fn ensure_saved(&self) -> Result<()> {
        if self.editor.is_modified() {
            bail!("No write since last change (add ! to override)");
        }
        Ok(())
    }

    fn write(&mut self, path: Option<&Path>) -> Result<()> {
        let path = self.editor.save(path)?;
        self.info(&format!("\"{}\" written", path.display()));
        Ok(())
    }

    fn open(&mut self, path: Option<&Path>) -> Result<()> {
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.editor.path.clone())
            .context("No file name")?;
        self.editor = Editor::open(&path)?;
        self.scroll = 0;
        self.last_change.clear();
        Ok(())
    }

    fn info(&mut self, text: &str) {
        self.message = Some(Message {
            text: text.to_string(),
            error: false,
        });
    }
}

/// The change a technique key makes to the note on the cursor's string:
///
/// - `/` / `\`: slide into it, from the note before, or from below / above
/// - `?` / `|` (the same keys shifted): slide up / down out of it
fn technique(key: char) -> Change {
    match key {
        '/' => Change::SlideInto(Slide::Up),
        '\\' => Change::SlideInto(Slide::Down),
        '?' => Change::SlideOut(Slide::Up),
        _ => Change::SlideOut(Slide::Down),
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::tab::{Approach, Tab};

    /// Types `keys`, with a few stand-ins for special keys (`␣` is
    /// Ctrl+Space, and `⌃` holds Ctrl for the next key).
    fn press(app: &mut App, keys: &str) {
        let mut ctrl = false;
        for c in keys.chars() {
            if c == '⌃' {
                ctrl = true;
                continue;
            }
            if std::mem::take(&mut ctrl) || c == '␣' {
                let c = if c == '␣' { ' ' } else { c };
                let key =
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
                app.handle_key(key);
                continue;
            }
            let code = match c {
                '⏎' => KeyCode::Enter,
                '⎋' => KeyCode::Esc,
                '⌫' => KeyCode::Backspace,
                '⌦' => KeyCode::Delete,
                '←' => KeyCode::Left,
                '→' => KeyCode::Right,
                '↑' => KeyCode::Up,
                '↓' => KeyCode::Down,
                c => KeyCode::Char(c),
            };
            app.handle_key(KeyEvent::from(code));
        }
    }

    fn new_app() -> App {
        App::new(Editor::new(Tab::default(), None))
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(72, 16)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                let line: String =
                    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                format!("{}\n", line.trim_end())
            })
            .collect()
    }

    /// Frets on string `s` (0 = top), beat by beat across the whole tab.
    fn frets(app: &App, s: usize) -> Vec<Option<u8>> {
        (app.editor.measures().iter())
            .flat_map(|m| m.beats.iter().map(move |b| b.frets[s]))
            .collect()
    }

    #[test]
    fn write_a_riff_in_insert_mode() {
        let mut app = new_app();
        // `-` leaves an eighth rest behind for the 5, and `+` takes the last
        // beat, so the bar stays 4/4.
        press(&mut app, "5js0 3- 5↑7 12+⎋");
        assert!(app.editor.measure().is_complete());
        let out = screen(&mut app);
        assert!(out.contains("E├   ┻ ───0───3───5────────┤"), "\n{out}");
        assert!(out.contains("A├ ┗━┫ ───────────7───12───┤"), "\n{out}");
        assert!(out.contains("half  4/4 beats"), "\n{out}");

        // Unsaved changes block :q.
        press(&mut app, ":q⏎");
        assert!(!app.should_quit);
        assert!(screen(&mut app).contains("No write since last change"));

        // The whole insert session is one undo step.
        press(&mut app, "u");
        assert_eq!(app.editor.tab, Tab::default());
        press(&mut app, ":q!⏎");
        assert!(app.should_quit);
    }

    #[test]
    fn q_works_after_undoing_every_change() {
        let mut app = new_app();
        press(&mut app, "s5 7⎋x");
        press(&mut app, ":q⏎");
        assert!(!app.should_quit);
        assert!(screen(&mut app).contains("[No Name] [+]"));
        press(&mut app, "uu:q⏎");
        assert!(!screen(&mut app).contains("[+]"));
        assert!(app.should_quit);
    }

    #[test]
    fn digits_in_normal_mode_are_counts() {
        let mut app = new_app();
        press(&mut app, "3o");
        assert_eq!(app.editor.measures().len(), 4);
        press(&mut app, "gg2w");
        assert_eq!(app.editor.cursor.measure, 2);
        press(&mut app, "3l");
        assert_eq!(app.editor.cursor.beat, 3);
        press(&mut app, "2G0");
        assert_eq!((app.editor.cursor.measure, app.editor.cursor.beat), (1, 0));
        assert_eq!(app.editor.tab, {
            let mut tab = Tab::default();
            tab.parts[0].measures = vec![tab.parts[0].measures[0].clone(); 4];
            tab
        });
    }

    #[test]
    fn typing_frets_in_insert_mode() {
        let mut app = new_app();
        let fret = |app: &App| app.editor.beat().frets[0];
        press(&mut app, "a12⎋");
        assert_eq!((app.mode, fret(&app)), (Mode::Normal, Some(12)));

        // `a` types after the digits, `i` in front of them, and a full fret
        // takes no more.
        press(&mut app, "a");
        assert_eq!((app.mode, app.text), (Mode::Insert, 2));
        press(&mut app, "3⎋");
        assert_eq!(fret(&app), Some(12));
        press(&mut app, "a⌫⌫4⎋i3⎋");
        assert_eq!(fret(&app), Some(34));
        // `s` types in place of them.
        press(&mut app, "s5⎋");
        assert_eq!(fret(&app), Some(5));

        // Backspace and Delete take one digit at a time, before and after
        // the text cursor, and ← → move it through the digits only.
        press(&mut app, "a7⎋");
        assert_eq!(fret(&app), Some(57));
        press(&mut app, "a←⌫⎋");
        assert_eq!(fret(&app), Some(7));
        press(&mut app, "a7←←←⌦9⎋");
        assert_eq!(fret(&app), Some(97));
        assert_eq!(app.editor.cursor.beat, 0, "← doesn't change beat");
        press(&mut app, "a→→⌫⌫⌫⎋");
        assert_eq!(fret(&app), None, "no digits, no note");

        // A fret can be 0, but doesn't start with one.
        press(&mut app, "a0⎋");
        assert_eq!(fret(&app), Some(0));
        press(&mut app, "a5⎋i5⎋");
        assert_eq!(fret(&app), Some(50));
        press(&mut app, "i0⎋");
        assert_eq!(fret(&app), Some(50));

        // Space goes to the next beat, after its digits; ↑ ↓ keep the
        // text cursor where it is, as far as the fret there goes.
        press(&mut app, "xla3 4⎋ha 5");
        assert_eq!(app.editor.beat().frets[0], Some(45));
        press(&mut app, "↓1←↑");
        assert_eq!(app.text, 0);
        press(&mut app, "⌦⎋");
        assert_eq!(app.editor.beat().frets[..2], [Some(5), Some(1)]);
    }

    #[test]
    fn the_text_cursor_is_the_terminal_cursor() {
        let mut app = new_app();
        let mut terminal = Terminal::new(TestBackend::new(72, 16)).unwrap();
        press(&mut app, "a12←");
        terminal.draw(|frame| app.render(frame)).unwrap();
        let position = terminal.get_cursor_position().unwrap();
        // Between the 1 and the 2, on the top string of the first line.
        let buf = terminal.backend().buffer();
        let one = (0..buf.area.width)
            .position(|x| buf[(x, 2)].symbol() == "1")
            .unwrap() as u16;
        assert_eq!((position.x, position.y), (one + 1, 2));
    }

    #[test]
    fn duration_keys_say_when_they_cant_fit() {
        let mut app = new_app();
        press(&mut app, "$+");
        assert!(
            screen(&mut app)
                .contains("Not enough room before the end of the tab")
        );
        assert!(!app.editor.is_modified());
        // A count stops where the room runs out: quarter, half, whole.
        press(&mut app, "0s5⎋9+");
        assert_eq!(app.editor.measure().beats.len(), 1);
        assert!(app.editor.measure().is_complete());
        press(&mut app, "u");
        assert_eq!(frets(&app, 0), [Some(5), None, None, None]);
    }

    #[test]
    fn r_replaces_a_note_like_s() {
        let mut app = new_app();
        press(&mut app, "s12⎋r5");
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.text, 1);
        press(&mut app, "⎋");
        assert_eq!(frets(&app, 0)[0], Some(5));
        // And it repeats with `.`, like `s`.
        press(&mut app, "l.");
        assert_eq!(frets(&app, 0)[..2], [Some(5), Some(5)]);
        // Ctrl+R is still redo.
        press(&mut app, "u⌃r");
        assert_eq!(frets(&app, 0)[..2], [Some(5), Some(5)]);
    }

    #[test]
    fn g_dot_dots_notes() {
        let mut app = new_app();
        let dotted =
            |app: &App, b: usize| app.editor.measure().beats[b].duration.dotted;
        // In Insert mode, just `.`.
        press(&mut app, "s5.⎋");
        assert!(dotted(&app, 0));
        assert_eq!(app.editor.measure().beats.len(), 4);
        // In Normal mode, `g.` again takes the dot away, and `.` repeats
        // that, here dotting it again.
        press(&mut app, "g.");
        assert!(!dotted(&app, 0));
        press(&mut app, ".");
        assert!(dotted(&app, 0));
        // `~` is free now.
        press(&mut app, "~");
        assert!(dotted(&app, 0));
    }

    #[test]
    fn a_note_held_over_the_bar_line_is_tied() {
        let mut app = new_app();
        press(&mut app, "o");
        // A quarter on the last beat of bar 1, made a half, then dotted.
        press(&mut app, "gg$s7⎋+g.");
        let out = screen(&mut app);
        assert!(out.contains("───7───┬──(7)───"), "\n{out}");
        assert_eq!(frets(&app, 0)[3..5], [Some(7), Some(7)]);
        let measures = &app.editor.measures();
        assert!(measures.iter().all(|measure| measure.is_complete()));
        press(&mut app, "l");
        assert!(screen(&mut app).contains("tied half"));
        // `x` on the first beat clears the whole held note.
        press(&mut app, "hx");
        assert!(frets(&app, 0).iter().all(Option::is_none));
    }

    #[test]
    fn hammer_ons_and_pull_offs() {
        let mut app = new_app();
        let approach = |app: &App| -> Vec<Option<Approach>> {
            let beats = app.editor.measure().beats.iter();
            beats.map(|b| b.approach[0]).collect()
        };
        let (o, slur, tap) = (None, Some(Approach::Slur), Some(Approach::Tap));

        // In Insert mode, `s` after a note goes to the next beat, and the
        // note typed there is slurred from it. Both ways are drawn as an
        // arc.
        press(&mut app, "a5s7s5⎋");
        assert_eq!(approach(&app), [o, slur, slur, o]);
        let out = screen(&mut app);
        assert!(out.contains("───5𜰱 𜰲7𜰱 𜰲5───"), "\n{out}");

        // In Normal mode, `gs` slurs from the cursor's note into the next
        // one (or picks it again), moving there; `.` does it again.
        press(&mut app, "hgs");
        assert_eq!(approach(&app), [o, slur, o, o]);
        assert_eq!(app.editor.cursor.beat, 2);
        assert!(screen(&mut app).contains("───5𜰱 𜰲7───5───"));
        press(&mut app, "h.");
        assert_eq!(approach(&app), [o, slur, slur, o]);

        // Not from or into nothing: the slur keys never make a tap.
        press(&mut app, "gs");
        assert!(screen(&mut app).contains("No note after this one"));
        press(&mut app, "lgs");
        assert!(screen(&mut app).contains("No note here to slur from"));
        press(&mut app, "as");
        assert!(screen(&mut app).contains("No note here to slur from"));
        assert_eq!(app.editor.cursor.beat, 3, "and it stays put");
        press(&mut app, "⎋");
        assert_eq!(approach(&app), [o, slur, slur, o]);

        // Taps are their own thing: `gt`, or `t` in Insert mode.
        press(&mut app, "0gt");
        assert_eq!(approach(&app), [tap, slur, slur, o]);
        let out = screen(&mut app);
        assert!(out.contains("──𜰲5𜰱 𜰲7"), "\n{out}");
        press(&mut app, "lat⎋");
        assert_eq!(approach(&app), [tap, tap, slur, o]);
        press(&mut app, "gt0gt");
        assert_eq!(approach(&app), [o, o, slur, o]);

        // The fret typed after `s` can take two digits, even if the first
        // one is the fret slurred from.
        press(&mut app, "o");
        press(&mut app, "a1s12⎋");
        assert_eq!(approach(&app), [o, slur, o, o]);
        // The same fret twice is a tie, not a slur.
        press(&mut app, "s1⎋");
        assert_eq!(approach(&app), [o, o, o, o]);
        press(&mut app, "hgs");
        assert!(screen(&mut app).contains("tie it instead"));

        // Only the cursor's string: the other notes of a chord are picked.
        press(&mut app, "o");
        press(&mut app, "a3↓5 4↑2⎋hgs");
        let beats = &app.editor.measure().beats;
        assert_eq!(beats[1].frets[..2], [Some(2), Some(4)]);
        assert_eq!(beats[1].approach[..2], [slur, None]);

        // After a held note, the arc comes after its parenthesis.
        press(&mut app, "o");
        press(&mut app, "a5 ␣s7⎋");
        let out = screen(&mut app);
        assert!(out.contains("───5──(5)𜰱𜰲7───"), "\n{out}");
    }

    #[test]
    fn slurring_backwards_and_with_counts() {
        let mut app = new_app();
        let approach = |app: &App| -> Vec<Option<Approach>> {
            let beats = app.editor.measure().beats.iter();
            beats.map(|b| b.approach[0]).collect()
        };
        let (o, slur) = (None, Some(Approach::Slur));

        // `S` in Insert mode: back to the beat before, and the note typed
        // there slurs into the one left.
        press(&mut app, "la7S5⎋");
        assert_eq!(approach(&app), [o, slur, o, o]);
        assert_eq!(app.editor.cursor.beat, 0);
        // Onto a note that's already there, right away.
        press(&mut app, "lls9S⎋");
        assert_eq!(approach(&app), [o, slur, slur, o]);
        assert_eq!(app.editor.cursor.beat, 1);

        // `gS` in Normal mode: into the cursor's note from the one before
        // (or picked again), moving there.
        press(&mut app, "gS");
        assert_eq!(approach(&app), [o, o, slur, o]);
        assert_eq!(app.editor.cursor.beat, 0);
        press(&mut app, "gS");
        assert!(screen(&mut app).contains("No beat before this one"));
        press(&mut app, "aS");
        assert!(screen(&mut app).contains("No beat before this one"));
        press(&mut app, "⎋");

        // Counts slur along that many notes, either way.
        let mut app = new_app();
        press(&mut app, "a1 2 3 4⎋03gs");
        assert_eq!(approach(&app), [o, slur, slur, slur]);
        assert_eq!(app.editor.cursor.beat, 3);
        press(&mut app, "3gS");
        assert_eq!(approach(&app), [o; 4]);
        assert_eq!(app.editor.cursor.beat, 0);
        press(&mut app, "2gs");
        assert_eq!(approach(&app), [o, slur, slur, o]);
        press(&mut app, "u");
        assert_eq!(approach(&app), [o; 4], "one undo step");
    }

    #[test]
    fn f_and_t_find_a_fret_on_the_line() {
        let mut app = new_app();
        // Two bars on one line: 3 5 12 5 | 3 . 15 5, and a 5 on the next
        // string down that the searches don't see.
        press(&mut app, "a3 5 12 5 3  15 5⎋");
        // Drawn, so both bars are known to be on one line.
        screen(&mut app);
        press(&mut app, "0j3la5⎋k0");
        assert_eq!(app.editor.measures().len(), 2);
        assert_eq!(app.lines[0], 0..2);
        let beat = |app: &App| {
            let c = app.editor.cursor;
            (c.measure, c.beat)
        };

        // `f`: the next fret starting with the digit, across the bar line.
        press(&mut app, "f5");
        assert_eq!(beat(&app), (0, 1));
        press(&mut app, "f1");
        assert_eq!(beat(&app), (0, 2), "12 starts with a 1");
        press(&mut app, "f3");
        assert_eq!(beat(&app), (1, 0));
        // `;` again, `,` the other way, and counts.
        press(&mut app, "0f5;");
        assert_eq!(beat(&app), (0, 3));
        press(&mut app, ",");
        assert_eq!(beat(&app), (0, 1));
        press(&mut app, "02f5");
        assert_eq!(beat(&app), (0, 3));
        press(&mut app, "3;");
        assert_eq!(beat(&app), (0, 3), "not that many: stays put");

        // `t` stops a beat short, and `;` gets past the match next to it.
        press(&mut app, "0t5");
        assert_eq!(beat(&app), (0, 0));
        press(&mut app, ";");
        assert_eq!(beat(&app), (0, 2));
        // `F` and `T` look back.
        press(&mut app, "$F5");
        assert_eq!(beat(&app), (0, 3));
        press(&mut app, "$T1");
        assert_eq!(beat(&app), (1, 3));
        press(&mut app, "$T3");
        assert_eq!(beat(&app), (1, 1));

        // With an operator: `f` / `t` take in the beat they stop on, `F` /
        // `T` leave out the cursor's.
        press(&mut app, "0dt3");
        assert_eq!(frets(&app, 0)[..5], [None, None, None, None, Some(3)]);
        press(&mut app, "u$dF3");
        assert_eq!(frets(&app, 0)[4..], [None, None, None, Some(5)]);
    }

    #[test]
    fn slides() {
        let mut app = new_app();
        // Between notes, the way the frets go, whichever key it is.
        press(&mut app, "s5 7/ 5/⎋");
        let out = screen(&mut app);
        assert!(out.contains("───5─/─7─\\─5───"), "\n{out}");
        // Again to pick it.
        press(&mut app, "\\");
        assert!(screen(&mut app).contains("───5─/─7───5───"));

        // From nowhere: up from below or down from above, and then the
        // other way.
        press(&mut app, "o");
        press(&mut app, "ls7⎋/");
        let up = Some(Approach::SlideIn(Slide::Up));
        let down = Some(Approach::SlideIn(Slide::Down));
        assert_eq!(app.editor.beat().approach[0], up);
        let out = screen(&mut app);
        assert!(out.contains("┬──────/7───"), "\n{out}");
        press(&mut app, "\\");
        assert_eq!(app.editor.beat().approach[0], down);
        press(&mut app, "\\");
        assert_eq!(app.editor.beat().approach[0], None);

        // Out of a note, into nothing.
        press(&mut app, "?");
        let out = screen(&mut app);
        assert!(out.contains("───7─/─────"), "\n{out}");
        press(&mut app, "|");
        assert_eq!(app.editor.beat().slide_out[0], Some(Slide::Down));
        press(&mut app, "ls9⎋h|");
        assert!(screen(&mut app).contains("A note comes right after"));
        // A note that comes after one sliding out stops it.
        assert_eq!(app.editor.beat().slide_out[0], None);

        // A held note slides out from its end.
        press(&mut app, "ll␣h?");
        let beats = &app.editor.measure().beats;
        assert_eq!(beats[2].slide_out[0], None);
        assert_eq!(beats[3].slide_out[0], Some(Slide::Up));
        let out = screen(&mut app);
        assert!(out.contains("9──(9)─/┤"), "\n{out}");
    }

    #[test]
    fn ctrl_space_ties_a_beat_to_the_one_before() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        let tied = |app: &App| -> Vec<bool> {
            app.editor.measure().beats.iter().map(|b| b.tied).collect()
        };
        // In Insert mode: a 5 held for two beats, then a 7.
        press(&mut app, "s5 ␣ 7⎋");
        assert_eq!(frets(&app, 0), [f(5), f(5), f(7), o]);
        assert_eq!(tied(&app), [false, true, false, false]);
        assert!(screen(&mut app).contains("───5──(5)──7───"));

        // In Normal mode, repeated with `.`, then untied again.
        press(&mut app, "o");
        press(&mut app, "s3⎋l␣");
        assert_eq!(frets(&app, 0)[4..], [f(3), f(3), o, o]);
        assert_eq!((app.mode, app.editor.cursor.beat), (Mode::Normal, 1));
        press(&mut app, "l.");
        assert_eq!(frets(&app, 0)[4..], [f(3), f(3), f(3), o]);
        assert_eq!(tied(&app), [false, true, true, false]);
        press(&mut app, "␣");
        assert_eq!(frets(&app, 0)[4..], [f(3), f(3), f(3), o]);
        assert_eq!(tied(&app), [false, true, false, false]);

        press(&mut app, "0␣");
        assert!(screen(&mut app).contains("Can't tie to a rest"));
        press(&mut app, "gg␣");
        let out = screen(&mut app);
        assert!(out.contains("No beat before this one to tie it to"));
    }

    #[test]
    fn y_and_d_take_motions() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        let all = [1, 2, 3, 4, 5, 6, 7, 8].map(Some);
        let pos =
            |app: &App| (app.editor.cursor.measure, app.editor.cursor.beat);
        press(&mut app, "s1 2 3 4⎋o");
        press(&mut app, "s5 6 7 8⎋");
        // Both bars are on one line.
        screen(&mut app);
        assert_eq!(frets(&app, 0), all);

        // `yw`: up to the next bar. Pasting over bar 2 shows what it got.
        press(&mut app, "gglywGp");
        assert_eq!(frets(&app, 0)[4..], [f(2), f(3), f(4), f(8)]);
        // `ye`: to the end of the bar, the last beat included.
        press(&mut app, "uggyeGp");
        assert_eq!(frets(&app, 0)[4..], [f(1), f(2), f(3), f(4)]);
        // `yb` and `y0`: back to the start of the bar, or of the line. The
        // cursor goes there too.
        press(&mut app, "ugg2lyb");
        assert_eq!(pos(&app), (0, 0));
        press(&mut app, "Gp");
        assert_eq!(frets(&app, 0)[4..], [f(1), f(2), f(7), f(8)]);
        press(&mut app, "uGly0");
        assert_eq!(pos(&app), (0, 0));
        press(&mut app, "lp");
        assert_eq!(frets(&app, 0)[..6], [1, 1, 2, 3, 4, 5].map(Some));
        // `y$`: to the end of the line.
        press(&mut app, "ugg2ly$ggp");
        assert_eq!(frets(&app, 0), [3, 4, 5, 6, 7, 8, 7, 8].map(Some));

        // Counts on either side multiply: `2y2l` is four beats.
        press(&mut app, "ugg2y2lGp");
        assert_eq!(frets(&app, 0)[4..], [f(1), f(2), f(3), f(4)]);
        // `y2w` runs out of bars, so it takes everything to the end.
        press(&mut app, "ugg2ly2wggp");
        assert_eq!(frets(&app, 0), [3, 4, 5, 6, 7, 8, 7, 8].map(Some));
        press(&mut app, "u");
        assert_eq!(frets(&app, 0), all);

        // `dw` leaves rests and yanks, and `.` repeats it.
        press(&mut app, "ggldw");
        assert_eq!(frets(&app, 0)[..4], [f(1), o, o, o]);
        assert_eq!(pos(&app), (0, 1));
        press(&mut app, "w.");
        assert!(frets(&app, 0)[1..].iter().all(Option::is_none));
        press(&mut app, "ggp");
        assert_eq!(frets(&app, 0)[..4], [f(5), f(6), f(7), f(8)]);
        press(&mut app, "uuu");
        assert_eq!(frets(&app, 0), all);

        // `dgg` and `yG` work in whole bars.
        press(&mut app, "Gdgg");
        assert_eq!(app.editor.measures().len(), 1);
        press(&mut app, "uggyGP");
        assert_eq!(app.editor.measures().len(), 4);
        assert_eq!(frets(&app, 0)[8..], all);

        // Another string isn't a range, and Esc gives up on the operator.
        press(&mut app, "uyj");
        assert_eq!(app.editor.cursor.string, 0);
        press(&mut app, "2d3");
        assert!(screen(&mut app).contains("2d3"));
        press(&mut app, "⎋w");
        assert_eq!(frets(&app, 0), all);
    }

    #[test]
    fn ge_goes_back_to_the_end_of_the_previous_measure() {
        let mut app = new_app();
        let pos =
            |app: &App| (app.editor.cursor.measure, app.editor.cursor.beat);
        press(&mut app, "3o");
        press(&mut app, "lge");
        assert_eq!(pos(&app), (2, 3));
        press(&mut app, "ge");
        assert_eq!(pos(&app), (1, 3), "from the end too");
        press(&mut app, "2ge");
        assert_eq!(pos(&app), (0, 0), "then the start of the tab");

        // After an operator, the beats in between and both ends.
        press(&mut app, "s1 2 3 4 5 6⎋");
        press(&mut app, "ggwlyge3wp");
        let f = Some;
        assert_eq!(frets(&app, 0)[12..], [f(4), f(5), f(6), None]);
    }

    #[test]
    fn gj_and_gk_go_to_the_start_of_the_next_line() {
        let mut app = new_app();
        let pos =
            |app: &App| (app.editor.cursor.measure, app.editor.cursor.beat);
        // Nine bars, three lines of three at this width.
        press(&mut app, "8o");
        screen(&mut app);
        assert_eq!(app.lines, [0..3, 3..6, 6..9]);

        press(&mut app, "gg2lgj");
        assert_eq!(pos(&app), (3, 0));
        press(&mut app, "w2lgj");
        assert_eq!(pos(&app), (6, 0));
        press(&mut app, "$gk");
        assert_eq!(pos(&app), (3, 0));
        // Counts stop at the first or last line.
        press(&mut app, "9gj");
        assert_eq!(pos(&app), (6, 0));
        press(&mut app, "lgj");
        assert_eq!(pos(&app), (6, 0), "the start of the last line");
        press(&mut app, "$9gk");
        assert_eq!(pos(&app), (0, 0));

        // Ctrl+D / Ctrl+U are the same, and don't undo or start a delete.
        press(&mut app, "l⌃d");
        assert_eq!(pos(&app), (3, 0));
        press(&mut app, "2⌃d");
        assert_eq!(pos(&app), (6, 0));
        press(&mut app, "$⌃u");
        assert_eq!(pos(&app), (3, 0));
        press(&mut app, "x");
        assert!(app.pending.is_empty());

        // They're not something to delete or yank up to.
        press(&mut app, "ggs1 2 3 4 5 6 7 8 9 1 2 3 4 5 6 7⎋");
        press(&mut app, "ggw2ldgjdgkygjp");
        let fretted = [1, 2, 3, 4, 5, 6, 7, 8, 9, 1, 2, 3, 4, 5, 6, 7];
        assert_eq!(frets(&app, 0)[..16], fretted.map(Some));
        assert_eq!(app.editor.measures().len(), 9);
        assert_eq!(pos(&app), (1, 2));
    }

    #[test]
    fn naming_sections() {
        let mut app = new_app();
        press(&mut app, "o:section Chorus⏎");
        assert!(screen(&mut app).contains("2 Chorus"));
        press(&mut app, "gg:sec Verse 1⏎");
        assert!(screen(&mut app).contains("1 Verse 1"));
        // On its own, it takes the name away; `u` brings it back.
        press(&mut app, ":section⏎");
        assert!(!screen(&mut app).contains("Verse"));
        press(&mut app, "u");
        assert!(screen(&mut app).contains("1 Verse 1"));
        let sections: Vec<_> = (app.editor.measures().iter())
            .map(|m| m.section.as_deref())
            .collect();
        assert_eq!(sections, [Some("Verse 1"), Some("Chorus")]);
    }

    #[test]
    fn jumping_between_sections() {
        let mut app = new_app();
        let pos =
            |app: &App| (app.editor.cursor.measure, app.editor.cursor.beat);
        let sections = |app: &App| -> Vec<Option<String>> {
            app.editor
                .measures()
                .iter()
                .map(|m| m.section.clone())
                .collect()
        };
        // Nine bars: a Verse at bar 3, a Chorus at bar 6 and an Outro at 8.
        press(&mut app, "8ogg2w:sec Verse⏎3w:sec Chorus⏎2w:sec Outro⏎");

        press(&mut app, "gg]]");
        assert_eq!(pos(&app), (2, 0));
        press(&mut app, "]]");
        assert_eq!(pos(&app), (5, 0));
        press(&mut app, "2]]");
        assert_eq!(pos(&app), (8, 3), "past the last one, the very end");
        press(&mut app, "[[");
        assert_eq!(pos(&app), (7, 0));
        press(&mut app, "hh[[");
        assert_eq!(pos(&app), (5, 0), "the start of this section");
        press(&mut app, "2[[");
        assert_eq!(pos(&app), (0, 0));
        press(&mut app, "3]]");
        assert_eq!(pos(&app), (7, 0));

        // `y]]` yanks the rest of the section as bars, to paste as bars.
        press(&mut app, "gg5wy]]Gp");
        assert_eq!(app.editor.measures().len(), 11);
        assert_eq!(sections(&app)[9].as_deref(), Some("Chorus"));
        // From the middle of a section, `y[[` takes it from its start.
        press(&mut app, "ugg6wly[[");
        assert_eq!(pos(&app), (5, 0));
        press(&mut app, "Gp");
        assert_eq!(app.editor.measures().len(), 11);
        // `d]]` takes the bars out.
        press(&mut app, "ugg2wd]]");
        let names: Vec<_> = sections(&app).into_iter().flatten().collect();
        assert_eq!(names, ["Chorus", "Outro"]);
        assert_eq!(app.editor.measures().len(), 6);
    }

    #[test]
    fn tuning_command() {
        let mut app = new_app();
        press(&mut app, ":tuning⏎");
        assert!(screen(&mut app).contains("tuning: E A D G B E"));

        // Lowest string first; the labels widen for longer names.
        press(&mut app, ":tuning D A D G B Eb⏎");
        let out = screen(&mut app);
        let labels: Vec<String> = (out.lines().skip(2).take(6))
            .map(|line| line.chars().take(3).collect())
            .collect();
        assert_eq!(labels, ["Eb├", "B ├", "G ├", "D ├", "A ├", "D ├"]);
        assert!(app.editor.is_modified());

        press(&mut app, ":tun dadgbe⏎:tun⏎");
        assert!(screen(&mut app).contains("tuning: D A D G B E"));
        press(&mut app, ":tuning E A D⏎");
        assert!(screen(&mut app).contains("tuning needs 6 strings, got 3"));
        press(&mut app, "uu:tuning⏎");
        assert!(screen(&mut app).contains("tuning: E A D G B E"));
        assert!(!app.editor.is_modified());
    }

    #[test]
    fn line_motions_follow_the_wrapped_lines_on_screen() {
        let mut app = new_app();
        press(&mut app, "5o");
        // At 72 columns that's two lines of three bars each.
        screen(&mut app);
        assert_eq!(app.lines, [0..3, 3..6]);
        let pos =
            |app: &App| (app.editor.cursor.measure, app.editor.cursor.beat);

        press(&mut app, "0");
        assert_eq!(pos(&app), (3, 0));
        press(&mut app, "6ls7⎋0^");
        assert_eq!(pos(&app), (4, 2), "^ skips leading rests");
        press(&mut app, "$");
        assert_eq!(pos(&app), (5, 3));
        press(&mut app, "gg$");
        assert_eq!(pos(&app), (2, 3));
        press(&mut app, "^");
        assert_eq!(pos(&app), (0, 0), "no notes on the line");
        press(&mut app, "2$");
        assert_eq!(pos(&app), (5, 3), "2$ is the end of the next line");
    }

    #[test]
    fn space_at_the_end_adds_a_measure() {
        let mut app = new_app();
        press(&mut app, "s1 2 3 4 5⎋");
        assert_eq!(app.editor.measures().len(), 2);
        let (o, f) = (None, Some);
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4), f(5), o, o, o]);
    }

    #[test]
    fn dot_repeats_an_insert_session() {
        let mut app = new_app();
        press(&mut app, "s5 7⎋l.");
        let (o, f) = (None, Some);
        assert_eq!(frets(&app, 0), [f(5), f(7), f(5), f(7)]);
        // ...and it's one undo step too.
        press(&mut app, "u");
        assert_eq!(frets(&app, 0), [f(5), f(7), o, o]);
    }

    #[test]
    fn counted_changes_and_dot_with_a_new_count() {
        let mut app = new_app();
        press(&mut app, "o");
        press(&mut app, "ggs1 1 1 1 1 1 1 1⎋");
        assert_eq!(frets(&app, 0), [Some(1); 8]);
        press(&mut app, "gg2x");
        let (o, f) = (None, Some(1));
        assert_eq!(frets(&app, 0), [o, o, f, f, f, f, f, f]);
        press(&mut app, "w3.");
        assert_eq!(frets(&app, 0), [o, o, f, f, o, o, o, f]);
        // `3x` + `3.` were one undo step each.
        press(&mut app, "uu");
        assert_eq!(frets(&app, 0), [f; 8]);
    }

    #[test]
    fn adding_beats_splits_them_and_stays_in_normal_mode() {
        let mut app = new_app();
        let pos =
            |app: &App| (app.editor.cursor.measure, app.editor.cursor.beat);
        let (o, f) = (None, Some);
        press(&mut app, "s1 2 3 4⎋");

        // `A` / `I`: the beat is cut in half, with a rest after / before.
        press(&mut app, "ggA");
        assert_eq!((app.mode, pos(&app)), (Mode::Normal, (0, 1)));
        assert_eq!(frets(&app, 0), [f(1), o, f(2), f(3), f(4)]);
        press(&mut app, "hI");
        assert_eq!((app.mode, pos(&app)), (Mode::Normal, (0, 0)));
        assert_eq!(frets(&app, 0), [o, f(1), o, f(2), f(3), f(4)]);
        assert!(app.editor.measure().is_complete());
        press(&mut app, "uu");

        // `o` / `O`: a bar after / before this one.
        press(&mut app, "o");
        assert_eq!((app.mode, pos(&app)), (Mode::Normal, (1, 0)));
        press(&mut app, "ggO");
        assert_eq!((app.mode, pos(&app)), (Mode::Normal, (0, 0)));
        assert_eq!(app.editor.measures().len(), 3);
        assert_eq!(frets(&app, 0)[4..8], [f(1), f(2), f(3), f(4)]);

        // They repeat with `.` and take counts, down to 64ths.
        press(&mut app, "Al.");
        assert_eq!(app.editor.measure().beats.len(), 6);
        press(&mut app, "uu");
        assert_eq!(app.editor.measure().beats.len(), 4);
        press(&mut app, "5A");
        assert_eq!(app.editor.measure().beats.len(), 8);
        assert!(app.editor.measure().is_complete());
        assert!(screen(&mut app).contains("Can't split a 64th"));
        press(&mut app, "u");
        assert_eq!(app.editor.measure().beats.len(), 4);
    }

    #[test]
    fn delete_yank_and_paste_with_counts() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        press(&mut app, "s1 2 3 4⎋0");

        // `p` writes over the beats from the cursor on.
        press(&mut app, "2yy2lp");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(1), f(2)]);
        press(&mut app, "u0yyl3p");
        assert_eq!(frets(&app, 0), [f(1), f(1), f(1), f(1)]);
        press(&mut app, "$2p");
        assert!(
            screen(&mut app)
                .contains("Not enough room before the end of the tab")
        );
        press(&mut app, "u");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4)]);

        // `dd` leaves rests behind.
        press(&mut app, "0l2dd");
        assert_eq!(frets(&app, 0), [f(1), o, o, f(4)]);

        // `P` pushes everything after it later, into a new bar if need be.
        press(&mut app, "0P");
        assert_eq!(frets(&app, 0), [f(2), f(3), f(1), o, o, f(4), o, o]);
        let measures = &app.editor.measures();
        assert_eq!(measures.len(), 2);
        assert!(measures.iter().all(|measure| measure.is_complete()));

        press(&mut app, "2dm");
        assert_eq!(app.editor.tab, Tab::default());
    }

    #[test]
    fn visual_mode_deletes_yanks_and_pastes_beats() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        let all = [1, 2, 3, 4, 5, 6, 7, 8].map(Some);
        press(&mut app, "s1 2 3 4⎋o");
        press(&mut app, "s5 6 7 8⎋");
        screen(&mut app);

        // `v` and motions select beats, and `d` turns them into rests,
        // yanking them.
        press(&mut app, "ggvll");
        assert_eq!(app.mode, Mode::Visual(Visual::Beats));
        assert!(screen(&mut app).contains("-- VISUAL --"));
        press(&mut app, "d");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(frets(&app, 0), [o, o, o, f(4), f(5), f(6), f(7), f(8)]);
        press(&mut app, "Gp");
        assert_eq!(frets(&app, 0)[4..], [f(1), f(2), f(3), f(8)]);
        press(&mut app, "uu");
        assert_eq!(frets(&app, 0), all);

        // Across a bar line, from either end: `o` swaps them.
        press(&mut app, "gg3lvlohx");
        assert_eq!(frets(&app, 0), [f(1), f(2), o, o, o, f(6), f(7), f(8)]);
        // `.` does it again from the cursor, the same keys.
        press(&mut app, "uGl.");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4), o, o, o, f(8)]);
        press(&mut app, "u");

        // `y` goes to the start, like vim.
        press(&mut app, "G$vhhy");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!((app.editor.cursor.measure, app.editor.cursor.beat), (1, 1));
        press(&mut app, "ggp");
        assert_eq!(frets(&app, 0)[..4], [f(6), f(7), f(8), f(4)]);
        press(&mut app, "u");

        // `p` pastes in place of what's selected, and yanks that; `P`
        // keeps what was yanked.
        press(&mut app, "ggyylvlp");
        assert_eq!(frets(&app, 0)[..4], [f(1), f(1), o, f(4)]);
        press(&mut app, "ggp");
        assert_eq!(frets(&app, 0)[..4], [f(2), f(3), o, f(4)]);
        press(&mut app, "uuggyylvlP$vP");
        assert_eq!(frets(&app, 0)[..4], [f(1), f(1), o, f(4)]);
        assert_eq!(frets(&app, 0)[4..], [f(5), f(6), f(7), f(1)]);

        // Esc, or `v` again, stops selecting.
        press(&mut app, "v⎋");
        assert_eq!(app.mode, Mode::Normal);
        press(&mut app, "vv");
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn visual_measure_mode_takes_whole_measures() {
        let mut app = new_app();
        press(&mut app, "s1 2 3 4⎋o");
        press(&mut app, "s5 6 7 8⎋");
        screen(&mut app);

        press(&mut app, "ggllV");
        assert!(screen(&mut app).contains("-- VISUAL MEASURE --"));
        press(&mut app, "y");
        press(&mut app, "GVp");
        assert_eq!(frets(&app, 0), [1, 2, 3, 4, 1, 2, 3, 4].map(Some));
        assert_eq!(app.editor.measures().len(), 2);
        press(&mut app, "u");

        // Switching from `v` keeps the ends, now whole measures.
        press(&mut app, "gglvwVd");
        assert_eq!(app.editor.tab, Tab::default());
    }

    #[test]
    fn visual_block_mode_takes_some_strings() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        press(&mut app, "s1 2 3 4⎋");
        press(&mut app, "ggjs5 6 7 8⎋");
        press(&mut app, "ggjs9 9 9 9⎋");

        // Strings 1 and 2, beats 1 and 2.
        press(&mut app, "ggkk⌃vjl");
        assert!(screen(&mut app).contains("-- VISUAL BLOCK --"));
        press(&mut app, "d");
        assert_eq!(frets(&app, 0), [o, o, f(3), f(4)]);
        assert_eq!(frets(&app, 1), [o, o, f(7), f(8)]);
        assert_eq!(frets(&app, 2), [f(9); 4]);
        let cursor = app.editor.cursor;
        assert_eq!((cursor.beat, cursor.string), (0, 0));

        // `y` takes just those strings' notes. The cursor goes to the
        // block's top left. Undo puts the cursor back on beat 2, string 2.
        press(&mut app, "u⌃vkhy");
        let cursor = app.editor.cursor;
        assert_eq!((cursor.beat, cursor.string), (0, 0));
        // `p` puts them on as many beats from the cursor, from its string
        // down, leaving the other strings be.
        press(&mut app, "llp");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(1), f(2)]);
        assert_eq!(frets(&app, 1), [f(5), f(6), f(5), f(6)]);
        assert_eq!(frets(&app, 2), [f(9); 4]);
        press(&mut app, "ujp");
        assert_eq!(frets(&app, 1), [f(5), f(6), f(1), f(2)]);
        assert_eq!(frets(&app, 2), [f(9), f(9), f(5), f(6)]);
        press(&mut app, "u4jp");
        assert!(screen(&mut app).contains("doesn't fit below this string"));

        // A beat at a time, keeping the beats' own lengths: here a half
        // note, then a quarter in the next bar.
        press(&mut app, "ggkkkkkoggll+p");
        let measures = app.editor.measures();
        assert_eq!(measures[0].beats.len(), 3);
        assert_eq!(measures[0].beats[2].duration.value.name(), "half");
        assert_eq!(frets(&app, 0)[..4], [f(1), f(2), f(1), f(2)]);
        assert_eq!(frets(&app, 2)[..4], [f(9), f(9), f(9), o]);
    }

    #[test]
    fn ctrl_a_and_ctrl_x_change_the_fret_of_a_note() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        press(&mut app, "s5 7 ␣⎋0");
        press(&mut app, "⌃a");
        assert_eq!(frets(&app, 0), [f(6), f(7), f(7), o]);
        // A count, and `.` again; only this string.
        press(&mut app, "l3⌃xl.");
        assert_eq!(frets(&app, 0), [f(6), f(1), f(1), o]);
        assert!(app.editor.measure().beats[2].tied);
        press(&mut app, "j⌃a");
        assert!(screen(&mut app).contains("No notes to transpose"));
        press(&mut app, "k⌃x2⌃x");
        assert!(screen(&mut app).contains("A fret would go below 0"));
        assert_eq!(frets(&app, 0), [f(6), f(0), f(0), o]);
        press(&mut app, "100⌃a");
        assert!(screen(&mut app).contains("A fret would go past 99"));
    }

    #[test]
    fn pasting_over_a_block() {
        let mut app = new_app();
        let f = Some;
        press(&mut app, "s1 2 3 4⎋");
        press(&mut app, "ggjs5 6 7 8⎋");
        // String 2's 5 and 6, in place of its 7 and 8; string 1 stays.
        press(&mut app, "gg⌃vly");
        press(&mut app, "ll⌃vlp");
        assert_eq!(frets(&app, 1), [f(5), f(6), f(5), f(6)]);
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4)]);
        // What it pasted over is yanked, as a block too.
        press(&mut app, "0p");
        assert_eq!(frets(&app, 1), [f(7), f(8), f(5), f(6)]);
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4)]);
    }

    #[test]
    fn typing_into_a_block() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        // G: 2 3 - and D: 2 - 4, over three beats.
        press(&mut app, "ggjjs2 3⎋ggjs2  4⎋");
        let block = |app: &App| (frets(app, 2), frets(app, 3));
        assert_eq!(
            block(&app),
            (vec![f(2), f(3), o, o], vec![f(2), o, f(4), o])
        );
        let select = "ggkkkkk2j⌃vjll";

        // `I`: in front of every note, changing as it's typed.
        press(&mut app, &format!("{select}I1"));
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(app.text, 1);
        assert_eq!(
            block(&app),
            (vec![f(12), f(13), o, o], vec![f(12), o, f(14), o])
        );
        // Not if a note would get three digits; Backspace takes it back.
        press(&mut app, "5");
        assert_eq!(frets(&app, 2)[0], f(12));
        press(&mut app, "⌫");
        assert_eq!(frets(&app, 2)[0], f(2));
        press(&mut app, "1⎋");
        assert_eq!(app.mode, Mode::Normal);
        // One undo for all of it.
        press(&mut app, "u");
        assert_eq!(frets(&app, 2)[..2], [f(2), f(3)]);

        // `A`: after them. Not a leading 0 with `I`.
        press(&mut app, &format!("{select}A0⎋"));
        assert_eq!(
            block(&app),
            (vec![f(20), f(30), o, o], vec![f(20), o, f(40), o])
        );
        press(&mut app, &format!("u{select}I0"));
        assert_eq!(frets(&app, 2)[0], f(2));
        press(&mut app, "⎋");

        // `c`: one fret on every spot; `r`: on every note.
        press(&mut app, &format!("{select}c5⎋"));
        assert_eq!(
            block(&app),
            (vec![f(5), f(5), f(5), o], vec![f(5), f(5), f(5), o])
        );
        press(&mut app, &format!("u{select}r7⎋"));
        assert_eq!(
            block(&app),
            (vec![f(7), f(7), o, o], vec![f(7), o, f(7), o])
        );
        // `.` does it again, as many beats and strings from the cursor.
        press(&mut app, "u");
        press(&mut app, "ggkkkkk2j.");
        assert_eq!(
            block(&app),
            (vec![f(7), f(7), o, o], vec![f(7), o, f(7), o])
        );

        // Nothing to type into.
        press(&mut app, "ggjjjj⌃vjI");
        assert!(screen(&mut app).contains("No notes in the selection"));
        assert_eq!(app.mode, Mode::Visual(Visual::Block));
    }

    #[test]
    fn changing_and_replacing_in_v_and_v_measure() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        press(&mut app, "s1 2 3 4⎋o");
        press(&mut app, "s5 6 7 8⎋");
        press(&mut app, "ggjs9⎋");

        // `c`: rests in place of the selection, yanked, and typing from its
        // first beat.
        press(&mut app, "ggklvl");
        press(&mut app, "c");
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!((app.editor.cursor.measure, app.editor.cursor.beat), (0, 1));
        assert_eq!(frets(&app, 0)[..4], [f(1), o, o, f(4)]);
        press(&mut app, "7 7⎋");
        assert_eq!(frets(&app, 0)[..4], [f(1), f(7), f(7), f(4)]);
        // All one undo.
        press(&mut app, "u");
        assert_eq!(frets(&app, 0)[..4], [f(1), f(2), f(3), f(4)]);
        // What it cleared was yanked.
        press(&mut app, "G0p");
        assert_eq!(frets(&app, 0)[4..], [f(2), f(3), f(7), f(8)]);
        press(&mut app, "u");

        // `V` keeps the measures, and `s` is the same.
        press(&mut app, "ggVs3⎋");
        assert_eq!(app.editor.measures().len(), 2);
        assert_eq!(frets(&app, 0)[..4], [f(3), o, o, o]);
        assert_eq!(frets(&app, 1)[0], o);
        press(&mut app, "u");

        // `r`: every note selected, on every string, on one fret.
        press(&mut app, "ggvlr5");
        assert_eq!(app.mode, Mode::Insert);
        assert_eq!(frets(&app, 0)[..3], [f(5), f(5), f(3)]);
        assert_eq!(frets(&app, 1)[0], f(5));
        press(&mut app, "⎋u");
        press(&mut app, "GVr12⎋");
        assert_eq!(frets(&app, 0)[4..], [f(12); 4]);
        assert_eq!(frets(&app, 0)[..2], [f(1), f(2)]);
    }

    #[test]
    fn transposing_a_selection() {
        let mut app = new_app();
        let f = Some;
        let ends = |app: &App| {
            let selection = app.selection().unwrap();
            (selection.first, selection.last)
        };
        press(&mut app, "s1 2 3 4⎋");
        press(&mut app, "0v$⌃a");
        assert_eq!(frets(&app, 0), [f(2), f(3), f(4), f(5)]);
        // The selection stays, to go again or the other way.
        assert_eq!(app.mode, Mode::Visual(Visual::Beats));
        assert_eq!(ends(&app), ((0, 0), (0, 3)));
        assert_eq!(app.editor.cursor.beat, 3);
        press(&mut app, "⌃a2⌃x");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4)]);
        // Each one is undone on its own.
        press(&mut app, "⎋u");
        assert_eq!(frets(&app, 0), [f(3), f(4), f(5), f(6)]);
        press(&mut app, "u");

        // Not below 0: nothing changes, and it can be tried again.
        press(&mut app, "0v$3⌃x");
        assert_eq!(app.mode, Mode::Visual(Visual::Beats));
        assert!(screen(&mut app).contains("A fret would go below 0"));
        press(&mut app, "⌃x⎋");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4)]);
        // `.` is the selection and what worked on it, from the cursor.
        press(&mut app, "0ll.");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(2), f(3)]);
        press(&mut app, "⎋");

        // A block only changes its strings.
        press(&mut app, "ggjs5 5⎋");
        press(&mut app, "ggk⌃vjl12⌃a⎋");
        assert_eq!(frets(&app, 0), [f(13), f(14), f(2), f(3)]);
        assert_eq!(frets(&app, 1), [f(17), f(17), None, None]);

        // A held note goes up whole, even if only some of it is selected.
        press(&mut app, "ko");
        press(&mut app, "s5 ␣⎋v⌃a");
        assert_eq!(frets(&app, 0)[4..6], [f(6), f(6)]);
        assert!(app.editor.measure().beats[1].tied);
    }

    #[test]
    fn changing_the_length_of_a_selection() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        let ends = |app: &App| {
            let selection = app.selection().unwrap();
            (selection.first, selection.last)
        };
        press(&mut app, "s1 2 3 4⎋");

        // Shorter closes them up, with a rest after. The selection stays
        // on the same notes, to go again.
        press(&mut app, "0vl-");
        assert_eq!(frets(&app, 0), [f(1), f(2), o, f(3), f(4)]);
        assert!(app.editor.measure().is_complete());
        assert_eq!(ends(&app), ((0, 0), (0, 1)));
        press(&mut app, "-");
        assert_eq!(frets(&app, 0), [f(1), f(2), o, o, f(3), f(4)]);
        assert_eq!(ends(&app), ((0, 0), (0, 1)));
        // Longer takes the time from what comes after, and the selection
        // grows with it, whichever end the cursor's at.
        press(&mut app, "⎋uu");
        press(&mut app, "0lvh+");
        assert_eq!(frets(&app, 0), [f(1), f(2)]);
        assert_eq!(ends(&app), ((0, 0), (0, 1)));
        assert_eq!(app.editor.cursor.beat, 0);
        // Dotted, it takes half the next beat.
        press(&mut app, "⎋u0vg.");
        assert_eq!(frets(&app, 0), [f(1), f(2), f(3), f(4)]);
        assert!(app.editor.measure().beats[0].duration.dotted);
        assert_eq!(ends(&app), ((0, 0), (0, 0)));
        // Too long for what's left of the tab.
        press(&mut app, "⎋u0v$+");
        assert!(screen(&mut app).contains("Not enough room"));
    }

    #[test]
    fn the_selection_is_highlighted() {
        let mut app = new_app();
        press(&mut app, "s1 2 3 4⎋0vll");
        let mut terminal = Terminal::new(TestBackend::new(72, 16)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        let lit = |y: u16| -> String {
            (0..buf.area.width)
                .map(|x| &buf[(x, y)])
                .filter(|cell| {
                    cell.bg == Color::DarkGray
                        || cell.modifier.contains(Modifier::REVERSED)
                })
                .map(|cell| cell.symbol())
                .collect()
        };
        // One band, up to the cursor (reversed) on the top string.
        assert_eq!(lit(2), "1───2───3");
        assert_eq!(lit(7).chars().count(), 9);
        assert_eq!(lit(8), "");
    }

    #[test]
    fn parts_share_their_bars() {
        let mut app = new_app();
        let (o, f) = (None, Some);
        let lens = |app: &App| -> Vec<usize> {
            (app.editor.tab.parts.iter())
                .map(|part| part.measures.len())
                .collect()
        };
        press(&mut app, "s1 2 3 4⎋");
        press(&mut app, ":part Lead⏎");
        assert_eq!(app.editor.cursor.part, 1);
        let out = screen(&mut app);
        assert!(out.contains("Lead 2/2"), "\n{out}");
        // Its own notes, and its own rhythm.
        assert_eq!(frets(&app, 0), [o, o, o, o]);
        press(&mut app, "0s7⎋+");
        assert_eq!(frets(&app, 0), [f(7), o, o]);
        assert_eq!(app.editor.tab.parts[0].measures[0].beats.len(), 4);

        // But a measure added in one part is in every part, and so are
        // time signatures and sections.
        press(&mut app, "o:ts 3/4⏎:section Solo⏎");
        assert_eq!(lens(&app), [2, 2]);
        let guitar = &app.editor.tab.parts[0].measures[1];
        assert_eq!(guitar.time_signature.to_string(), "3/4");
        assert!(guitar.is_complete());
        assert_eq!(guitar.section.as_deref(), Some("Solo"));
        // Taking one out of Guitar takes it out of Lead; undo puts it back.
        press(&mut app, ":part guitar⏎");
        assert_eq!(app.editor.cursor.part, 0);
        press(&mut app, "dm");
        assert_eq!(lens(&app), [1, 1]);
        press(&mut app, "u");
        assert_eq!(lens(&app), [2, 2]);

        // Going to another part keeps to the time: the third quarter of
        // Guitar is the second beat of Lead, after its half note.
        press(&mut app, "gg0ll:pn⏎");
        let cursor = app.editor.cursor;
        assert_eq!((cursor.part, cursor.beat), (1, 1));
        press(&mut app, ":pn⏎0l:pn⏎");
        let cursor = app.editor.cursor;
        assert_eq!((cursor.part, cursor.beat), (1, 0));
        press(&mut app, ":part 1⏎");
        assert_eq!(app.editor.cursor.part, 0);
        press(&mut app, ":part 3⏎");
        assert!(screen(&mut app).contains("There's no part 3: there are 2"));

        // Yanked in one part, pasted in another: over the first half of
        // the half note, which still sounds for the rest of it.
        press(&mut app, "0yy:pp⏎0p");
        assert_eq!(frets(&app, 0)[..2], [f(1), f(7)]);

        // Renaming and deleting.
        press(&mut app, ":part! Guitar⏎");
        assert!(screen(&mut app).contains("already a part called that"));
        press(&mut app, ":part! Solo⏎:part⏎");
        assert!(screen(&mut app).contains("part 2 of 2: Solo (Guitar, Solo)"));
        press(&mut app, ":delpart⏎");
        assert_eq!(app.editor.tab.parts.len(), 1);
        assert_eq!(app.editor.cursor.part, 0);
        press(&mut app, ":delpart⏎");
        assert!(screen(&mut app).contains("Can't delete the only part"));
        press(&mut app, "u");
        assert_eq!(app.editor.tab.parts[1].name, "Solo");
    }

    #[test]
    fn every_part_stacked() {
        let mut app = new_app();
        press(&mut app, ":part Solo⏎:part 1⏎");
        assert!(!screen(&mut app).contains("Solo   E├"));
        press(&mut app, ":stack⏎");
        let out = screen(&mut app);
        assert!(out.contains("Showing every part"), "\n{out}");
        assert!(out.contains("Guitar E├"), "\n{out}");
        assert!(out.contains("Solo   E├"), "\n{out}");

        // Past the last string is the next part's first, and back.
        press(&mut app, "5j");
        assert_eq!(app.editor.cursor.part, 0);
        press(&mut app, "j");
        let cursor = app.editor.cursor;
        assert_eq!((cursor.part, cursor.string), (1, 0));
        press(&mut app, "k");
        let cursor = app.editor.cursor;
        assert_eq!((cursor.part, cursor.string), (0, 5));
        // Not in Visual mode, which stays in one part.
        press(&mut app, "vj⎋");
        assert_eq!(app.editor.cursor.part, 0);
        // Nor with one part shown.
        press(&mut app, ":stack⏎j");
        assert_eq!(app.editor.cursor.part, 0);
    }
}
