/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An editing host's (`contenteditable`) text for assistive technology, which reads and edits it
//! as a text area's: its rendered text as one string, where each character is laid out, where its
//! caret or selection is, and the DOM position of each place in it (to set a selection
//! assistive technology asks for).
//!
//! The text is what the caret moves through: each text node's rendered characters (white space
//! collapsed as laid out), and a hard line break (`"\n"`) between two pieces of text in different
//! blocks or with a `<br>` between them. An empty line (a `<br>` alone on its line, as in
//! `<div><br></div>`) is an empty line of the text.

use std::sync::Arc;

use accesskit::Rect;
use app_units::Au;
use euclid::Size2D;
use layout_api::{LayoutElement, LayoutNode};
use rustc_hash::FxHashMap;
use script::layout_dom::ServoLayoutNode;
use servo_base::text::Utf32CodeUnits;
use style::dom::{NodeInfo, OpaqueNode};
use style::values::specified::box_::DisplayOutside;
use web_atoms::local_name;

use super::AccessibilityContext;
use super::text_geometry::{
    character_boxes, fragment_rect, in_line_order, line_axis, line_of, reads_from_max_edge,
};
use super::text_runs::{CharacterGeometry, FieldTextGeometry, LineAxis};
use crate::dom::NodeExt;
use crate::flow::inline::text_run::SharedTextRunData;
use crate::fragment_tree::{CumulativeContentRectCalculation, Fragment, TextFragment};
use crate::geom::PhysicalRect;

/// A place in the DOM inside an editing host: the index of a node among the host's nodes in tree
/// order (0 is the host), and an offset in it (UTF-16 code units in a text node, children in an
/// element), as script sets a selection.
pub(super) type HostPosition = (u32, u32);

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct EditableText {
    pub(super) text: String,
    /// Where its characters are laid out (`None` if it has no text).
    pub(super) geometry: Option<FieldTextGeometry>,
    /// The selection's anchor and focus, in Unicode scalar values of `text`, when the document's
    /// selection is in the host.
    pub(super) selection: Option<(usize, usize)>,
    /// The DOM position of each place in `text`: before each Unicode scalar value, and its end.
    pub(super) positions: Vec<HostPosition>,
}

/// One piece of an editing host's text, in tree order.
struct Piece {
    /// The node's index among the host's nodes in tree order.
    node: u32,
    /// The index of the nearest block-level element (or the host) around it.
    block: u32,
    /// Whether a `<br>` comes between it and the piece before.
    after_line_break: bool,
    kind: PieceKind,
}

enum PieceKind {
    /// A text node's rendered characters: each one, its UTF-16 offset in the node, and where it is
    /// laid out.
    Text(Vec<(char, u32, Option<(usize, f64, f64, bool)>)>, u32),
    /// A `<br>` alone on its line: an empty line, at (its parent, its index).
    EmptyLine(HostPosition),
}

/// Where an editing host's text fragments are, by their text run and the index of the character in
/// the run's transformed text, and the `<br>`s that hold an otherwise empty line.
struct HostLayout {
    lines: Vec<Rect>,
    characters: FxHashMap<(*const SharedTextRunData, usize), (usize, f64, f64, bool)>,
    empty_lines: Vec<OpaqueNode>,
    /// Which way the host's lines run.
    axis: LineAxis,
    /// Whether the host's lines start at their max edge (right to left, or up the page).
    rtl: bool,
}

