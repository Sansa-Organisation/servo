/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A text field's text as AccessKit text runs, so that assistive technology can move through it by
//! character, word and line, and read and set the caret and the selection ("text ranges").

use accesskit::{NodeId, Role, TextPosition, TextSelection};
use icu_segmenter::{GraphemeClusterSegmenter, WordSegmenter};

/// AccessKit counts word starts in a `u8`, so a run holds at most this many characters; a longer
/// line is split into several runs linked as one line.
const MAX_CHARACTERS_PER_RUN: usize = 255;

/// One line of a text field's text, or a piece of a long line.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FieldTextRun {
    pub(super) id: NodeId,
    /// The `TextRun` node, without bounds (it takes its field's when it is sent).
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
pub(super) fn field_text_runs(
    field: NodeId,
    text: &str,
    multiline: bool,
    selection: Option<(usize, usize)>,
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
    let mut continues_line = false;
    let mut ended_line = false;
    let mut push_run = |runs: &mut Vec<FieldTextRun>, end: usize, lengths: &mut Vec<u8>, words: &mut Vec<u8>, continues_line: bool| {
        let id = text_run_id(field, runs.len());
        let mut node = accesskit::Node::new(Role::TextRun);
        node.set_value(&text[run_start..end]);
        node.set_character_lengths(std::mem::take(lengths));
        node.set_word_starts(std::mem::take(words));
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
    for (start, end) in characters {
        if lengths.len() == MAX_CHARACTERS_PER_RUN {
            push_run(&mut runs, start, &mut lengths, &mut words, continues_line);
            continues_line = true;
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
        scalar_offset += text[start..end].chars().count();
        ended_line = multiline && is_line_break(&text[start..end]);
        if ended_line {
            push_run(&mut runs, end, &mut lengths, &mut words, continues_line);
            continues_line = false;
        }
    }
    // The rest of the text; an empty field, and an empty last line, get an empty run.
    if !lengths.is_empty() || runs.is_empty() || ended_line {
        push_run(&mut runs, text.len(), &mut lengths, &mut words, continues_line);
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
        let (runs, selection) = field_text_runs(field, "Hello, wide world\nbye\n", true, Some((7, 7)));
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
        let (_, selection) = field_text_runs(field, "a\n", true, Some((2, 2)));
        assert_eq!(selection.unwrap().focus, TextPosition { node: text_run_id(field, 1), character_index: 0 });
    }

    #[test]
    fn graphemes_long_lines_and_utf16() {
        let field = NodeId(3);
        // "é" as e + combining accent is one character; "😀" is two UTF-16 units.
        let text = "e\u{301}😀x";
        let (runs, selection) = field_text_runs(field, text, false, Some((1, 3)));
        assert_eq!(runs[0].node.character_lengths(), &[3, 4, 1]);
        let selection = selection.unwrap();
        // Scalar offset 1 is inside "é": the position moves to the next character.
        assert_eq!((selection.anchor.character_index, selection.focus.character_index), (1, 2));
        let utf16 = selection_in_utf16(field, text, &runs, selection).unwrap();
        assert_eq!((utf16.anchor.character_index, utf16.focus.character_index), (2, 4));

        let long = "a".repeat(600);
        let (runs, selection) = field_text_runs(field, &long, false, Some((600, 600)));
        assert_eq!(runs.iter().map(|run| run.node.character_lengths().len()).collect::<Vec<_>>(), vec![255, 255, 90]);
        assert_eq!(runs[1].node.previous_on_line(), Some(runs[0].id));
        assert_eq!(runs[0].node.next_on_line(), Some(runs[1].id));
        assert_eq!(selection.unwrap().focus, TextPosition { node: runs[2].id, character_index: 90 });

        let (runs, selection) = field_text_runs(field, "", false, Some((0, 0)));
        assert_eq!(summary(&runs), vec![(String::new(), 0, vec![], false)]);
        assert_eq!(selection.unwrap().anchor, TextPosition { node: runs[0].id, character_index: 0 });
    }
}
