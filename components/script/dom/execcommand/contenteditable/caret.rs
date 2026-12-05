/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Moving the caret, and extending the selection, with the keyboard in an editing host
//! (`contenteditable`): by character, word, line, page, to the start or end of a line, and to the
//! start or end of the editing host.
//!
//! Positions are DOM positions in the editing host's rendered text nodes, and just before each
//! `<br>` that ends an otherwise empty line (held here as offset 0 in the `<br>`). Layout says
//! where each one is painted (`Window::text_rects_query`) and which one is nearest to a point
//! (`Window::text_index_query_on_node_for_event`), so moves follow what is shown: collapsed white
//! space is skipped, the end of one text node and the start of the next on the same line are one
//! place, and lines are the lines as laid out, soft-wrapped and empty ones included.

use std::cell::Cell;
use std::cmp::Ordering;

use app_units::Au;
use embedder_traits::{EditingDirection, EditingMotion, ModifySelection};
use euclid::{Point2D, Rect};
use js::context::JSContext;
use layout_api::SegmentGranularity;
use script_bindings::codegen::GenericBindings::CharacterDataBinding::CharacterDataMethods;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use servo_base::text::{AssumeUnder4GB, Utf16CodeUnits, Utf32CodeUnits, Utf32CodeUnitsOrNodeOffset};
use style_traits::CSSPixel;
use unicode_segmentation::UnicodeSegmentation;

use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::characterdata::CharacterData;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::range::abstractrange::bp_position;
use crate::dom::text::Text;
use crate::dom::{Document, Node, NodeTraits};

/// A position: a node and an offset in it (UTF-16 code units in a text node; 0 in a `<br>`,
/// for the DOM position just before it).
type Position = (DomRoot<Node>, u32);

thread_local! {
    /// The horizontal position line moves keep to (as the caret passes shorter lines), and the
    /// position it was set at: (x in CSS pixels, the node's address, offset). A move from
    /// anywhere else starts from that place's own x.
    static GOAL_X: Cell<Option<(f32, usize, u32)>> = const { Cell::new(None) };
}

/// Move the caret, or the selection's focus when `modify` is `Yes`, in the editing host the
/// selection is in. Returns `false` when the selection isn't in an editing host, so the key does
/// what it does elsewhere (scrolling).
pub(crate) fn move_caret_in_editing_host(
    cx: &mut JSContext,
    document: &Document,
    direction: EditingDirection,
    motion: EditingMotion,
    modify: ModifySelection,
) -> bool {
    let Some(selection) = document.GetSelection(cx) else {
        return false;
    };
    let Some(focus_node) = selection.GetFocusNode(cx) else {
        return false;
    };
    let focus_offset = selection.FocusOffset(cx);
    let Some(host) = focus_node.editing_host_of() else {
        return false;
    };
    let texts = rendered_text_nodes(cx, &host);
    let forward = direction == EditingDirection::Forward;
    let extend = modify == ModifySelection::Yes;

    // Without Shift, a selection collapses to its edge in the direction of the move; a
    // character move stops there.
    let mut from: Position = (focus_node, focus_offset);
    if !extend && !selection.IsCollapsed(cx) {
        if let Some(range) = selection.active_range(cx) {
            from = if forward {
                (range.end_container(), range.end_offset())
            } else {
                (range.start_container(), range.start_offset())
            };
        }
        if matches!(motion, EditingMotion::Grapheme | EditingMotion::Character) {
            let _ = selection.Collapse(cx, Some(&from.0), from.1);
            return true;
        }
    }

    let vertical = matches!(motion, EditingMotion::Line | EditingMotion::Page);
    if !vertical {
        GOAL_X.with(|goal| goal.set(None));
    }

    let to = match normalize(cx, &texts, &from, forward) {
        None => Some((DomRoot::from_ref(&*host), 0)),
        Some(from) => match motion {
            EditingMotion::Grapheme | EditingMotion::Character => {
                Some(step_visually(cx, &texts, &from, forward))
            },
            EditingMotion::Word => word_edge(cx, &texts, &from, forward),
            EditingMotion::LineStartOrEnd => line_edge(cx, &host, &from, forward),
            EditingMotion::Line | EditingMotion::Page => {
                vertical_move(cx, document, &host, &texts, &from, forward, motion)
            },
            EditingMotion::DocumentStartOrEnd => Some(host_edge(&texts, forward)),
        },
    };
    let Some((node, offset)) = to.map(dom_position) else {
        return true;
    };
    let _ = if extend {
        selection.Extend(cx, &node, offset)
    } else {
        selection.Collapse(cx, Some(&node), offset)
    };
    true
}

