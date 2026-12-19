//! Editing state: the tab, the cursor, undo history and the yank register.
//! Knows nothing about keys or the terminal.

use std::{
    collections::VecDeque,
    fs, iter,
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::{
    format,
    tab::{
        Approach, Beat, Duration, MAX_FRET, Measure, Part, STRINGS, Slide,
        TICKS_PER_WHOLE, Tab, TimeSignature,
    },
};

const UNDO_LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Which of the tab's parts.
    pub part: usize,
    pub measure: usize,
    pub beat: usize,
    /// 0 is the top (highest) string.
    pub string: usize,
}

/// A note's place in the cursor's part: `(measure, beat, string)`.
pub type Spot = (usize, usize, usize);

/// How far the range of a motion goes, from the cursor to where the motion
/// ends up (in either direction).
#[derive(Clone, Copy, Debug)]
pub enum Reach {
    /// Up to the later of the two beats, but not including it (`w`, `b`).
    Exclusive,
    /// Both beats and everything between them (`e`, `$`).
    Inclusive,
    /// Every measure it touches, whole (`G`, `gg`).
    Measures,
    /// The beats of [`Inclusive`](Reach::Inclusive), but only the strings
    /// from the cursor's to the other end's (Ctrl+V). Yanking takes just
    /// their notes, beat by beat, without the beats' lengths.
    Block,
}

/// What `+` / `-` / `g.` do to how long something sounds.
#[derive(Clone, Copy, Debug)]
pub enum Length {
    Longer,
    Shorter,
    ToggleDot,
}

/// An edit at the cursor. Counts are handled by the caller (by repeating),
/// except where `n` is part of the change itself.
///
/// No change makes a measure longer or shorter than its time signature:
/// time is only ever divided up differently, or moved across bar lines. A
/// note that has to cross a bar line is written as beats tied together.
#[derive(Clone, Copy, Debug)]
pub enum Change {
    SetFret(u8),
    /// Clear the note on the cursor's string in `n` beats, starting here.
    ClearNotes(usize),
    /// Cut the cursor's beat into two halves, one of them a new rest: the
    /// second half if `after`, otherwise the first. The cursor moves to the
    /// rest.
    SplitBeat {
        after: bool,
    },
    /// Yank `n` beats from the cursor (at most to the end of the measure)
    /// and turn them into rests.
    DeleteBeats(usize),
    InsertMeasure {
        after: bool,
    },
    DeleteMeasures(usize),
    /// Yank what a motion from the cursor to `to` covers, and then turn the
    /// beats into rests, or remove the measures.
    DeleteTo {
        to: Cursor,
        reach: Reach,
    },
    /// Tie the cursor's beat to the one before it: it takes that beat's
    /// notes, held on instead of picked again. If it's already tied, untie
    /// it instead, leaving it a note of its own.
    ToggleTie,
    /// Slur from the note on the cursor's string into the note on that
    /// string in the next beat (a hammer-on or pull-off, whichever way the
    /// frets go), and move the cursor there. If it's already slurred, pick
    /// it again instead.
    SlurToNext,
    /// The same backwards: slur into the note on the cursor's string from
    /// the note on that string in the beat before, and move the cursor
    /// there.
    SlurFromPrevious,
    /// Slur the note on the cursor's string from the note on that string in
    /// the beat before, if it isn't already.
    Slur,
    /// Slur from the note on the cursor's string into the note on that
    /// string in the next beat, if it isn't already.
    SlurNext,
    /// Tap the note on the cursor's string, whatever comes before it, or
    /// pick it again if it already is.
    ToggleTap,
    /// Slide into the note on the cursor's string from the note on that
    /// string in the beat before (whichever way the frets go), or if
    /// there's none, from nowhere: from below if it's [`Slide::Up`]. Or
    /// pick it again if it already slides that way.
    SlideInto(Slide),
    /// Slide out of the note on the cursor's string into nothing (from the
    /// end of it, if it's held), or stop it doing so.
    SlideOut(Slide),
    /// Double / halve / dot what sounds at the cursor (see
    /// [`Editor::change_lengths`]).
    Longer,
    Shorter,
    ToggleDot,
    /// The same `times` over for everything that sounds in what a range
    /// from the cursor to `to` covers. Notes that get shorter close up,
    /// with a rest after them all for the time they free. The cursor goes
    /// to the last beat they take up.
    Lengths {
        to: Cursor,
        reach: Reach,
        length: Length,
        times: usize,
    },
    /// Raise (or lower, if `by` is negative) every fret in what a range
    /// from the cursor to `to` covers, held notes whole.
    Transpose {
        to: Cursor,
        reach: Reach,
        by: i16,
    },
    /// Paste `times` copies of what was last yanked or deleted in place of
    /// what a range from the cursor to `to` covers: measures in place of
    /// measures, otherwise over it from its start, with what's left of it
    /// turned to rests. What was there is yanked, unless `keep`.
    Replace {
        to: Cursor,
        reach: Reach,
        keep: bool,
        times: usize,
    },
    /// `times` copies of what was last yanked or deleted. Measures go after
    /// the cursor's measure, or before it if `insert`. Beats are written
    /// over the same amount of time from the cursor's beat on (across bar
    /// lines), or if `insert`, put in before it, pushing everything after
    /// them later.
    Paste {
        insert: bool,
        times: usize,
    },
}

const NO_ROOM: &str = "Not enough room before the end of the tab";
const TOO_SHORT: &str = "Can't write a beat that short";

/// A note, chord or rest as it sounds: one length, however many tied beats
/// it takes to write down.
#[derive(Clone)]
struct Sound {
    ticks: u32,
    frets: [Option<u8>; STRINGS],
    /// Carries on from the beat before it.
    tied: bool,
    /// How its notes are played into, and slid out of, by string (see
    /// [`Beat::approach`] and [`Beat::slide_out`]).
    approach: [Option<Approach>; STRINGS],
    slide_out: [Option<Slide>; STRINGS],
}

impl Sound {
    fn rest(ticks: u32) -> Self {
        Self {
            ticks,
            frets: [None; STRINGS],
            tied: false,
            approach: [None; STRINGS],
            slide_out: [None; STRINGS],
        }
    }

    fn is_rest(&self) -> bool {
        self.frets.iter().all(Option::is_none)
    }

    /// What `beats` sound like: tied beats are one sound.
    fn of(beats: &[Beat]) -> Vec<Self> {
        let mut sounds: Vec<Self> = Vec::new();
        for beat in beats {
            let ticks = beat.duration.ticks();
            match sounds.last_mut() {
                Some(sound) if beat.tied => {
                    sound.ticks += ticks;
                    sound.slide_out = beat.slide_out;
                }
                _ => sounds.push(Self {
                    ticks,
                    frets: beat.frets,
                    tied: false,
                    approach: beat.approach,
                    slide_out: beat.slide_out,
                }),
            }
        }
        sounds
    }
}

#[derive(Clone)]
enum Register {
    Beats(Vec<Beat>),
    Measures(Vec<Measure>),
    /// A Ctrl+V block: the notes on its strings, beat by beat, without how
    /// long the beats are. `Block[i][k]` is beat `i`'s note on the block's
    /// `k`th string from the top.
    Block(Vec<Vec<Note>>),
}

/// A note on one string of a beat, or none, and how it's played.
#[derive(Clone, Copy)]
struct Note {
    fret: Option<u8>,
    approach: Option<Approach>,
    slide_out: Option<Slide>,
}

struct Snapshot {
    tab: Tab,
    cursor: Cursor,
    state: u64,
}

pub struct Editor {
    pub tab: Tab,
    pub cursor: Cursor,
    pub path: Option<PathBuf>,
    /// Identifies the tab's current contents: every edit makes a new state,
    /// and undo/redo bring back the old one. Comparing it with the state at
    /// the last save tells whether there are unsaved changes, so undoing
    /// everything back to the save counts as unmodified (like Neovim).
    state: u64,
    saved_state: u64,
    last_state: u64,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// While grouping, every edit joins one undo step (see [`begin_group`]).
    ///
    /// [`begin_group`]: Editor::begin_group
    grouping: bool,
    group_start: Option<Snapshot>,
    register: Option<Register>,
    /// Why the last change was refused, for showing to the user.
    pub problem: Option<&'static str>,
}

impl Editor {
    pub fn new(tab: Tab, path: Option<PathBuf>) -> Self {
        Self {
            tab,
            cursor: Cursor::default(),
            path,
            state: 0,
            saved_state: 0,
            last_state: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            grouping: false,
            group_start: None,
            register: None,
            problem: None,
        }
    }

    /// Opens `path`, or starts a new tab that will be saved there if the file
    /// doesn't exist yet (like `nvim newfile`).
    pub fn open(path: &Path) -> Result<Self> {
        let tab = if path.exists() {
            let src = fs::read_to_string(path)
                .with_context(|| format!("can't read {}", path.display()))?;
            format::parse(&src)
                .with_context(|| format!("can't parse {}", path.display()))?
        } else {
            let mut tab = Tab::default();
            if let Some(stem) = path.file_stem() {
                tab.title = stem.to_string_lossy().into_owned();
            }
            tab
        };
        Ok(Self::new(tab, Some(path.to_path_buf())))
    }

    /// Saves to `path`, or to the current file if `None`.
    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf> {
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .context("No file name")?;
        fs::write(&path, format::serialize(&self.tab))
            .with_context(|| format!("can't write {}", path.display()))?;
        self.path = Some(path.clone());
        self.saved_state = self.state;
        Ok(path)
    }

    /// Whether there are changes since the last save (or since opening).
    pub fn is_modified(&self) -> bool {
        self.state != self.saved_state
    }

    pub fn measure(&self) -> &Measure {
        &self.tab.parts[self.cursor.part].measures[self.cursor.measure]
    }

    pub fn beat(&self) -> &Beat {
        &self.measure().beats[self.cursor.beat]
    }

    fn beat_mut(&mut self) -> &mut Beat {
        let Cursor { measure, beat, .. } = self.cursor;
        &mut self.tab.parts[self.cursor.part].measures[measure].beats[beat]
    }

    pub fn at_end(&self) -> bool {
        self.cursor.measure + 1
            == self.tab.parts[self.cursor.part].measures.len()
            && self.cursor.beat + 1 == self.measure().beats.len()
    }

    // ---- movement ----

