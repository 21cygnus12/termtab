//! The `.ttab` file format: plain text meant to be readable and editable by
//! hand.
//!
//! ```text
//! # lines starting with '#' are comments
//! title: YYZ
//! tuning: E A D G B E
//!
//! [5/4] q(5:3) e(6:2) q(5:3) q(5:3) q(5:3) e(6:2)
//! q(5:3) q(5:3) q(5:3) q(5:3) e(6:2) e(6:2)
//! ```
//!
//! - `tuning` lists the lowest string first, the way you'd say it out loud.
//! - `part: Lead` starts a part (another guitar), with its own `tuning` and
//!   measures after it. Measures before the first one are a part called
//!   "Guitar". Every part has the first part's bars: its time signatures
//!   (which the others don't have to repeat, but can't change) and its
//!   sections. A part that runs out of measures before the first part
//!   does is filled up with rests.
//! - `section: Chorus` names the part of the song that starts with the next
//!   measure. Sections only go in the first part.
//! - Every other line is one measure. A measure may start with a time
//!   signature in brackets; otherwise it keeps the previous one (4/4 at the
//!   start).
//! - Each beat is a duration — `w h q e s t x` for whole through 64th, with a
//!   `.` suffix for dotted — followed by `(string:fret, ...)`. A bare duration
//!   is a rest. Strings are numbered 1 (highest) to 6 (lowest), like standard
//!   tab.
//! - A beat tied to the one before it is `~` and a duration, with no notes
//!   of its own: `q(5:3) ~e` holds the note for a quarter and an eighth. The
//!   beat before it may be at the end of the previous measure.
//! - How a note is played into goes before its fret, and a slide out of it
//!   after:
//!   - `h` / `p`: hammered on / pulled off from the note before it on its
//!     string, `e(3:5) e(3:h7) q(3:p5)`
//!   - `t`: tapped
//!   - `/` / `\`: slid up / down into, from the note before it if there is
//!     one, otherwise from below / above: `q(3:5) q(3:/7) q q(3:\5)`.
//!     `_/` / `_\` slide in from below / above even after a note,
//!     `q(3:5) q(3:_/7)`.
//!   - `/` / `\` after the fret: slid out of, up / down into nothing, with
//!     no note after it on its string, `q(3:5\) q`. A held note slides out
//!     from its end: `q(3:5) ~q(3:\)`.

use anyhow::{Context, Result, anyhow, bail};

use crate::tab::{
    Approach, Beat, DEFAULT_PART, Duration, Link, MAX_FRET, Measure, NoteValue,
    Part, STRINGS, Slide, Tab, TimeSignature,
};

