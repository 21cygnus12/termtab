//! Draws a [`Tab`] in the terminal, Songsterr style: fret numbers on the
//! strings, rhythm stems and beams underneath, wrapping measures onto new
//! lines ("systems") to fit the width.

use std::{collections::BTreeMap, ops::Range};

use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Widget,
};

use crate::{
    box_drawing as bd,
    editor::Cursor,
    tab::{Beat, Link, Measure, NoteValue, Part, STRINGS, Tab, TimeSignature},
};

/// Rows above the first system: the title.
pub const HEADER_HEIGHT: u16 = 1;
/// A part's strings, two rhythm rows and a row for the dots of notes whose
/// stems take up both. A line of measures ("system") is the measure
/// numbers and then each part shown; the measure numbers of the next line
/// keep it apart from the one above.
pub const PART_HEIGHT: u16 = STRINGS as u16 + 3;

/// Dashes between a bar line and the measure's first beat.
const LEAD: u16 = 3;
/// Dashes after each beat's fret numbers.
const GAP: u16 = 3;
/// Which string rests are drawn on.
const REST_STRING: usize = 2;
const DOT: char = '·';
/// The two halves of a slur's arc: the top of a circle drawn in twelfths.
const ARC_LEFT: char = '\u{1CC31}';
const ARC_RIGHT: char = '\u{1CC32}';

/// Big time signature digits, three rows tall.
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

/// Where everything goes horizontally. Recomputed every frame (it's cheap),
/// so resizing the terminal just works.
pub struct Layout {
    /// Which parts are drawn, top to bottom.
    pub parts: Vec<usize>,
    /// Columns for the part names before the string names, if shown.
    pub name_width: Option<u16>,
    /// Up to the `├` after the string names.
    pub label_width: u16,
    pub systems: Vec<Vec<MeasureLayout>>,
}

pub struct MeasureLayout {
    pub index: usize,
    /// First column after the previous bar line.
    pub x: u16,
    /// Width including the closing bar line.
    pub width: u16,
    pub show_time_signature: bool,
    /// The time signature the next line starts with, if this is the last
    /// measure on its line and the next one changes it. Drawn after the bar
    /// line as a warning, like the courtesy time signature in sheet music.
    pub courtesy: Option<TimeSignature>,
    /// Column and width of each beat's fret numbers, for each part drawn.
    pub beats: Vec<Vec<(u16, u16)>>,
}

impl Layout {
    /// Lays out `parts` of `tab`, one under the other, with their names
    /// beside them if there's more than one.
    pub fn new(tab: &Tab, parts: Vec<usize>, width: u16) -> Self {
        let name_width = (parts.len() > 1).then(|| {
            (parts.iter())
                .map(|&p| tab.parts[p].name.chars().count() as u16)
                .max()
                .unwrap_or(0)
        });
        let label_width = (parts.iter())
            .flat_map(|&p| &tab.parts[p].tuning)
            .map(|name| name.chars().count())
            .max()
            .unwrap_or(1) as u16
            + name_width.map_or(0, |width| width + 1);
        // String names, then `├`.
        let start = label_width + 1;

        // The parts share their bars, so any of them will do for those.
        let measures = &tab.parts[parts[0]].measures;
        let changes = |index: usize| {
            index == 0
                || measures[index - 1].time_signature
                    != measures[index].time_signature
        };
        let mut systems: Vec<Vec<MeasureLayout>> = Vec::new();
        let mut system: Vec<MeasureLayout> = Vec::new();
        let mut x = start;
        for index in 0..measures.len() {
            let mut measure =
                MeasureLayout::new(tab, &parts, index, x, changes(index));
            // If the next measure changes the time signature and this one
            // ends the line, the warning has to fit after it. (If the next
            // measure fits on this line after all, so did the warning.)
            let courtesy = (measures.get(index + 1))
                .filter(|_| changes(index + 1))
                .map_or(0, |next| courtesy_width(next.time_signature));
            if !system.is_empty()
                && measure.x + measure.width + courtesy > width
            {
                systems.push(std::mem::take(&mut system));
                x = start;
                measure =
                    MeasureLayout::new(tab, &parts, index, x, changes(index));
            }
            x += measure.width;
            system.push(measure);
        }
        systems.push(system);

        for i in 1..systems.len() {
            let next = &systems[i][0];
            if next.show_time_signature {
                let time_signature = measures[next.index].time_signature;
                if let Some(last) = systems[i - 1].last_mut() {
                    last.courtesy = Some(time_signature);
                }
            }
        }

        Self {
            parts,
            name_width,
            label_width,
            systems,
        }
    }