    /// `h` / `l`: previous / next beat, crossing bar lines.
    pub fn move_beat(&mut self, forward: bool) {
        let c = &mut self.cursor;
        let measures = &self.tab.parts[c.part].measures;
        if forward {
            if c.beat + 1 < measures[c.measure].beats.len() {
                c.beat += 1;
            } else if c.measure + 1 < measures.len() {
                c.measure += 1;
                c.beat = 0;
            }
        } else if c.beat > 0 {
            c.beat -= 1;
        } else if c.measure > 0 {
            c.measure -= 1;
            c.beat = measures[c.measure].beats.len() - 1;
        }
    }

    /// `j` / `k`: down / up a string.
    pub fn move_string(&mut self, down: bool) {
        let s = &mut self.cursor.string;
        *s = if down {
            (*s + 1).min(STRINGS - 1)
        } else {
            s.saturating_sub(1)
        };
    }

    /// `w` / `b`: start of the next measure / start of this (or the previous)
    /// measure, like moving by words.
    pub fn move_measure(&mut self, forward: bool) {
        let c = &mut self.cursor;
        if forward {
            if c.measure + 1 < self.tab.parts[c.part].measures.len() {
                c.measure += 1;
                c.beat = 0;
            } else {
                c.beat =
                    self.tab.parts[c.part].measures[c.measure].beats.len() - 1;
            }
        } else if c.beat > 0 {
            c.beat = 0;
        } else {
            c.measure = c.measure.saturating_sub(1);
        }
    }

    /// `e`: last beat of this measure, or of the next one if already there.
    pub fn move_measure_end(&mut self) {
        let c = &mut self.cursor;
        let measures = &self.tab.parts[c.part].measures;
        if c.beat + 1 == measures[c.measure].beats.len()
            && c.measure + 1 < measures.len()
        {
            c.measure += 1;
        }
        c.beat = measures[c.measure].beats.len() - 1;
    }

    /// `ge`: last beat of the previous measure (the start of the tab from
    /// the first measure), like going back by word ends.
    pub fn move_measure_end_back(&mut self) {
        let c = &mut self.cursor;
        if c.measure > 0 {
            c.measure -= 1;
            c.beat = self.tab.parts[c.part].measures[c.measure].beats.len() - 1;
        } else {
            c.beat = 0;
        }
    }

    pub fn goto_measure(&mut self, index: usize) {
        self.cursor.measure =
            index.min(self.tab.parts[self.cursor.part].measures.len() - 1);
        self.cursor.beat = 0;
    }

    /// `0`: first beat of the line, given as the range of measures on it.
    pub fn goto_line_start(&mut self, line: Range<usize>) {
        self.cursor.measure = line.start;
        self.cursor.beat = 0;
    }

    /// `^`: first beat on the line with a note in it (like vim's first
    /// non-blank character), or the first beat if it's all rests.
    pub fn goto_first_note(&mut self, line: Range<usize>) {
        let first_note = self.tab.parts[self.cursor.part].measures
            [line.clone()]
        .iter()
        .zip(line.clone())
        .find_map(|(measure, m)| {
            let b = measure.beats.iter().position(|b| !b.is_rest())?;
            Some((m, b))
        });
        (self.cursor.measure, self.cursor.beat) =
            first_note.unwrap_or((line.start, 0));
    }

    /// `$`: last beat of the line.
    pub fn goto_line_end(&mut self, line: Range<usize>) {
        self.cursor.measure = line.end - 1;
        self.cursor.beat = self.measure().beats.len() - 1;
    }

    fn clamp_cursor(&mut self) {
        let c = &mut self.cursor;
        c.part = c.part.min(self.tab.parts.len() - 1);
        let measures = &self.tab.parts[c.part].measures;
        c.measure = c.measure.min(measures.len() - 1);
        c.beat = c.beat.min(measures[c.measure].beats.len() - 1);
    }

    /// The part the cursor is in.
    pub fn part(&self) -> &Part {
        &self.tab.parts[self.cursor.part]
    }

    /// The measures of the part the cursor is in.
    pub fn measures(&self) -> &[Measure] {
        &self.part().measures
    }

    // ---- editing ----

    pub fn change(&mut self, change: Change) -> bool {
        self.edit(|editor| editor.apply(change))
    }

    /// Yanks `n` beats from the cursor, up to the end of the measure.
    pub fn yank_beats(&mut self, n: usize) {
        let beats = &self.measure().beats[self.cursor.beat..];
        let mut beats = beats[..n.min(beats.len())].to_vec();
        beats[0].tied = false;
        self.register = Some(Register::Beats(beats));
    }

    /// Yanks what a motion from the cursor to `to` covers. The cursor goes
    /// to the start of it, as in vim.
    pub fn yank_to(&mut self, to: Cursor, reach: Reach) {
        let Some((first, last)) = self.range(to, reach) else {
            return;
        };
        self.register = Some(self.copy(first, last, to, reach));
        // Whole measures only move the cursor if they start in another one.
        let whole = matches!(reach, Reach::Measures);
        if !whole || first.0 != self.cursor.measure {
            (self.cursor.measure, self.cursor.beat) = first;
        }
    }

    /// The first and last beat a motion from the cursor to `to` covers, or
    /// `None` if that's nothing.
    fn range(
        &self,
        to: Cursor,
        reach: Reach,
    ) -> Option<((usize, usize), (usize, usize))> {
        let from = (self.cursor.measure, self.cursor.beat);
        let to = (to.measure, to.beat);
        let (first, last) = (from.min(to), from.max(to));
        match reach {
            Reach::Inclusive | Reach::Block => Some((first, last)),
            Reach::Exclusive if first == last => None,
            Reach::Exclusive => Some((first, self.previous(last)?)),
            Reach::Measures => {
                let end = self.tab.parts[self.cursor.part].measures[last.0]
                    .beats
                    .len()
                    - 1;
                Some(((first.0, 0), (last.0, end)))
            }
        }
    }

    /// What's from `first` to `last`, for a range from the cursor to `to`.
    fn copy(
        &self,
        first: (usize, usize),
        last: (usize, usize),
        to: Cursor,
        reach: Reach,
    ) -> Register {
        if let Reach::Block = reach {
            let strings = self.strings(to, reach);
            let notes = (self.span(first, last).into_iter())
                .map(|(m, b)| {
                    let beat = &self.measures()[m].beats[b];
                    (strings.clone())
                        .map(|s| Note {
                            fret: beat.frets[s],
                            approach: beat.approach[s],
                            slide_out: beat.slide_out[s],
                        })
                        .collect()
                })
                .collect();
            return Register::Block(notes);
        }
        if let Reach::Measures = reach {
            let mut measures = self.tab.parts[self.cursor.part].measures
                [first.0..=last.0]
                .to_vec();
            measures[0].beats[0].tied = false;
            return Register::Measures(measures);
        }
        let mut beats: Vec<Beat> = (self.span(first, last).into_iter())
            .map(|(m, b)| {
                self.tab.parts[self.cursor.part].measures[m].beats[b].clone()
            })
            .collect();
        beats[0].tied = false;
        Register::Beats(beats)
    }

    /// Every beat from `first` to `last`, both included, across bar lines.
    fn span(
        &self,
        first: (usize, usize),
        last: (usize, usize),
    ) -> Vec<(usize, usize)> {
        let mut beats = Vec::new();
        let mut at = Some(first);
        while let Some(beat) = at {
            beats.push(beat);
            at = self.next(beat).filter(|_| beat != last);
        }
        beats
    }

    /// The strings a range from the cursor to `to` covers: all of them,
    /// unless it's a block.
    fn strings(&self, to: Cursor, reach: Reach) -> Range<usize> {
        match reach {
            Reach::Block => {
                let (a, b) = (self.cursor.string, to.string);
                a.min(b)..a.max(b) + 1
            }
            _ => 0..STRINGS,
        }
    }

    pub fn yank_measures(&mut self, n: usize) {
        let measures =
            &self.tab.parts[self.cursor.part].measures[self.cursor.measure..];
        let mut measures = measures[..n.min(measures.len())].to_vec();
        measures[0].beats[0].tied = false;
        self.register = Some(Register::Measures(measures));
    }

    /// Names the part of the song that starts at the cursor's measure, or
    /// takes the name away if `name` is empty.
    pub fn set_section(&mut self, name: &str) {
        self.edit(|editor| {
            let measure = editor.cursor.measure;
            let section = (!name.is_empty()).then(|| name.to_string());
            let part = &mut editor.tab.parts[editor.cursor.part];
            let old = &mut part.measures[measure].section;
            std::mem::replace(old, section.clone()) != section
        });
    }

    /// The tuning of the cursor's part, in the order of [`Part::tuning`]:
    /// highest string first.
    pub fn set_tuning(&mut self, tuning: [String; STRINGS]) {
        self.edit(|editor| {
            let part = &mut editor.tab.parts[editor.cursor.part];
            std::mem::replace(&mut part.tuning, tuning.clone()) != tuning
        });
    }

    /// The spots in what a range from the cursor to `to` covers, as
    /// `(measure, beat, string)`, beat by beat and top to bottom, and
    /// their frets.
    pub fn notes_in(
        &self,
        to: Cursor,
        reach: Reach,
    ) -> Vec<(Spot, Option<u8>)> {
        let Some((first, last)) = self.range(to, reach) else {
            return Vec::new();
        };
        let strings = self.strings(to, reach);
        let measures = self.measures();
        (self.span(first, last).into_iter())
            .flat_map(|(m, b)| {
                (strings.clone())
                    .map(move |s| ((m, b, s), measures[m].beats[b].frets[s]))
            })
            .collect()
    }

    /// Sets the frets at those spots, in the cursor's part, and of the
    /// notes held on from them, as one edit.
    pub fn set_notes(&mut self, notes: &[(Spot, Option<u8>)]) -> bool {
        self.edit(|editor| {
            let mut changed = false;
            for &((m, b, s), fret) in notes {
                for (m, b) in editor.chain((m, b)) {
                    let part = &mut editor.tab.parts[editor.cursor.part];
                    let old = &mut part.measures[m].beats[b].frets[s];
                    changed |= std::mem::replace(old, fret) != fret;
                }
            }
            changed
        })
    }

    // ---- parts ----

    /// The part called `name` (whatever its case).
    pub fn find_part(&self, name: &str) -> Option<usize> {
        (self.tab.parts.iter())
            .position(|part| part.name.eq_ignore_ascii_case(name))
    }

    /// Adds a part called `name` after the cursor's, in the same tuning,
    /// and goes to it.
    pub fn add_part(&mut self, name: &str) -> bool {
        if self.find_part(name).is_some() {
            self.problem = Some("There's already a part called that");
            return false;
        }
        self.edit(|editor| {
            let tuning = editor.part().tuning.clone();
            let part = editor.tab.new_part(name, tuning);
            let at = editor.cursor.part + 1;
            editor.tab.parts.insert(at, part);
            editor.goto_part(at);
            true
        })
    }

