/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Kroma patch: CSS anchor positioning (<https://drafts.csswg.org/css-anchor-position-1/>).
//!
//! Anchors are laid out before the boxes positioned against them only within one layout, and the
//! fragment tree doesn't know page positions until it's done, so layout runs in rounds, like
//! container queries: after a layout, [`record`] finds every element with an `anchor-name` and
//! every absolutely positioned box that uses anchors, and works out each box's acceptable anchors
//! from the fragment tree. If what a box sees changed, the box is laid out again with the new
//! [`AnchorMap`], where `anchor()` and `anchor-size()` resolve through an [`AnchorContext`].

use std::cell::RefCell;
use std::rc::Rc;

use app_units::Au;
use rustc_hash::{FxHashMap, FxHashSet};
use style::Zero;
use servo_arc::Arc as ServoArc;
use style::Atom;
use style::computed_values::position::T as ComputedPosition;
use style::logical_geometry::{PhysicalAxis, PhysicalSide, WritingMode};
use style::properties::ComputedValues;
use style::values::DashedIdent;
use style::values::computed::length_percentage::{
    AllowAnchorPosResolutionInCalcPercentage, AnchorResolver,
};
use style::values::computed::position::AnchorSide;
use style::values::computed::{
    Inset, Length, LengthPercentage, Margin, MaxSize as StyleMaxSize, Size as StyleSize,
};
use style::values::generics::length::AnchorSizeKeyword;
use style::values::generics::position::{AnchorSideKeyword, TreeScoped};
use style::values::specified::position::PositionAnchorKeyword;

use crate::DefiniteContainingBlock;
use crate::fragment_tree::{Fragment, FragmentTree};
use crate::geom::{AuOrAuto, PhysicalPoint, PhysicalRect, PhysicalSides, PhysicalVec};
use crate::sizing::Size;

/// What each absolutely positioned box that uses anchors saw in the last layout, by
/// [`crate::fragment_tree::Tag::to_display_list_fragment_id`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AnchorMap {
    boxes: FxHashMap<u64, AnchoredBox>,
}

#[derive(Clone, Debug, PartialEq)]
struct AnchoredBox {
    /// The element's `OpaqueNode`, to lay it out again.
    node: usize,
    /// The page origin of the content box of the fragment this box's fragment is a child of: its
    /// containing block's origins are relative to it.
    parent_origin: PhysicalPoint<Au>,
    /// The border boxes (page coordinates) of the acceptable anchor for each name, with `None` for
    /// the default anchor (`position-anchor`).
    anchors: Vec<(Option<Atom>, PhysicalRect<Au>)>,
}

impl AnchorMap {
    /// The `OpaqueNode`s of the boxes that see something different in `self` than in `previous`.
    pub(crate) fn changed_since(&self, previous: &AnchorMap) -> Vec<usize> {
        self.boxes
            .iter()
            .filter(|(key, anchored)| previous.boxes.get(key) != Some(anchored))
            .map(|(_, anchored)| anchored.node)
            .collect()
    }

    /// The context to resolve the anchor functions of a box with `style` laid out in
    /// `containing_block`, or `None` if it uses none.
    pub(crate) fn context_for(
        &self,
        key: Option<u64>,
        style: &ServoArc<ComputedValues>,
        containing_block: &DefiniteContainingBlock,
        containing_block_origin: PhysicalVec<Au>,
    ) -> Option<Rc<AnchorContext>> {
        if !uses_anchors(style) {
            return None;
        }
        let anchored = key.and_then(|key| self.boxes.get(&key));
        let size = containing_block
            .size
            .to_physical_size(containing_block.style.writing_mode);
        let origin = anchored
            .map(|anchored| anchored.parent_origin)
            .unwrap_or_default() +
            containing_block_origin;
        Some(Rc::new(AnchorContext {
            style: style.clone(),
            anchors: anchored
                .map(|anchored| anchored.anchors.clone())
                .unwrap_or_default(),
            containing_block: PhysicalRect::new(origin, size),
            containing_block_writing_mode: containing_block.style.writing_mode,
        }))
    }
}