    /// Rows a line of measures takes up.
    pub fn system_height(&self) -> u16 {
        1 + self.parts.len() as u16 * PART_HEIGHT
    }

    /// The measures on each line, top to bottom.
    pub fn lines(&self) -> Vec<Range<usize>> {
        self.systems
            .iter()
            .map(|system| system[0].index..system[system.len() - 1].index + 1)
            .collect()
    }

    /// Where the fret numbers of `cursor`'s beat start on its string, as
    /// a column and row of the tab's area, if its line is scrolled into
    /// view.
    pub fn position(
        &self,
        cursor: Cursor,
        scroll: usize,
        height: u16,
    ) -> Option<(u16, u16)> {
        let system = self.system_of(cursor.measure);
        let measure = (self.systems[system].iter())
            .find(|measure| measure.index == cursor.measure)?;
        let row = self.parts.iter().position(|&p| p == cursor.part)?;
        let &(x, _) = measure.beats[row].get(cursor.beat)?;
        let lines = system.checked_sub(scroll)? as u16;
        let y = HEADER_HEIGHT
            + lines * self.system_height()
            + 1
            + row as u16 * PART_HEIGHT
            + cursor.string as u16;
        (y < height).then_some((x, y))
    }

    pub fn system_of(&self, measure: usize) -> usize {
        self.systems
            .iter()
            .position(|system| system.iter().any(|m| m.index == measure))
            .unwrap_or(0)
    }
}

impl MeasureLayout {
    fn new(
        tab: &Tab,
        parts: &[usize],
        index: usize,
        x: u16,
        show_time_signature: bool,
    ) -> Self {
        let measure = &tab.parts[parts[0]].measures[index];
        let mut first = x;
        if show_time_signature {
            first += time_signature_width(measure.time_signature) + 2;
        }
        first += LEAD;
        // Beats line up by when they start: every time a beat starts in any
        // of the parts gets a column, wide enough for the widest fret
        // number starting then, and each part's beats go in theirs.
        let starts = |p: usize| {
            let beats = &tab.parts[p].measures[index].beats;
            let mut tick = 0;
            beats.iter().map(move |beat| {
                let start = tick;
                tick += beat.duration.ticks();
                (start, beat)
            })
        };
        let mut widths: BTreeMap<u32, u16> = BTreeMap::new();
        for &p in parts {
            for (start, beat) in starts(p) {
                let width = widths.entry(start).or_default();
                *width = (*width).max(fret_width(beat));
            }
        }
        let mut col = first;
        let columns: BTreeMap<u32, u16> = (widths.into_iter())
            .map(|(start, width)| {
                let x = col;
                col += width + GAP;
                (start, x)
            })
            .collect();
        let beats = (parts.iter())
            .map(|&p| {
                starts(p)
                    .map(|(start, beat)| (columns[&start], fret_width(beat)))
                    .collect()
            })
            .collect();
        // Room for the measure number and the section name beside it, with
        // a space before the next measure's number.
        let label = |name: &String| name.chars().count() as u16 + 1;
        let above = (index + 1).to_string().len() as u16
            + measure.section.as_ref().map_or(0, label)
            + 1;
        Self {
            index,
            x,
            width: (col + 1 - x).max(above),
            show_time_signature,
            courtesy: None,
            beats,
        }
    }
}

fn fret_width(beat: &Beat) -> u16 {
    beat.frets
        .iter()
        .flatten()
        .map(|fret| fret.to_string().len() as u16)
        .max()
        .unwrap_or(1)
}