pub fn parse(src: &str) -> Result<Tab> {
    let mut tab = Tab {
        parts: vec![Part {
            measures: Vec::new(),
            ..Part::default()
        }],
        ..Tab::default()
    };
    // Whether the part being read has had its `part:` line, so the next
    // one starts another.
    let mut named = false;
    let mut time_signature = TimeSignature::default();
    // The last beat read, for a tied beat to carry on and for the next
    // note on each string to come from.
    let mut previous = Beat::rest(Duration::new(NoteValue::Whole));
    // A section waiting for its first measure, and the line it's on.
    let mut section: Option<(String, usize)> = None;

    for (i, line) in src.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let context = || format!("line {}", i + 1);
        let p = tab.parts.len() - 1;
        if let Some((key, value)) = header(line) {
            match key {
                "title" => tab.title = value.to_string(),
                "part" if value.is_empty() => {
                    return Err(anyhow!("part needs a name"))
                        .with_context(context);
                }
                "part" => {
                    if let Some((name, i)) = section.take() {
                        bail!(
                            "line {}: no measure after section `{name}`",
                            i + 1
                        );
                    }
                    if named || !tab.parts[p].measures.is_empty() {
                        tab.parts.push(Part {
                            measures: Vec::new(),
                            ..Part::default()
                        });
                        time_signature = TimeSignature::default();
                        previous = Beat::rest(Duration::new(NoteValue::Whole));
                    }
                    named = true;
                    tab.parts.last_mut().expect("never empty").name =
                        value.to_string();
                }
                "section" if value.is_empty() => {
                    return Err(anyhow!("section needs a name"))
                        .with_context(context);
                }
                "section" if p > 0 => {
                    return Err(anyhow!(
                        "sections go in the first part only, and count for \
                         every part"
                    ))
                    .with_context(context);
                }
                "section" => section = Some((value.to_string(), i)),
                "tuning" => {
                    tab.parts[p].tuning =
                        parse_tuning(value).with_context(context)?
                }
                _ => {
                    return Err(anyhow!("unknown header `{key}`"))
                        .with_context(context);
                }
            }
        } else {
            // After the first part, measures are in the first part's time
            // signatures, whether they say so or not.
            let index = tab.parts[p].measures.len();
            let expected = (p > 0).then(|| {
                let first = &tab.parts[0].measures;
                first.get(index).map(|measure| measure.time_signature)
            });
            if let Some(expected) = expected {
                let Some(expected) = expected else {
                    return Err(anyhow!(
                        "part `{}` has more measures than the first part ({})",
                        tab.parts[p].name,
                        tab.parts[0].measures.len()
                    ))
                    .with_context(context);
                };
                time_signature = expected;
            }
            let mut measure =
                parse_measure(line, &mut time_signature, &mut previous)
                    .with_context(context)?;
            if let Some(Some(expected)) = expected
                && measure.time_signature != expected
            {
                return Err(anyhow!(
                    "the first part's measure {} is in {expected}",
                    index + 1
                ))
                .with_context(context);
            }
            measure.section = section.take().map(|(name, _)| name);
            tab.parts[p].measures.push(measure);
        }
    }
    if let Some((name, i)) = section {
        bail!("line {}: no measure after section `{name}`", i + 1);
    }

    let first = &mut tab.parts[0].measures;
    if first.is_empty() {
        first.push(Measure::empty(time_signature));
    }
    // Parts with fewer measures get empty ones at the end.
    tab.sync(0);
    Ok(tab)
}

/// String names, lowest first, as [`parse_tuning`] reads them.
pub fn tuning_names(part: &Part) -> String {
    let tuning: Vec<&str> =
        part.tuning.iter().rev().map(String::as_str).collect();
    tuning.join(" ")
}

pub fn serialize(tab: &Tab) -> String {
    let mut out = format!("title: {}\n", tab.title);
    // A lone part that was never named is written as before parts were a
    // thing.
    let named = tab.parts.len() > 1 || tab.parts[0].name != DEFAULT_PART;
    for (p, part) in tab.parts.iter().enumerate() {
        if named {
            out.push_str(&format!("\npart: {}\n", part.name));
        }
        out.push_str(&format!("tuning: {}\n\n", tuning_names(part)));
        serialize_part(&mut out, part, p == 0);
    }
    out
}

