/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A text field's text as AccessKit text runs, so that assistive technology can move through it by
//! character, word and line, and read and set the caret and the selection ("text ranges").

use accesskit::{NodeId, Rect, Role, TextDirection, TextPosition, TextSelection};
use icu_segmenter::{GraphemeClusterSegmenter, WordSegmenter};

/// AccessKit counts word starts in a `u8`, so a run holds at most this many characters; a longer
/// line is split into several runs linked as one line.
const MAX_CHARACTERS_PER_RUN: usize = 255;

/// Where a text field's characters are laid out, from its text fragments: in CSS pixels relative to
/// the document origin, like the field's bounds. Only for horizontal fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct FieldTextGeometry {
    /// The field's lines as laid out, top to bottom, soft-wrapped lines included.
    pub(super) lines: Vec<Rect>,
    /// For each Unicode scalar value of the field's text, where it is (`None` if it has no glyph,
    /// like a hard line break).
    pub(super) characters: Vec<Option<CharacterGeometry>>,
    /// Whether the field's base direction is right to left: its lines start at their right edge.
    pub(super) rtl: bool,
}

/// Where one character of a field is laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CharacterGeometry {
    /// Its line, an index into [`FieldTextGeometry::lines`].
    pub(super) line: usize,
    /// Where it starts, from the document's left edge.
    pub(super) x: f64,
    /// Its advance.
    pub(super) width: f64,
    /// Whether it is in a right-to-left part of its line (bidi resolved).
    pub(super) rtl: bool,
}

/// One line of a text field's text, or a piece of a long line.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FieldTextRun {
    pub(super) id: NodeId,
    /// The `TextRun` node. Without the field's geometry it has no bounds, and takes its field's
    /// when it is sent.
    pub(super) node: accesskit::Node,
    /// Where this run starts in the field's text, in bytes.
    start: usize,
}

/// The id of a field's `index`th text run: the field's id with the top bit set, so it can't collide
/// with the id of a node for a DOM node.
fn text_run_id(field: NodeId, index: usize) -> NodeId {
    NodeId((1 << 63) | (field.0 << 20) | (index as u64 & 0xF_FFFF))
}

fn is_line_break(character: &str) -> bool {
    matches!(character, "\n" | "\r" | "\r\n")
}