fn number_glyph(n: u8) -> [String; 3] {
    let digits: Vec<usize> =
        n.to_string().bytes().map(|b| (b - b'0') as usize).collect();
    std::array::from_fn(|row| {
        digits
            .iter()
            .map(|&d| DIGITS[d][row])
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn glyph_width(glyph: &[String; 3]) -> u16 {
    glyph[0].chars().count() as u16
}

fn time_signature_width(ts: TimeSignature) -> u16 {
    glyph_width(&number_glyph(ts.count))
        .max(glyph_width(&number_glyph(ts.unit)))
}

/// Columns a courtesy time signature takes after a bar line: a space and
/// the digits.
fn courtesy_width(ts: TimeSignature) -> u16 {
    1 + time_signature_width(ts)
}

/// Drawn on [`REST_STRING`] in place of a fret number.
fn rest_glyph(value: NoteValue) -> char {
    match value {
        NoteValue::Whole => '▀',
        NoteValue::Half => '▄',
        NoteValue::Quarter => 'ζ',
        NoteValue::Eighth => 'γ',
        NoteValue::Sixteenth => 'ψ',
        NoteValue::ThirtySecond => 'Ψ',
        NoteValue::SixtyFourth => 'Ж',
    }
}

/// What a beam (or flag) looks like in one of the two rhythm rows. The first
/// row holds a note's first two beams and the second row the next two, so an
/// eighth is a single line, a 16th a double line, a 32nd a double line over
/// a single one and a 64th two double lines.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Line {
    None,
    Single,
    Double,
}

impl Line {
    /// What `beams` beams come to in `row` (0 or 1).
    fn of(beams: usize, row: u16) -> Self {
        match beams.saturating_sub(row as usize * 2) {
            0 => Self::None,
            1 => Self::Single,
            _ => Self::Double,
        }
    }

    fn horizontal(self) -> Option<char> {
        match self {
            Self::None => None,
            Self::Single => Some(bd::LIGHT_HORIZONTAL),
            Self::Double => Some(bd::DOUBLE_HORIZONTAL),
        }
    }
}

/// The bottom of a stem, with beams joining from either side.
///
/// There is no character with a single line on one side and a double line
/// on the other, so where an eighth's beam meets a 16th's the stem is drawn
/// double on both sides.
fn stem_end(left: Line, right: Line) -> char {
    use Line::{Double, None, Single};
    match (left, right) {
        (None, None) => bd::LIGHT_VERTICAL,
        (None, Single) => bd::LIGHT_UP_AND_RIGHT,
        (Single, None) => bd::LIGHT_UP_AND_LEFT,
        (Single, Single) => bd::LIGHT_UP_AND_HORIZONTAL,
        (None, Double) => bd::UP_SINGLE_AND_RIGHT_DOUBLE,
        (Double, None) => bd::UP_SINGLE_AND_LEFT_DOUBLE,
        _ => bd::UP_SINGLE_AND_HORIZONTAL_DOUBLE,
    }
}

/// A stem passing through to the row below, with beams joining from either
/// side.
fn stem_crossing(left: Line, right: Line) -> char {
    use Line::{Double, None, Single};
    match (left, right) {
        (None, None) => bd::LIGHT_VERTICAL,
        (None, Single) => bd::LIGHT_VERTICAL_AND_RIGHT,
        (Single, None) => bd::LIGHT_VERTICAL_AND_LEFT,
        (Single, Single) => bd::LIGHT_VERTICAL_AND_HORIZONTAL,
        (None, Double) => bd::VERTICAL_SINGLE_AND_RIGHT_DOUBLE,
        (Double, None) => bd::VERTICAL_SINGLE_AND_LEFT_DOUBLE,
        _ => bd::VERTICAL_SINGLE_AND_HORIZONTAL_DOUBLE,
    }
}

pub struct TabView<'a> {
    pub tab: &'a Tab,
    pub layout: &'a Layout,
    pub cursor: Option<Cursor>,
    /// Draws the cursor as Insert mode's.
    pub insert: bool,
    /// What's selected in Visual mode.
    pub selection: Option<Selection>,
    /// Index of the first visible system.
    pub scroll: usize,
}

/// Beats selected in Visual mode, as `(measure, beat)`, on some strings.
pub struct Selection {
    pub first: (usize, usize),
    pub last: (usize, usize),
    pub strings: Range<usize>,
}

impl Selection {
    fn contains(&self, at: (usize, usize)) -> bool {
        self.first <= at && at <= self.last
    }
}

impl Widget for TabView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let mut canvas = Canvas { buf, area };

        let title_width = self.tab.title.chars().count() as u16;
        canvas.put(
            area.width.saturating_sub(title_width) / 2,
            0,
            &self.tab.title,
            Style::new().add_modifier(Modifier::BOLD),
        );

        let height = self.layout.system_height();
        for (i, system) in
            self.layout.systems.iter().enumerate().skip(self.scroll)
        {
            let y = HEADER_HEIGHT + (i - self.scroll) as u16 * height;
            if y >= area.height {
                break;
            }
            self.draw_system(&mut canvas, system, y);
        }
    }
}

