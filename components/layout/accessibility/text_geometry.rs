/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Where a text field's characters are laid out, read from its text fragments, so that its text
//! runs can carry character positions and soft-wrapped lines (see [`super::text_runs`]).

use std::sync::Arc;

use accesskit::Rect;
use app_units::Au;
use euclid::Size2D;
use script::layout_dom::ServoLayoutNode;
use servo_base::text::Utf32CodeUnits;

use super::AccessibilityContext;
use super::text_runs::{CharacterGeometry, FieldTextGeometry};
use crate::dom::NodeExt;
use crate::fragment_tree::{CumulativeContentRectCalculation, Fragment, TextFragment};
use crate::geom::PhysicalRect;

/// The geometry of a text field whose text has `character_count` Unicode scalar values, from the
/// text fragments inside its box. `None` if it has no text, isn't laid out, or isn't horizontal
/// and left-to-right (the only direction its runs describe for now).
///
/// When a field has text, its placeholder isn't rendered, so every text fragment inside the field
/// is its value's.
pub(super) fn field_text_geometry(
    dom_node: &ServoLayoutNode<'_>,
    context: &AccessibilityContext,
    character_count: usize,
) -> Option<FieldTextGeometry> {
    if character_count == 0 {
        return None;
    }
    dom_node
        .with_fragments(|fragments| {
            let field = fragments.iter().find_map(Fragment::retrieve_box_fragment)?;
            let writing_mode = field.style().writing_mode;
            if !writing_mode.is_horizontal() || !writing_mode.is_bidi_ltr() {
                return None;
            }

            // Child fragments are positioned relative to their parent's content box (a positioning
            // fragment's own rectangle); start from where the field's parent content box is.
            let calculation: CumulativeContentRectCalculation = context.layout_thread.into();
            let content = field.cumulative_content_box_rect(calculation);
            let parent_origin = content.origin - field.content_rect().origin.to_vector();
            let mut texts: Vec<(Arc<TextFragment>, PhysicalRect<Au>)> = Vec::new();
            Fragment::Box(Arc::clone(&field)).find(
                &PhysicalRect::new(parent_origin, Size2D::zero()),
                0,
                &mut |fragment, _, containing| {
                    if let Fragment::Text(text) = fragment {
                        let rect = text.base.rect().translate(containing.origin.to_vector());
                        texts.push((Arc::clone(text), rect));
                    }
                    None::<()>
                },
            );
            Some(geometry_from_text_fragments(&texts, character_count))
        })
        .flatten()
}

fn geometry_from_text_fragments(
    texts: &[(Arc<TextFragment>, PhysicalRect<Au>)],
    character_count: usize,
) -> FieldTextGeometry {
    let Some((first, _)) = texts.first() else {
        return FieldTextGeometry::default();
    };
    let run_data = &first.run_data;

    // Lines: fragments whose vertical middle falls within a line are on it (a fallback font can
    // make a fragment taller or shorter than its neighbours).
    let mut lines: Vec<Rect> = Vec::new();
    // Per character of the transformed text: (line, x, width).
    let mut transformed: Vec<Option<(usize, f64, f64)>> = Vec::new();
    for (text, rect) in texts {
        if !Arc::ptr_eq(&text.run_data, run_data) {
            continue;
        }
        let rect = fragment_rect(rect);
        let line = line_of(&mut lines, rect);
        if text.is_empty_for_text_cursor {
            continue;
        }

        for (index, x, width) in character_boxes(text, rect.x0) {
            if transformed.len() <= index {
                transformed.resize(index + 1, None);
            }
            transformed[index] = Some((line, x, width));
        }
    }

    let (lines, rank) = top_to_bottom(lines);

    // Each character of the field's text, through white space processing and `text-transform`.
    let characters = (0..character_count)
        .map(|character| {
            let start = Utf32CodeUnits(character as u32);
            let range = run_data.map_dom_range_to_transformed_range((start..start + Utf32CodeUnits(1)).into());
            if range.start >= range.end {
                return None;
            }
            let (line, x, width) = (*transformed.get(range.start.0 as usize)?)?;
            Some(CharacterGeometry { line: rank[line], x, width })
        })
        .collect();
    FieldTextGeometry { lines, characters }
}

/// The line `rect` (a text fragment's) is on, adding one if it is on none yet: fragments whose
/// vertical middle falls within a line are on it (a fallback font can make a fragment taller or
/// shorter than its neighbours).
pub(super) fn line_of(lines: &mut Vec<Rect>, rect: Rect) -> usize {
    let middle = (rect.y0 + rect.y1) / 2.0;
    match lines.iter().position(|line| line.y0 <= middle && middle < line.y1) {
        Some(line) => {
            lines[line] = lines[line].union(rect);
            line
        },
        None => {
            lines.push(rect);
            lines.len() - 1
        },
    }
}

/// `lines` sorted top to bottom, and each line's index in that order.
pub(super) fn top_to_bottom(lines: Vec<Rect>) -> (Vec<Rect>, Vec<usize>) {
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by(|&a, &b| lines[a].y0.total_cmp(&lines[b].y0));
    let mut rank = vec![0; lines.len()];
    for (new, &old) in order.iter().enumerate() {
        rank[old] = new;
    }
    (order.into_iter().map(|line| lines[line]).collect(), rank)
}

/// Where each character of a text fragment starting at `x` is, as the caret is painted (each
/// glyph's advance shared by the characters it covers): (its index in the run's transformed text,
/// x, width).
pub(super) fn character_boxes(text: &TextFragment, x: f64) -> Vec<(usize, f64, f64)> {
    let mut boxes = Vec::new();
    let mut index = text.character_range_in_dom_node.start.0 as usize;
    let mut x = x;
    for glyph_store in text.glyphs.iter() {
        for glyph in glyph_store.glyphs() {
            let mut advance = glyph.advance();
            if glyph.char_is_word_separator() {
                advance += text.justification_adjustment;
            }
            let advance = advance.to_f64_px();
            let count = (glyph.character_count().0 as usize).max(1);
            let width = advance / count as f64;
            boxes.extend((0..count).map(|offset| (index + offset, x + width * offset as f64, width)));
            index += glyph.character_count().0 as usize;
            x += advance;
        }
    }
    boxes
}

/// A text fragment's rectangle as an AccessKit one.
pub(super) fn fragment_rect(rect: &PhysicalRect<Au>) -> Rect {
    Rect::new(
        rect.min_x().to_f64_px(),
        rect.min_y().to_f64_px(),
        rect.max_x().to_f64_px(),
        rect.max_y().to_f64_px(),
    )
}