/// Split a field's `text` into text runs: a hard line break ends its line's run (in a multiline
/// field), and a run has at most [`MAX_CHARACTERS_PER_RUN`] characters (grapheme clusters, as
/// carets move). Also returns `selection` (start and end in Unicode scalar values, as layout has
/// it) as AccessKit positions.
///
/// With the field's `geometry`, a soft-wrapped line also starts a new run, and each run gets its
/// bounds, its direction, and the position and width of each character, so assistive technology
/// can frame a character or a word, and find the character at a point. A change of direction on a
/// line (left-to-right words in right-to-left text) starts a new run on the same line, so the
/// positions in a run go one way, from the run's start edge.
pub(super) fn field_text_runs(
    field: NodeId,
    text: &str,
    multiline: bool,
    selection: Option<(usize, usize)>,
    geometry: Option<&FieldTextGeometry>,
) -> (Vec<FieldTextRun>, Option<TextSelection>) {
    // Characters, by byte range. A cluster too long for AccessKit's `u8` lengths is split into its
    // scalar values.
    let mut characters = Vec::new();
    let mut previous = 0;
    for boundary in GraphemeClusterSegmenter::new().segment_str(text) {
        if boundary <= previous {
            continue;
        }
        if boundary - previous > usize::from(u8::MAX) {
            characters.extend(text[previous..boundary].char_indices().map(|(i, c)| (previous + i, previous + i + c.len_utf8())));
        } else {
            characters.push((previous, boundary));
        }
        previous = boundary;
    }

    // Words start at each word-like segment; spaces and punctuation belong to the word before.
    let mut word_starts = Vec::new();
    let mut previous = 0;
    for (boundary, word_type) in WordSegmenter::new_auto(Default::default()).segment_str(text).iter_with_word_type() {
        if boundary > previous && word_type.is_word_like() {
            word_starts.push(previous);
        }
        previous = boundary;
    }
    let mut word_starts = word_starts.into_iter().peekable();

    let mut runs: Vec<FieldTextRun> = Vec::new();
    let mut run_start = 0;
    let mut lengths: Vec<u8> = Vec::new();
    let mut words: Vec<u8> = Vec::new();
    // With geometry: the run's line and direction, and where each of its characters starts and
    // how wide it is.
    let mut run_line: Option<usize> = None;
    let mut run_rtl: Option<bool> = None;
    let mut boxes: Vec<(f64, f64)> = Vec::new();
    let mut continues_line = false;
    let mut ended_line = false;
    let mut push_run = |runs: &mut Vec<FieldTextRun>,
                        end: usize,
                        lengths: &mut Vec<u8>,
                        words: &mut Vec<u8>,
                        line: Option<usize>,
                        rtl: Option<bool>,
                        boxes: &mut Vec<(f64, f64)>,
                        continues_line: bool| {
        let id = text_run_id(field, runs.len());
        let mut node = accesskit::Node::new(Role::TextRun);
        node.set_value(&text[run_start..end]);
        let complete = boxes.len() == lengths.len();
        node.set_character_lengths(std::mem::take(lengths));
        node.set_word_starts(std::mem::take(words));
        let boxes = std::mem::take(boxes);
        if let Some(geometry) = geometry.filter(|_| complete) &&
            let Some(line) = line.and_then(|line| line_rect(geometry, line))
        {
            // The run spans its characters on its line; an empty one sits at the line's start. Its
            // character positions are from its start edge: the right one if it is right to left.
            let rtl = rtl.unwrap_or(geometry.rtl);
            let start_edge = if rtl { line.x1 } else { line.x0 };
            let left = boxes.iter().map(|&(x, _)| x).reduce(f64::min).unwrap_or(start_edge);
            let right = boxes.iter().map(|&(x, width)| x + width).fold(left, f64::max);
            node.set_bounds(Rect::new(left, line.y0, right, line.y1));
            let positions: Vec<f32> = if rtl {
                node.set_text_direction(TextDirection::RightToLeft);
                boxes.iter().map(|&(x, width)| (right - (x + width)) as f32).collect()
            } else {
                node.set_text_direction(TextDirection::LeftToRight);
                boxes.iter().map(|&(x, _)| (x - left) as f32).collect()
            };
            node.set_character_positions(positions);
            node.set_character_widths(boxes.iter().map(|&(_, width)| width as f32).collect::<Vec<_>>());
        }
        if continues_line && let Some(previous) = runs.last_mut() {
            previous.node.set_next_on_line(id);
            node.set_previous_on_line(previous.id);
        }
        runs.push(FieldTextRun { id, node, start: run_start });
        run_start = end;
    };

    let targets = selection.map(|(start, end)| [start, end]);
    let mut positions: [Option<(usize, usize)>; 2] = [None, None];
    let mut scalar_offset = 0;
    // Where the previous character ended (its left edge if it is right to left), for one without a
    // glyph: (line, x).
    let mut previous_end: Option<(usize, f64)> = None;
    for (start, end) in characters {
        let scalars = text[start..end].chars().count();
        // A hard line break stays at the end of the line it ends, wherever layout put it.
        let breaks_line = multiline && is_line_break(&text[start..end]);
        let scalar_range = if breaks_line { 0..0 } else { scalar_offset..scalar_offset + scalars };
        let mut placed = geometry.map(|geometry| place_character(geometry, scalar_range, previous_end));
        // An empty line's hard break sits at the start of its own line (the one after the line
        // the break before ended), not where the previous character ended.
        if breaks_line &&
            ended_line &&
            let (Some(geometry), Some(line)) = (geometry, run_line)
        {
            placed = Some(line_rect(geometry, line).map(|rect| {
                let start_edge = if geometry.rtl { rect.x1 } else { rect.x0 };
                (line, start_edge, 0.0, None)
            }));
        }
        let line = placed.flatten().map(|(line, ..)| line);
        let rtl = placed.flatten().and_then(|(.., rtl)| rtl);
        if !lengths.is_empty() && line.is_some() && run_line.is_some() && line != run_line {
            // A soft-wrapped line starts here.
            push_run(&mut runs, start, &mut lengths, &mut words, run_line, run_rtl, &mut boxes, continues_line);
            continues_line = false;
        } else if !lengths.is_empty() && rtl.is_some() && run_rtl.is_some() && rtl != run_rtl ||
            lengths.len() == MAX_CHARACTERS_PER_RUN
        {
            // The direction changes, or the run is full: the line goes on in a new run.
            push_run(&mut runs, start, &mut lengths, &mut words, run_line, run_rtl, &mut boxes, continues_line);
            continues_line = true;
        }
        if lengths.is_empty() {
            run_line = line;
            run_rtl = None;
        }
        if run_rtl.is_none() {
            run_rtl = rtl;
        }
        if let Some((line, x, width, rtl)) = placed.flatten() {
            boxes.push((x, width));
            let rtl = rtl.or(run_rtl).unwrap_or(geometry.is_some_and(|geometry| geometry.rtl));
            previous_end = Some((line, if rtl { x } else { x + width }));
        }
        if let Some(targets) = targets {
            for (position, target) in positions.iter_mut().zip(targets) {
                if position.is_none() && target <= scalar_offset {
                    *position = Some((runs.len(), lengths.len()));
                }
            }
        }
        while word_starts.next_if(|&word| word < start).is_some() {}
        if word_starts.next_if_eq(&start).is_some() {
            words.push(lengths.len() as u8);
        }
        lengths.push((end - start) as u8);
        scalar_offset += scalars;
        ended_line = breaks_line;
        if ended_line {
            push_run(&mut runs, end, &mut lengths, &mut words, run_line, run_rtl, &mut boxes, continues_line);
            continues_line = false;
            // The next line, even if it is empty, in its own direction.
            run_line = run_line.map(|line| line + 1);
            run_rtl = None;
        }
    }
    // The rest of the text; an empty field, and an empty last line, get an empty run.
    if !lengths.is_empty() || runs.is_empty() || ended_line {
        let line = if runs.is_empty() && lengths.is_empty() { Some(0) } else { run_line };
        push_run(&mut runs, text.len(), &mut lengths, &mut words, line, run_rtl, &mut boxes, continues_line);
    }

    let end_of_text = || {
        let last = runs.last().expect("there is always a run");
        (runs.len() - 1, last.node.character_lengths().len())
    };
    let position = |(run, character_index): (usize, usize)| TextPosition {
        node: runs[run].id,
        character_index,
    };
    let selection = targets.map(|_| TextSelection {
        anchor: position(positions[0].unwrap_or_else(end_of_text)),
        focus: position(positions[1].unwrap_or_else(end_of_text)),
    });
    (runs, selection)
}