impl TabView<'_> {
    /// The measure numbers and sections along the top, then each part.
    fn draw_system(&self, c: &mut Canvas, system: &[MeasureLayout], y: u16) {
        let measures = &self.tab.parts[self.layout.parts[0]].measures;
        for layout in system {
            let number = (layout.index + 1).to_string();
            c.put(layout.x, y, &number, Style::new().fg(Color::DarkGray));
            if let Some(section) = &measures[layout.index].section {
                let style =
                    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
                let x = layout.x + number.len() as u16 + 1;
                c.put(x, y, section, style);
            }
        }
        for (row, &p) in self.layout.parts.iter().enumerate() {
            let top = y + 1 + row as u16 * PART_HEIGHT;
            self.draw_part(c, system, row, p, top);
        }
    }

    /// Part `p`, drawn as the `row`th part shown, with its top string at
    /// `top`.
    fn draw_part(
        &self,
        c: &mut Canvas,
        system: &[MeasureLayout],
        row: usize,
        p: usize,
        top: u16,
    ) {
        let string_y = |string: usize| top + string as u16;
        let plain = Style::new();
        let part: &Part = &self.tab.parts[p];
        // Only the cursor's part shows it, and the selection.
        let cursor = self.cursor.filter(|cursor| cursor.part == p);
        let selection = self.selection.as_ref().filter(|_| cursor.is_some());

        let names_x = self.layout.name_width.map_or(0, |width| width + 1);
        if self.layout.name_width.is_some() {
            let style = if cursor.is_some() {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::DarkGray)
            };
            c.put(0, top, &part.name, style);
        }
        for (string, name) in part.tuning.iter().enumerate() {
            c.put(names_x, string_y(string), name, plain);
            c.put_char(
                self.layout.label_width,
                string_y(string),
                bd::LIGHT_VERTICAL_AND_RIGHT,
                plain,
            );
        }

        for (k, layout) in system.iter().enumerate() {
            let measure = &part.measures[layout.index];
            let last_in_system = k + 1 == system.len();
            let beats = &layout.beats[row];

            // Strings and the closing bar line.
            let bar_x = layout.x + layout.width - 1;
            let bar_style = if measure.is_complete() {
                plain
            } else {
                Style::new().fg(Color::Red)
            };
            for string in 0..STRINGS {
                let sy = string_y(string);
                for x in layout.x..bar_x {
                    c.put_char(x, sy, bd::LIGHT_HORIZONTAL, plain);
                }
                let bar = if last_in_system {
                    bd::LIGHT_VERTICAL_AND_LEFT
                } else if string == 0 {
                    bd::LIGHT_DOWN_AND_HORIZONTAL
                } else if string == STRINGS - 1 {
                    bd::LIGHT_UP_AND_HORIZONTAL
                } else {
                    bd::LIGHT_VERTICAL_AND_HORIZONTAL
                };
                c.put_char(bar_x, sy, bar, bar_style);
            }

            if layout.show_time_signature {
                draw_time_signature(
                    c,
                    measure.time_signature,
                    layout.x,
                    string_y(0),
                );
            }
            if let Some(time_signature) = layout.courtesy {
                draw_time_signature(c, time_signature, bar_x + 1, string_y(0));
            }

            for (b, (beat, &(bx, width))) in
                measure.beats.iter().zip(beats).enumerate()
            {
                let previous = match b.checked_sub(1) {
                    Some(b) => measure.beats.get(b),
                    None => (layout.index.checked_sub(1))
                        .and_then(|m| part.measures[m].beats.last()),
                };
                for (string, fret) in beat.frets.iter().enumerate() {
                    let Some(fret) = fret else { continue };
                    let (fret, sy) = (fret.to_string(), string_y(string));
                    c.put(bx, sy, &fret, plain);
                    // A tied note is held, not picked again: it goes in
                    // parentheses, which take the dashes on either side.
                    if beat.tied {
                        c.put_char(bx - 1, sy, '(', plain);
                        c.put_char(bx + fret.len() as u16, sy, ')', plain);
                    }
                    let tied = u16::from(beat.tied);
                    if let Some(link) = beat.link(string, previous) {
                        // Where the note before ends, if it's in this
                        // measure; otherwise the bar line.
                        let after_previous = match b.checked_sub(1) {
                            Some(p) => previous
                                .and_then(|beat| beat.frets[string])
                                .map(|fret| {
                                    let held = previous.is_some_and(|p| p.tied);
                                    beats[p].0
                                        + fret.to_string().len() as u16
                                        + u16::from(held)
                                }),
                            None => None,
                        };
                        let start = after_previous.unwrap_or(bx - 3);
                        draw_link(c, link, start, bx - tied, sy);
                    }
                    if let Some(slide) = beat.slide_out[string] {
                        let end = bx + fret.len() as u16 + tied;
                        c.put_char(end + 1, sy, slide.symbol(), plain);
                    }
                }
                if beat.is_rest() {
                    let sy = string_y(REST_STRING);
                    c.put_char(bx, sy, rest_glyph(beat.duration.value), plain);
                    if beat.duration.dotted {
                        c.put_char(bx + 1, sy, DOT, plain);
                    }
                }

                // The selection is one band, through the dashes between
                // the beats in it and across bar lines.
                if let Some(selection) = selection
                    && selection.contains((layout.index, b))
                {
                    let (m, last) = (layout.index, measure.beats.len() - 1);
                    let start = if b == 0 && selection.first < (m, 0) {
                        layout.x
                    } else {
                        bx
                    };
                    let end = if b < last && selection.contains((m, b + 1)) {
                        beats[b + 1].0
                    } else if b == last && selection.last > (m, b) {
                        bar_x
                    } else {
                        bx + width
                    };
                    for string in selection.strings.clone() {
                        let style = Style::new().bg(Color::DarkGray);
                        c.style(start, string_y(string), end - start, style);
                    }
                }

                let Some(cursor) = cursor else { continue };
                if cursor.measure == layout.index && cursor.beat == b {
                    for string in 0..STRINGS {
                        let style = if string != cursor.string {
                            Style::new().bg(Color::DarkGray)
                        } else if self.insert {
                            Style::new().bg(Color::Green).fg(Color::Black)
                        } else {
                            // Over the selection's background too.
                            Style::new()
                                .bg(Color::Reset)
                                .add_modifier(Modifier::REVERSED)
                        };
                        c.style(bx, string_y(string), width, style);
                    }
                }
            }

            draw_rhythm(c, measure, beats, string_y(STRINGS));
        }
    }
}