/// Resolves the anchor functions of one absolutely positioned box.
pub(crate) struct AnchorContext {
    style: ServoArc<ComputedValues>,
    anchors: Vec<(Option<Atom>, PhysicalRect<Au>)>,
    /// The box's containing block, in page coordinates.
    containing_block: PhysicalRect<Au>,
    containing_block_writing_mode: WritingMode,
}

impl AnchorContext {
    fn anchor_rect(&self, target: &TreeScoped<DashedIdent>) -> Option<PhysicalRect<Au>> {
        let name = (!target.value.0.is_empty()).then_some(&target.value.0);
        self.anchors
            .iter()
            .find(|(anchor, _)| anchor.as_ref() == name)
            .map(|(_, rect)| *rect)
    }
}

fn axis_of(side: PhysicalSide) -> PhysicalAxis {
    match side {
        PhysicalSide::Top | PhysicalSide::Bottom => PhysicalAxis::Vertical,
        PhysicalSide::Left | PhysicalSide::Right => PhysicalAxis::Horizontal,
    }
}

/// Whether the logical start of `axis` in `writing_mode` is its top or left side.
fn start_is_min(axis: PhysicalAxis, writing_mode: WritingMode) -> bool {
    let inline = writing_mode.is_vertical() == (axis == PhysicalAxis::Vertical);
    let start = if inline {
        writing_mode.inline_start_physical_side()
    } else {
        writing_mode.block_start_physical_side()
    };
    matches!(start, PhysicalSide::Top | PhysicalSide::Left)
}

impl AnchorResolver for AnchorContext {
    fn anchor(
        &self,
        target: &TreeScoped<DashedIdent>,
        side: &AnchorSide,
        prop_side: PhysicalSide,
    ) -> Option<Length> {
        let rect = self.anchor_rect(target)?;
        let axis = axis_of(prop_side);
        let prop_side_is_min = matches!(prop_side, PhysicalSide::Top | PhysicalSide::Left);
        let start = |writing_mode| if start_is_min(axis, writing_mode) { 0. } else { 1. };
        let fraction: f32 = match side {
            AnchorSide::Keyword(keyword) => match keyword {
                AnchorSideKeyword::Top | AnchorSideKeyword::Left => 0.,
                AnchorSideKeyword::Bottom | AnchorSideKeyword::Right => 1.,
                AnchorSideKeyword::Inside => if prop_side_is_min { 0. } else { 1. },
                AnchorSideKeyword::Outside => if prop_side_is_min { 1. } else { 0. },
                AnchorSideKeyword::Start => start(self.containing_block_writing_mode),
                AnchorSideKeyword::End => 1. - start(self.containing_block_writing_mode),
                AnchorSideKeyword::SelfStart => start(self.style.writing_mode),
                AnchorSideKeyword::SelfEnd => 1. - start(self.style.writing_mode),
                AnchorSideKeyword::Center => 0.5,
            },
            AnchorSide::Percentage(percentage) => {
                let from_start = percentage.0;
                if start_is_min(axis, self.containing_block_writing_mode) {
                    from_start
                } else {
                    1. - from_start
                }
            },
        };
        let (anchor_min, anchor_size, cb_min, cb_max) = match axis {
            PhysicalAxis::Horizontal => (
                rect.min_x(),
                rect.width(),
                self.containing_block.min_x(),
                self.containing_block.max_x(),
            ),
            PhysicalAxis::Vertical => (
                rect.min_y(),
                rect.height(),
                self.containing_block.min_y(),
                self.containing_block.max_y(),
            ),
        };
        let edge = anchor_min.to_f32_px() + anchor_size.to_f32_px() * fraction;
        Some(Length::new(if prop_side_is_min {
            edge - cb_min.to_f32_px()
        } else {
            cb_max.to_f32_px() - edge
        }))
    }