    pub fn rename_part(&mut self, name: &str) -> bool {
        if let Some(other) = self.find_part(name)
            && other != self.cursor.part
        {
            self.problem = Some("There's already a part called that");
            return false;
        }
        self.edit(|editor| {
            let part = &mut editor.tab.parts[editor.cursor.part];
            std::mem::replace(&mut part.name, name.to_string()) != name
        })
    }

    /// Deletes the cursor's part, going to the one after it (or before, if
    /// it was the last).
    pub fn delete_part(&mut self) -> bool {
        if self.tab.parts.len() == 1 {
            self.problem = Some("Can't delete the only part");
            return false;
        }
        self.edit(|editor| {
            let part = editor.cursor.part;
            let time = editor.time();
            editor.tab.parts.remove(part);
            editor.cursor.part = part.min(editor.tab.parts.len() - 1);
            editor.goto_time(time);
            true
        })
    }

    /// Goes to part `part`, in the same measure, on the beat that's sounding
    /// at the same time as the cursor's.
    pub fn goto_part(&mut self, part: usize) {
        let time = self.time();
        self.cursor.part = part.min(self.tab.parts.len() - 1);
        self.goto_time(time);
    }

    /// How far into its measure the cursor's beat starts.
    fn time(&self) -> u32 {
        let beats = &self.measure().beats[..self.cursor.beat];
        beats.iter().map(|beat| beat.duration.ticks()).sum()
    }

    /// The beat in the cursor's measure sounding `time` into it.
    fn goto_time(&mut self, time: u32) {
        let mut start = 0;
        self.cursor.beat = 0;
        for (b, beat) in self.measure().beats.iter().enumerate() {
            start += beat.duration.ticks();
            if start > time {
                self.cursor.beat = b;
                return;
            }
        }
        self.cursor.beat = self.measure().beats.len() - 1;
    }

    pub fn set_title(&mut self, title: &str) {
        self.edit(|editor| {
            editor.tab.title = title.to_string();
            true
        });
    }

    /// Changes the time signature of the current measure and of the following
    /// measures that shared its old one, padding or trimming them to fit
    /// (see [`Measure::fit`]).
    pub fn set_time_signature(&mut self, time_signature: TimeSignature) {
        self.edit(|editor| {
            let start = editor.cursor.measure;
            let measures = &mut editor.tab.parts[editor.cursor.part].measures;
            let old = measures[start].time_signature;
            if old == time_signature {
                return false;
            }
            for measure in &mut measures[start..] {
                if measure.time_signature != old {
                    break;
                }
                measure.time_signature = time_signature;
                measure.fit();
            }
            true
        });
    }

    // ---- undo ----

    /// Until [`end_group`](Editor::end_group), all edits become a single undo
    /// step. Used for counted commands (`3x`) and whole insert sessions.
    pub fn begin_group(&mut self) {
        self.end_group();
        self.grouping = true;
    }

    pub fn end_group(&mut self) {
        self.grouping = false;
        if let Some(snapshot) = self.group_start.take() {
            self.push_undo(snapshot);
        }
    }

    pub fn undo(&mut self) -> bool {
        self.end_group();
        let Some(snapshot) = self.undo.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.redo.push(current);
        self.restore(snapshot);
        true
    }

    pub fn redo(&mut self) -> bool {
        self.end_group();
        let Some(snapshot) = self.redo.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo.push(current);
        self.restore(snapshot);
        true
    }

    /// Runs `f` as an undoable edit. `f` returns whether it changed anything.
    fn edit(&mut self, f: impl FnOnce(&mut Self) -> bool) -> bool {
        self.problem = None;
        let before = self.snapshot();
        if !f(self) {
            return false;
        }
        // Time signatures, sections and measures added at the end, in the
        // cursor's part, go for every part.
        self.tab.sync(self.cursor.part);
        self.tab.fix_ties();
        self.clamp_cursor();
        if self.grouping {
            self.group_start.get_or_insert(before);
        } else {
            self.push_undo(before);
        }
        self.redo.clear();
        self.last_state += 1;
        self.state = self.last_state;
        true
    }