/// Draws how a note is played into, in the dashes between `start` (where
/// the note before ends) and `end` (where this one starts):
///
/// - hammer-on or pull-off: an arc between the two, `3𜰱 𜰲4`
/// - tap: just the end of the arc, `──𜰲4`
/// - slide: `3─/─4` or `4─\─3`
/// - slide in from nowhere: right before the note, `───/4`
fn draw_link(c: &mut Canvas, link: Link, start: u16, end: u16, y: u16) {
    let plain = Style::new();
    match link {
        Link::HammerOn | Link::PullOff => {
            c.put_char(start, y, ARC_LEFT, plain);
            for x in start + 1..end - 1 {
                c.put_char(x, y, ' ', plain);
            }
            c.put_char(end - 1, y, ARC_RIGHT, plain);
        }
        Link::Tap => c.put_char(end - 1, y, ARC_RIGHT, plain),
        Link::Slide(slide) => c.put_char(end - 2, y, slide.symbol(), plain),
        // Right against the note, so it doesn't look like it comes from
        // the one before.
        Link::SlideIn(slide) => {
            c.put_char(end - 1, y, slide.symbol(), plain);
        }
    }
}

fn draw_time_signature(c: &mut Canvas, ts: TimeSignature, x: u16, y: u16) {
    let width = time_signature_width(ts);
    for string in 0..STRINGS as u16 {
        for dx in 0..width + 2 {
            c.put_char(x + dx, y + string, ' ', Style::new());
        }
    }
    for (n, top) in [(ts.count, y), (ts.unit, y + 3)] {
        let glyph = number_glyph(n);
        let offset = (width - glyph_width(&glyph)) / 2;
        for (row, line) in glyph.iter().enumerate() {
            c.put(x + 1 + offset, top + row as u16, line, Style::new());
        }
    }
}

/// Two rows under the strings:
///
/// - whole: nothing; half: one-row stem; quarter: two-row stem
/// - eighths: one-row stems joined by a single line, `└───┘`
/// - 16ths: the same with a double line for their two beams, `╘═══╛`
/// - 32nds: two-row stems, with a single line under the double one
/// - 64ths: two-row stems, with a double line under the double one
/// - a note with more beams than its neighbours gets a short partial beam
///   for the extra ones; a note with nothing to beam to gets flags instead
/// - dotted: a dot right under the stem (or for a whole note, under the
///   note), on the row below the rhythm if the stem takes up both
fn draw_rhythm(
    c: &mut Canvas,
    measure: &Measure,
    cells: &[(u16, u16)],
    y: u16,
) {
    let plain = Style::new();
    let beats = &measure.beats;
    let xs: Vec<u16> = cells.iter().map(|&(x, _)| x).collect();
    let beams = |i: usize| beats[i].duration.value.beams();

    for group in beam_groups(measure) {
        for i in group.clone() {
            // How many beams this note shares with each neighbour.
            let left = (i > group.start).then(|| beams(i - 1).min(beams(i)));
            let right = (i + 1 < group.end).then(|| beams(i).min(beams(i + 1)));

            for row in 0..2 {
                let own = Line::of(beams(i), row);
                if own == Line::None {
                    break;
                }
                let shared = |with: Option<usize>| {
                    with.map_or(Line::None, |beams| Line::of(beams, row))
                };
                let (mut l, mut r) = (shared(left), shared(right));
                if let Some(beam) = r.horizontal() {
                    for x in xs[i] + 1..xs[i + 1] {
                        c.put_char(x, y + row, beam, plain);
                    }
                }
                // Beams that neither neighbour shares: a partial beam
                // pointing into the group, or back from the end of it. A
                // note on its own has just the corner, as a flag.
                if l.max(r) < own {
                    let stub = if right.is_some() {
                        r = own;
                        Some(xs[i] + 1)
                    } else if left.is_some() {
                        l = own;
                        Some(xs[i] - 1)
                    } else {
                        r = own;
                        None
                    };
                    if let (Some(x), Some(beam)) = (stub, own.horizontal()) {
                        c.put_char(x, y + row, beam, plain);
                    }
                }
                let stem = if Line::of(beams(i), row + 1) == Line::None {
                    stem_end(l, r)
                } else {
                    stem_crossing(l, r)
                };
                c.put_char(xs[i], y + row, stem, plain);
            }
        }
    }

    for (i, beat) in beats.iter().enumerate() {
        if beat.is_rest() {
            continue;
        }
        match beat.duration.value {
            NoteValue::Half => c.put_char(xs[i], y, bd::LIGHT_VERTICAL, plain),
            NoteValue::Quarter => {
                c.put_char(xs[i], y, bd::LIGHT_VERTICAL, plain);
                c.put_char(xs[i], y + 1, bd::LIGHT_VERTICAL, plain);
            }
            _ => {}
        }
        // How many rows the stem takes up, and so where the dot goes.
        let value = beat.duration.value;
        let stem = match value {
            NoteValue::Whole => 0,
            NoteValue::Half => 1,
            NoteValue::Quarter => 2,
            _ if value.beams() > 2 => 2,
            _ => 1,
        };
        if beat.duration.dotted {
            c.put_char(xs[i], y + stem, DOT, plain);
        }
    }
}

