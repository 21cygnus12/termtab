//! The core data model for a piece of guitar tablature.

use std::{fmt, iter, ops::Range, str::FromStr};

use anyhow::{Context, bail};

pub const STRINGS: usize = 6;
/// Frets are typed as two digits at most.
pub const MAX_FRET: u8 = 99;

/// Durations are measured in ticks so dotted notes (and later tuplets) stay
/// whole numbers.
pub const TICKS_PER_QUARTER: u32 = 96;
pub const TICKS_PER_WHOLE: u32 = TICKS_PER_QUARTER * 4;

/// What a part is called if it isn't given a name.
pub const DEFAULT_PART: &str = "Guitar";

#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    pub title: String,
    /// Never empty. They share their bars: every part has as many measures
    /// as the others, with the same time signatures and sections (see
    /// [`Tab::sync`]), but its own notes and rhythm in them.
    pub parts: Vec<Part>,
}

/// One instrument's tab, like "Rhythm" or "Lead".
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub name: String,
    /// Open string names, from string 1 (highest, drawn on top) to string 6.
    pub tuning: [String; STRINGS],
    /// Never empty.
    pub measures: Vec<Measure>,
}

impl Tab {
    pub fn fix_ties(&mut self) {
        for part in &mut self.parts {
            part.fix_ties();
        }
    }

    /// Gives every other part the bars of part `from`: as many measures, with
    /// its time signatures and sections. Their notes are fitted to a time
    /// signature that changes (see [`Measure::fit`]); measures they're
    /// missing at the end are empty, and ones past the end go.
    ///
    /// This can't tell measures put in or taken out in the middle: those
    /// have to be done to every part (see [`Tab::insert_measures`]).
    pub fn sync(&mut self, from: usize) {
        let bars: Vec<(TimeSignature, Option<String>)> = (self.parts[from]
            .measures
            .iter())
        .map(|measure| (measure.time_signature, measure.section.clone()))
        .collect();
        for (p, part) in self.parts.iter_mut().enumerate() {
            if p == from {
                continue;
            }
            part.measures.truncate(bars.len());
            for (i, (time_signature, section)) in bars.iter().enumerate() {
                match part.measures.get_mut(i) {
                    Some(measure) => {
                        measure.section = section.clone();
                        if measure.time_signature != *time_signature {
                            measure.time_signature = *time_signature;
                            measure.fit();
                        }
                    }
                    None => part.measures.push(Measure {
                        section: section.clone(),
                        ..Measure::empty(*time_signature)
                    }),
                }
            }
        }
    }

    /// Puts `measures` into part `part` at `at`, and empty measures with the
    /// same time signatures and sections into the others.
    pub fn insert_measures(
        &mut self,
        part: usize,
        at: usize,
        measures: Vec<Measure>,
    ) {
        for (p, other) in self.parts.iter_mut().enumerate() {
            let added = measures.iter().map(|measure| {
                if p == part {
                    measure.clone()
                } else {
                    Measure {
                        section: measure.section.clone(),
                        ..Measure::empty(measure.time_signature)
                    }
                }
            });
            other.measures.splice(at..at, added.collect::<Vec<_>>());
        }
    }

    /// Takes measures `range` out of every part, returning part `part`'s.
    /// Taking them all leaves every part an empty measure in the time
    /// signature of the first one taken.
    pub fn remove_measures(
        &mut self,
        part: usize,
        range: Range<usize>,
    ) -> Vec<Measure> {
        let mut removed = Vec::new();
        for (p, other) in self.parts.iter_mut().enumerate() {
            let taken: Vec<Measure> =
                other.measures.drain(range.clone()).collect();
            if other.measures.is_empty() {
                other.measures.push(Measure::empty(taken[0].time_signature));
            }
            if p == part {
                removed = taken;
            }
        }
        removed
    }

    /// A new part called `name`, with no notes, in `tuning`, fitting the
    /// bars of the others.
    pub fn new_part(&self, name: &str, tuning: [String; STRINGS]) -> Part {
        let measures = (self.parts[0].measures.iter())
            .map(|measure| Measure {
                section: measure.section.clone(),
                ..Measure::empty(measure.time_signature)
            })
            .collect();
        Part {
            name: name.to_string(),
            tuning,
            measures,
        }
    }
}