    fn push_undo(&mut self, snapshot: Snapshot) {
        if self.undo.len() == UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push(snapshot);
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            tab: self.tab.clone(),
            cursor: self.cursor,
            state: self.state,
        }
    }

    /// Says why a change can't be made. Returns false, for the change to
    /// return in turn.
    fn refuse(&mut self, problem: &'static str) -> bool {
        self.problem = Some(problem);
        false
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.tab = snapshot.tab;
        self.cursor = snapshot.cursor;
        self.state = snapshot.state;
        self.clamp_cursor();
    }

    fn apply(&mut self, change: Change) -> bool {
        let cursor = self.cursor;
        let Cursor {
            measure: m,
            beat: b,
            string: s,
            ..
        } = cursor;
        match change {
            Change::SetFret(fret) => {
                // The beats tied to this one hold the same notes. This one
                // is picked, though, even if it was tied before.
                for (m, b) in self.chain((m, b)) {
                    self.tab.parts[self.cursor.part].measures[m].beats[b]
                        .frets[s] = Some(fret);
                }
                self.beat_mut().tied = false;
            }
            Change::ClearNotes(n) => {
                let mut at = Some((m, b));
                let mut changed = false;
                for _ in 0..n {
                    let Some(beat) = at else { break };
                    for (m, b) in self.chain(beat) {
                        let fret = &mut self.tab.parts[self.cursor.part]
                            .measures[m]
                            .beats[b]
                            .frets[s];
                        changed |= fret.take().is_some();
                    }
                    at = self.next(beat);
                }
                return changed;
            }
            Change::SplitBeat { after } => {
                return self.split_beat((m, b), after);
            }
            Change::DeleteBeats(n) => {
                let beats =
                    &mut self.tab.parts[self.cursor.part].measures[m].beats;
                let end = (b + n).min(beats.len());
                let mut deleted = beats[b..end].to_vec();
                for beat in &mut beats[b..end] {
                    *beat = Beat::rest(beat.duration);
                }
                let changed = deleted.iter().any(|beat| !beat.is_rest());
                deleted[0].tied = false;
                self.register = Some(Register::Beats(deleted));
                return changed;
            }
            Change::InsertMeasure { after } => {
                let time_signature = self.measure().time_signature;
                let at = if after { m + 1 } else { m };
                let empty = Measure::empty(time_signature);
                self.tab.insert_measures(self.cursor.part, at, vec![empty]);
                self.cursor.measure = at;
                self.cursor.beat = 0;
            }
            Change::DeleteMeasures(n) => {
                let n = n.min(self.measures().len() - m);
                let mut deleted =
                    self.tab.remove_measures(self.cursor.part, m..m + n);
                deleted[0].beats[0].tied = false;
                self.register = Some(Register::Measures(deleted));
                self.cursor.beat = 0;
            }
            Change::DeleteTo { to, reach } => {
                let Some((first, last)) = self.range(to, reach) else {
                    return false;
                };
                self.register = Some(self.copy(first, last, to, reach));
                if let Reach::Measures = reach {
                    let part = self.cursor.part;
                    self.tab.remove_measures(part, first.0..last.0 + 1);
                    (self.cursor.measure, self.cursor.beat) = (first.0, 0);
                    return true;
                }
                let strings = self.strings(to, reach);
                (self.cursor.measure, self.cursor.beat) = first;
                let mut changed = false;
                if let Reach::Block = reach {
                    self.cursor.string = strings.start;
                    // Just those strings, and the rest of a note held on
                    // past the end.
                    let end = *self.chain(last).last().expect("never empty");
                    for (m, b) in self.span(first, end) {
                        let beat = &mut self.tab.parts[self.cursor.part]
                            .measures[m]
                            .beats[b];
                        for fret in &mut beat.frets[strings.clone()] {
                            changed |= fret.take().is_some();
                        }
                    }
                    return changed;
                }
                for (m, b) in self.span(first, last) {
                    let beat = &mut self.tab.parts[self.cursor.part].measures
                        [m]
                        .beats[b];
                    changed |= !beat.is_rest();
                    *beat = Beat::rest(beat.duration);
                }
                return changed;
            }
            Change::ToggleTie => {
                if self.beat().tied {
                    self.beat_mut().tied = false;
                    return true;
                }
                let Some((pm, pb)) = self.previous((m, b)) else {
                    return self.refuse("No beat before this one to tie it to");
                };
                let held =
                    &self.tab.parts[self.cursor.part].measures[pm].beats[pb];
                if held.is_rest() {
                    return self.refuse("Can't tie to a rest");
                }
                // The beats tied to this one hold the same notes.
                let frets = held.frets;
                for (m, b) in self.chain((m, b)) {
                    self.tab.parts[self.cursor.part].measures[m].beats[b]
                        .frets = frets;
                }
                self.beat_mut().tied = true;
            }
            Change::SlurFromPrevious => {
                let Some(to) = self.beat().frets[s] else {
                    return self.refuse("No note here to slur to");
                };
                let Some((pm, pb)) = self.previous((m, b)) else {
                    return self.refuse("No beat before this one to slur from");
                };
                match self.tab.parts[self.cursor.part].measures[pm].beats[pb]
                    .frets[s]
                {
                    None => {
                        return self.refuse(
                            "No note before this one on this string to slur \
                             from",
                        );
                    }
                    Some(from) if from == to => {
                        return self.refuse(
                            "Same fret as the note before: tie it instead",
                        );
                    }
                    Some(_) => {}
                }
                let approach = &mut self.beat_mut().approach[s];
                *approach = (*approach != Some(Approach::Slur))
                    .then_some(Approach::Slur);
                (self.cursor.measure, self.cursor.beat) = (pm, pb);
            }
            Change::SlurNext => {
                let Some(next) = self.next((m, b)) else {
                    return false;
                };
                let cursor = self.cursor;
                (self.cursor.measure, self.cursor.beat) = next;
                let changed = self.apply(Change::Slur);
                self.cursor = cursor;
                return changed;
            }
            Change::SlurToNext => {
                if self.beat().frets[s].is_none() {
                    return self.refuse("No note here to slur from");
                }
                let Some((nm, nb)) = self.next((m, b)) else {
                    return self.refuse("No beat after this one to slur to");
                };
                let from = self.beat().frets[s];
                let next = &mut self.tab.parts[self.cursor.part].measures[nm]
                    .beats[nb];
                match next.frets[s] {
                    None => {
                        return self.refuse(
                            "No note after this one on this string to slur to",
                        );
                    }
                    to if to == from => {
                        return self.refuse(
                            "Same fret as the note after: tie it instead",
                        );
                    }
                    _ => {}
                }
                let approach = &mut next.approach[s];
                *approach = (*approach != Some(Approach::Slur))
                    .then_some(Approach::Slur);
                (self.cursor.measure, self.cursor.beat) = (nm, nb);
            }
            Change::Slur => {
                let Some(to) = self.beat().frets[s] else {
                    return self.refuse("No note on this string");
                };
                let from = self.previous((m, b)).and_then(|(pm, pb)| {
                    self.tab.parts[self.cursor.part].measures[pm].beats[pb]
                        .frets[s]
                });
                match from {
                    None => {
                        return self.refuse(
                            "No note before this one on this string to slur \
                             from",
                        );
                    }
                    Some(from) if from == to => {
                        return self.refuse(
                            "Same fret as the note before: tie it instead",
                        );
                    }
                    Some(_) => {}
                }
                let approach = &mut self.beat_mut().approach[s];
                if *approach == Some(Approach::Slur) {
                    return false;
                }
                *approach = Some(Approach::Slur);
            }
            Change::ToggleTap => {
                if self.beat().frets[s].is_none() {
                    return self.refuse("No note on this string");
                }
                let approach = &mut self.beat_mut().approach[s];
                *approach =
                    (*approach != Some(Approach::Tap)).then_some(Approach::Tap);
            }
            Change::SlideInto(slide) => {
                let Some(to) = self.beat().frets[s] else {
                    return self.refuse("No note on this string");
                };
                let from = self.previous((m, b)).and_then(|(pm, pb)| {
                    self.tab.parts[self.cursor.part].measures[pm].beats[pb]
                        .frets[s]
                });
                let current = self.beat().approach[s];
                let approach = match from {
                    // A slide in from nowhere keeps coming from nowhere,
                    // even with a note before it now: the keys turn it off
                    // or the other way.
                    _ if matches!(current, Some(Approach::SlideIn(_))) => {
                        Approach::SlideIn(slide)
                    }
                    Some(from) => Approach::Slide(Slide::between(from, to)),
                    None => Approach::SlideIn(slide),
                };
                let current = &mut self.beat_mut().approach[s];
                if *current == Some(approach) {
                    *current = None;
                } else if from == Some(to)
                    && !matches!(approach, Approach::SlideIn(_))
                {
                    return self.refuse(
                        "Same fret as the note before: tie it instead",
                    );
                } else {
                    *current = Some(approach);
                }
            }
            Change::SlideOut(slide) => {
                if self.beat().frets[s].is_none() {
                    return self.refuse("No note on this string");
                }
                // From the end of the note, if it's held.
                let (lm, lb) = *self.chain((m, b)).last().expect("never empty");
                let next = self.next((lm, lb));
                if next.is_some_and(|(nm, nb)| {
                    self.tab.parts[self.cursor.part].measures[nm].beats[nb]
                        .frets[s]
                        .is_some()
                }) {
                    return self.refuse(
                        "A note comes right after: slide into it with / or \\",
                    );
                }
                let current = &mut self.tab.parts[self.cursor.part].measures
                    [lm]
                    .beats[lb]
                    .slide_out[s];
                *current = (*current != Some(slide)).then_some(slide);
            }
            Change::Longer | Change::Shorter | Change::ToggleDot => {
                let length = match change {
                    Change::Longer => Length::Longer,
                    Change::Shorter => Length::Shorter,
                    _ => Length::ToggleDot,
                };
                return self
                    .change_lengths((m, b), (m, b), length, 1)
                    .is_some();
            }
            Change::Lengths {
                to,
                reach,
                length,
                times,
            } => {
                let Some((first, last)) = self.range(to, reach) else {
                    return false;
                };
                let Some(end) = self.change_lengths(first, last, length, times)
                else {
                    return false;
                };
                (self.cursor.measure, self.cursor.beat) = end;
            }
            Change::Transpose { to, reach, by } => {
                let Some((first, last)) = self.range(to, reach) else {
                    return false;
                };
                // Held notes whole, or they'd come untied.
                let mut start = first;
                while self.tab.parts[self.cursor.part].measures[start.0].beats
                    [start.1]
                    .tied
                    && let Some(previous) = self.previous(start)
                {
                    start = previous;
                }
                let end = *self.chain(last).last().expect("never empty");
                let strings = self.strings(to, reach);
                let beats = self.span(start, end);
                let frets: Vec<u8> = (beats.iter())
                    .flat_map(|&(m, b)| {
                        self.tab.parts[self.cursor.part].measures[m].beats[b]
                            .frets
                    })
                    .zip(iter::repeat(0..STRINGS).flatten())
                    .filter(|(_, string)| strings.contains(string))
                    .filter_map(|(fret, _)| fret)
                    .collect();
                if frets.is_empty() {
                    return self.refuse("No notes to transpose");
                }
                let lowest = *frets.iter().min().expect("not empty") as i16;
                let highest = *frets.iter().max().expect("not empty") as i16;
                if lowest + by < 0 {
                    return self.refuse("A fret would go below 0");
                }
                if highest + by > MAX_FRET as i16 {
                    return self.refuse("A fret would go past 99");
                }
                for (m, b) in beats {
                    let beat = &mut self.tab.parts[self.cursor.part].measures
                        [m]
                        .beats[b];
                    for fret in beat.frets[strings.clone()].iter_mut().flatten()
                    {
                        *fret = (*fret as i16 + by) as u8;
                    }
                }
                (self.cursor.measure, self.cursor.beat) = first;
                if let Reach::Block = reach {
                    self.cursor.string = strings.start;
                }
            }
            Change::Replace {
                to,
                reach,
                keep,
                times,
            } => {
                let Some((first, last)) = self.range(to, reach) else {
                    return false;
                };
                let Some(register) = self.register.clone() else {
                    return self.refuse("Nothing to paste");
                };
                let replaced = self.copy(first, last, to, reach);
                let strings = self.strings(to, reach);
                let before = self.tab.clone();
                let measures = matches!(reach, Reach::Measures);
                if let (true, Register::Measures(pasted)) = (measures, register)
                {
                    let pasted = iter::repeat_n(pasted, times).flatten();
                    let replaced = first.0..last.0 + 1;
                    if replaced.len() == self.measures().len() {
                        for part in &mut self.tab.parts {
                            part.measures.clear();
                        }
                    } else {
                        self.tab.remove_measures(self.cursor.part, replaced);
                    }
                    self.tab.insert_measures(
                        self.cursor.part,
                        first.0,
                        pasted.collect(),
                    );
                    (self.cursor.measure, self.cursor.beat) = (first.0, 0);
                } else {
                    for (m, b) in self.span(first, last) {
                        let beat = &mut self.tab.parts[self.cursor.part]
                            .measures[m]
                            .beats[b];
                        if let Reach::Block = reach {
                            for fret in &mut beat.frets[strings.clone()] {
                                *fret = None;
                            }
                        } else {
                            *beat = Beat::rest(beat.duration);
                        }
                    }
                    (self.cursor.measure, self.cursor.beat) = first;
                    if let Reach::Block = reach {
                        self.cursor.string = strings.start;
                    }
                    let paste = Change::Paste {
                        insert: false,
                        times,
                    };
                    if !self.apply(paste) {
                        self.tab = before;
                        self.cursor = cursor;
                        return false;
                    }
                }
                if !keep {
                    self.register = Some(replaced);
                }
            }
            Change::Paste { insert, times } => match self.register.clone() {
                None => return self.refuse("Nothing to paste"),
                Some(Register::Beats(beats)) => {
                    let beats: Vec<Beat> =
                        iter::repeat_n(beats, times).flatten().collect();
                    return if insert {
                        self.insert_beats(beats)
                    } else {
                        self.write_or_refuse((m, b), Sound::of(&beats))
                    };
                }
                // Whether or not it's `insert`: a block has no time of its
                // own to put in.
                Some(Register::Block(notes)) => {
                    return self.paste_block(&notes, times);
                }
                Some(Register::Measures(measures)) => {
                    let at = if insert { m } else { m + 1 };
                    let measures = iter::repeat_n(measures, times).flatten();
                    self.tab.insert_measures(
                        self.cursor.part,
                        at,
                        measures.collect(),
                    );
                    self.cursor.measure = at;
                    self.cursor.beat = 0;
                }
            },
        }
        true
    }

    /// Writes `times` copies of a block's notes onto as many beats from the
    /// cursor's on, one beat each whatever their lengths, on the strings
    /// from the cursor's down. Its empty spots clear what's there.
    fn paste_block(&mut self, notes: &[Vec<Note>], times: usize) -> bool {
        let Cursor {
            measure: m,
            beat: b,
            string: s,
            ..
        } = self.cursor;
        if s + notes[0].len() > STRINGS {
            return self.refuse("The block doesn't fit below this string");
        }
        let rows = iter::repeat_n(notes, times).flatten();
        let mut beats = Vec::new();
        let mut at = Some((m, b));
        for row in rows {
            let Some(beat) = at else {
                return self.refuse(NO_ROOM);
            };
            beats.push((beat, row));
            at = self.next(beat);
        }
        for ((m, b), row) in beats {
            let beat =
                &mut self.tab.parts[self.cursor.part].measures[m].beats[b];
            for (k, note) in row.iter().enumerate() {
                beat.frets[s + k] = note.fret;
                beat.approach[s + k] = note.approach;
                beat.slide_out[s + k] = note.slide_out;
            }
        }
        true
    }

    /// The beat after the one at `(measure, beat)`, across bar lines.
    fn next(&self, (m, b): (usize, usize)) -> Option<(usize, usize)> {
        if b + 1 < self.tab.parts[self.cursor.part].measures[m].beats.len() {
            Some((m, b + 1))
        } else {
            (m + 1 < self.tab.parts[self.cursor.part].measures.len())
                .then_some((m + 1, 0))
        }
    }

    /// The beat before the one at `(measure, beat)`, across bar lines.
    fn previous(&self, (m, b): (usize, usize)) -> Option<(usize, usize)> {
        match b.checked_sub(1) {
            Some(b) => Some((m, b)),
            None => {
                let m = m.checked_sub(1)?;
                Some((
                    m,
                    self.tab.parts[self.cursor.part].measures[m].beats.len()
                        - 1,
                ))
            }
        }
    }

    /// The beat at `start` and the beats after it that are tied to it.
    fn chain(&self, start: (usize, usize)) -> Vec<(usize, usize)> {
        let mut chain = vec![start];
        while let Some(&last) = chain.last()
            && let Some((m, b)) = self.next(last)
            && self.tab.parts[self.cursor.part].measures[m].beats[b].tied
        {
            chain.push((m, b));
        }
        chain
    }

    /// What sounds from the beat at `start` on.
    fn sound(&self, start: (usize, usize)) -> Sound {
        let beat = |(m, b): (usize, usize)| {
            &self.tab.parts[self.cursor.part].measures[m].beats[b]
        };
        let chain = self.chain(start);
        Sound {
            ticks: chain.iter().map(|&at| beat(at).duration.ticks()).sum(),
            frets: beat(start).frets,
            tied: beat(start).tied,
            approach: beat(start).approach,
            slide_out: beat(*chain.last().expect("never empty")).slide_out,
        }
    }

    /// `+` / `-` / `g.`: makes what sounds at the cursor twice or half as
    /// long, or dots it, without throwing any measure off. If it gets
    /// shorter, a rest fills the time it frees; if it gets longer, it takes
    /// the time from what comes after it, in the next measures too.
    ///
    /// The same for everything that sounds from `first` to `last`, `times`
    /// over: what gets shorter closes up, with one rest after it all.
    ///
    /// Returns the last beat they take up now, or `None` if they can't
    /// change.
    fn change_lengths(
        &mut self,
        first: (usize, usize),
        last: (usize, usize),
        length: Length,
        times: usize,
    ) -> Option<(usize, usize)> {
        let mut sounds = Vec::new();
        let mut at = Some(first);
        while let Some(start) = at
            && start <= last
        {
            let end = *self.chain(start).last().expect("never empty");
            sounds.push(self.sound(start));
            at = self.next(end);
        }
        let old: u32 = sounds.iter().map(|sound| sound.ticks).sum();
        for sound in &mut sounds {
            for _ in 0..times {
                match change_ticks(sound.ticks, length) {
                    Ok(ticks) => sound.ticks = ticks,
                    Err(problem) => {
                        self.refuse(problem);
                        return None;
                    }
                }
            }
        }
        let new: u32 = sounds.iter().map(|sound| sound.ticks).sum();
        if new < old {
            sounds.push(Sound::rest(old - new));
        }
        if !self.write_or_refuse(first, sounds) {
            return None;
        }
        let ticks = |(m, b): (usize, usize)| {
            self.tab.parts[self.cursor.part].measures[m].beats[b]
                .duration
                .ticks()
        };
        let (mut end, mut taken) = (first, ticks(first));
        while taken < new
            && let Some(next) = self.next(end)
        {
            end = next;
            taken += ticks(end);
        }
        Some(end)
    }

    /// Cuts what sounds at `start` into two halves. Its notes stay in one;
    /// the other is a rest (the second half if `after`, otherwise the first)
    /// and gets the cursor.
    fn split_beat(&mut self, start: (usize, usize), after: bool) -> bool {
        let mut sound = self.sound(start);
        let half = sound.ticks / 2;
        if !sound.ticks.is_multiple_of(2) || Duration::split(half).is_none() {
            return self.refuse("Can't split a 64th");
        }
        sound.ticks = half;
        let rest = Sound::rest(half);
        let sounds = if after {
            vec![sound, rest]
        } else {
            sound.tied = false;
            vec![rest, sound]
        };
        if !self.write_or_refuse(start, sounds) {
            return false;
        }
        // The rest starts half way through, wherever that now is.
        let (mut at, mut ticks) = (start, if after { half } else { 0 });
        while ticks > 0
            && let Some(next) = self.next(at)
        {
            let beat =
                &self.tab.parts[self.cursor.part].measures[at.0].beats[at.1];
            ticks = ticks.saturating_sub(beat.duration.ticks());
            at = next;
        }
        (self.cursor.measure, self.cursor.beat) = at;
        true
    }

    fn write_or_refuse(
        &mut self,
        start: (usize, usize),
        sounds: Vec<Sound>,
    ) -> bool {
        match self.write(start, sounds) {
            Ok(()) => true,
            Err(problem) => self.refuse(problem),
        }
    }

    /// Writes `sounds` over the time they take up, from the beat at `start`
    /// on and across bar lines. A sound that crosses a bar line, or isn't a
    /// single duration long, is written as beats tied together. A beat that
    /// is only partly written over keeps its notes for what's left of it.
    ///
    /// Changes nothing if the tab ends first, or if something would be too
    /// short to write.
    fn write(
        &mut self,
        start: (usize, usize),
        sounds: Vec<Sound>,
    ) -> Result<(), &'static str> {
        let mut measures = self.tab.parts[self.cursor.part].measures.clone();
        let mut left: u32 = sounds.iter().map(|sound| sound.ticks).sum();
        if left == 0 {
            return Ok(());
        }

        // Clear the time out of each measure it covers...
        let mut holes = Vec::new();
        let (mut m, mut at) = start;
        while left > 0 {
            let beats = &mut measures.get_mut(m).ok_or(NO_ROOM)?.beats;
            let available: u32 =
                beats[at..].iter().map(|beat| beat.duration.ticks()).sum();
            let ticks = left.min(available);
            take_time(beats, at, ticks)?;
            holes.push((m, at, ticks));
            left -= ticks;
            (m, at) = (m + 1, 0);
        }

        // ...and fill it back in.
        let mut sounds = sounds.into_iter().filter(|sound| sound.ticks > 0);
        let mut cut: Option<Sound> = None;
        let mut end = start;
        for (m, at, mut room) in holes {
            let mut beats = Vec::new();
            while room > 0
                && let Some(mut sound) = cut.take().or_else(|| sounds.next())
            {
                let ticks = sound.ticks.min(room);
                let mut durations = Duration::split(ticks).ok_or(TOO_SHORT)?;
                // Long beats first, unless it runs on past the bar line.
                if ticks == sound.ticks {
                    durations.reverse();
                }
                let (count, ends) = (durations.len(), ticks == sound.ticks);
                for (i, duration) in durations.into_iter().enumerate() {
                    let held = sound.tied || i > 0;
                    let last = ends && i + 1 == count;
                    beats.push(Beat {
                        duration,
                        frets: sound.frets,
                        tied: !sound.is_rest() && held,
                        // Only its first beat is played into, and only its
                        // last slides out.
                        approach: if held {
                            [None; STRINGS]
                        } else {
                            sound.approach
                        },
                        slide_out: if last {
                            sound.slide_out
                        } else {
                            [None; STRINGS]
                        },
                    });
                }
                room -= ticks;
                sound.ticks -= ticks;
                if sound.ticks > 0 {
                    sound.tied = true;
                    cut = Some(sound);
                }
            }
            end = (m, at + beats.len());
            measures[m].beats.splice(at..at, beats);
        }

        // Whatever comes next has lost the beat it may have been tied to.
        if end.1 == measures[end.0].beats.len() {
            end = (end.0 + 1, 0);
        }
        if let Some(measure) = measures.get_mut(end.0) {
            measure.beats[end.1].tied = false;
        }
        self.tab.parts[self.cursor.part].measures = measures;
        Ok(())
    }

    /// `P`: puts `beats` in before the cursor's beat, like typing into text:
    /// everything after them moves later, across the bar lines, up to the
    /// end of the tab (see [`push_later`]).
    fn insert_beats(&mut self, beats: Vec<Beat>) -> bool {
        let Cursor {
            measure: m,
            beat: b,
            ..
        } = self.cursor;
        let Some(measures) = push_later(
            &self.tab.parts[self.cursor.part].measures[m..],
            b,
            beats,
        ) else {
            return self.refuse(TOO_SHORT);
        };
        self.tab.parts[self.cursor.part]
            .measures
            .splice(m.., measures);
        true
    }
}