    fn anchor_size(
        &self,
        target: &TreeScoped<DashedIdent>,
        axis: PhysicalAxis,
        size: AnchorSizeKeyword,
    ) -> Option<Length> {
        let rect = self.anchor_rect(target)?;
        let block_axis = |writing_mode: WritingMode| {
            if writing_mode.is_vertical() {
                PhysicalAxis::Horizontal
            } else {
                PhysicalAxis::Vertical
            }
        };
        let other = |axis| match axis {
            PhysicalAxis::Horizontal => PhysicalAxis::Vertical,
            PhysicalAxis::Vertical => PhysicalAxis::Horizontal,
        };
        let axis = match size {
            AnchorSizeKeyword::None => axis,
            AnchorSizeKeyword::Width => PhysicalAxis::Horizontal,
            AnchorSizeKeyword::Height => PhysicalAxis::Vertical,
            AnchorSizeKeyword::Block => block_axis(self.containing_block_writing_mode),
            AnchorSizeKeyword::Inline => other(block_axis(self.containing_block_writing_mode)),
            AnchorSizeKeyword::SelfBlock => block_axis(self.style.writing_mode),
            AnchorSizeKeyword::SelfInline => other(block_axis(self.style.writing_mode)),
        };
        Some(Length::new(match axis {
            PhysicalAxis::Horizontal => rect.width().to_f32_px(),
            PhysicalAxis::Vertical => rect.height().to_f32_px(),
        }))
    }
}

/// Resolves every anchor function as invalid, so they use their fallbacks: for elements that
/// aren't absolutely positioned.
struct NoAnchors;

impl AnchorResolver for NoAnchors {
    fn anchor(&self, _: &TreeScoped<DashedIdent>, _: &AnchorSide, _: PhysicalSide) -> Option<Length> {
        None
    }

    fn anchor_size(
        &self,
        _: &TreeScoped<DashedIdent>,
        _: PhysicalAxis,
        _: AnchorSizeKeyword,
    ) -> Option<Length> {
        None
    }
}

thread_local! {
    /// The context of the absolutely positioned box being laid out on this thread, so its sizes and
    /// margins can resolve `anchor-size()` where they're read.
    static ACTIVE: RefCell<Option<Rc<AnchorContext>>> = const { RefCell::new(None) };
}

/// Makes `context` the active one until the guard is dropped.
pub(crate) struct ActiveAnchorContext(Option<Rc<AnchorContext>>);

impl ActiveAnchorContext {
    pub(crate) fn new(context: Option<Rc<AnchorContext>>) -> Self {
        Self(ACTIVE.with(|active| active.replace(context)))
    }
}

impl Drop for ActiveAnchorContext {
    fn drop(&mut self) {
        let previous = self.0.take();
        ACTIVE.with(|active| *active.borrow_mut() = previous);
    }
}

/// Calls `f` with the resolver for `style`'s anchor functions: the active context if it's for
/// this style, or one that makes them use their fallbacks.
fn with_resolver<R>(style: &ComputedValues, f: impl FnOnce(&dyn AnchorResolver) -> R) -> R {
    let context = ACTIVE.with(|active| {
        active
            .borrow()
            .as_ref()
            .filter(|context| std::ptr::eq(&*context.style, style))
            .cloned()
    });
    match context {
        Some(context) => f(&*context),
        None => f(&NoAnchors),
    }
}

/// The used value of an inset on `side`, with percentages against `basis`.
fn used_inset(
    resolver: &dyn AnchorResolver,
    inset: &Inset,
    side: PhysicalSide,
    basis: Au,
) -> AuOrAuto {
    let length = |length: Length| AuOrAuto::LengthPercentage(Au::from_f32_px(length.px()));
    match inset {
        Inset::LengthPercentage(value) => AuOrAuto::LengthPercentage(value.to_used_value(basis)),
        Inset::Auto => AuOrAuto::Auto,
        Inset::AnchorFunction(function) => {
            let resolved = function
                .side
                .valid_for(side)
                .then(|| resolver.anchor(&function.target_element, &function.side, side))
                .flatten();
            match (resolved, function.fallback.as_ref()) {
                (Some(resolved), _) => length(resolved),
                (None, Some(fallback)) => used_inset(resolver, fallback, side, basis),
                (None, None) => AuOrAuto::Auto,
            }
        },
        Inset::AnchorSizeFunction(function) => {
            let resolved =
                resolver.anchor_size(&function.target_element, axis_of(side), function.size);
            match (resolved, function.fallback.as_ref()) {
                (Some(resolved), _) => length(resolved),
                (None, Some(fallback)) => used_inset(resolver, fallback, side, basis),
                (None, None) => AuOrAuto::Auto,
            }
        },
        Inset::AnchorContainingCalcFunction(value) => value
            .resolve_anchors(AllowAnchorPosResolutionInCalcPercentage::Both(side), resolver)
            .map_or(AuOrAuto::Auto, |value| {
                AuOrAuto::LengthPercentage(value.to_used_value(basis))
            }),
    }
}