/// Runs of consecutive notes beamed together. A note with a flag but nothing
/// to beam to is a group of one; rests and quarters (or longer) are in none.
fn beam_groups(measure: &Measure) -> Vec<Range<usize>> {
    let beats = &measure.beats;
    let group_ticks = measure.time_signature.beam_group_ticks();
    let mut groups: Vec<Range<usize>> = Vec::new();
    let mut start_tick = 0;
    let mut previous_group_tick = None;
    for (i, beat) in beats.iter().enumerate() {
        let group_tick = start_tick / group_ticks;
        if !beat.is_rest() && beat.duration.value.beams() > 0 {
            match groups.last_mut() {
                // Continue the previous note's group if it's in the same beat.
                Some(group)
                    if group.end == i
                        && previous_group_tick == Some(group_tick) =>
                {
                    group.end += 1
                }
                _ => groups.push(i..i + 1),
            }
        }
        previous_group_tick = Some(group_tick);
        start_tick += beat.duration.ticks();
    }
    groups
}

/// A buffer view that clips to `area`, with coordinates relative to it.
struct Canvas<'a> {
    buf: &'a mut Buffer,
    area: Rect,
}

impl Canvas<'_> {
    fn cell(&mut self, x: u16, y: u16) -> Option<&mut Cell> {
        if x >= self.area.width || y >= self.area.height {
            return None;
        }
        self.buf.cell_mut((self.area.x + x, self.area.y + y))
    }

    fn put_char(&mut self, x: u16, y: u16, ch: char, style: Style) {
        if let Some(cell) = self.cell(x, y) {
            cell.set_char(ch).set_style(style);
        }
    }

    fn put(&mut self, x: u16, y: u16, s: &str, style: Style) {
        for (i, ch) in s.chars().enumerate() {
            self.put_char(x.saturating_add(i as u16), y, ch, style);
        }
    }

    fn style(&mut self, x: u16, y: u16, width: u16, style: Style) {
        for dx in 0..width {
            if let Some(cell) = self.cell(x + dx, y) {
                cell.set_style(style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format;

    fn render(src: &str, width: u16) -> String {
        let tab = format::parse(src).unwrap();
        let parts = (0..tab.parts.len()).collect();
        let layout = Layout::new(&tab, parts, width);
        let height = HEADER_HEIGHT
            + layout.systems.len() as u16 * layout.system_height();
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        TabView {
            tab: &tab,
            layout: &layout,
            cursor: None,
            insert: false,
            selection: None,
            scroll: 0,
        }
        .render(area, &mut buf);

        let mut out = String::new();
        for y in 0..height {
            let line: String =
                (0..width).map(|x| buf[(x, y)].symbol()).collect();
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn yyz_matches_the_mockup() {
        let expected = [
            "                                 YYZ",
            "  1                                2",
            "E├ ┏━━ ───────────────────────────┬───────────────────────────┤",
            "B├ ┗━┓ ───────────────────────────┼───────────────────────────┤",
            "G├ ━━┛ ───────────────────────────┼───────────────────────────┤",
            "D├ ┳ ┳ ───────────────────────────┼───────────────────────────┤",
            "A├ ┗━┫ ───3───────3───3───3───────┼───3───3───3───3───────────┤",
            "E├   ┻ ───────2───────────────2───┴───────────────────2───2───┤",
            "          │   └   │   │   │   └       │   │   │   │   └───┘",
            "          │       │   │   │           │   │   │   │",
            "",
        ]
        .map(|line| format!("{line}\n"))
        .concat();
        assert_eq!(render(include_str!("../assets/yyz.ttab"), 70), expected);
    }

    #[test]
    fn wraps_measures_that_dont_fit() {
        let out = render(include_str!("../assets/yyz.ttab"), 40);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[2].ends_with('┤'));
        // Second measure starts a new system, without repeating 5/4.
        assert_eq!(lines[11].trim(), "2");
        assert!(lines[16].starts_with("A├───3───3"), "{out}");
    }

    #[test]
    fn a_time_signature_change_on_the_next_line_is_warned_about() {
        let src = "q q q q\nq q q q\n[3/4] q q q\nq q q\n[4/4] q q q q";
        // Two 4/4 bars fit, the 3/4 ones start the next line.
        let out = render(src, 60);
        let lines: Vec<&str> = out.lines().collect();
        let ends: Vec<String> = (lines[2..8].iter())
            .map(|line| line.chars().skip(43).collect())
            .collect();
        assert_eq!(
            ends,
            [
                "───┤ ━━┓",
                "───┤ ━━┫",
                "───┤ ━━┛",
                "───┤ ┳ ┳",
                "───┤ ┗━┫",
                "───┤   ┻"
            ],
            "\n{out}"
        );
        assert!(lines[12].starts_with("E├ ━━┓ ───"), "\n{out}");
        // That line ends with the 4/4 coming back.
        assert!(lines[12].ends_with("┤ ┳ ┳"), "\n{out}");
        // No change after the last line, so no warning.
        assert!(lines[22].ends_with("───┤"), "\n{out}");

        // The second bar would fit at this width, but not with the warning
        // after it, so it moves down. Then the 3/4 bar fits beside it and
        // nothing needs warning about.
        let tab = format::parse(src).unwrap();
        let layout = Layout::new(&tab, vec![0], 49);
        assert_eq!(layout.lines()[..2], [0..1, 1..3]);
        assert!(layout.systems[0][0].courtesy.is_none());
        assert!(render(src, 49).lines().nth(2).unwrap().ends_with("───┤"));
    }

    /// The two rhythm rows under the strings and the row of dots under
    /// them, from the first beat on.
    fn rhythm(src: &str) -> [String; 3] {
        let out = render(src, 80);
        let lines: Vec<&str> = out.lines().collect();
        let first_beat =
            MeasureLayout::new(&format::parse(src).unwrap(), &[0], 0, 2, true)
                .beats[0][0]
                .0 as usize;
        [8, 9, 10]
            .map(|row| lines[row].chars().skip(first_beat).collect::<String>())
    }

    #[test]
    fn beams_by_note_value() {
        // Eighths: a single line.
        assert_eq!(rhythm("[1/4] e(1:0) e(1:0)"), ["└───┘", "", ""]);
        // 16ths: a double line, for their two beams.
        assert_eq!(
            rhythm("[1/4] s(1:0) s(1:0) s(1:0) s(1:0)"),
            ["╘═══╧═══╧═══╛", "", ""]
        );
        // 32nds: a single line under that.
        assert_eq!(
            rhythm("[1/8] t(1:0) t(1:0) t(1:0) t(1:0)"),
            ["╞═══╪═══╪═══╡", "└───┴───┴───┘", ""]
        );
        // 64ths: a double line under it instead.
        assert_eq!(
            rhythm("[1/16] x(1:0) x(1:0) x(1:0) x(1:0)"),
            ["╞═══╪═══╪═══╡", "╘═══╧═══╧═══╛", ""]
        );
    }

    #[test]
    fn mixed_groups_share_the_beams_they_have_in_common() {
        // Four 16ths, and eighth-16th-16th.
        assert_eq!(
            rhythm("[2/4] s(1:0) s(1:0) s(1:0) s(1:0) e(1:0) s(1:0) s(1:0)"),
            ["╘═══╧═══╧═══╛   └───╧═══╛", "", ""]
        );
        assert_eq!(
            rhythm("[1/8] t(1:0) t(1:0) s(1:0)"),
            ["╞═══╪═══╛", "└───┘", ""]
        );
        assert_eq!(
            rhythm("[1/4] e(1:0) s(1:0) x(1:0) x(1:0) t(1:0)"),
            ["└───╧═══╪═══╪═══╡", "        ╘═══╧───┘", ""]
        );
    }

    #[test]
    fn partial_beams_and_flags() {
        // Dotted eighth + 16th: the 16th's second beam is a short one, back
        // from the end of the group. The dot goes under the stem.
        assert_eq!(
            rhythm("[2/4] e.(1:0) s(1:1) s(1:2) s(1:3)"),
            ["└──═╛   ╘═══╛", "·", ""]
        );
        // 16th + dotted eighth: it points into the group.
        assert_eq!(rhythm("[1/4] s(1:0) e.(1:1)"), ["╘═──┘", "    ·", ""]);
        assert_eq!(rhythm("[1/4] s(1:0) e(1:0) s(1:0)"), ["╘═──┴──═╛", "", ""]);
        // The same a row down: a dotted 32nd and a 64th. Its stem takes up
        // both rows, so the dot goes below them.
        assert_eq!(rhythm("[1/16] t.(1:0) x(1:0)"), ["╞═══╡", "└──═╛", "·"]);

        // Notes with nothing to beam to get flags instead.
        assert_eq!(
            rhythm("[5/4] e(1:0) q s(1:0) q t(1:0) q x(1:0) q e.(1:0) e q"),
            [
                "└       ╘       ╞       ╞       └",
                "                └       ╘       ·",
                ""
            ]
        );
    }

    #[test]
    fn stacked_parts_line_up_by_time() {
        let out = render(
            "part: A\nq(1:3) h(1:5) q(1:7)\n\
             part: B\ne(1:12) e(1:1) q(1:2) q(1:3) q(1:4)",
            80,
        );
        let lines: Vec<&str> = out.lines().collect();
        // A's 5 and 7 are over B's 2 and 4, which start at the same time,
        // and the measure leaves room for both.
        assert_eq!(lines[2], "A E├ ┳ ┳ ───3────────5───────7───┤", "\n{out}");
        assert_eq!(lines[11], "B E├ ┳ ┳ ───12───1───2───3───4───┤", "\n{out}");
        // The stems line up too.
        assert_eq!(lines[8], "            │        │       │", "\n{out}");
        assert_eq!(lines[17], "            └────┘   │   │   │", "\n{out}");
    }

    #[test]
    fn sections_go_beside_the_measure_number() {
        let out = render("section: Chorus\nq(1:0) q q q\nq q q q", 60);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "  1 Chorus                 2", "\n{out}");

        // A short measure is made wide enough for its name.
        let out = render("[1/4] q\nsection: Pre-chorus\nq\nq", 60);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "  1            2 Pre-chorus 3", "\n{out}");
        assert_eq!(lines[2], "E├ ━┓  ───────┬────────────┬───────┤", "\n{out}");
    }

    #[test]
    fn tied_notes_are_in_parentheses() {
        let out = render("[2/4] q(1:3,2:10) ~q\n~h", 60);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[2].contains("───3───(3)───┬──(3)───┤"), "\n{out}");
        assert!(lines[3].contains("───10──(10)──┼──(10)──┤"), "\n{out}");
    }

    #[test]
    fn slurs_and_slides_go_in_the_dashes_between_notes() {
        let out = render(
            "[3/4] q(1:5) q(1:h12) q(1:p10)\nq(1:/12,2:t5) q(1:3\\) q",
            60,
        );
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[2].contains("───5𜰱 𜰲12𜰱 𜰲10───┬─/─12───3─\\─────┤"),
            "\n{out}"
        );
        assert!(
            lines[3].contains("─────────────────┼──𜰲5────────────┤"),
            "\n{out}"
        );
        // A slide in from nowhere is right against its note, so it doesn't
        // look like a slide from the one before.
        let out = render("[2/4] q(1:5) q(1:_/7)", 60);
        assert!(
            out.lines().nth(2).unwrap().contains("───5──/7───┤"),
            "\n{out}"
        );
    }

    #[test]
    fn rests_and_dots() {
        let out = render("[2/4] q.(1:0) e h", 60);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[4].contains('γ'), "eighth rest on G:\n{out}");
        assert!(lines[4].contains('▄'), "half rest on G:\n{out}");
        // A dotted quarter's stem takes up both rows, so its dot goes
        // below them; a dotted whole note's goes right under it.
        assert_eq!(rhythm("[2/4] q.(1:0) e h"), ["│", "│", "·"]);
        assert_eq!(rhythm("[6/4] w.(1:0)"), ["·", "", ""]);
        // Overfull measure: bar line still drawn.
        assert!(lines[2].ends_with('┤'));
    }
}