/// Writes `part`'s measures, and the sections if it's the `first` part.
fn serialize_part(out: &mut String, part: &Part, first: bool) {
    let mut previous = None;
    let mut previous_beat: Option<&Beat> = None;
    for measure in &part.measures {
        if let Some(section) = measure.section.as_ref().filter(|_| first) {
            if !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&format!("section: {section}\n"));
        }
        let mut parts = Vec::new();
        if previous != Some(measure.time_signature) {
            parts.push(format!("[{}]", measure.time_signature));
        }
        previous = Some(measure.time_signature);

        for beat in &measure.beats {
            let notes = (0..STRINGS).filter_map(|string| {
                let fret = beat.frets[string]?;
                let after_note =
                    previous_beat.is_some_and(|p| p.frets[string].is_some());
                let link =
                    beat.link(string, previous_beat).map(|link| match link {
                        Link::HammerOn => "h".to_string(),
                        Link::PullOff => "p".to_string(),
                        Link::Tap => "t".to_string(),
                        Link::Slide(slide) => slide.symbol().to_string(),
                        // From nowhere, even though a note comes before it.
                        Link::SlideIn(slide) if after_note => {
                            format!("_{}", slide.symbol())
                        }
                        Link::SlideIn(slide) => slide.symbol().to_string(),
                    });
                let out = beat.slide_out[string].map(Slide::symbol);
                let fret = if beat.tied { None } else { Some(fret) };
                // A held note only says how it slides out.
                if fret.is_none() && out.is_none() {
                    return None;
                }
                let [link, fret, out] =
                    [link, fret.map(|f| f.to_string()), out.map(String::from)]
                        .map(Option::unwrap_or_default);
                Some(format!("{}:{link}{fret}{out}", string + 1))
            });
            let notes: Vec<String> = notes.collect();
            previous_beat = Some(beat);
            let tie = if beat.tied { "~" } else { "" };
            parts.push(if notes.is_empty() {
                format!("{tie}{}", beat.duration)
            } else {
                format!("{tie}{}({})", beat.duration, notes.join(","))
            });
        }
        out.push_str(&parts.join(" "));
        out.push('\n');
    }
}

/// `key: value` lines, where the key is a plain word.
fn header(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| (key, value.trim()))
}

/// String names, lowest first (as written in the file and in `:tuning`),
/// turned around to the order of [`Tab::tuning`].
///
/// Each is a note letter, maybe a sharp or flat (`#`, `b`) and maybe an
/// octave number. Capitals and spaces are optional: `dadgbe` is `D A D G B E`. A
/// lowercase `b` after a letter could be a flat or the note B, so it's
/// whichever makes six strings, a flat if both do (`dadgbbe` is
/// `D A D Gb B E`); a capital `B` is always the note.
pub fn parse_tuning(value: &str) -> Result<[String; STRINGS]> {
    let chars: Vec<char> = value.chars().collect();
    let mut names = Vec::new();
    if !split_notes(&chars, 0, &mut names) {
        if let Some(c) = (chars.iter()).find(|&&c| {
            !(is_letter(c)
                || is_accidental(c)
                || c.is_ascii_digit()
                || c.is_whitespace())
        }) {
            bail!("`{c}` isn't part of a note name");
        }
        let letters = chars.iter().filter(|&&c| is_letter(c)).count();
        bail!("tuning needs {STRINGS} strings, got {letters}");
    }
    names.reverse();
    Ok(names.try_into().expect("split_notes makes exactly STRINGS"))
}

fn is_letter(c: char) -> bool {
    matches!(c.to_ascii_lowercase(), 'a'..='g')
}

fn is_accidental(c: char) -> bool {
    matches!(c, '#' | 'b' | '♯' | '♭')
}

/// Reads note names from `chars[i..]` into `names`, trying flats before
/// B's, until there are exactly [`STRINGS`] of them and nothing is left.
fn split_notes(chars: &[char], mut i: usize, names: &mut Vec<String>) -> bool {
    while chars.get(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    let Some(&letter) = chars.get(i) else {
        return names.len() == STRINGS;
    };
    if names.len() == STRINGS || !is_letter(letter) {
        return false;
    }
    // One sharp or flat at most, or `gbbb` would read as a triple flat.
    let start = i + 1;
    let accidentals = start
        + usize::from(chars.get(start).copied().is_some_and(is_accidental));
    for end in (start..=accidentals).rev() {
        let mut octave = end;
        while chars.get(octave).is_some_and(char::is_ascii_digit) {
            octave += 1;
        }
        let mut name = letter.to_ascii_uppercase().to_string();
        name.extend(&chars[start..octave]);
        names.push(name);
        if split_notes(chars, octave, names) {
            return true;
        }
        names.pop();
    }
    false
}

fn parse_measure(
    line: &str,
    time_signature: &mut TimeSignature,
    previous: &mut Beat,
) -> Result<Measure> {
    let mut rest = line;
    if let Some(inner) = rest.strip_prefix('[') {
        let (sig, after) = inner
            .split_once(']')
            .context("missing `]` after time signature")?;
        *time_signature = sig.trim().parse()?;
        rest = after;
    }
    let mut beats = Vec::new();
    for token in tokens(rest)? {
        let beat = parse_beat(token, previous)?;
        *previous = beat.clone();
        beats.push(beat);
    }
    if beats.is_empty() {
        bail!("measure has no beats");
    }
    Ok(Measure {
        section: None,
        time_signature: *time_signature,
        beats,
    })
}

/// Splits on whitespace, except inside parentheses.
fn tokens(s: &str) -> Result<Vec<&str>> {
    let mut out = Vec::new();
    let mut start = None;
    let mut depth = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    bail!("unexpected `)`");
                }
                depth -= 1;
            }
            c if c.is_whitespace() && depth == 0 => {
                if let Some(start) = start.take() {
                    out.push(&s[start..i]);
                }
                continue;
            }
            _ => {}
        }
        start.get_or_insert(i);
    }
    if depth != 0 {
        bail!("unclosed `(`");
    }
    if let Some(start) = start {
        out.push(&s[start..]);
    }
    Ok(out)
}