/// The used insets of a box with `style`, with percentages against `basis` (width for left and
/// right, height for top and bottom). A `None` basis makes percentages `auto`.
pub(crate) fn used_insets(
    style: &ComputedValues,
    width: Option<Au>,
    height: Option<Au>,
) -> PhysicalSides<AuOrAuto> {
    let position = style.get_position();
    with_resolver(style, |resolver| {
        let side = |inset: &Inset, side: PhysicalSide, basis: Option<Au>| match basis {
            Some(basis) => used_inset(resolver, inset, side, basis),
            None => match used_inset(resolver, inset, side, Au::zero()) {
                AuOrAuto::LengthPercentage(_) if has_percentage(resolver, inset, side) => {
                    AuOrAuto::Auto
                },
                used => used,
            },
        };
        PhysicalSides::new(
            side(&position.top, PhysicalSide::Top, height),
            side(&position.right, PhysicalSide::Right, width),
            side(&position.bottom, PhysicalSide::Bottom, height),
            side(&position.left, PhysicalSide::Left, width),
        )
    })
}

/// Whether the value an inset resolves to has a percentage.
fn has_percentage(resolver: &dyn AnchorResolver, inset: &Inset, side: PhysicalSide) -> bool {
    match inset {
        Inset::LengthPercentage(value) => value.has_percentage(),
        Inset::Auto => false,
        Inset::AnchorFunction(function) => {
            let resolved = function.side.valid_for(side) &&
                resolver
                    .anchor(&function.target_element, &function.side, side)
                    .is_some();
            !resolved &&
                function
                    .fallback
                    .as_ref()
                    .is_some_and(|fallback| has_percentage(resolver, fallback, side))
        },
        Inset::AnchorSizeFunction(function) => {
            let resolved = resolver
                .anchor_size(&function.target_element, axis_of(side), function.size)
                .is_some();
            !resolved &&
                function
                    .fallback
                    .as_ref()
                    .is_some_and(|fallback| has_percentage(resolver, fallback, side))
        },
        Inset::AnchorContainingCalcFunction(value) => value
            .resolve_anchors(AllowAnchorPosResolutionInCalcPercentage::Both(side), resolver)
            .is_ok_and(|value| value.has_percentage()),
    }
}

/// The used value of a margin on `side`, with percentages against `basis`.
pub(crate) fn used_margin(
    style: &ComputedValues,
    margin: &Margin,
    side: PhysicalSide,
    basis: Au,
) -> AuOrAuto {
    fn used(resolver: &dyn AnchorResolver, margin: &Margin, axis: PhysicalAxis, basis: Au) -> AuOrAuto {
        match margin {
            Margin::LengthPercentage(value) => AuOrAuto::LengthPercentage(value.to_used_value(basis)),
            Margin::Auto => AuOrAuto::Auto,
            Margin::AnchorSizeFunction(function) => {
                match (
                    resolver.anchor_size(&function.target_element, axis, function.size),
                    function.fallback.as_ref(),
                ) {
                    (Some(resolved), _) => {
                        AuOrAuto::LengthPercentage(Au::from_f32_px(resolved.px()))
                    },
                    (None, Some(fallback)) => used(resolver, fallback, axis, basis),
                    (None, None) => AuOrAuto::LengthPercentage(Au::zero()),
                }
            },
            Margin::AnchorContainingCalcFunction(value) => AuOrAuto::LengthPercentage(
                value
                    .resolve_anchors(
                        AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(axis),
                        resolver,
                    )
                    .map_or(Au::zero(), |value| value.to_used_value(basis)),
            ),
        }
    }
    with_resolver(style, |resolver| used(resolver, margin, axis_of(side), basis))
}