impl Part {
    /// Puts right what edits may have left wrong between neighbouring
    /// beats:
    ///
    /// - A tied beat carries on the notes of the beat before it, so that
    ///   beat has to have the same notes, or it's untied.
    /// - A note can't be slurred or slid into from the same fret: that's a
    ///   tie. A slide from another note goes whichever way the frets go.
    /// - A slur or slide from the note before goes if that note does. Taps
    ///   and slides in from nowhere stay what they are whatever comes
    ///   before them.
    /// - A note can only slide out into nothing: if a note follows on its
    ///   string, the slide out goes.
    pub fn fix_ties(&mut self) {
        let mut beats: Vec<&mut Beat> = self
            .measures
            .iter_mut()
            .flat_map(|m| &mut m.beats)
            .collect();
        for i in 0..beats.len() {
            let previous = i.checked_sub(1).map(|i| beats[i].frets);
            let next = beats.get(i + 1).map(|beat| beat.frets);
            let beat = &mut beats[i];
            if beat.is_rest() || previous != Some(beat.frets) {
                beat.tied = false;
            }
            for string in 0..STRINGS {
                let Some(to) = beat.frets[string] else {
                    beat.approach[string] = None;
                    beat.slide_out[string] = None;
                    continue;
                };
                match (
                    previous.and_then(|frets| frets[string]),
                    beat.approach[string],
                ) {
                    (_, Some(Approach::Tap | Approach::SlideIn(_))) => {}
                    (Some(from), Some(_)) if from == to => {
                        beat.approach[string] = None;
                    }
                    (Some(from), Some(Approach::Slide(_))) => {
                        beat.approach[string] =
                            Some(Approach::Slide(Slide::between(from, to)));
                    }
                    (None, Some(Approach::Slur | Approach::Slide(_))) => {
                        beat.approach[string] = None;
                    }
                    _ => {}
                }
                if next.is_some_and(|frets| frets[string].is_some()) {
                    beat.slide_out[string] = None;
                }
            }
        }
    }
}

impl Default for Tab {
    fn default() -> Self {
        Self {
            title: "Untitled".to_string(),
            parts: vec![Part::default()],
        }
    }
}

impl Default for Part {
    fn default() -> Self {
        Self {
            name: DEFAULT_PART.to_string(),
            tuning: standard_tuning(),
            measures: vec![Measure::empty(TimeSignature::default())],
        }
    }
}