/// How long something `ticks` long becomes, or why it can't.
fn change_ticks(ticks: u32, length: Length) -> Result<u32, &'static str> {
    match length {
        Length::Longer if ticks >= TICKS_PER_WHOLE => {
            Err("Can't make this any longer")
        }
        Length::Longer => Ok(ticks * 2),
        Length::Shorter if !ticks.is_multiple_of(2) => Err(TOO_SHORT),
        Length::Shorter => Ok(ticks / 2),
        Length::ToggleDot => Duration::from_ticks(ticks)
            .map(|d| {
                Duration {
                    dotted: !d.dotted,
                    ..d
                }
                .ticks()
            })
            .ok_or("Can't dot a tied note of this length"),
    }
}

/// Takes `ticks` of time out of `beats`, starting with the beat at `at`:
/// whole beats, and then maybe the front of one more. What's left of that one
/// keeps its notes, after rests if it isn't a single duration.
///
/// Changes nothing if it can't be done.
fn take_time(
    beats: &mut Vec<Beat>,
    at: usize,
    mut ticks: u32,
) -> Result<(), &'static str> {
    let available: u32 =
        beats[at..].iter().map(|beat| beat.duration.ticks()).sum();
    if ticks > available {
        return Err(NO_ROOM);
    }
    let mut end = at;
    while ticks > 0 && beats[end].duration.ticks() <= ticks {
        ticks -= beats[end].duration.ticks();
        end += 1;
    }
    let mut left = Vec::new();
    if ticks > 0 {
        let beat = &beats[end];
        let durations =
            Duration::split(beat.duration.ticks() - ticks).ok_or(TOO_SHORT)?;
        left.extend(durations.into_iter().map(Beat::rest));
        if let Some(last) = left.last_mut() {
            last.frets = beat.frets;
        }
        end += 1;
    }
    beats.splice(at..end, left);
    Ok(())
}