/// Where the character made of the scalar values `scalars` is: (line, x, width, whether it is
/// right to left). Its glyphs are on the line of its first one; a character without any (a hard
/// line break) sits where the previous one ended, with no width and no direction of its own.
fn place_character(
    geometry: &FieldTextGeometry,
    scalars: std::ops::Range<usize>,
    previous_end: Option<(usize, f64)>,
) -> Option<(usize, f64, f64, Option<bool>)> {
    let mut placed: Option<(usize, f64, f64, bool)> = None;
    for character in geometry.characters.get(scalars).into_iter().flatten().flatten() {
        placed = Some(match placed {
            None => (character.line, character.x, character.x + character.width, character.rtl),
            Some((line, left, right, rtl)) if line == character.line => {
                (line, left.min(character.x), right.max(character.x + character.width), rtl)
            },
            Some(placed) => placed,
        });
    }
    match placed {
        Some((line, left, right, rtl)) => Some((line, left, right - left, Some(rtl))),
        None => {
            let (line, x) = previous_end.or_else(|| {
                let first = geometry.lines.first()?;
                Some((0, if geometry.rtl { first.x1 } else { first.x0 }))
            })?;
            Some((line, x, 0.0, None))
        },
    }
}

/// The rectangle of line `line`. One past the last line is a line below it, where the caret goes
/// after a final hard line break when layout hasn't placed it.
fn line_rect(geometry: &FieldTextGeometry, line: usize) -> Option<Rect> {
    if let Some(rect) = geometry.lines.get(line) {
        return Some(*rect);
    }
    let last = geometry.lines.last().filter(|_| line == geometry.lines.len())?;
    let first = geometry.lines.first().unwrap_or(last);
    let start_edge = if geometry.rtl { first.x1 } else { first.x0 };
    Some(Rect::new(start_edge, last.y1, start_edge, last.y1 + last.height()))
}