/// A preferred or min size of a box with `style`, in `axis`.
pub(crate) fn size(style: &ComputedValues, size: &StyleSize, axis: PhysicalAxis) -> Size<LengthPercentage> {
    fn resolve(
        resolver: &dyn AnchorResolver,
        size: &StyleSize,
        axis: PhysicalAxis,
    ) -> Size<LengthPercentage> {
        match size {
            StyleSize::AnchorSizeFunction(function) => {
                match (
                    resolver.anchor_size(&function.target_element, axis, function.size),
                    function.fallback.as_ref(),
                ) {
                    (Some(resolved), _) => Size::Numeric(LengthPercentage::new_length(resolved)),
                    (None, Some(fallback)) => resolve(resolver, fallback, axis),
                    (None, None) => Size::Initial,
                }
            },
            StyleSize::AnchorContainingCalcFunction(value) => value
                .0
                .resolve_anchors(
                    AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(axis),
                    resolver,
                )
                .map_or(Size::Initial, Size::Numeric),
            other => other.into(),
        }
    }
    if !matches!(
        size,
        StyleSize::AnchorSizeFunction(_) | StyleSize::AnchorContainingCalcFunction(_)
    ) {
        return size.into();
    }
    with_resolver(style, |resolver| resolve(resolver, size, axis))
}

/// A max size of a box with `style`, in `axis`.
pub(crate) fn max_size(
    style: &ComputedValues,
    size: &StyleMaxSize,
    axis: PhysicalAxis,
) -> Size<LengthPercentage> {
    fn resolve(
        resolver: &dyn AnchorResolver,
        size: &StyleMaxSize,
        axis: PhysicalAxis,
    ) -> Size<LengthPercentage> {
        match size {
            StyleMaxSize::AnchorSizeFunction(function) => {
                match (
                    resolver.anchor_size(&function.target_element, axis, function.size),
                    function.fallback.as_ref(),
                ) {
                    (Some(resolved), _) => Size::Numeric(LengthPercentage::new_length(resolved)),
                    (None, Some(fallback)) => resolve(resolver, fallback, axis),
                    (None, None) => Size::Initial,
                }
            },
            StyleMaxSize::AnchorContainingCalcFunction(value) => value
                .0
                .resolve_anchors(
                    AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(axis),
                    resolver,
                )
                .map_or(Size::Initial, Size::Numeric),
            other => other.into(),
        }
    }
    if !matches!(
        size,
        StyleMaxSize::AnchorSizeFunction(_) | StyleMaxSize::AnchorContainingCalcFunction(_)
    ) {
        return size.into();
    }
    with_resolver(style, |resolver| resolve(resolver, size, axis))
}

/// The value anchor functions in `size` resolve to without anchors (their fallbacks), for places
/// that aren't absolutely positioned boxes.
pub(crate) fn size_without_anchors(size: &StyleSize) -> Size<LengthPercentage> {
    match size {
        StyleSize::AnchorSizeFunction(function) => function
            .fallback
            .as_ref()
            .map_or(Size::Initial, size_without_anchors),
        StyleSize::AnchorContainingCalcFunction(value) => value
            .0
            .resolve_anchors(
                AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(PhysicalAxis::Horizontal),
                &NoAnchors,
            )
            .map_or(Size::Initial, Size::Numeric),
        _ => unreachable!("only called for anchor functions"),
    }
}

/// As [`size_without_anchors`], for a max size.
pub(crate) fn max_size_without_anchors(size: &StyleMaxSize) -> Size<LengthPercentage> {
    match size {
        StyleMaxSize::AnchorSizeFunction(function) => function
            .fallback
            .as_ref()
            .map_or(Size::Initial, max_size_without_anchors),
        StyleMaxSize::AnchorContainingCalcFunction(value) => value
            .0
            .resolve_anchors(
                AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(PhysicalAxis::Horizontal),
                &NoAnchors,
            )
            .map_or(Size::Initial, Size::Numeric),
        _ => unreachable!("only called for anchor functions"),
    }
}