/// The nodes in `host` that hold caret positions, in tree order: the rendered text nodes, and
/// the `<br>`s that end otherwise empty lines (which layout gives a caret placeholder).
fn rendered_text_nodes(cx: &mut JSContext, host: &Node) -> Vec<DomRoot<Node>> {
    host.traverse_preorder(ShadowIncluding::No)
        .filter(|node| (node.is::<Text>() && node.len() > 0) || is_line_break(node))
        .collect::<Vec<_>>()
        .into_iter()
        .filter(|node| {
            let length = Utf32CodeUnits(text_of(node).chars().count() as u32);
            !node
                .owner_window()
                .text_rects_query(cx, node, Utf32CodeUnits(0), length)
                .is_empty()
        })
        .collect()
}

fn is_line_break(node: &Node) -> bool {
    node.is::<HTMLBRElement>()
}

/// The DOM position of `position`: offset 0 in a `<br>` is just before it.
fn dom_position(position: Position) -> Position {
    let (node, offset) = &position;
    if is_line_break(node) &&
        let Some(parent) = node.GetParentNode()
    {
        let index = node.index();
        return (parent, index + offset.min(&1));
    }
    position
}

fn text_of(node: &Node) -> String {
    node.downcast::<CharacterData>()
        .map(|data| String::from(data.Data()))
        .unwrap_or_default()
}

fn to_utf32(text: &str, offset: u32) -> Utf32CodeUnits {
    Utf16CodeUnits(offset).to_utf32_code_units_in(text)
}

fn to_utf16(text: &str, offset: Utf32CodeUnits) -> u32 {
    offset.to_utf16_code_units_in(AssumeUnder4GB, text).0
}

/// UTF-16 offset of byte offset `byte` in `text`.
fn utf16_of_byte(text: &str, byte: usize) -> u32 {
    text[..byte].encode_utf16().count() as u32
}

/// Byte offset of UTF-16 offset `offset` in `text` (rounded down to a character boundary).
fn byte_of_utf16(text: &str, offset: u32) -> usize {
    let mut units = 0;
    for (byte, character) in text.char_indices() {
        if units >= offset {
            return byte;
        }
        units += character.len_utf16() as u32;
    }
    text.len()
}

/// Where the caret at `position` (in a text node) is painted.
fn caret_rect(cx: &mut JSContext, position: &Position) -> Option<Rect<Au, CSSPixel>> {
    let (node, offset) = position;
    if !node.is::<Text>() && !is_line_break(node) {
        return None;
    }
    let offset = to_utf32(&text_of(node), *offset);
    node.owner_window()
        .text_rects_query(cx, node, offset, offset)
        .into_iter()
        .next()
}

fn same_place(a: &Rect<Au, CSSPixel>, b: &Rect<Au, CSSPixel>) -> bool {
    (a.origin.x - b.origin.x).abs() < Au::from_f32_px(0.5) &&
        (a.origin.y - b.origin.y).abs() < Au::from_f32_px(0.5)
}

/// `position` as a position in one of `texts`: itself if it's in one, otherwise the nearest text
/// position after it (`forward`) or before it, falling back to the other side. `None` if the
/// editing host has no rendered text.
fn normalize(
    cx: &mut JSContext,
    texts: &[DomRoot<Node>],
    position: &Position,
    forward: bool,
) -> Option<Position> {
    let (node, offset) = position;
    if texts.iter().any(|text| text == node) {
        return Some((node.clone(), *offset));
    }
    // Just before a `<br>` that holds a caret position.
    if let Some(child) = node.children().nth(*offset as usize) &&
        texts.contains(&child)
    {
        return Some((child, 0));
    }
    let after = texts.iter().find(|text| {
        bp_position(cx.no_gc(), text, 0, node, *offset) != Ordering::Less
    });
    let before = texts.iter().rev().find(|text| {
        bp_position(cx.no_gc(), text, text.len(), node, *offset) != Ordering::Greater
    });
    let start = |text: &DomRoot<Node>| (text.clone(), 0);
    let end = |text: &DomRoot<Node>| (text.clone(), text.len());
    if forward {
        after.map(start).or_else(|| before.map(end))
    } else {
        before.map(end).or_else(|| after.map(start))
    }
}