fn parse_beat(token: &str, previous: &Beat) -> Result<Beat> {
    let (tied, token) = match token.strip_prefix('~') {
        Some(token) => (true, token),
        None => (false, token),
    };
    let (head, notes) = match token.split_once('(') {
        Some((head, notes)) => {
            let notes = notes
                .strip_suffix(')')
                .with_context(|| format!("expected `)` at end of `{token}`"))?;
            (head, notes)
        }
        None => (token, ""),
    };
    let mut beat = Beat::rest(head.parse()?);
    if tied {
        if previous.is_rest() {
            bail!("no note before `~{token}` to tie it to");
        }
        beat.frets = previous.frets;
        beat.tied = true;
    }

    let mut seen = [false; STRINGS];
    for note in notes.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        let (string, fret) = note
            .split_once(':')
            .with_context(|| format!("expected `string:fret`, got `{note}`"))?;
        let string: usize = string
            .trim()
            .parse()
            .ok()
            .filter(|s| (1..=STRINGS).contains(s))
            .with_context(|| {
                format!("invalid string `{string}` (expected 1-{STRINGS})")
            })?;
        let i = string - 1;
        if std::mem::replace(&mut seen[i], true) {
            bail!("string {string} is used twice in `{token}`");
        }

        let mut fret = fret.trim();
        let slide = |c: char| match c {
            '/' => Some(Slide::Up),
            '\\' => Some(Slide::Down),
            _ => None,
        };
        let out = fret.chars().last().and_then(slide);
        if out.is_some() {
            fret = &fret[..fret.len() - 1];
        }
        beat.slide_out[i] = out;

        if tied {
            // A held note only says how it slides out.
            if !fret.is_empty() || out.is_none() {
                bail!(
                    "a tied beat has no notes of its own, only slides out \
                     of them, like `~q({string}:\\)`, not `~{token}`"
                );
            }
            if beat.frets[i].is_none() {
                bail!("no note on string {string} before `~{token}`");
            }
            continue;
        }

        // `_` before a slide: in from nowhere, even after a note.
        let from_nowhere = fret.starts_with('_');
        if from_nowhere {
            fret = &fret[1..];
        }
        let link = fret.chars().next().filter(|c| !c.is_ascii_digit());
        if let Some(link) = link {
            fret = &fret[link.len_utf8()..];
        }
        if from_nowhere && !link.is_some_and(|c| slide(c).is_some()) {
            bail!("`_` goes before a slide, like `{string}:_/5`, in `{note}`");
        }
        let to: u8 =
            fret.parse().ok().filter(|f| *f <= MAX_FRET).with_context(
                || format!("invalid fret `{fret}` (expected 0-{MAX_FRET})"),
            )?;
        beat.frets[i] = Some(to);
        let Some(link) = link else { continue };
        let from = previous.frets[i].filter(|_| !from_nowhere);
        let approach = match (link, from) {
            ('h' | 'p', None) => bail!(
                "nothing before `{note}` on string {string} to hammer on or \
                 pull off from (a tap is `{string}:t{to}`)"
            ),
            ('t', _) => Approach::Tap,
            (_, Some(from)) if from == to => {
                bail!("`{note}` is the same fret as the note before it")
            }
            ('h' | 'p', Some(from)) => {
                let right = if to > from { 'h' } else { 'p' };
                if link != right {
                    bail!(
                        "`{note}` goes from fret {from} to {to}, so it's \
                         `{string}:{right}{to}`"
                    );
                }
                Approach::Slur
            }
            (c, from) => {
                let Some(slide) = slide(c) else {
                    bail!("invalid fret `{fret}` in `{note}`");
                };
                if let Some(from) = from
                    && slide != Slide::between(from, to)
                {
                    let right = Slide::between(from, to).symbol();
                    bail!(
                        "`{note}` goes from fret {from} to {to}, so it's \
                         `{string}:{right}{to}`"
                    );
                }
                match from {
                    Some(_) => Approach::Slide(slide),
                    None => Approach::SlideIn(slide),
                }
            }
        };
        beat.approach[i] = Some(approach);
    }
    for string in 1..=STRINGS {
        if beat.frets[string - 1].is_some()
            && previous.slide_out[string - 1].is_some()
        {
            bail!(
                "`{token}` has a note on string {string} right after a slide \
                 out of the note before it: slide into it instead"
            );
        }
    }
    Ok(beat)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab::{Duration, NoteValue};

    const YYZ: &str = include_str!("../assets/yyz.ttab");

    #[test]
    fn parses_yyz() {
        let tab = parse(YYZ).unwrap();
        assert_eq!(tab.title, "YYZ");
        assert_eq!(tab.parts[0].tuning[0], "E");
        assert_eq!(tab.parts[0].tuning[3], "D");
        assert_eq!(tab.parts[0].measures.len(), 2);
        for measure in &tab.parts[0].measures {
            assert_eq!(measure.time_signature, "5/4".parse().unwrap());
            assert!(measure.is_complete());
        }
        let first = &tab.parts[0].measures[0].beats[0];
        assert_eq!(first.duration, Duration::new(NoteValue::Quarter));
        assert_eq!(first.frets, [None, None, None, None, Some(3), None]);
    }

    #[test]
    fn round_trips() {
        let src = "title: Test\ntuning: D A D G B E\n\n\
                   [3/4] q.(1:12,6:0) e h\n\
                   w(2:3)\n\
                   [6/8] e s(3:5) s t.(4:7) t q(1:0,2:1)\n\
                   ~q. q.\n\
                   [1/16] t x(1:5) x.\n";
        let tab = parse(src).unwrap();
        assert_eq!(serialize(&tab), src);
        assert_eq!(parse(&serialize(&tab)).unwrap(), tab);

        // The tie carries the chord over the bar line.
        let (held, tied) = (
            &tab.parts[0].measures[2].beats[5],
            &tab.parts[0].measures[3].beats[0],
        );
        assert!(tied.tied && !held.tied);
        assert_eq!(tied.frets, held.frets);
    }

    #[test]
    fn parts() {
        let src = "title: Test\n\
                   \npart: Rhythm\ntuning: D A D G B E\n\n\
                   section: Intro\n\
                   [3/4] q(6:0) q q\n\
                   [4/4] w(6:0)\n\
                   \npart: Lead\ntuning: E A D G B E\n\n\
                   [3/4] h.(1:12)\n\
                   [4/4] q(1:15) q q q\n";
        let tab = parse(src).unwrap();
        assert_eq!(serialize(&tab), src);
        let names: Vec<&str> =
            tab.parts.iter().map(|part| part.name.as_str()).collect();
        assert_eq!(names, ["Rhythm", "Lead"]);
        assert_eq!(tab.parts[1].tuning[5], "E");
        // The sections are every part's.
        assert_eq!(tab.parts[1].measures[0].section.as_deref(), Some("Intro"));

        // Later parts needn't say the time signature, and get rests for
        // measures they leave out.
        let short = "part: A\n[3/4] q q q\nq q q\npart: B\nh(1:3) q\n";
        let tab = parse(short).unwrap();
        let b = &tab.parts[1].measures;
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].beats[0].frets[0], Some(3));
        assert!(b[1].beats.iter().all(Beat::is_rest));
        assert!(b.iter().all(Measure::is_complete));
        // Measures before the first `part:` are a part called Guitar, which
        // is written without one when it's all there is.
        let tab = parse("q\npart: B\nq\n").unwrap();
        assert_eq!(tab.parts.len(), 2);
        assert_eq!(tab.parts[0].name, "Guitar");
        // Just a tuning before it is the named part's.
        let tab = parse("tuning: D A D G B E\npart: B\nq\n").unwrap();
        assert_eq!(tab.parts.len(), 1);
        assert_eq!(
            (tab.parts[0].name.as_str(), tab.parts[0].tuning[5].as_str()),
            ("B", "D")
        );

        // But they can't have more, or other time signatures.
        for (src, needle) in [
            ("q\npart: B\nq\nq", "more measures than the first part"),
            (
                "[3/4] q q q\npart: B\n[4/4] w",
                "first part's measure 1 is in 3/4",
            ),
            ("part: A\nq\npart: B\nsection: X", "first part only"),
        ] {
            let err = format!("{:#}", parse(src).unwrap_err());
            assert!(err.contains(needle), "{err}");
        }
    }

    #[test]
    fn slurs_and_slides() {
        let src = "title: Test\ntuning: E A D G B E\n\n\
                   [4/4] e(3:5) e(3:h7,4:t5) e(3:p5,4:h7) e(3:t9) h(3:\\2)\n\
                   q(3:h3) ~q h(3:/5)\n\
                   q q(3:\\7/) q(2:5) ~q(2:\\)\n\
                   q(3:5) q(3:_/7) q(3:_\\7) q(3:/9)\n";
        let tab = parse(src).unwrap();
        assert_eq!(serialize(&tab), src);
        let beats = &tab.parts[0].measures[0].beats;
        let slur = Some(Approach::Slur);
        assert_eq!(beats[1].approach[2..4], [slur, Some(Approach::Tap)]);
        assert_eq!(beats[2].approach[2..4], [slur, slur]);
        assert_eq!(beats[3].approach[2], Some(Approach::Tap), "after a note");
        assert_eq!(beats[4].approach[2], Some(Approach::Slide(Slide::Down)));
        assert_eq!(
            tab.parts[0].measures[1].beats[0].approach[2], slur,
            "bar line"
        );
        let third = &tab.parts[0].measures[2].beats;
        assert_eq!(third[1].approach[2], Some(Approach::SlideIn(Slide::Down)));
        assert_eq!(third[1].slide_out[2], Some(Slide::Up));
        assert_eq!(third[3].slide_out[1], Some(Slide::Down));
        let fourth = &tab.parts[0].measures[3].beats;
        let slide_in = |slide| Some(Approach::SlideIn(slide));
        assert_eq!(fourth[1].approach[2], slide_in(Slide::Up));
        assert_eq!(fourth[2].approach[2], slide_in(Slide::Down), "same fret");
        assert_eq!(fourth[3].approach[2], Some(Approach::Slide(Slide::Up)));

        for (src, needle) in [
            ("q(1:h3)", "a tap is `1:t3`"),
            ("q(2:3) q(1:p3)", "nothing before"),
            ("q(1:3) q(1:h3)", "same fret"),
            ("q(1:3) q(1:/3)", "same fret"),
            ("q(1:3) q(1:p5)", "so it's `1:h5`"),
            ("q(1:3) q(1:\\5)", "so it's `1:/5`"),
            ("q(1:3) q(1:hp1)", "invalid fret"),
            ("q(1:3) q(1:_h5)", "`_` goes before a slide"),
            ("q(1:3/) q(1:5)", "slide into it instead"),
            ("q(1:3/) ~q", "slide into it instead"),
            ("q(1:3) ~q(1:5)", "no notes of its own"),
            ("q(1:3) ~q(2:/)", "no note on string 2"),
        ] {
            let err = format!("{:#}", parse(src).unwrap_err());
            assert!(err.contains(needle), "{src}: {err}");
        }
    }

    #[test]
    fn sections() {
        let src = "title: Test\ntuning: E A D G B E\n\n\
                   section: Intro\n\
                   [4/4] q q q q\n\
                   q q q q\n\
                   \n\
                   section: Verse 1\n\
                   [3/4] q q q\n";
        let tab = parse(src).unwrap();
        let sections: Vec<_> = tab.parts[0]
            .measures
            .iter()
            .map(|m| m.section.as_deref())
            .collect();
        assert_eq!(sections, [Some("Intro"), None, Some("Verse 1")]);
        assert_eq!(serialize(&tab), src);
    }

    #[test]
    fn tunings() {
        let tuning = |s: &str| {
            let mut names = parse_tuning(s).unwrap();
            names.reverse();
            names.join(" ")
        };
        for s in ["D A D G B E", "dadgbe", "d a d g b e", "DADGBE", "Dadg Be"] {
            assert_eq!(tuning(s), "D A D G B E", "{s}");
        }
        assert_eq!(tuning("ebabdbgbbbeb"), "Eb Ab Db Gb Bb Eb");
        assert_eq!(tuning("eb ab db gb bb eb"), "Eb Ab Db Gb Bb Eb");
        assert_eq!(tuning("c#f#bea#d#"), "C# F# B E A# D#");
        assert_eq!(tuning("dadgbbe"), "D A D Gb B E", "a flat if it could be");
        assert_eq!(tuning("DADGBbE"), "D A D G Bb E", "a capital B is a B");
        assert_eq!(tuning("e2a2d3g3b3e4"), "E2 A2 D3 G3 B3 E4");

        for (s, error) in [
            ("dadgb", "tuning needs 6 strings, got 5"),
            ("eadgaee", "tuning needs 6 strings, got 7"),
            ("eadgbx", "`x` isn't part of a note name"),
            ("E A D G B E#b", "tuning needs 6 strings, got 7"),
        ] {
            assert_eq!(parse_tuning(s).unwrap_err().to_string(), error, "{s}");
        }
    }

    #[test]
    fn chord_with_spaces() {
        let tab = parse("q(1:0, 2:1, 3:0)").unwrap();
        let beat = &tab.parts[0].measures[0].beats[0];
        assert_eq!(beat.frets[..3], [Some(0), Some(1), Some(0)]);
    }

    #[test]
    fn empty_file_gives_one_measure() {
        assert_eq!(parse("title: x\n").unwrap().parts[0].measures.len(), 1);
    }

    #[test]
    fn reports_errors_with_line_numbers() {
        for (src, needle) in [
            ("q(7:3)", "invalid string"),
            ("q(1:100)", "invalid fret"),
            ("z(1:3)", "invalid duration"),
            ("[5/3] q", "invalid beat unit"),
            ("q(1:3", "unclosed"),
            ("q(1:3,1:4)", "used twice"),
            ("tuning: E A D", "tuning needs"),
            ("bogus: 1", "unknown header"),
            ("section:", "needs a name"),
            ("section: Outro", "no measure after section `Outro`"),
            ("~q", "no note before"),
            ("part:", "needs a name"),
            ("q(1:3) q ~q", "no note before"),
            ("q(1:3) ~q(1:3)", "no notes of its own"),
        ] {
            let err = format!("{:#}", parse(&format!("\n{src}")).unwrap_err());
            assert!(err.starts_with("line 2"), "{err}");
            assert!(err.contains(needle), "{err}");
        }
    }
}