/// Whether a box with `style` is absolutely positioned and uses an anchor function.
pub(crate) fn uses_anchors(style: &ComputedValues) -> bool {
    if !matches!(
        style.get_box().position,
        ComputedPosition::Absolute | ComputedPosition::Fixed
    ) {
        return false;
    }
    let position = style.get_position();
    let inset = |inset: &Inset| !matches!(inset, Inset::LengthPercentage(_) | Inset::Auto);
    let size = |size: &StyleSize| {
        matches!(
            size,
            StyleSize::AnchorSizeFunction(_) | StyleSize::AnchorContainingCalcFunction(_)
        )
    };
    let max_size = |size: &StyleMaxSize| {
        matches!(
            size,
            StyleMaxSize::AnchorSizeFunction(_) | StyleMaxSize::AnchorContainingCalcFunction(_)
        )
    };
    let margin = |margin: &Margin| {
        matches!(
            margin,
            Margin::AnchorSizeFunction(_) | Margin::AnchorContainingCalcFunction(_)
        )
    };
    let margins = style.get_margin();
    inset(&position.top) ||
        inset(&position.right) ||
        inset(&position.bottom) ||
        inset(&position.left) ||
        size(&position.width) ||
        size(&position.height) ||
        size(&position.min_width) ||
        size(&position.min_height) ||
        max_size(&position.max_width) ||
        max_size(&position.max_height) ||
        margin(&margins.margin_top) ||
        margin(&margins.margin_right) ||
        margin(&margins.margin_bottom) ||
        margin(&margins.margin_left)
}

/// One step down the fragment tree: the `index`th child of the fragment `frame` (an id unique
/// within one walk), and whether that child is absolutely positioned.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Step {
    frame: usize,
    index: usize,
    out_of_flow: bool,
}

struct FoundAnchor {
    names: Vec<Atom>,
    node: usize,
    rect: PhysicalRect<Au>,
    /// The steps from the root to the anchor's (first) fragment.
    path: Vec<Step>,
}

struct FoundBox {
    key: u64,
    node: usize,
    step: Step,
    parent_origin: PhysicalPoint<Au>,
    default_anchor: Option<Atom>,
}

#[derive(Default)]
struct Walk {
    anchors: Vec<FoundAnchor>,
    anchor_index: FxHashMap<u64, usize>,
    boxes: Vec<FoundBox>,
    path: Vec<Step>,
    frames: usize,
}

impl Walk {
    fn visit(&mut self, fragment: &Fragment, frame: usize, index: usize, parent: &PhysicalRect<Au>) {
        match fragment {
            Fragment::LayoutRoot(layout_root) => {
                self.visit(&layout_root.inner(), frame, index, parent)
            },
            Fragment::Box(fragment) | Fragment::Float(fragment) => {
                let style = fragment.style();
                let out_of_flow = matches!(
                    style.get_box().position,
                    ComputedPosition::Absolute | ComputedPosition::Fixed
                );
                self.path.push(Step {
                    frame,
                    index,
                    out_of_flow,
                });
                if let Some(tag) = fragment.base.tag {
                    let key = tag.to_display_list_fragment_id();
                    let names = &style.get_box().anchor_name.value.0;
                    if !names.is_empty() {
                        let rect = fragment
                            .border_rect()
                            .translate(parent.origin.to_vector());
                        match self.anchor_index.get(&key) {
                            Some(&found) => {
                                let anchor = &mut self.anchors[found];
                                anchor.rect = anchor.rect.union(&rect);
                            },
                            None => {
                                self.anchor_index.insert(key, self.anchors.len());
                                self.anchors.push(FoundAnchor {
                                    names: names.iter().map(|name| name.0.clone()).collect(),
                                    node: tag.node.0,
                                    rect,
                                    path: self.path.clone(),
                                });
                            },
                        }
                    }
                    if out_of_flow && uses_anchors(&style) {
                        let default_anchor = match &style.get_position().position_anchor.value {
                            PositionAnchorKeyword::Ident(name) => Some(name.0.clone()),
                            _ => None,
                        };
                        self.boxes.push(FoundBox {
                            key,
                            node: tag.node.0,
                            step: Step {
                                frame,
                                index,
                                out_of_flow,
                            },
                            parent_origin: parent.origin,
                            default_anchor,
                        });
                    }
                }
                let content = fragment
                    .content_rect()
                    .translate(parent.origin.to_vector());
                self.visit_children(&fragment.children, &content);
                self.path.pop();
            },
            Fragment::Positioning(fragment) => {
                self.path.push(Step {
                    frame,
                    index,
                    out_of_flow: false,
                });
                let rect = fragment.base.rect().translate(parent.origin.to_vector());
                self.visit_children(&fragment.children, &rect);
                self.path.pop();
            },
            _ => {},
        }
    }