/// The next grapheme boundary in DOM order, crossing into the next text node at the end of one.
fn step(texts: &[DomRoot<Node>], position: &Position, forward: bool) -> Option<Position> {
    let (node, offset) = position;
    let text = text_of(node);
    let byte = byte_of_utf16(&text, *offset);
    let boundary = if forward {
        text.grapheme_indices(true)
            .map(|(start, grapheme)| start + grapheme.len())
            .find(|&end| end > byte)
    } else {
        text.grapheme_indices(true)
            .map(|(start, _)| start)
            .filter(|&start| start < byte)
            .last()
    };
    if let Some(boundary) = boundary {
        return Some((node.clone(), utf16_of_byte(&text, boundary)));
    }
    let index = texts.iter().position(|text| text == node)?;
    if forward {
        texts.get(index + 1).map(|next| (next.clone(), 0))
    } else {
        index
            .checked_sub(1)
            .map(|previous| (texts[previous].clone(), texts[previous].len()))
    }
}

/// One character over as shown: step until the caret would be painted somewhere else. Stays put
/// at either end of the editing host.
fn step_visually(
    cx: &mut JSContext,
    texts: &[DomRoot<Node>],
    from: &Position,
    forward: bool,
) -> Position {
    let start = caret_rect(cx, from);
    let mut current = from.clone();
    for _ in 0..10_000 {
        let Some(next) = step(texts, &current, forward) else {
            break;
        };
        if let Some(rect) = caret_rect(cx, &next) &&
            start.as_ref().is_none_or(|start| !same_place(start, &rect))
        {
            return next;
        }
        current = next;
    }
    from.clone()
}

