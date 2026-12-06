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
use style::logical_geometry::WritingMode;

use super::text_runs::{CharacterGeometry, FieldTextGeometry, LineAxis};
use crate::dom::NodeExt;
use crate::fragment_tree::{
    CumulativeContentRectCalculation, Fragment, LineDirection, TextFragment,
};
use crate::geom::PhysicalRect;

/// The geometry of a text field whose text has `character_count` Unicode scalar values, from the
/// text fragments inside its box. `None` if it has no text or isn't laid out.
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
            let (axis, rtl) = line_axis(field.style().writing_mode);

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
            Some(geometry_from_text_fragments(
                &texts,
                character_count,
                axis,
                rtl,
            ))
        })
        .flatten()
}

/// Kroma patch: which way lines run in `writing_mode`, and whether they start at their max edge
/// (the right one in right-to-left text, the bottom one when vertical lines run up the page).
pub(super) fn line_axis(writing_mode: WritingMode) -> (LineAxis, bool) {
    let axis = if writing_mode.is_horizontal() {
        LineAxis::Horizontal
    } else if writing_mode.is_vertical_lr() {
        LineAxis::VerticalLr
    } else {
        LineAxis::VerticalRl
    };
    let upward = LineDirection::of(writing_mode) == LineDirection::Upward;
    (axis, !writing_mode.is_bidi_ltr() != upward)
}

fn geometry_from_text_fragments(
    texts: &[(Arc<TextFragment>, PhysicalRect<Au>)],
    character_count: usize,
    axis: LineAxis,
    rtl: bool,
) -> FieldTextGeometry {
    let Some((first, _)) = texts.first() else {
        return FieldTextGeometry { rtl, axis, ..Default::default() };
    };
    let run_data = &first.run_data;

    // Lines: fragments whose middle across the lines falls within a line are on it (a fallback font
    // can make a fragment taller or shorter than its neighbours).
    let mut lines: Vec<Rect> = Vec::new();
    // Per character of the transformed text: (line, start along it, width, from its max edge).
    let mut transformed: Vec<Option<(usize, f64, f64, bool)>> = Vec::new();
    for (text, rect) in texts {
        if !Arc::ptr_eq(&text.run_data, run_data) {
            continue;
        }
        let rect = fragment_rect(rect);
        let line = line_of(&mut lines, rect, axis);
        if text.is_empty_for_text_cursor {
            continue;
        }

        for (index, start, width) in character_boxes(text, rect) {
            if transformed.len() <= index {
                transformed.resize(index + 1, None);
            }
            transformed[index] = Some((line, start, width, reads_from_max_edge(text)));
        }
    }

    let (lines, rank) = in_line_order(lines, axis);

    // Each character of the field's text, through white space processing and `text-transform`.
    let characters = (0..character_count)
        .map(|character| {
            let start = Utf32CodeUnits(character as u32);
            let range = run_data.map_dom_range_to_transformed_range((start..start + Utf32CodeUnits(1)).into());
            if range.start >= range.end {
                return None;
            }
            let (line, start, width, rtl) = (*transformed.get(range.start.0 as usize)?)?;
            Some(CharacterGeometry { line: rank[line], start, width, rtl })
        })
        .collect();
    FieldTextGeometry { lines, characters, rtl, axis }
}

/// Kroma patch: whether a text fragment's characters read from its max edge along its line: right
/// to left, or up the page (`sideways-lr`), but not both.
pub(super) fn reads_from_max_edge(text: &TextFragment) -> bool {
    text.is_rtl != (text.line_direction() == LineDirection::Upward)
}

/// The line `rect` (a text fragment's) is on, adding one if it is on none yet: fragments whose
/// middle across the lines falls within a line are on it (a fallback font can make a fragment
/// taller or shorter than its neighbours).
pub(super) fn line_of(lines: &mut Vec<Rect>, rect: Rect, axis: LineAxis) -> usize {
    let (start, end) = axis.across(&rect);
    let middle = (start + end) / 2.0;
    match lines.iter().position(|line| {
        let (start, end) = axis.across(line);
        start <= middle && middle < end
    }) {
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

/// `lines` sorted in the order they follow each other (top to bottom, right to left in
/// `vertical-rl`, left to right in `vertical-lr`), and each line's index in that order.
pub(super) fn in_line_order(lines: Vec<Rect>, axis: LineAxis) -> (Vec<Rect>, Vec<usize>) {
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by(|&a, &b| match axis {
        LineAxis::Horizontal => lines[a].y0.total_cmp(&lines[b].y0),
        LineAxis::VerticalLr => lines[a].x0.total_cmp(&lines[b].x0),
        LineAxis::VerticalRl => lines[b].x1.total_cmp(&lines[a].x1),
    });
    let mut rank = vec![0; lines.len()];
    for (new, &old) in order.iter().enumerate() {
        rank[old] = new;
    }
    (order.into_iter().map(|line| lines[line]).collect(), rank)
}

/// Where each character of a text fragment laid out in `rect` is, as the caret is painted (a
/// ligature's advance shared by its characters, right-to-left text included): (its index in the
/// run's transformed text, where it starts along the line, its width). Along the line is x, or y
/// in vertical text; a character starts at its min edge, whichever way it reads.
///
/// Combined text (`text-combine-upright: all`) is one cell of its vertical line: its characters
/// share the cell along the line, in order, since a line's characters only have positions along it.
pub(super) fn character_boxes(text: &TextFragment, rect: Rect) -> Vec<(usize, f64, f64)> {
    if text.combined.is_some() {
        let characters = &text.character_range_in_dom_node;
        let count = (characters.end.0 - characters.start.0).max(1) as usize;
        let width = rect.height() / count as f64;
        return (0..count)
            .map(|offset| (characters.start.0 as usize + offset, rect.y0 + width * offset as f64, width))
            .collect();
    }
    let direction = text.line_direction();
    let mut boxes = Vec::new();
    for cluster in text.glyph_clusters() {
        let start = cluster.characters.start.0 as usize;
        let count = (cluster.characters.end.0 as usize).saturating_sub(start).max(1);
        let advance = cluster.advance.to_f64_px();
        let width = advance / count as f64;
        boxes.extend((0..count).map(|offset| {
            // Glyph clusters are in painted order, from the line's painted start.
            let painted = if text.is_rtl { count - 1 - offset } else { offset };
            let distance = cluster.x.to_f64_px() + width * painted as f64;
            let from_min = match direction {
                LineDirection::Rightward => rect.x0 + distance,
                LineDirection::Downward => rect.y0 + distance,
                LineDirection::Upward => rect.y1 - distance - width,
            };
            (start + offset, from_min, width)
        }));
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