/// `host`'s text. `None` if it isn't laid out.
pub(super) fn editable_text(host: &ServoLayoutNode<'_>, context: &AccessibilityContext) -> Option<EditableText> {
    let layout = host_layout(host, context)?;

    // The host's nodes in tree order, with each node's index and the index past its descendants.
    let mut pieces: Vec<Piece> = Vec::new();
    let mut indices: FxHashMap<OpaqueNode, (u32, u32)> = FxHashMap::default();
    let mut next_index = 0;
    let mut pending_line_break = false;
    collect_pieces(
        host,
        None,
        0,
        &layout,
        &mut next_index,
        &mut indices,
        &mut pieces,
        &mut pending_line_break,
    );

    // The text, and each place's position: a hard line break stands where the piece before ends.
    let mut text = String::new();
    let mut characters: Vec<Option<CharacterGeometry>> = Vec::new();
    let mut positions: Vec<HostPosition> = Vec::new();
    // Where each piece starts in the text (in scalar values), for mapping the selection.
    let mut starts: Vec<usize> = Vec::new();
    let mut end_of_previous: HostPosition = (0, 0);
    for (index, piece) in pieces.iter().enumerate() {
        if index > 0 {
            let previous = &pieces[index - 1];
            let breaks = piece.after_line_break ||
                matches!(previous.kind, PieceKind::EmptyLine(_)) ||
                previous.block != piece.block;
            if breaks {
                text.push('\n');
                characters.push(None);
                positions.push(end_of_previous);
            }
        }
        starts.push(positions.len());
        match &piece.kind {
            PieceKind::Text(rendered, end) => {
                for &(character, offset, placed) in rendered {
                    text.push(character);
                    characters.push(placed.map(|(line, start, width, rtl)| CharacterGeometry { line, start, width, rtl }));
                    positions.push((piece.node, offset));
                }
                end_of_previous = (piece.node, *end);
            },
            PieceKind::EmptyLine(position) => end_of_previous = *position,
        }
    }
    positions.push(end_of_previous);

    let (lines, rank) = in_line_order(layout.lines, layout.axis);
    for character in characters.iter_mut().flatten() {
        character.line = rank[character.line];
    }
    let geometry = (!text.is_empty()).then_some(FieldTextGeometry {
        lines,
        characters,
        rtl: layout.rtl,
        axis: layout.axis,
    });

    let selection = host.accessibility_document_selection().and_then(|(anchor, focus)| {
        let place = |(node, offset): (ServoLayoutNode<'_>, u32)| {
            place_of(&node, offset, &indices, &pieces, &starts, positions.len() - 1)
        };
        Some((place(anchor)?, place(focus)?))
    });

    Some(EditableText {
        text,
        geometry,
        selection,
        positions,
    })
}

/// Walk `node` (the host's descendant with index `*next_index`, or the host), adding its pieces.
#[allow(clippy::too_many_arguments)]
fn collect_pieces(
    node: &ServoLayoutNode<'_>,
    parent: Option<(u32, u32)>,
    block: u32,
    layout: &HostLayout,
    next_index: &mut u32,
    indices: &mut FxHashMap<OpaqueNode, (u32, u32)>,
    pieces: &mut Vec<Piece>,
    pending_line_break: &mut bool,
) {
    let index = *next_index;
    *next_index += 1;

    if node.is_text_node() {
        if let Some(run_data) = node.inner_layout_data().and_then(|data| data.text_run_data()) {
            let rendered = rendered_characters(&node.text_content(), &run_data, layout);
            if let Some(&(last_character, last, _)) = rendered.last() {
                let end = last + last_character.len_utf16() as u32;
                pieces.push(Piece {
                    node: index,
                    block,
                    after_line_break: std::mem::take(pending_line_break),
                    kind: PieceKind::Text(rendered, end),
                });
            }
        }
        indices.insert(node.opaque(), (index, *next_index));
        return;
    }

    let mut block = block;
    if let Some(element) = node.as_element() {
        if element.local_name() == &local_name!("br") {
            if layout.empty_lines.contains(&node.opaque()) &&
                let Some((parent, child_index)) = parent
            {
                pieces.push(Piece {
                    node: index,
                    block,
                    after_line_break: std::mem::take(pending_line_break),
                    kind: PieceKind::EmptyLine((parent, child_index)),
                });
            } else {
                *pending_line_break = true;
            }
        }
        if index > 0 && element.style_data().is_some() {
            let data = element.element_data();
            let display = data.styles.primary().get_box().display;
            if display.outside() != DisplayOutside::Inline {
                block = index;
            }
        }
    }

    for (child_index, child) in node.flat_tree_children().enumerate() {
        collect_pieces(
            &child,
            Some((index, child_index as u32)),
            block,
            layout,
            next_index,
            indices,
            pieces,
            pending_line_break,
        );
    }
    indices.insert(node.opaque(), (index, *next_index));
}