/// The character after (`forward`) or before `position`, across text nodes.
fn character_beside(texts: &[DomRoot<Node>], position: &Position, forward: bool) -> Option<char> {
    let (node, offset) = position;
    let text = text_of(node);
    let byte = byte_of_utf16(&text, *offset);
    let character = if forward {
        text[byte..].chars().next()
    } else {
        text[..byte].chars().next_back()
    };
    if character.is_some() {
        return character;
    }
    let neighbour = step(texts, position, forward)?;
    if neighbour.0 == *node {
        return None;
    }
    if is_line_break(&neighbour.0) {
        return Some('\n');
    }
    character_beside(texts, &neighbour, forward)
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// The end of the next word (`forward`), or the start of the previous one, as macOS moves with
/// Option-arrow: white space and punctuation in between are skipped.
fn word_edge(
    cx: &mut JSContext,
    texts: &[DomRoot<Node>],
    from: &Position,
    forward: bool,
) -> Option<Position> {
    let mut current = from.clone();
    while let Some(character) = character_beside(texts, &current, forward) {
        if is_word_character(character) {
            break;
        }
        current = step(texts, &current, forward)?;
    }
    if character_beside(texts, &current, forward).is_none() {
        return Some(current);
    }
    // A position inside the word, for layout's word segmentation: in the text node holding its
    // first character in the direction of the move.
    let mut inside = current.clone();
    while if forward {
        inside.1 >= inside.0.len()
    } else {
        inside.1 == 0
    } {
        inside = step(texts, &inside, forward)?;
    }
    if !forward {
        inside = step(texts, &inside, false)?;
    }
    let (node, offset) = &inside;
    let offset = to_utf32(&text_of(node), *offset);
    let (start, end) = node.owner_window().query_text_segment(
        cx,
        node,
        Utf32CodeUnitsOrNodeOffset(offset.0),
        SegmentGranularity::Word,
    )?;
    let edge = if forward { end } else { start };
    Some((edge.container, edge.offset))
}

/// The start or end of the line the caret is on, as laid out: the character nearest to a point
/// just outside the editing host's left or right edge (top or bottom edge in vertical text), level
/// with the caret.
fn line_edge(cx: &mut JSContext, host: &Node, from: &Position, forward: bool) -> Option<Position> {
    let caret = caret_rect(cx, from)?;
    let host_rect = host.border_boxes(cx).into_iter().next()?;
    let lines = Lines::of(&from.0);
    // The line's end is at its left edge in right-to-left text (its top in right-to-left
    // vertical text, its bottom in `sideways-lr`).
    let towards_max = forward != (is_right_to_left(&from.0) != lines.upward);
    let along = if towards_max {
        lines.along_max(&host_rect) + Au::from_f32_px(1.)
    } else {
        lines.along_min(&host_rect) - Au::from_f32_px(1.)
    };
    nearest_position(cx, host, lines.point(along, lines.across_centre(&caret)))
}

/// Kroma patch: the writing mode of the text at `node`: that of the element it is in.
pub(crate) fn writing_mode_of(node: &Node) -> style::logical_geometry::WritingMode {
    node.inclusive_ancestors(ShadowIncluding::No)
        .find_map(DomRoot::downcast::<crate::dom::Element>)
        .and_then(|element| element.style())
        .map_or(style::logical_geometry::WritingMode::empty(), |style| {
            style.writing_mode
        })
}

/// Kroma patch: the geometry of lines in some text. Horizontal lines run along x and follow each
/// other down the page; vertical lines run along y (down, or up in `sideways-lr`) and follow each
/// other leftward (`vertical-rl`, `sideways-rl`) or rightward. "Along" is the coordinate along a
/// line, "across" the one lines follow each other in.
#[derive(Clone, Copy)]
struct Lines {
    vertical: bool,
    /// Vertical lines run up the page.
    upward: bool,
    /// The next line is at a smaller coordinate across (leftward).
    next_is_before: bool,
}

impl Lines {
    fn of(node: &Node) -> Self {
        let writing_mode = writing_mode_of(node);
        let vertical = writing_mode.is_vertical();
        let upward = vertical &&
            writing_mode.is_sideways() &&
            writing_mode.is_vertical_lr() &&
            !writing_mode.intersects(style::logical_geometry::WritingMode::LINE_INVERTED) &&
            writing_mode.intersects(style::logical_geometry::WritingMode::VERTICAL_SIDEWAYS);
        Lines {
            vertical,
            upward,
            next_is_before: vertical && !writing_mode.is_vertical_lr(),
        }
    }

    fn point(&self, along: Au, across: Au) -> Point2D<Au, CSSPixel> {
        if self.vertical {
            Point2D::new(across, along)
        } else {
            Point2D::new(along, across)
        }
    }

    fn along(&self, rect: &Rect<Au, CSSPixel>) -> Au {
        if self.vertical {
            rect.origin.y
        } else {
            rect.origin.x
        }
    }

    fn along_min(&self, rect: &Rect<Au, CSSPixel>) -> Au {
        if self.vertical {
            rect.min_y()
        } else {
            rect.min_x()
        }
    }

    fn along_max(&self, rect: &Rect<Au, CSSPixel>) -> Au {
        if self.vertical {
            rect.max_y()
        } else {
            rect.max_x()
        }
    }

    /// Where a caret's rectangle is across: vertical text is centred on its line (sideways and
    /// upright text, in fonts of any size), horizontal text keeps its top edge.
    fn across(&self, rect: &Rect<Au, CSSPixel>) -> Au {
        if self.vertical {
            self.across_centre(rect)
        } else {
            rect.origin.y
        }
    }

    fn across_centre(&self, rect: &Rect<Au, CSSPixel>) -> Au {
        if self.vertical {
            rect.origin.x + rect.size.width / 2
        } else {
            rect.origin.y + rect.size.height / 2
        }
    }

    /// How thick a caret's rectangle is across the line.
    fn thickness(&self, rect: &Rect<Au, CSSPixel>) -> Au {
        if self.vertical {
            rect.size.width
        } else {
            rect.size.height
        }
    }

    /// A coordinate across, `distance` beyond `rect` towards the next line (`forward`) or the
    /// previous one.
    fn beyond(&self, rect: &Rect<Au, CSSPixel>, distance: Au, forward: bool) -> Au {
        let (min, max) = if self.vertical {
            (rect.min_x(), rect.max_x())
        } else {
            (rect.min_y(), rect.max_y())
        };
        if forward != self.next_is_before {
            max + distance
        } else {
            min - distance
        }
    }
}

/// Whether the text at `node` is right to left: the `direction` of the element it is in.
pub(crate) fn is_right_to_left(node: &Node) -> bool {
    use style::computed_values::direction::T as Direction;
    node.inclusive_ancestors(ShadowIncluding::No)
        .find_map(DomRoot::downcast::<crate::dom::Element>)
        .and_then(|element| element.style())
        .is_some_and(|style| style.get_inherited_box().direction == Direction::Rtl)
}

/// The text position nearest to `point` (client coordinates) in `host`.
fn nearest_position(cx: &mut JSContext, host: &Node, point: Point2D<Au, CSSPixel>) -> Option<Position> {
    let (node, offset) = host
        .owner_window()
        .text_index_query_on_node_for_event(cx, host, point)?;
    if is_line_break(&node) {
        return Some((node, 0));
    }
    let offset = to_utf16(&text_of(&node), offset);
    Some((node, offset))
}

/// The start (`forward` false) or end of the editing host's text.
fn host_edge(texts: &[DomRoot<Node>], forward: bool) -> Position {
    if forward {
        let last = texts.last().expect("normalize found a text node");
        (last.clone(), last.len())
    } else {
        (texts[0].clone(), 0)
    }
}

/// Kroma patch: a move by lines or pages in one text node (a text area's value), as laid out:
/// the UTF-16 offset it goes to, if the text has been laid out.
pub(crate) fn line_move_in_text_node(
    cx: &mut JSContext,
    text: &Node,
    offset: u32,
    forward: bool,
    motion: EditingMotion,
) -> Option<u32> {
    let container = text.GetParentNode()?;
    let texts = vec![DomRoot::from_ref(text)];
    let from = (DomRoot::from_ref(text), offset);
    let document = text.owner_doc();
    let (node, offset) = vertical_move(cx, &document, &container, &texts, &from, forward, motion)?;
    (&*node == text).then_some(offset)
}

/// A line, or a page, up or down (left or right in vertical text), keeping to the position along
/// the line the first of a run of such moves started from. Past the first or last line, the caret goes to the start or end of the
/// editing host.
fn vertical_move(
    cx: &mut JSContext,
    document: &Document,
    host: &Node,
    texts: &[DomRoot<Node>],
    from: &Position,
    forward: bool,
    motion: EditingMotion,
) -> Option<Position> {
    let caret = caret_rect(cx, from)?;
    // Kroma patch: in vertical text lines are columns, following each other leftward or
    // rightward, and the goal is a position down the line.
    let lines = Lines::of(&from.0);
    let address = from.0.to_opaque().0;
    let x = GOAL_X
        .with(|goal| goal.get())
        .filter(|(_, node, offset)| *node == address && *offset == from.1)
        .map(|(x, ..)| Au::from_f32_px(x))
        .unwrap_or(lines.along(&caret));
    // The caret's rectangle may be thinner than its line (line-height adds space above and
    // below), so look further and further away until a point is on another line.
    let height = lines.thickness(&caret).max(Au::from_f32_px(1.));
    let distances: Vec<Au> = match motion {
        EditingMotion::Page => {
            let window = document.window();
            let page = if lines.vertical {
                window.InnerWidth()
            } else {
                window.InnerHeight()
            };
            vec![Au::from_f32_px((page as f32 * 0.85).max(1.))]
        },
        _ => [0.05, 0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0]
            .iter()
            .map(|fraction| height.scale_by(*fraction).max(Au::from_f32_px(1.)))
            .collect(),
    };
    let on_another_line = |cx: &mut JSContext, target: &Position| {
        caret_rect(cx, target).is_some_and(|rect| {
            (lines.across(&rect) - lines.across(&caret)).abs() >= Au::from_f32_px(1.)
        })
    };
    let mut found = None;
    for distance in distances {
        let y = lines.beyond(&caret, distance, forward);
        if let Some(target) = nearest_position(cx, host, lines.point(x, y)) &&
            on_another_line(cx, &target)
        {
            found = Some(target);
            break;
        }
    }
    let target = found.unwrap_or_else(|| host_edge(texts, forward));
    GOAL_X.with(|goal| {
        goal.set(Some((x.to_f32_px(), target.0.to_opaque().0, target.1)))
    });
    Some(target)
}