/// Puts `beats` in before beat `b` of the first of `measures` and lays
/// everything out again in measures of the same time signatures.
///
/// A beat that lands across a bar line is cut there, and the two parts are
/// tied. Rests pushed past the last measure are dropped, and notes pushed
/// past it get new measures.
///
/// `None` if a beat would have to be cut shorter than can be written.
fn push_later(
    measures: &[Measure],
    b: usize,
    beats: Vec<Beat>,
) -> Option<Vec<Measure>> {
    let (first, last) = (measures.first()?, measures.last()?);
    let pushed = beats.len();
    let mut head = first.beats[..b].to_vec();
    let mut stream: VecDeque<Beat> = (beats.into_iter())
        .chain(first.beats[b..].iter().cloned())
        .chain(measures[1..].iter().flat_map(|m| m.beats.iter().cloned()))
        .collect();
    // The beat that was at `b` no longer follows the one it may be tied to.
    if pushed > 0 {
        stream[pushed].tied = false;
    }

    let mut laid_out: Vec<Measure> = Vec::new();
    loop {
        let time_signature = match measures.get(laid_out.len()) {
            Some(measure) => measure.time_signature,
            None => {
                while stream.back().is_some_and(Beat::is_rest) {
                    stream.pop_back();
                }
                if stream.is_empty() {
                    return Some(laid_out);
                }
                last.time_signature
            }
        };
        // Sections stay with the bars they started at.
        let section =
            measures.get(laid_out.len()).and_then(|m| m.section.clone());
        let mut measure = Measure {
            time_signature,
            beats: std::mem::take(&mut head),
            section,
        };
        let mut room = time_signature.ticks().saturating_sub(measure.ticks());
        while room > 0 {
            let Some(beat) = stream.pop_front() else {
                let filled = time_signature.ticks() - room;
                measure
                    .beats
                    .extend(Measure::rests(time_signature, filled)?);
                break;
            };
            let ticks = beat.duration.ticks();
            if ticks <= room {
                room -= ticks;
                measure.beats.push(beat);
                continue;
            }
            // Short beats last before the bar line, and first after it.
            let before = Duration::split(room)?;
            let after = Duration::split(ticks - room)?;
            let held = !beat.is_rest();
            for (i, duration) in before.into_iter().enumerate() {
                measure.beats.push(Beat {
                    duration,
                    tied: held && (beat.tied || i > 0),
                    ..beat
                });
            }
            for duration in after {
                stream.push_front(Beat {
                    duration,
                    tied: held,
                    ..beat
                });
            }
            room = 0;
        }
        laid_out.push(measure);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab::{Link, NoteValue};

    fn editor() -> Editor {
        Editor::new(Tab::default(), None)
    }

    #[test]
    fn group_is_one_undo_step() {
        let mut e = editor();
        e.begin_group();
        e.change(Change::SetFret(1));
        e.change(Change::SetFret(12));
        assert_eq!(e.beat().frets[0], Some(12));
        e.move_beat(true);
        e.change(Change::SetFret(3));
        e.end_group();
        e.undo();
        assert_eq!(e.tab, Tab::default());
        assert_eq!(e.cursor, Cursor::default());
        e.redo();
        assert_eq!(e.tab.parts[0].measures[0].beats[1].frets[0], Some(3));
    }

    #[test]
    fn undoing_back_to_the_save_is_unmodified() {
        let dir = std::env::temp_dir()
            .join(format!("termtab-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut e = Editor::new(Tab::default(), Some(dir.join("t.ttab")));
        assert!(!e.is_modified());

        e.change(Change::SetFret(1));
        e.change(Change::SetFret(2));
        assert!(e.is_modified());
        e.undo();
        assert!(e.is_modified());
        e.undo();
        assert!(!e.is_modified(), "back where we opened");
        e.redo();
        assert!(e.is_modified());

        e.save(None).unwrap();
        assert!(!e.is_modified());
        e.undo();
        assert!(e.is_modified(), "the saved file has the 1");
        e.redo();
        assert!(!e.is_modified(), "redo returns to what was saved");

        // A new edit after undoing is a new state, even if a later redo
        // would have been the same.
        e.undo();
        e.change(Change::SetFret(1));
        assert!(e.is_modified());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clear_notes_crosses_measures_and_keeps_cursor() {
        let mut e = editor();
        e.change(Change::InsertMeasure { after: true });
        e.goto_measure(0);
        for _ in 0..8 {
            e.change(Change::SetFret(5));
            e.move_beat(true);
        }
        e.goto_measure(0);
        e.cursor.beat = 2;
        e.change(Change::ClearNotes(3));
        let frets: Vec<_> = (e.tab.parts[0].measures.iter())
            .flat_map(|m| m.beats.iter().map(|b| b.frets[0]))
            .collect();
        let (x, o) = (Some(5), None);
        assert_eq!(frets, [x, x, o, o, o, x, x, x]);
        assert_eq!(e.cursor.beat, 2);
    }

    #[test]
    fn deleting_last_measure_leaves_an_empty_one() {
        let mut e = editor();
        e.change(Change::DeleteMeasures(5));
        assert_eq!(e.tab.parts[0].measures.len(), 1);
        assert!(e.measure().is_complete());
    }

    #[test]
    fn durations_stop_at_the_ends() {
        let mut e = editor();
        e.change(Change::Shorter);
        assert_eq!(e.beat().duration.value, NoteValue::Eighth);
        for _ in 0..10 {
            e.change(Change::Longer);
        }
        assert_eq!(e.beat().duration.value, NoteValue::Whole);
    }

    /// The top string of the whole tab, as e.g. `q5 e e7 h5 | ~q5 h.`, where
    /// `~` is a beat tied to the one before it.
    fn beats(e: &Editor) -> String {
        let measures = e.tab.parts[0].measures.iter().map(|measure| {
            let beats = measure.beats.iter().map(|beat| {
                let tie = if beat.tied { "~" } else { "" };
                let fret = beat.frets[0].map(|f| f.to_string());
                format!("{tie}{}{}", beat.duration, fret.unwrap_or_default())
            });
            beats.collect::<Vec<_>>().join(" ")
        });
        measures.collect::<Vec<_>>().join(" | ")
    }

    /// An editor on a tab written like the result of [`beats`].
    fn tab(beats: &str) -> Editor {
        let beat = |beat: &str| {
            let (tied, beat) = match beat.strip_prefix('~') {
                Some(beat) => (true, beat),
                None => (false, beat),
            };
            let split = beat.find(char::is_numeric).unwrap_or(beat.len());
            let mut b = Beat::rest(beat[..split].parse().unwrap());
            b.frets[0] = beat[split..].parse().ok();
            b.tied = tied;
            b
        };
        let mut e = editor();
        e.tab.parts[0].measures = (beats.split(" | "))
            .map(|measure| Measure {
                time_signature: TimeSignature::default(),
                beats: measure.split(' ').map(beat).collect(),
                section: None,
            })
            .collect();
        e
    }

    #[test]
    fn slurs_and_slides_stay_with_their_notes() {
        let links = |e: &Editor| -> Vec<Option<Link>> {
            let beats: Vec<&Beat> = e.tab.parts[0]
                .measures
                .iter()
                .flat_map(|m| &m.beats)
                .collect();
            (0..beats.len())
                .map(|i| {
                    let previous = i.checked_sub(1).map(|i| beats[i]);
                    beats[i].link(0, previous)
                })
                .collect()
        };
        let at = |e: &mut Editor, measure, beat| {
            e.cursor = Cursor {
                part: 0,
                measure,
                beat,
                string: 0,
            };
        };
        let (o, pull, tap) = (None, Some(Link::PullOff), Some(Link::Tap));

        // A pull-off over the bar line.
        let mut e = tab("h q q7 | q5 q h");
        at(&mut e, 1, 0);
        assert!(e.change(Change::Slur));
        assert_eq!(links(&e), [o, o, o, pull, o, o]);
        // Made longer, it's still pulled off.
        e.change(Change::Longer);
        assert_eq!(beats(&e), "h q q7 | h5 h");
        assert_eq!(links(&e), [o, o, o, pull, o]);

        // It goes when the note it came from does...
        at(&mut e, 0, 2);
        e.change(Change::ClearNotes(1));
        assert_eq!(links(&e), [o; 5]);
        e.undo();
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "h q e7 e | h5 h");
        assert_eq!(links(&e), [o; 6]);
        e.undo();
        // ...and when it's on the same fret.
        at(&mut e, 1, 0);
        e.change(Change::SetFret(7));
        assert_eq!(links(&e), [o; 5]);

        // Held over a bar line, only the first beat is played into, and
        // only the last slides out.
        let mut e = tab("h q7 q5 | w");
        at(&mut e, 0, 1);
        e.change(Change::SlurToNext);
        assert_eq!(e.cursor.beat, 2, "onto the note slurred to");
        e.change(Change::SlideOut(Slide::Down));
        e.change(Change::Longer);
        assert_eq!(beats(&e), "h q7 q5 | ~q5 h.");
        assert_eq!(links(&e), [o, o, pull, o, o]);
        let outs: Vec<_> = (e.tab.parts[0].measures.iter())
            .flat_map(|m| m.beats.iter().map(|b| b.slide_out[0]))
            .collect();
        assert_eq!(outs, [None, None, None, Some(Slide::Down), None]);
        // From any beat of it.
        at(&mut e, 1, 0);
        e.change(Change::SlideOut(Slide::Down));
        assert!(e.tab.parts[0].measures[1].beats[0].slide_out[0].is_none());

        // A slide between notes goes the way the frets do.
        let mut e = tab("q5 q7 h");
        at(&mut e, 0, 1);
        e.change(Change::SlideInto(Slide::Down));
        assert_eq!(links(&e), [o, Some(Link::Slide(Slide::Up)), o]);
        at(&mut e, 0, 0);
        e.change(Change::SetFret(9));
        assert_eq!(links(&e), [o, Some(Link::Slide(Slide::Down)), o]);
        e.change(Change::ClearNotes(1));
        assert_eq!(links(&e), [o; 3]);

        // A tap stays a tap, whatever is put before it or taken away.
        let mut e = tab("q q7 h");
        at(&mut e, 0, 1);
        assert!(!e.change(Change::Slur), "nothing to slur from");
        assert!(e.change(Change::ToggleTap));
        assert_eq!(links(&e), [o, tap, o]);
        at(&mut e, 0, 0);
        e.change(Change::SetFret(5));
        assert_eq!(links(&e), [o, tap, o]);
        e.change(Change::SetFret(7));
        assert_eq!(links(&e), [o, tap, o], "even on the same fret");
        e.change(Change::ClearNotes(1));
        assert_eq!(links(&e), [o, tap, o]);
        // The tap key takes it off, with a note before it or not.
        e.change(Change::SetFret(5));
        at(&mut e, 0, 1);
        e.change(Change::ToggleTap);
        assert_eq!(links(&e), [o; 3]);
        // Slurring into it from the 5, and back out again.
        at(&mut e, 0, 0);
        e.change(Change::SlurToNext);
        assert_eq!(links(&e), [o, Some(Link::HammerOn), o]);
        at(&mut e, 0, 0);
        e.change(Change::SlurToNext);
        assert_eq!(links(&e), [o; 3]);
        // Not into a rest or the same fret, or from nothing.
        at(&mut e, 0, 1);
        assert!(!e.change(Change::SlurToNext), "a rest after it");
        at(&mut e, 0, 2);
        assert!(!e.change(Change::SlurToNext), "no note here");

        // So does a slide in from nowhere.
        let mut e = tab("q q7 h");
        at(&mut e, 0, 1);
        e.change(Change::SlideInto(Slide::Down));
        let (up, down) = (Slide::Up, Slide::Down);
        assert_eq!(links(&e), [o, Some(Link::SlideIn(down)), o]);
        at(&mut e, 0, 0);
        e.change(Change::SetFret(5));
        assert_eq!(links(&e), [o, Some(Link::SlideIn(down)), o]);
        // The slide keys turn it the other way, or off.
        at(&mut e, 0, 1);
        e.change(Change::SlideInto(up));
        assert_eq!(links(&e), [o, Some(Link::SlideIn(up)), o]);
        e.change(Change::SlideInto(up));
        assert_eq!(links(&e), [o; 3]);
        // Then it slides from the note before.
        e.change(Change::SlideInto(down));
        assert_eq!(links(&e), [o, Some(Link::Slide(up)), o]);
    }

    #[test]
    fn splitting_a_beat_adds_a_rest() {
        let mut e = tab("q5 q q q");
        e.change(Change::SplitBeat { after: true });
        assert_eq!((beats(&e).as_str(), e.cursor.beat), ("e5 e q q q", 1));
        e.cursor.beat = 0;
        e.change(Change::SplitBeat { after: false });
        assert_eq!((beats(&e).as_str(), e.cursor.beat), ("s s5 e q q q", 0));
        e.cursor.beat = 5;
        e.change(Change::SplitBeat { after: true });
        assert_eq!((beats(&e).as_str(), e.cursor.beat), ("s s5 e q q e e", 6));
        assert!(e.measure().is_complete());
        e.cursor.beat = 0;
        e.undo();
        assert_eq!(e.cursor.beat, 5, "undo puts the cursor back");

        let mut e = tab("t5 t s e q q q");
        e.change(Change::SplitBeat { after: true });
        assert_eq!(beats(&e), "x5 x t s e q q q");
        assert!(!e.change(Change::SplitBeat { after: true }));
        assert_eq!(e.problem, Some("Can't split a 64th"));

        let mut e = tab("q.5 e q q");
        e.change(Change::SplitBeat { after: true });
        assert_eq!(beats(&e), "e.5 e. e q q");
    }

    #[test]
    fn deleting_beats_leaves_rests() {
        let mut e = tab("q5 q7 q8 q9 | w");
        e.cursor.beat = 1;
        e.change(Change::DeleteBeats(2));
        assert_eq!(beats(&e), "q5 q q q9 | w");
        e.cursor.beat = 0;
        e.change(Change::DeleteBeats(99));
        assert_eq!(beats(&e), "q q q q | w");
    }

    #[test]
    fn pasting_beats_over() {
        let (over, twice) = (
            Change::Paste {
                insert: false,
                times: 1,
            },
            Change::Paste {
                insert: false,
                times: 2,
            },
        );
        let mut e = tab("e1 e2 q3 h4");
        e.yank_beats(2);
        e.cursor.beat = 3;
        e.change(over);
        // What's left of the half keeps its notes.
        assert_eq!(beats(&e), "e1 e2 q3 e1 e2 q4");
        e.cursor.beat = 2;
        e.change(twice);
        assert_eq!(beats(&e), "e1 e2 e1 e2 e1 e2 q4");
        e.cursor.beat = 6;
        assert!(!e.change(twice), "the tab ends first");
        assert_eq!(e.problem, Some(NO_ROOM));
        assert_eq!(beats(&e), "e1 e2 e1 e2 e1 e2 q4");
    }

    #[test]
    fn pasting_beats_in_pushes_the_rest_later() {
        let mut e = tab("q1 q2 q3 q4 | q5 q q q");
        e.yank_beats(1);
        e.cursor.beat = 2;
        e.change(Change::Paste {
            insert: true,
            times: 1,
        });
        // The rest pushed off the end of the tab is dropped...
        assert_eq!(beats(&e), "q1 q2 q1 q3 | q4 q5 q q");
        assert_eq!((e.cursor.measure, e.cursor.beat), (0, 2));
        // ...and notes pushed off it get a new measure.
        e.change(Change::Paste {
            insert: true,
            times: 3,
        });
        assert_eq!(beats(&e), "q1 q2 q1 q1 | q1 q1 q3 q4 | q5 q q q");
        e.undo();
        e.undo();
        assert_eq!(beats(&e), "q1 q2 q3 q4 | q5 q q q");
    }

    #[test]
    fn a_pushed_beat_is_cut_and_tied_at_the_bar_line() {
        let mut e = tab("q7 q h2 | q q q q");
        e.yank_beats(1);
        e.change(Change::Paste {
            insert: true,
            times: 1,
        });
        assert_eq!(beats(&e), "q7 q7 q q2 | ~q2 q q q");
    }

    #[test]
    fn time_signature_change_pads_or_trims() {
        let mut e = tab("q1 q2 h3 | w4");
        e.set_time_signature("3/4".parse().unwrap());
        assert_eq!(beats(&e), "q1 q2 q3 | h.4");
        e.set_time_signature("5/4".parse().unwrap());
        assert_eq!(beats(&e), "q1 q2 q3 q q | h.4 q q");
        assert!(e.tab.parts[0].measures.iter().all(Measure::is_complete));

        // A note cut by the end of the measure is held up to it, and stays
        // tied to what it was tied to.
        let mut e = tab("h. q5 | ~h5 h");
        e.set_time_signature("7/8".parse().unwrap());
        assert_eq!(beats(&e), "h. e5 | ~h5 e e e");
    }

    #[test]
    fn time_signature_change_lays_the_rests_out_again() {
        let ts = |e: &mut Editor, ts: &str| {
            e.set_time_signature(ts.parse().unwrap());
            beats(e)
        };
        // Empty measures get one rest per beat of the new time signature.
        let mut e = tab("q q q q | w");
        assert_eq!(ts(&mut e, "7/8"), "e e e e e e e | e e e e e e e");
        assert_eq!(ts(&mut e, "4/4"), "q q q q | q q q q");
        assert_eq!(ts(&mut e, "2/2"), "h h | h h");
        assert_eq!(ts(&mut e, "6/8"), "e e e e e e | e e e e e e");

        // After the last note, rests go up to the next beat and then on
        // the beats. Rests before a note stay as they were written.
        let mut e = tab("e5 e e e7 s s q");
        assert_eq!(ts(&mut e, "3/4"), "e5 e e e7 q");
        assert_eq!(ts(&mut e, "4/4"), "e5 e e e7 q q");
        assert_eq!(ts(&mut e, "5/8"), "e5 e e e7 e");
        let mut e = tab("q5 s7 e. h");
        assert_eq!(ts(&mut e, "4/4"), "q5 s7 e. h", "it's 4/4 already");
        assert!(!e.is_modified());
        assert_eq!(ts(&mut e, "5/4"), "q5 s7 e. q q q");
    }

    #[test]
    fn shorter_leaves_a_rest_behind() {
        let mut e = editor();
        e.change(Change::SetFret(5));
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "e5 e q q q");
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "s5 s e q q q");
        assert_eq!(e.cursor.beat, 0);
        assert!(e.measure().is_complete());
        e.undo();
        e.undo();
        assert_eq!(beats(&e), "q5 q q q");

        let mut e = tab("q.5 e q q");
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "e.5 e. e q q");
        e.change(Change::ToggleDot);
        assert_eq!(beats(&e), "e5 s e. e q q");
    }

    #[test]
    fn longer_takes_time_from_the_beats_after() {
        // A whole beat...
        let mut e = tab("e5 e7 q8 q9 q");
        e.change(Change::Longer);
        assert_eq!(beats(&e), "q5 q8 q9 q");
        // ...or the front of one, which keeps its notes...
        e.change(Change::ToggleDot);
        assert_eq!(beats(&e), "q.5 e8 q9 q");
        // ...or both.
        e.change(Change::Longer);
        assert_eq!(beats(&e), "h.5 q");
        assert!(e.measure().is_complete());

        // What's left of a beat isn't always one duration.
        let mut e = tab("e5 w7");
        e.tab.parts[0].measures[0].time_signature = "9/8".parse().unwrap();
        e.change(Change::Longer);
        assert_eq!(beats(&e), "q5 e h.7");
    }

    #[test]
    fn longer_crosses_the_bar_line_with_a_tie() {
        let mut e = tab("h q q5 | q7 q8 h");
        e.cursor.beat = 2;
        e.change(Change::Longer);
        assert_eq!(beats(&e), "h q q5 | ~q5 q8 h");
        // The cursor is on the whole held note, not just its first beat.
        e.change(Change::Longer);
        assert_eq!(beats(&e), "h q q5 | ~h.5 q");
        assert!(!e.change(Change::Longer), "nothing longer than a whole");
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "h q q5 | ~q5 h q");
        e.change(Change::ToggleDot);
        assert_eq!(beats(&e), "h q q5 | ~h5 q q");
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "h q q5 | ~e5 q. q q");
        assert!(e.tab.parts[0].measures.iter().all(Measure::is_complete));
        assert_eq!((e.cursor.measure, e.cursor.beat), (0, 2));

        // A note that isn't one duration long is tied inside the measure
        // too.
        let mut e = tab("h. e. s5 | q q q q");
        e.cursor.beat = 2;
        e.change(Change::Longer);
        e.change(Change::ToggleDot);
        assert_eq!(beats(&e), "h. e. s5 | ~e5 e q q q");
        e.change(Change::Longer);
        assert_eq!(beats(&e), "h. e. s5 | ~q5 ~s5 e. q q");
        // All of that is a dotted quarter, which can lose its dot.
        e.change(Change::ToggleDot);
        assert_eq!(beats(&e), "h. e. s5 | ~e.5 e e. q q");
        assert!(e.tab.parts[0].measures.iter().all(Measure::is_complete));

        let mut e = tab("q5 ~s5 e. h");
        assert!(!e.change(Change::ToggleDot), "5 16ths can't be dotted");
        assert_eq!(e.problem, Some("Can't dot a tied note of this length"));
    }

    #[test]
    fn longer_needs_room_in_the_tab() {
        let mut e = tab("h q q5");
        e.cursor.beat = 2;
        assert!(!e.change(Change::Longer), "nothing after the last beat");
        assert_eq!(e.problem, Some(NO_ROOM));
        assert!(!e.change(Change::ToggleDot));
        assert_eq!(beats(&e), "h q q5");
        assert!(!e.is_modified());
        e.cursor.beat = 1;
        assert!(e.change(Change::ToggleDot));
        assert_eq!(beats(&e), "h q. e5");
    }

    #[test]
    fn frets_follow_the_tie() {
        let mut e = tab("h q q5 | ~q5 q h");
        e.cursor.beat = 2;
        e.change(Change::SetFret(7));
        assert_eq!(beats(&e), "h q q7 | ~q7 q h");
        e.change(Change::ClearNotes(1));
        assert_eq!(beats(&e), "h q q | q q h");
        e.undo();
        // Typing on the tied beat picks it again.
        e.move_beat(true);
        e.change(Change::SetFret(7));
        assert_eq!(beats(&e), "h q q7 | q7 q h");
        e.undo();
        // Deleting the first beat leaves the second as a note of its own.
        e.move_beat(false);
        e.change(Change::DeleteBeats(1));
        assert_eq!(beats(&e), "h q q | q7 q h");
    }

    #[test]
    fn yanking_and_deleting_up_to_a_motion() {
        let at = |measure, beat| Cursor {
            part: 0,
            measure,
            beat,
            string: 0,
        };
        let over = Change::Paste {
            insert: false,
            times: 1,
        };
        let mut e = tab("q1 q2 q3 q4 | q5 ~q5 q7 q8 | w");

        // Exclusive: up to the far beat. Inclusive: that one too.
        e.cursor.beat = 1;
        e.yank_to(at(1, 0), Reach::Exclusive);
        e.goto_measure(2);
        e.change(over);
        assert_eq!(beats(&e), "q1 q2 q3 q4 | q5 ~q5 q7 q8 | q2 q3 q4 q");
        e.undo();
        e.cursor = at(0, 3);
        e.yank_to(at(1, 1), Reach::Inclusive);
        e.goto_measure(2);
        e.change(over);
        assert_eq!(beats(&e), "q1 q2 q3 q4 | q5 ~q5 q7 q8 | q4 h5 q");
        e.undo();

        // Backwards, the cursor ends up at the start of the range.
        e.cursor = at(1, 2);
        e.yank_to(at(0, 2), Reach::Exclusive);
        assert_eq!(e.cursor, at(0, 2));
        e.yank_to(at(0, 2), Reach::Exclusive);
        assert_eq!(e.cursor, at(0, 2), "nothing to yank");

        // Deleting leaves rests, and what was tied on becomes its own note.
        e.cursor = at(0, 2);
        e.change(Change::DeleteTo {
            to: at(1, 0),
            reach: Reach::Inclusive,
        });
        assert_eq!(beats(&e), "q1 q2 q q | q q5 q7 q8 | w");
        assert_eq!(e.cursor, at(0, 2));
        e.change(over);
        assert_eq!(beats(&e), "q1 q2 q3 q4 | q5 q5 q7 q8 | w");

        // Whole measures.
        e.cursor = at(1, 2);
        e.yank_to(at(0, 3), Reach::Measures);
        assert_eq!(e.cursor, at(0, 0));
        e.cursor = at(1, 2);
        e.change(Change::DeleteTo {
            to: at(2, 0),
            reach: Reach::Measures,
        });
        assert_eq!(beats(&e), "q1 q2 q3 q4");
        e.change(Change::Paste {
            insert: false,
            times: 1,
        });
        assert_eq!(beats(&e), "q1 q2 q3 q4 | q5 q5 q7 q8 | w");
    }

    #[test]
    fn tying_and_untying_a_beat() {
        let mut e = tab("q5 q7 q q | q9 ~q9 h");
        // The beat takes the notes of the one before it; the cursor stays.
        e.cursor.beat = 1;
        e.change(Change::ToggleTie);
        assert_eq!(beats(&e), "q5 ~q5 q q | q9 ~q9 h");
        assert_eq!(e.cursor.beat, 1);
        // A rest can be tied on as well.
        for beat in [2, 3] {
            e.cursor.beat = beat;
            e.change(Change::ToggleTie);
        }
        assert_eq!(beats(&e), "q5 ~q5 ~q5 ~q5 | q9 ~q9 h");
        // Over the bar line, and what was tied to this beat comes along.
        e.goto_measure(1);
        e.change(Change::ToggleTie);
        assert_eq!(beats(&e), "q5 ~q5 ~q5 ~q5 | ~q5 ~q5 h");
        // It's all one note now: six quarters, halved.
        e.goto_measure(0);
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "h.5 q | h h");

        // Again on a tied beat: untie it.
        let mut e = tab("q5 ~q5 ~q5 e e");
        e.cursor.beat = 1;
        e.change(Change::ToggleTie);
        assert_eq!(beats(&e), "q5 q5 ~q5 e e");
        assert_eq!(e.cursor.beat, 1);

        e.cursor.beat = 0;
        assert!(!e.change(Change::ToggleTie));
        assert_eq!(e.problem, Some("No beat before this one to tie it to"));
        e.cursor.beat = 4;
        assert!(!e.change(Change::ToggleTie));
        assert_eq!(e.problem, Some("Can't tie to a rest"));
        assert_eq!(beats(&e), "q5 q5 ~q5 e e");
    }

    #[test]
    fn splitting_a_tied_note_moves_to_the_rest() {
        let mut e = tab("h q q5 | ~q5 q h");
        e.cursor.beat = 2;
        e.change(Change::SplitBeat { after: true });
        assert_eq!(beats(&e), "h q q5 | q q h");
        assert_eq!((e.cursor.measure, e.cursor.beat), (1, 0));
        e.undo();
        e.change(Change::SplitBeat { after: false });
        assert_eq!(beats(&e), "h q q | q5 q h");
        assert_eq!((e.cursor.measure, e.cursor.beat), (0, 2));
    }

    #[test]
    fn pasting_over_a_bar_line_ties() {
        let mut e = tab("h1 q2 q | w");
        e.yank_beats(2);
        e.cursor.beat = 2;
        e.change(Change::Paste {
            insert: false,
            times: 1,
        });
        assert_eq!(beats(&e), "h1 q2 q1 | ~q1 q2 h");
        // Yanking from the middle of a tie gives a note of its own.
        e.goto_measure(1);
        e.yank_beats(1);
        e.cursor.beat = 2;
        e.change(Change::Paste {
            insert: false,
            times: 1,
        });
        assert_eq!(beats(&e), "h1 q2 q1 | ~q1 q2 q1 q");
    }

    /// Whatever the keys do, every measure stays as long as its time
    /// signature says and every tie has a note to hold on to.
    #[test]
    fn random_edits_never_break_a_measure() {
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut random = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut e = tab("q q q q | q q q q | q q q q");
        for step in 0..4000 {
            let (coin, few) = (random(2) == 0, 1 + random(3));
            match random(19) {
                0 | 1 => e.move_beat(coin),
                2 => e.move_string(coin),
                3 | 4 => drop(e.change(Change::SetFret(random(4) as u8))),
                5 => drop(e.change(Change::ClearNotes(few))),
                6 | 7 => drop(e.change(Change::Longer)),
                8 | 9 => drop(e.change(Change::Shorter)),
                10 => drop(e.change(Change::ToggleDot)),
                11 => drop(e.change(Change::SplitBeat { after: coin })),
                12 => drop(e.change(Change::SplitBeat { after: !coin })),
                13 => drop(e.change(Change::DeleteBeats(few))),
                14 if coin => e.yank_beats(few),
                14 => e.yank_measures(few),
                15 => drop(e.change(Change::Paste {
                    insert: coin,
                    times: few,
                })),
                16 if coin => drop(e.undo()),
                16 => drop(e.change(Change::DeleteMeasures(1))),
                17 if coin => drop(e.change(Change::ToggleTie)),
                17 => drop(e.change(match random(3) {
                    0 if coin => Change::SlurToNext,
                    0 => Change::ToggleTap,
                    1 => Change::SlideInto(Slide::Up),
                    _ => Change::SlideOut(Slide::Down),
                })),
                _ => {
                    let sigs = ["4/4", "3/4", "6/8", "5/4", "7/8", "2/2"];
                    e.set_time_signature(sigs[random(6)].parse().unwrap());
                }
            }
            let shown = beats(&e);
            for measure in &e.tab.parts[0].measures {
                assert!(measure.is_complete(), "step {step}: {shown}");
            }
            let mut fixed = e.tab.clone();
            fixed.fix_ties();
            assert_eq!(fixed, e.tab, "step {step}: {shown}");
            e.beat();
        }
        let all = || e.tab.parts[0].measures.iter().flat_map(|m| &m.beats);
        assert!(all().any(|b| b.tied));
        assert!(all().any(|b| b.approach.iter().any(Option::is_some)));
    }

    #[test]
    fn nothing_is_shorter_than_a_64th() {
        let mut e = tab("x.5 x. x s e q q q");
        assert!(e.measure().is_complete());
        assert!(
            !e.change(Change::ToggleDot),
            "a 128th rest can't be written"
        );
        assert!(!e.change(Change::Shorter));
        let mut e = tab("x5 x7 t s e q q q");
        assert!(!e.change(Change::ToggleDot), "nor half of the next 64th");
        assert!(e.measure().is_complete());

        // Taking half of a dotted 64th's worth leaves a plain 64th.
        let mut e = tab("t5 x. x. x t e q q q");
        assert!(e.measure().is_complete());
        e.change(Change::Longer);
        assert_eq!(beats(&e), "s5 x x t e q q q");

        // Five 128ths' worth is a dotted 64th and a 64th, tied.
        let mut e = tab("t.5 ~t5 t. e q q q");
        assert!(e.measure().is_complete());
        e.change(Change::Shorter);
        assert_eq!(beats(&e), "x.5 ~x5 x. x t. e q q q");
    }

    #[test]
    fn movement_wraps_across_measures() {
        let mut e = editor();
        e.change(Change::InsertMeasure { after: true });
        assert_eq!(
            e.cursor,
            Cursor {
                part: 0,
                measure: 1,
                beat: 0,
                string: 0
            }
        );
        e.move_beat(false);
        assert_eq!((e.cursor.measure, e.cursor.beat), (0, 3));
        e.move_measure(true);
        assert_eq!((e.cursor.measure, e.cursor.beat), (1, 0));
    }

    #[test]
    fn e_goes_to_the_end_of_this_or_the_next_measure() {
        let mut e = editor();
        e.change(Change::InsertMeasure { after: true });
        e.goto_measure(0);
        e.cursor.beat = 1;
        e.move_measure_end();
        assert_eq!((e.cursor.measure, e.cursor.beat), (0, 3));
        e.move_measure_end();
        assert_eq!((e.cursor.measure, e.cursor.beat), (1, 3));
        e.move_measure_end();
        assert_eq!((e.cursor.measure, e.cursor.beat), (1, 3));
    }

    #[test]
    fn time_signature_change_carries_forward() {
        let mut e = editor();
        e.change(Change::InsertMeasure { after: true });
        e.goto_measure(0);
        e.set_time_signature("3/4".parse().unwrap());
        assert!(
            e.tab.parts[0]
                .measures
                .iter()
                .all(|m| m.time_signature.count == 3)
        );
    }
}