/// A selection from assistive technology, in positions in a field's text runs, as UTF-16 offsets
/// into the field's `text` (in `character_index`, with the field as `node`), the way script sets a
/// field's selection.
pub(super) fn selection_in_utf16(
    field: NodeId,
    text: &str,
    runs: &[FieldTextRun],
    selection: TextSelection,
) -> Option<TextSelection> {
    let offset = |position: TextPosition| {
        let run = runs.iter().find(|run| run.id == position.node)?;
        let lengths = run.node.character_lengths();
        let index = position.character_index.min(lengths.len());
        let byte = run.start + lengths[..index].iter().map(|&length| usize::from(length)).sum::<usize>();
        let utf16 = text.get(..byte)?.encode_utf16().count();
        Some(TextPosition { node: field, character_index: utf16 })
    };
    Some(TextSelection {
        anchor: offset(selection.anchor)?,
        focus: offset(selection.focus)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(runs: &[FieldTextRun]) -> Vec<(String, usize, Vec<u8>, bool)> {
        runs.iter()
            .map(|run| {
                (
                    run.node.value().unwrap_or_default().to_owned(),
                    run.node.character_lengths().len(),
                    run.node.word_starts().to_vec(),
                    run.node.previous_on_line().is_some(),
                )
            })
            .collect()
    }

    #[test]
    fn lines_words_and_the_caret() {
        let field = NodeId(7);
        let (runs, selection) = field_text_runs(field, "Hello, wide world\nbye\n", true, Some((7, 7)), None);
        assert_eq!(
            summary(&runs),
            vec![
                ("Hello, wide world\n".to_owned(), 18, vec![0, 7, 12], false),
                ("bye\n".to_owned(), 4, vec![0], false),
                (String::new(), 0, vec![], false),
            ]
        );
        let caret = TextPosition { node: runs[0].id, character_index: 7 };
        assert_eq!(selection, Some(TextSelection { anchor: caret, focus: caret }));

        // The caret after the last line break is on the empty last line.
        let (_, selection) = field_text_runs(field, "a\n", true, Some((2, 2)), None);
        assert_eq!(selection.unwrap().focus, TextPosition { node: text_run_id(field, 1), character_index: 0 });
    }

    #[test]
    fn graphemes_long_lines_and_utf16() {
        let field = NodeId(3);
        // "é" as e + combining accent is one character; "😀" is two UTF-16 units.
        let text = "e\u{301}😀x";
        let (runs, selection) = field_text_runs(field, text, false, Some((1, 3)), None);
        assert_eq!(runs[0].node.character_lengths(), &[3, 4, 1]);
        let selection = selection.unwrap();
        // Scalar offset 1 is inside "é": the position moves to the next character.
        assert_eq!((selection.anchor.character_index, selection.focus.character_index), (1, 2));
        let utf16 = selection_in_utf16(field, text, &runs, selection).unwrap();
        assert_eq!((utf16.anchor.character_index, utf16.focus.character_index), (2, 4));

        let long = "a".repeat(600);
        let (runs, selection) = field_text_runs(field, &long, false, Some((600, 600)), None);
        assert_eq!(runs.iter().map(|run| run.node.character_lengths().len()).collect::<Vec<_>>(), vec![255, 255, 90]);
        assert_eq!(runs[1].node.previous_on_line(), Some(runs[0].id));
        assert_eq!(runs[0].node.next_on_line(), Some(runs[1].id));
        assert_eq!(selection.unwrap().focus, TextPosition { node: runs[2].id, character_index: 90 });

        let (runs, selection) = field_text_runs(field, "", false, Some((0, 0)), None);
        assert_eq!(summary(&runs), vec![(String::new(), 0, vec![], false)]);
        assert_eq!(selection.unwrap().anchor, TextPosition { node: runs[0].id, character_index: 0 });
    }

    /// Geometry for `text` laid out in a monospace font, 10 px per character and 20 px per line,
    /// from (100, 50), with `wraps[i]` the scalar offset where line i+1 starts. Hard line breaks
    /// have no glyph.
    fn monospace(text: &str, wraps: &[usize]) -> FieldTextGeometry {
        let mut lines = Vec::new();
        let mut characters = Vec::new();
        let (mut line, mut column) = (0, 0);
        let new_line = |lines: &mut Vec<Rect>, line: usize| {
            while lines.len() <= line {
                let y = 50.0 + 20.0 * lines.len() as f64;
                lines.push(Rect::new(100.0, y, 100.0, y + 20.0));
            }
        };
        new_line(&mut lines, 0);
        for (offset, character) in text.chars().enumerate() {
            if wraps.contains(&offset) {
                (line, column) = (line + 1, 0);
                new_line(&mut lines, line);
            }
            if character == '\n' {
                characters.push(None);
                (line, column) = (line + 1, 0);
                new_line(&mut lines, line);
                continue;
            }
            let x = 100.0 + 10.0 * column as f64;
            characters.push(Some(CharacterGeometry { line, x, width: 10.0, rtl: false }));
            lines[line].x1 = x + 10.0;
            column += 1;
        }
        FieldTextGeometry { lines, characters, rtl: false }
    }

    #[test]
    fn right_to_left() {
        let field = NodeId(11);
        // "אב cd" in a right-to-left field from x 100 to 150: א at the right edge, then ב and the
        // space leftwards, and "cd" left to right at the left end.
        let line = Rect::new(100.0, 50.0, 150.0, 70.0);
        let character = |x: f64, rtl: bool| Some(CharacterGeometry { line: 0, x, width: 10.0, rtl });
        let geometry = FieldTextGeometry {
            lines: vec![line],
            characters: vec![
                character(140.0, true),
                character(130.0, true),
                character(120.0, true),
                character(100.0, false),
                character(110.0, false),
            ],
            rtl: true,
        };
        let (runs, selection) = field_text_runs(field, "אב cd", false, Some((1, 1)), Some(&geometry));
        assert_eq!(runs.len(), 2);
        let (rtl, ltr) = (&runs[0].node, &runs[1].node);
        assert_eq!(rtl.value().as_deref(), Some("אב "));
        assert_eq!(rtl.text_direction(), Some(TextDirection::RightToLeft));
        assert_eq!(rtl.bounds(), Some(Rect::new(120.0, 50.0, 150.0, 70.0)));
        assert_eq!(rtl.character_positions().unwrap(), &[0.0, 10.0, 20.0]);
        assert_eq!(ltr.value().as_deref(), Some("cd"));
        assert_eq!(ltr.text_direction(), Some(TextDirection::LeftToRight));
        assert_eq!(ltr.bounds(), Some(Rect::new(100.0, 50.0, 120.0, 70.0)));
        assert_eq!(ltr.character_positions().unwrap(), &[0.0, 10.0]);
        // The two directions are one line.
        assert_eq!(rtl.next_on_line(), Some(runs[1].id));
        assert_eq!(ltr.previous_on_line(), Some(runs[0].id));
        assert_eq!(selection.unwrap().focus, TextPosition { node: runs[0].id, character_index: 1 });

        // A hard line break ends the line at its left end; the empty line after it starts at the
        // right edge.
        let geometry = FieldTextGeometry {
            lines: vec![line],
            characters: vec![character(140.0, true), character(130.0, true), None],
            rtl: true,
        };
        let (runs, _) = field_text_runs(field, "אב\n", true, None, Some(&geometry));
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].node.bounds(), Some(Rect::new(130.0, 50.0, 150.0, 70.0)));
        assert_eq!(runs[0].node.character_positions().unwrap(), &[0.0, 10.0, 20.0]);
        assert_eq!(runs[1].node.bounds(), Some(Rect::new(150.0, 70.0, 150.0, 90.0)));
        assert_eq!(runs[1].node.text_direction(), Some(TextDirection::RightToLeft));
    }

    #[test]
    fn character_positions() {
        let field = NodeId(5);
        let text = "Hi there";
        let geometry = monospace(text, &[]);
        let (runs, _) = field_text_runs(field, text, false, None, Some(&geometry));
        assert_eq!(runs.len(), 1);
        let node = &runs[0].node;
        assert_eq!(node.bounds(), Some(Rect::new(100.0, 50.0, 180.0, 70.0)));
        assert_eq!(node.text_direction(), Some(TextDirection::LeftToRight));
        assert_eq!(node.character_positions().unwrap(), &[0.0, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0]);
        assert_eq!(node.character_widths().unwrap(), &[10.0; 8]);

        // An emoji (two scalar values as one character) spans both of its glyphs.
        let text = "a👍🏽b";
        let geometry = monospace(text, &[]);
        let (runs, _) = field_text_runs(field, text, false, None, Some(&geometry));
        assert_eq!(runs[0].node.character_positions().unwrap(), &[0.0, 10.0, 30.0]);
        assert_eq!(runs[0].node.character_widths().unwrap(), &[10.0, 20.0, 10.0]);
    }

    #[test]
    fn soft_wrapped_and_hard_lines() {
        let field = NodeId(9);
        // "one two " wraps before "three"; then a hard break and an empty last line.
        let text = "one two three\n";
        let geometry = monospace(text, &[8]);
        let (runs, selection) = field_text_runs(field, text, true, Some((10, 10)), Some(&geometry));
        assert_eq!(
            summary(&runs),
            vec![
                ("one two ".to_owned(), 8, vec![0, 4], false),
                ("three\n".to_owned(), 6, vec![0], false),
                (String::new(), 0, vec![], false),
            ]
        );
        assert_eq!(runs[0].node.bounds(), Some(Rect::new(100.0, 50.0, 180.0, 70.0)));
        // The line break sits at the end of its line, with no width.
        assert_eq!(runs[1].node.bounds(), Some(Rect::new(100.0, 70.0, 150.0, 90.0)));
        assert_eq!(runs[1].node.character_positions().unwrap(), &[0.0, 10.0, 20.0, 30.0, 40.0, 50.0]);
        assert_eq!(runs[1].node.character_widths().unwrap(), &[10.0, 10.0, 10.0, 10.0, 10.0, 0.0]);
        // The empty last line is below, where layout put no glyph.
        assert_eq!(runs[2].node.bounds(), Some(Rect::new(100.0, 90.0, 100.0, 110.0)));
        // Offset 10 ("r" of "three") is on the second line.
        let caret = TextPosition { node: runs[1].id, character_index: 2 };
        assert_eq!(selection, Some(TextSelection { anchor: caret, focus: caret }));
        // Selections still map to UTF-16 offsets across soft-wrapped runs.
        let utf16 = selection_in_utf16(field, text, &runs, selection.unwrap()).unwrap();
        assert_eq!(utf16.anchor.character_index, 10);

        // An empty line between two lines is on its own line.
        let two_lines = "ab\n\ncd";
        let two_lines_geometry = monospace(two_lines, &[]);
        let (runs, selection) =
            field_text_runs(field, two_lines, true, Some((3, 3)), Some(&two_lines_geometry));
        assert_eq!(
            summary(&runs),
            vec![
                ("ab\n".to_owned(), 3, vec![0], false),
                ("\n".to_owned(), 1, vec![], false),
                ("cd".to_owned(), 2, vec![0], false),
            ]
        );
        assert_eq!(runs[1].node.bounds(), Some(Rect::new(100.0, 70.0, 100.0, 90.0)));
        assert_eq!(runs[2].node.bounds(), Some(Rect::new(100.0, 90.0, 120.0, 110.0)));
        let caret = TextPosition { node: runs[1].id, character_index: 0 };
        assert_eq!(selection, Some(TextSelection { anchor: caret, focus: caret }));

        // Without geometry the same text is one line until its hard break.
        let (runs, _) = field_text_runs(field, text, true, None, None);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].node.bounds(), None);
    }
}