/// A text node's rendered characters: those white space processing keeps and a line shows. Each
/// with its UTF-16 offset in the node and where it is (line, start along it, width, whether it reads
/// from its max edge), if it has a glyph.
fn rendered_characters(
    content: &str,
    run_data: &Arc<SharedTextRunData>,
    layout: &HostLayout,
) -> Vec<(char, u32, Option<(usize, f64, f64, bool)>)> {
    let pointer = Arc::as_ptr(run_data);
    let mut utf16 = 0;
    let mut rendered = Vec::new();
    for (index, character) in content.chars().enumerate() {
        let start = Utf32CodeUnits(index as u32);
        let range = run_data.map_dom_range_to_transformed_range((start..start + Utf32CodeUnits(1)).into());
        if range.start < range.end &&
            let Some(&placed) = layout.characters.get(&(pointer, range.start.0 as usize))
        {
            rendered.push((character, utf16, Some(placed)));
        }
        utf16 += character.len_utf16() as u32;
    }
    rendered
}

/// Where the DOM position (`node`, `offset`) is in the host's text (in scalar values), if it is in
/// the host.
fn place_of(
    node: &ServoLayoutNode<'_>,
    offset: u32,
    indices: &FxHashMap<OpaqueNode, (u32, u32)>,
    pieces: &[Piece],
    starts: &[usize],
    end: usize,
) -> Option<usize> {
    let &(index, past_descendants) = indices.get(&node.opaque())?;

    // In a text node with rendered characters: the first one at or after the offset.
    if let Some(piece) = pieces.iter().position(|piece| piece.node == index) &&
        let PieceKind::Text(rendered, _) = &pieces[piece].kind
    {
        let start = starts[piece];
        return Some(match rendered.iter().position(|&(_, character_offset, _)| character_offset >= offset) {
            Some(character) => start + character,
            None => start + rendered.len(),
        });
    }

    // Elsewhere: the first piece at or after the position, in tree order.
    let boundary = if node.is_text_node() {
        if offset == 0 { index } else { past_descendants }
    } else {
        match node.flat_tree_children().nth(offset as usize) {
            Some(child) => indices.get(&child.opaque())?.0,
            None => past_descendants,
        }
    };
    Some(
        pieces
            .iter()
            .position(|piece| piece.node >= boundary)
            .map_or(end, |piece| starts[piece]),
    )
}

/// The host's text fragments, from the fragments of its boxes.
fn host_layout(host: &ServoLayoutNode<'_>, context: &AccessibilityContext) -> Option<HostLayout> {
    let fragments = host.fragments_for_pseudo(None);
    let mut texts: Vec<(Arc<TextFragment>, PhysicalRect<Au>)> = Vec::new();
    let mut axis = None;
    let mut laid_out = false;
    for fragment in &fragments {
        let Some(box_fragment) = fragment.retrieve_box_fragment() else {
            continue;
        };
        laid_out = true;
        axis.get_or_insert(line_axis(box_fragment.style().writing_mode));
        // Child fragments are positioned relative to their parent's content box (a positioning
        // fragment's own rectangle); start from where the host's parent content box is.
        let calculation: CumulativeContentRectCalculation = context.layout_thread.into();
        let content = box_fragment.cumulative_content_box_rect(calculation);
        let parent_origin = content.origin - box_fragment.content_rect().origin.to_vector();
        Fragment::Box(Arc::clone(&box_fragment)).find(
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
    }
    if !laid_out {
        return None;
    }

    let (axis, rtl) = axis.unwrap_or_default();
    let mut lines: Vec<Rect> = Vec::new();
    let mut characters = FxHashMap::default();
    let mut empty_lines = Vec::new();
    for (text, rect) in &texts {
        let rect = fragment_rect(rect);
        let line = line_of(&mut lines, rect, axis);
        if text.is_empty_for_text_cursor {
            // A caret placeholder for an empty line ending in a `<br>` is tagged with the `<br>`.
            if let Some(tag) = text.base.tag.as_ref() {
                empty_lines.push(tag.node);
            }
            continue;
        }
        let pointer = Arc::as_ptr(&text.run_data);
        for (index, start, width) in character_boxes(text, rect) {
            characters.insert(
                (pointer, index),
                (line, start, width, reads_from_max_edge(text)),
            );
        }
    }
    Some(HostLayout {
        lines,
        characters,
        empty_lines,
        axis,
        rtl,
    })
}