    fn visit_children(&mut self, children: &[Fragment], parent: &PhysicalRect<Au>) {
        self.frames += 1;
        let frame = self.frames;
        for (index, child) in children.iter().enumerate() {
            self.visit(child, frame, index, parent);
        }
    }
}

/// Whether `anchor` is an acceptable anchor element for `positioned`
/// (<https://drafts.csswg.org/css-anchor-position-1/#acceptable-anchor-element>): it's in the
/// subtree of the positioned box's containing block (whose fragment is the positioned box's
/// fragment's parent), and laid out before the positioned box: not the box or inside it, and not
/// inside an absolutely positioned box later in that containing block. (In-flow content of a
/// containing block is laid out before the absolutely positioned boxes it contains.)
fn is_acceptable(anchor: &FoundAnchor, positioned: &FoundBox) -> bool {
    let Some(step) = anchor
        .path
        .iter()
        .find(|step| step.frame == positioned.step.frame)
    else {
        return false;
    };
    if step.index == positioned.step.index {
        return false;
    }
    !(step.out_of_flow && step.index > positioned.step.index)
}

/// Finds the anchors and anchored boxes in `tree`. `tree_order` gives the tree order of the
/// elements with the given `OpaqueNode`s, for when several acceptable anchors have one name.
pub(crate) fn record(
    tree: &FragmentTree,
    tree_order: impl FnOnce(&FxHashSet<usize>) -> FxHashMap<usize, usize>,
) -> AnchorMap {
    let mut walk = Walk::default();
    let icb = tree.initial_containing_block;
    for (index, fragment) in tree.root_fragments.iter().enumerate() {
        walk.visit(fragment, 0, index, &icb);
    }
    if walk.boxes.is_empty() {
        return AnchorMap::default();
    }

    let mut names: Vec<&Atom> = walk
        .anchors
        .iter()
        .flat_map(|anchor| anchor.names.iter())
        .collect();
    names.sort_unstable_by(|a, b| str::cmp(a, b));
    names.dedup();

    let mut order: Option<FxHashMap<usize, usize>> = None;
    let mut tree_order = Some(tree_order);
    let mut choose = |name: &Atom, positioned: &FoundBox| -> Option<PhysicalRect<Au>> {
        let mut candidates = walk
            .anchors
            .iter()
            .enumerate()
            .filter(|(_, anchor)| anchor.names.contains(name) && is_acceptable(anchor, positioned));
        let first = candidates.next()?;
        let rest: Vec<_> = candidates.collect();
        if rest.is_empty() {
            return Some(first.1.rect);
        }
        let order = order.get_or_insert_with(|| {
            let nodes = walk.anchors.iter().map(|anchor| anchor.node).collect();
            tree_order.take().map_or_else(Default::default, |tree_order| tree_order(&nodes))
        });
        std::iter::once(first)
            .chain(rest)
            .max_by_key(|(walk_index, anchor)| (order.get(&anchor.node).copied(), *walk_index))
            .map(|(_, anchor)| anchor.rect)
    };

    let mut map = AnchorMap::default();
    for positioned in &walk.boxes {
        let mut anchors: Vec<(Option<Atom>, PhysicalRect<Au>)> = names
            .iter()
            .filter_map(|name| Some((Some((*name).clone()), choose(name, positioned)?)))
            .collect();
        if let Some(rect) = positioned
            .default_anchor
            .as_ref()
            .and_then(|name| choose(name, positioned))
        {
            anchors.push((None, rect));
        }
        map.boxes.insert(
            positioned.key,
            AnchoredBox {
                node: positioned.node,
                parent_origin: positioned.parent_origin,
                anchors,
            },
        );
    }
    map
}