/// E A D G B E, highest string first.
pub fn standard_tuning() -> [String; STRINGS] {
    ["E", "B", "G", "D", "A", "E"].map(String::from)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Measure {
    pub time_signature: TimeSignature,
    /// Never empty.
    pub beats: Vec<Beat>,
    /// The name of the part of the song that starts here, like "Verse" or
    /// "Chorus", shown above the measure.
    pub section: Option<String>,
}

impl Measure {
    /// A measure filled with one rest per beat of the time signature.
    pub fn empty(time_signature: TimeSignature) -> Self {
        let value = NoteValue::from_denominator(time_signature.unit)
            .unwrap_or(NoteValue::Quarter);
        Self {
            time_signature,
            beats: vec![
                Beat::rest(Duration::new(value));
                time_signature.count as usize
            ],
            section: None,
        }
    }

    pub fn ticks(&self) -> u32 {
        self.beats.iter().map(|beat| beat.duration.ticks()).sum()
    }

    /// Whether the beats add up to exactly what the time signature asks for.
    pub fn is_complete(&self) -> bool {
        self.ticks() == self.time_signature.ticks()
    }

    /// Rests filling the measure from `from` ticks in, laid out on the beats
    /// of the time signature: short ones up to the next beat, then one rest
    /// per beat. `None` if the time up to the next beat is too short to
    /// write.
    pub fn rests(
        time_signature: TimeSignature,
        from: u32,
    ) -> Option<Vec<Beat>> {
        let (full, unit) =
            (time_signature.ticks(), time_signature.unit_ticks());
        let left = full.saturating_sub(from);
        let to_beat = ((unit - from % unit) % unit).min(left);
        let value = NoteValue::from_denominator(time_signature.unit)
            .unwrap_or(NoteValue::Quarter);

        let mut rests: Vec<Beat> = Duration::split(to_beat)?
            .into_iter()
            .map(Beat::rest)
            .collect();
        let beats = ((left - to_beat) / unit) as usize;
        rests.extend(iter::repeat_n(Beat::rest(Duration::new(value)), beats));
        Some(rests)
    }

    /// Makes the beats add up to the time signature. Beats past the end are
    /// cut off; a note that crosses the end is shortened. Then the rests at
    /// the end are laid out again on the beats of the time signature, so an
    /// empty 7/8 measure made 4/4 is four quarter rests.
    pub fn fit(&mut self) {
        let full = self.time_signature.ticks();
        let mut ticks = 0;
        let mut keep = 0;
        for beat in &self.beats {
            if ticks + beat.duration.ticks() > full {
                break;
            }
            ticks += beat.duration.ticks();
            keep += 1;
        }

        // A note that crosses the end is held up to it.
        let cut = self.beats.get(keep).filter(|beat| !beat.is_rest()).cloned();
        self.beats.truncate(keep);
        if let Some(cut) = cut
            && let Some(durations) = Duration::split(full - ticks)
            && !durations.is_empty()
        {
            let held =
                durations.into_iter().enumerate().map(|(i, duration)| Beat {
                    duration,
                    tied: cut.tied || i > 0,
                    ..cut
                });
            self.beats.extend(held);
            return;
        }

        loop {
            while self.beats.last().is_some_and(Beat::is_rest) {
                ticks -=
                    self.beats.pop().map_or(0, |beat| beat.duration.ticks());
            }
            if let Some(rests) = Self::rests(self.time_signature, ticks) {
                self.beats.extend(rests);
                return;
            }
            // The time up to the next beat can't be written as rests
            // (there's an odd dotted 64th somewhere): give up one more beat.
            let Some(beat) = self.beats.pop() else {
                return;
            };
            ticks -= beat.duration.ticks();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeSignature {
    pub count: u8,
    pub unit: u8,
}

impl Default for TimeSignature {
    fn default() -> Self {
        Self { count: 4, unit: 4 }
    }
}

impl TimeSignature {
    pub fn ticks(self) -> u32 {
        self.count as u32 * self.unit_ticks()
    }

    pub fn unit_ticks(self) -> u32 {
        TICKS_PER_WHOLE / self.unit as u32
    }

    /// How many ticks of notes get beamed together: a dotted quarter in
    /// compound meters (6/8, 9/8, 12/8), otherwise a quarter.
    pub fn beam_group_ticks(self) -> u32 {
        if self.unit == 8 && self.count.is_multiple_of(3) && self.count >= 6 {
            TICKS_PER_QUARTER * 3 / 2
        } else {
            TICKS_PER_QUARTER
        }
    }
}

impl fmt::Display for TimeSignature {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}/{}", self.count, self.unit)
    }
}

impl FromStr for TimeSignature {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        let (count, unit) = s
            .split_once('/')
            .with_context(|| format!("invalid time signature `{s}`"))?;
        let count: u8 = count
            .trim()
            .parse()
            .ok()
            .filter(|c| (1..=32).contains(c))
            .with_context(|| format!("invalid beat count `{count}`"))?;
        let unit: u8 = unit
            .trim()
            .parse()
            .ok()
            .filter(|u| NoteValue::from_denominator(*u).is_some())
            .with_context(|| format!("invalid beat unit `{unit}`"))?;
        Ok(Self { count, unit })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Beat {
    pub duration: Duration,
    /// Fret played on each string, indexed like [`Tab::tuning`].
    /// A beat with no frets is a rest.
    pub frets: [Option<u8>; STRINGS],
    /// Tied to the beat before it (which may be in the previous measure):
    /// its notes are that beat's, held on instead of picked again.
    pub tied: bool,
    /// For each string, how its note is played if it isn't simply picked:
    /// slurred or slid into, from the note on that string in the beat before
    /// (which may be in the previous measure), or from nowhere if there is
    /// none there.
    pub approach: [Option<Approach>; STRINGS],
    /// For each string, a slide out of its note into nothing. Only on the
    /// last beat of a held note, with no note after it on the string.
    pub slide_out: [Option<Slide>; STRINGS],
}

impl Beat {
    pub fn rest(duration: Duration) -> Self {
        Self {
            duration,
            frets: [None; STRINGS],
            tied: false,
            approach: [None; STRINGS],
            slide_out: [None; STRINGS],
        }
    }

    pub fn is_rest(&self) -> bool {
        self.frets.iter().all(Option::is_none)
    }

    /// How the note on `string` is played, given `previous`, the beat
    /// before this one (if there is one).
    pub fn link(&self, string: usize, previous: Option<&Beat>) -> Option<Link> {
        let to = self.frets[string]?;
        let from = previous.and_then(|beat| beat.frets[string]);
        Some(match (self.approach[string]?, from) {
            (Approach::Tap, _) | (Approach::Slur, None) => Link::Tap,
            (Approach::Slur, Some(from)) if to > from => Link::HammerOn,
            (Approach::Slur, Some(_)) => Link::PullOff,
            (Approach::Slide(slide), Some(_)) => Link::Slide(slide),
            (Approach::Slide(slide), None) | (Approach::SlideIn(slide), _) => {
                Link::SlideIn(slide)
            }
        })
    }
}

/// How a note is played other than by picking it, on top of its fret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
///
/// Slurs and slides come from the note before on the same string, and go if
/// it does. Taps and slides in come from nowhere, and stay what they are
/// whatever comes before them.
pub enum Approach {
    /// A hammer-on or pull-off from the note before: by the fretting hand
    /// alone.
    Slur,
    /// Played by the fretting (or picking) hand alone, not slurred from
    /// anything. Made with nothing before it, but stays a tap if a note is
    /// put there.
    Tap,
    /// Slid into from the note before (the way the frets go).
    Slide(Slide),
    /// Slid into from nowhere: from below if it's `Up`. Made with nothing
    /// before it, but stays a slide in if a note is put there.
    SlideIn(Slide),
}

/// Which way a slide goes along the neck.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slide {
    /// Up the neck, to higher frets.
    Up,
    Down,
}

impl Slide {
    /// The way a slide from fret `from` to fret `to` goes.
    pub fn between(from: u8, to: u8) -> Self {
        if to > from { Self::Up } else { Self::Down }
    }

    /// How it's drawn and written: `/` up, `\` down.
    pub fn symbol(self) -> char {
        match self {
            Self::Up => '/',
            Self::Down => '\\',
        }
    }
}

/// What an [`Approach`] comes to, given what's before the note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// Slurred up from the note before.
    HammerOn,
    /// Slurred down from the note before.
    PullOff,
    /// Slurred from nothing.
    Tap,
    /// Slid from the note before.
    Slide(Slide),
    /// Slid into from nowhere: from below if it's `Up`.
    SlideIn(Slide),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Duration {
    pub value: NoteValue,
    pub dotted: bool,
}

impl Duration {
    pub const fn new(value: NoteValue) -> Self {
        Self {
            value,
            dotted: false,
        }
    }

    pub fn ticks(self) -> u32 {
        let base = TICKS_PER_WHOLE / self.value.denominator();
        if self.dotted { base * 3 / 2 } else { base }
    }

    /// The duration that is exactly `ticks` long, if there is one.
    pub fn from_ticks(ticks: u32) -> Option<Self> {
        let all = NoteValue::ALL.into_iter().flat_map(|value| {
            [true, false].map(|dotted| Self { value, dotted })
        });
        all.into_iter().find(|duration| duration.ticks() == ticks)
    }

    /// Durations adding up to exactly `ticks`, shortest first: 5 eighths
    /// become an eighth and a half. `None` if no notes add up to it.
    pub fn split(ticks: u32) -> Option<Vec<Self>> {
        // Longest first, taking as much as fits each time. Only a dotted
        // 64th is an odd number of 64ths long, so if that doesn't come out
        // even, set one aside and try again.
        let dotted_64th = Self {
            value: NoteValue::SixtyFourth,
            dotted: true,
        };
        Self::split_greedily(ticks).or_else(|| {
            let rest = ticks.checked_sub(dotted_64th.ticks())?;
            let mut durations = Self::split_greedily(rest)?;
            durations.insert(0, dotted_64th);
            durations.sort_by_key(|duration| duration.ticks());
            Some(durations)
        })
    }

    fn split_greedily(mut ticks: u32) -> Option<Vec<Self>> {
        let mut durations = Vec::new();
        for value in NoteValue::ALL {
            for dotted in [true, false] {
                let duration = Self { value, dotted };
                while duration.ticks() <= ticks {
                    ticks -= duration.ticks();
                    durations.push(duration);
                }
            }
        }
        durations.reverse();
        (ticks == 0).then_some(durations)
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.value.symbol())?;
        if self.dotted {
            write!(f, ".")?;
        }
        Ok(())
    }
}

impl FromStr for Duration {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        let (head, dotted) = match s.strip_suffix('.') {
            Some(head) => (head, true),
            None => (s, false),
        };
        let mut chars = head.chars();
        match (chars.next().and_then(NoteValue::from_symbol), chars.next()) {
            (Some(value), None) => Ok(Self { value, dotted }),
            _ => bail!(
                "invalid duration `{s}` (expected one of w h q e s t x, \
                 optionally followed by `.`)"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoteValue {
    Whole,
    Half,
    Quarter,
    Eighth,
    Sixteenth,
    ThirtySecond,
    SixtyFourth,
}

impl NoteValue {
    const ALL: [Self; 7] = [
        Self::Whole,
        Self::Half,
        Self::Quarter,
        Self::Eighth,
        Self::Sixteenth,
        Self::ThirtySecond,
        Self::SixtyFourth,
    ];

    pub fn denominator(self) -> u32 {
        1 << self as u32
    }

    pub fn from_denominator(denominator: u8) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.denominator() == denominator as u32)
    }

    /// The letter used in the file format.
    pub fn symbol(self) -> char {
        ['w', 'h', 'q', 'e', 's', 't', 'x'][self as usize]
    }

    pub fn from_symbol(symbol: char) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.symbol() == symbol)
    }

    pub fn name(self) -> &'static str {
        ["whole", "half", "quarter", "eighth", "16th", "32nd", "64th"]
            [self as usize]
    }

    /// Number of flags/beams: 0 for quarters and longer, 1 for eighths, up
    /// to 4 for 64ths.
    pub fn beams(self) -> usize {
        (self as usize).saturating_sub(2)
    }
}
