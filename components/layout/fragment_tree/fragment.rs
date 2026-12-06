/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use app_units::Au;
use atomic_refcell::AtomicRef;
use euclid::{Point2D, Rect, Size2D};
use fonts::{FontMetrics, ShapedTextSlice};
use layout_api::BoxAreaType;
use malloc_size_of_derive::MallocSizeOf;
use servo_arc::Arc as ServoArc;
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::id::PipelineId;
use servo_base::print_tree::PrintTree;
use servo_base::text::Utf32CodeUnits;
use servo_url::ServoUrl;
use style::Zero;
use style::logical_geometry::WritingMode;
use style::properties::ComputedValues;
use style::values::generics::font::LineHeight;
use style_traits::CSSPixel;
use webrender_api::{FontInstanceKey, ImageKey};

use super::{BaseFragment, BoxFragment, HoistedSharedFragment, PositioningFragment, Tag};
use crate::SharedStyle;
use crate::cell::{ArcRefCell, RefOrAtomicRef};
use crate::flow::inline::text_run::SharedTextRunData;
use crate::fragment_tree::FragmentStatus;
use crate::geom::{LogicalSides, PhysicalPoint, PhysicalRect};
use crate::layout_impl::LayoutThread;

#[derive(Clone, MallocSizeOf)]
pub(crate) enum Fragment {
    LayoutRoot(LayoutRootFragment),
    Box(#[conditional_malloc_size_of] Arc<BoxFragment>),
    /// Floating content. A floated fragment is very similar to a normal
    /// [BoxFragment] but it isn't positioned using normal in block flow
    /// positioning rules (margin collapse, etc). Instead, they are laid
    /// out by the [crate::flow::float::SequentialLayoutState] of their
    /// float containing block formatting context.
    Float(#[conditional_malloc_size_of] Arc<BoxFragment>),
    Positioning(#[conditional_malloc_size_of] Arc<PositioningFragment>),
    /// Absolute and fixed position fragments are hoisted up so that they are children of the
    /// BoxFragment that establishes their containing blocks, so that they can be laid out properly.
    /// When this happens an `AbsoluteOrFixedPositionedPlaceholder` fragment is left at the original
    /// tree position. This allows these hoisted fragments to be painted with regard to their
    /// original tree order during stacking context tree / display list construction.
    AbsoluteOrFixedPositionedPlaceholder(ArcRefCell<HoistedSharedFragment>),
    Text(#[conditional_malloc_size_of] Arc<TextFragment>),
    Image(#[conditional_malloc_size_of] Arc<ImageFragment>),
    IFrame(#[conditional_malloc_size_of] Arc<IFrameFragment>),
}

#[derive(Clone, MallocSizeOf)]
pub(crate) struct CollapsedBlockMargins {
    pub collapsed_through: bool,
    pub start: CollapsedMargin,
    pub end: CollapsedMargin,
}

#[derive(Clone, Copy, Debug, MallocSizeOf)]
pub(crate) struct CollapsedMargin {
    max_positive: Au,
    min_negative: Au,
}

#[derive(Clone, MallocSizeOf)]
pub(crate) struct LayoutRootFragment {
    pub fragment: ArcRefCell<HoistedSharedFragment>,
}

impl LayoutRootFragment {
    pub(crate) fn inner(&self) -> AtomicRef<'_, Fragment> {
        AtomicRef::map(self.fragment.borrow(), |fragment| {
            fragment
                .fragment
                .as_ref()
                .expect("Should never create LayoutRoot without a Fragment")
        })
    }

    pub(crate) fn inner_box_fragment(&self) -> AtomicRef<'_, Arc<BoxFragment>> {
        AtomicRef::map(self.inner(), |fragment| match fragment {
            Fragment::Box(box_fragment) => box_fragment,
            _ => unreachable!("Layout root should always contain box fragment"),
        })
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct TextFragment {
    pub base: BaseFragment,
    #[conditional_malloc_size_of]
    pub run_data: Arc<SharedTextRunData>,
    #[conditional_malloc_size_of]
    pub font_metrics: Arc<FontMetrics>,
    pub font_key: FontInstanceKey,
    #[conditional_malloc_size_of]
    pub glyphs: Vec<Arc<ShapedTextSlice>>,
    /// Extra space to add for each justification opportunity.
    pub justification_adjustment: Au,
    /// The range of characters this [`TextFragment`] represents within the text of its
    /// original DOM node (modified by text transformation).
    pub character_range_in_dom_node: Range<Utf32CodeUnits>,
    /// Whether or not this [`TextFragment`] is an empty fragment added for the
    /// benefit of placing a text cursor on an otherwise empty editable line.
    pub is_empty_for_text_cursor: bool,
    /// For `text-overflow: ellipsis`: only glyphs that end within this inline advance from the
    /// start of the fragment are painted (`Some(Au(0))`: none). The ellipsis itself is a separate
    /// [`TextFragment`]. Layout, hit testing and selection still see the whole text.
    pub visible_advance: Option<Au>,
    /// Whether this fragment's text is right-to-left (an odd bidi level). Its glyphs are then in
    /// visual order, left to right, so its last character comes first.
    pub is_rtl: bool,
    /// Whether its glyphs are set upright in a vertical line (shaped top to bottom); otherwise a
    /// vertical line's text is turned sideways.
    pub upright: bool,
    /// Kroma patch: for combined text (`text-combine-upright: all`), how it is set in its cell.
    pub combined: Option<CombinedText>,
}

/// Kroma patch: combined text (`text-combine-upright: all` in a vertical line): a horizontal run
/// set in one upright 1em cell. Its [`TextFragment`] is the cell: 1em along the vertical line and
/// as thick as other text across it, centred on the central baseline. Its glyphs are painted
/// unrotated, centred in the cell and scaled horizontally to fit its 1em, and its line runs
/// rightward inside it: distances along the line are glyph advances from the composition's start,
/// before scaling.
#[derive(Clone, Copy, Debug, MallocSizeOf)]
pub(crate) struct CombinedText {
    /// The horizontal scale its glyphs are painted at: at most 1, so that their advance fits in
    /// 1em (CSS Writing Modes 3 § 9.1.3, after the font's width variants).
    pub scale: f32,
}

/// Kroma patch: which way a [`TextFragment`]'s line runs on the page, as its glyphs are painted.
/// Distances "along the line" ([`GlyphCluster::x`], [`TextFragment::caret_x`], ...) are from
/// the fragment's edge where that is: its left edge, its top edge, or its bottom edge in
/// `sideways-lr` (painted turned anticlockwise).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LineDirection {
    Rightward,
    Downward,
    Upward,
}

impl LineDirection {
    pub(crate) fn of(writing_mode: WritingMode) -> Self {
        if !writing_mode.is_vertical() {
            LineDirection::Rightward
        } else if writing_mode.is_sideways() &&
            writing_mode.is_vertical_lr() &&
            !writing_mode.intersects(WritingMode::LINE_INVERTED) &&
            writing_mode.intersects(WritingMode::VERTICAL_SIDEWAYS)
        {
            LineDirection::Upward
        } else {
            LineDirection::Downward
        }
    }

    pub(crate) fn is_vertical(self) -> bool {
        self != LineDirection::Rightward
    }
}

/// One glyph cluster of a [`TextFragment`], left to right as painted.
#[derive(Clone, Debug)]
pub(crate) struct GlyphCluster {
    /// The characters it is for, in the run's transformed text.
    pub characters: Range<Utf32CodeUnits>,
    /// Where it starts, from the fragment's left edge.
    pub x: Au,
    /// Its advance, justification included.
    pub advance: Au,
}

#[derive(MallocSizeOf)]
pub(crate) struct ImageFragment {
    pub base: BaseFragment,
    pub style: SharedStyle,
    /// The style to use for the selection overlay if this [`ImageFragment`] is
    /// selected.
    pub selected_style: SharedStyle,
    pub clip: PhysicalRect<Au>,
    pub image_key: Option<ImageKey>,
    pub showing_broken_image_icon: bool,
    pub url: Option<ServoUrl>,
    pub load_time: Option<CrossProcessInstant>,
    /// The intrinsic (natural) width of the image, if known.
    pub natural_width: Option<Au>,
    /// The intrinsic (natural) height of the image, if known.
    pub natural_height: Option<Au>,
    /// Whether or not this image is selected.
    #[conditional_malloc_size_of]
    pub selected: Arc<AtomicBool>,
}

#[derive(MallocSizeOf)]
pub(crate) struct IFrameFragment {
    pub base: BaseFragment,
    pub style: SharedStyle,
    pub pipeline_id: PipelineId,
}

impl Fragment {
    pub fn base(&self) -> Option<RefOrAtomicRef<'_, BaseFragment>> {
        Some(match self {
            Fragment::LayoutRoot(fragment) => RefOrAtomicRef::AtomicRef(AtomicRef::map(
                fragment.inner_box_fragment(),
                |box_fragment| &box_fragment.base,
            )),
            Fragment::Box(fragment) => RefOrAtomicRef::Ref(&fragment.base),
            Fragment::Text(fragment) => RefOrAtomicRef::Ref(&fragment.base),
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) => return None,
            Fragment::Positioning(fragment) => RefOrAtomicRef::Ref(&fragment.base),
            Fragment::Image(fragment) => RefOrAtomicRef::Ref(&fragment.base),
            Fragment::IFrame(fragment) => RefOrAtomicRef::Ref(&fragment.base),
            Fragment::Float(fragment) => RefOrAtomicRef::Ref(&fragment.base),
        })
    }

    pub(crate) fn set_cumulative_content_rect(&self, content_rect: &PhysicalRect<Au>) {
        match self {
            Fragment::LayoutRoot(layout_root_fragment) => layout_root_fragment
                .inner()
                .set_cumulative_content_rect(content_rect),
            Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                box_fragment.set_cumulative_content_rect(content_rect)
            },
            Fragment::Positioning(positioning_fragment) => {
                positioning_fragment.set_cumulative_content_rect(content_rect)
            },
            Fragment::AbsoluteOrFixedPositionedPlaceholder(..) |
            Fragment::Text(..) |
            Fragment::Image(..) |
            Fragment::IFrame(..) => {},
        }
    }

    pub fn tag(&self) -> Option<Tag> {
        self.base().and_then(|base| base.tag)
    }

    pub fn print(&self, tree: &mut PrintTree) {
        match self {
            Fragment::LayoutRoot(layout_root_fragment) => layout_root_fragment.inner().print(tree),
            Fragment::Box(fragment) => fragment.print(tree),
            Fragment::Float(fragment) => {
                tree.new_level("Float".to_string());
                fragment.print(tree);
                tree.end_level();
            },
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) => {
                tree.add_item("AbsoluteOrFixedPositioned".to_string());
            },
            Fragment::Positioning(fragment) => fragment.print(tree),
            Fragment::Text(fragment) => fragment.print(tree),
            Fragment::Image(fragment) => fragment.print(tree),
            Fragment::IFrame(fragment) => fragment.print(tree),
        }
    }

    pub(crate) fn scrolling_area(&self, layout_thread: &LayoutThread) -> PhysicalRect<Au> {
        self.retrieve_box_fragment().map_or_else(
            || self.scrollable_overflow_for_parent(),
            |box_fragment| {
                box_fragment.offset_by_cumulative_content_offset(
                    &box_fragment.with_style().scrollable_overflow(),
                    layout_thread.into(),
                )
            },
        )
    }

    /// Clear the scrollable overflow on this [`Fragment`]. This is called during damage
    /// propagation when a fragment is preserved, itself or one of its descendants has
    /// scrollable overflow damage.
    pub(crate) fn clear_scrollable_overflow(&self) {
        match self {
            Fragment::LayoutRoot(fragment) => {
                fragment.inner_box_fragment().clear_scrollable_overflow()
            },
            Fragment::Box(fragment) | Fragment::Float(fragment) => {
                fragment.clear_scrollable_overflow()
            },
            Fragment::Positioning(fragment) => fragment.clear_scrollable_overflow(),
            _ => {},
        }
    }

    pub(crate) fn scrollable_overflow_for_parent(&self) -> PhysicalRect<Au> {
        match self {
            Fragment::LayoutRoot(layout_root) => {
                layout_root.inner().scrollable_overflow_for_parent()
            },
            Fragment::Box(fragment) | Fragment::Float(fragment) => {
                fragment.with_style().scrollable_overflow_for_parent()
            },
            Fragment::Positioning(fragment) => fragment.scrollable_overflow_for_parent(),
            Fragment::Text(fragment) => fragment.scrollable_overflow_for_parent(),
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) |
            Fragment::Image(..) |
            Fragment::IFrame(..) => self.base().map(|base| base.rect()).unwrap_or_default(),
        }
    }

    /// From <https://drafts.csswg.org/css-overflow-3/#scrollable>:
    /// > This padding represents, within the scrollable overflow rectangle, the box’s own padding
    /// > so that when its content is scrolled to its end, there is padding between the edge of its
    /// > in-flow (or floated) content and the border edge of the box. It typically ends up being
    /// > exactly the same size as the box’s own padding, except in a few cases—​such as when an
    /// > out-of-flow positioned element, or the visible overflow of a descendent, has already
    /// > increased the size of the scrollable overflow rectangle outside the conceptual “content
    /// > edge” of the scroll container’s content.
    pub(crate) fn scrollable_overflow_padding_contribution_for_parent(
        &self,
    ) -> Option<PhysicalRect<Au>> {
        match self {
            // TODO: This should consider the box in pre-relative-adjusted position state.
            Fragment::Box(fragment) | Fragment::Float(fragment)
                if !fragment
                    .style()
                    .get_box()
                    .position
                    .is_absolutely_positioned() =>
            {
                Some(fragment.margin_rect())
            },
            // Layout roots and absolutely positioned elements do not affect scrollable overflow
            // for parents.
            Fragment::Box(..) | Fragment::Float(..) | Fragment::LayoutRoot(..) => None,
            // TODO: This rectangle does not include extra size from overflowing inline items. As
            // this measurement is concerned with the actual fragments, it's quite likely that this
            // rectangle should include that.
            Fragment::Positioning(fragment) => Some(fragment.base.rect()),
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) => None,
            Fragment::Text(..) | Fragment::Image(..) | Fragment::IFrame(..) => {
                Some(self.base()?.rect())
            },
        }
    }

    pub(crate) fn cumulative_box_area_rect(
        &self,
        area: BoxAreaType,
        cumulative_content_rect_calculation: CumulativeContentRectCalculation<'_>,
    ) -> Option<PhysicalRect<Au>> {
        match self {
            Fragment::LayoutRoot(layout_root_fragment) => layout_root_fragment
                .inner()
                .cumulative_box_area_rect(area, cumulative_content_rect_calculation),
            Fragment::Box(fragment) | Fragment::Float(fragment) => Some(match area {
                BoxAreaType::Content => {
                    fragment.cumulative_content_box_rect(cumulative_content_rect_calculation)
                },
                BoxAreaType::Padding => {
                    fragment.cumulative_padding_box_rect(cumulative_content_rect_calculation)
                },
                BoxAreaType::Border => {
                    fragment.cumulative_border_box_rect(cumulative_content_rect_calculation)
                },
            }),
            Fragment::Positioning(fragment) => Some(fragment.offset_by_containing_block(
                &fragment.base.rect(),
                cumulative_content_rect_calculation,
            )),
            Fragment::Text(_) |
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) |
            Fragment::Image(_) |
            Fragment::IFrame(_) => None,
        }
    }

    pub(crate) fn client_rect(&self) -> Rect<i32, CSSPixel> {
        let Some(fragment) = self.retrieve_box_fragment() else {
            return Rect::zero();
        };
        let fragment = fragment.with_style();

        // https://drafts.csswg.org/cssom-view/#dom-element-clienttop
        // " If the element has no associated CSS layout box or if the
        //   CSS layout box is inline, return zero." For this check we
        // also explicitly ignore the list item portion of the display
        // style.
        if fragment.is_inline_box() {
            return Rect::zero();
        }

        let rect = if fragment.is_table_wrapper() {
            // For tables the border actually belongs to the table grid box,
            // so we need to include it in the dimension of the table wrapper box.
            let mut rect = fragment.border_rect();
            rect.origin = PhysicalPoint::zero();
            rect
        } else {
            let mut rect = fragment.padding_rect();
            rect.origin = PhysicalPoint::new(fragment.border.left, fragment.border.top);
            rect
        };

        let rect = Rect::new(
            Point2D::new(rect.origin.x.to_f32_px(), rect.origin.y.to_f32_px()),
            Size2D::new(rect.size.width.to_f32_px(), rect.size.height.to_f32_px()),
        );
        rect.round().to_i32()
    }

    pub(crate) fn children(&self) -> Option<RefOrAtomicRef<'_, Vec<Fragment>>> {
        match self {
            Fragment::LayoutRoot(fragment) => Some(RefOrAtomicRef::AtomicRef(AtomicRef::map(
                fragment.inner_box_fragment(),
                |fragment| &fragment.children,
            ))),
            Fragment::Box(fragment) | Fragment::Float(fragment) => {
                Some(RefOrAtomicRef::Ref(&fragment.children))
            },
            Fragment::Positioning(fragment) => Some(RefOrAtomicRef::Ref(&fragment.children)),
            _ => None,
        }
    }

    pub(crate) fn find<T>(
        &self,
        parent_content_rect: &PhysicalRect<Au>,
        level: usize,
        process_func: &mut impl FnMut(&Fragment, usize, &PhysicalRect<Au>) -> Option<T>,
    ) -> Option<T> {
        if let Some(result) = process_func(self, level, parent_content_rect) {
            return Some(result);
        }

        match self {
            Fragment::LayoutRoot(layout_root_fragment) => {
                layout_root_fragment
                    .inner()
                    .find(parent_content_rect, level, process_func)
            },
            Fragment::Box(fragment) | Fragment::Float(fragment) => {
                let content_rect_for_descendants = fragment
                    .content_rect()
                    .translate(parent_content_rect.origin.to_vector());
                fragment.children.iter().find_map(|child| {
                    child.find(&content_rect_for_descendants, level + 1, process_func)
                })
            },
            Fragment::Positioning(fragment) => {
                let content_rect_for_descendants = fragment
                    .base
                    .rect()
                    .translate(parent_content_rect.origin.to_vector());
                fragment.children.iter().find_map(|child| {
                    child.find(&content_rect_for_descendants, level + 1, process_func)
                })
            },
            _ => None,
        }
    }

    pub(crate) fn repair_style(&self, new_style: &ServoArc<ComputedValues>) {
        if let Some(base) = self.base() {
            base.set_status(FragmentStatus::StyleChanged);
        }

        let inner_box_fragment;
        let shared_style = match self {
            Fragment::LayoutRoot(fragment) => {
                inner_box_fragment = fragment.inner_box_fragment();
                &inner_box_fragment.style
            },
            Fragment::Box(fragment) => &fragment.style,
            Fragment::Text(fragment) => &fragment.run_data.inline_styles.style,
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) => return,
            Fragment::Positioning(fragment) => &fragment.style,
            Fragment::Image(fragment) => &fragment.style,
            Fragment::IFrame(fragment) => &fragment.style,
            Fragment::Float(fragment) => &fragment.style,
        };
        *shared_style.borrow_mut() = new_style.clone();
    }

    pub(crate) fn retrieve_box_fragment(&self) -> Option<RefOrAtomicRef<'_, Arc<BoxFragment>>> {
        match self {
            Fragment::LayoutRoot(layout_root_fragment) => Some(RefOrAtomicRef::AtomicRef(
                layout_root_fragment.inner_box_fragment(),
            )),
            Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                Some(RefOrAtomicRef::Ref(box_fragment))
            },
            _ => None,
        }
    }

    pub(crate) fn is_box_fragment(&self, box_fragment: &BoxFragment) -> bool {
        self.retrieve_box_fragment()
            .is_some_and(|this_box_fragment| std::ptr::eq(&**this_box_fragment, box_fragment))
    }
}

impl TextFragment {
    pub(crate) fn style<'a>(&'a self) -> AtomicRef<'a, ServoArc<ComputedValues>> {
        self.run_data.inline_styles.style.borrow()
    }

    pub(crate) fn selected_style<'a>(&'a self) -> AtomicRef<'a, ServoArc<ComputedValues>> {
        self.run_data.inline_styles.selected.borrow()
    }

    pub fn print(&self, tree: &mut PrintTree) {
        tree.add_item(format!(
            "Text num_glyphs={} box={:?}",
            self.glyphs
                .iter()
                .map(|shaped_text_slice| shaped_text_slice.glyph_count())
                .sum::<usize>(),
            self.base.rect()
        ));
    }

    /// This fragment's glyph clusters, left to right as painted, each with the characters it is
    /// for (several when a glyph is a ligature). In right-to-left text the characters count down.
    pub(crate) fn glyph_clusters(&self) -> Vec<GlyphCluster> {
        let mut clusters: Vec<GlyphCluster> = Vec::new();
        let mut slice_start = self.character_range_in_dom_node.start;
        let mut x = Au::zero();
        for slice in &self.glyphs {
            let slice_end = slice_start + slice.character_count();
            let mut index = if self.is_rtl { slice_end } else { slice_start };
            for glyph in slice.glyphs() {
                let mut advance = glyph.advance();
                if glyph.char_is_word_separator() {
                    advance += self.justification_adjustment;
                }
                let count = glyph.character_count();
                // A glyph for no character of its own is another glyph of the character before.
                if count == Utf32CodeUnits(0) &&
                    let Some(previous) = clusters.last_mut()
                {
                    previous.advance += advance;
                    x += advance;
                    continue;
                }
                let characters = if self.is_rtl {
                    let end = index;
                    index = Utf32CodeUnits(index.0.saturating_sub(count.0)).max(slice_start);
                    index..end
                } else {
                    let start = index;
                    index += count;
                    start..index
                };
                clusters.push(GlyphCluster { characters, x, advance });
                x += advance;
            }
            slice_start = slice_end;
        }
        clusters
    }

    /// Where a caret before the character `character` (in the run's transformed text) is, from
    /// the fragment's left edge: the start of the character (its right edge in right-to-left
    /// text), or the fragment's end edge after its last character.
    pub(crate) fn caret_x(&self, character: Utf32CodeUnits) -> Au {
        let clusters = self.glyph_clusters();
        for cluster in &clusters {
            if cluster.characters.start <= character && character < cluster.characters.end {
                // Inside a ligature: share its advance between its characters.
                let count = (cluster.characters.end.0 - cluster.characters.start.0).max(1);
                let into = cluster
                    .advance
                    .scale_by((character.0 - cluster.characters.start.0) as f32 / count as f32);
                return if self.is_rtl {
                    cluster.x + cluster.advance - into
                } else {
                    cluster.x + into
                };
            }
        }
        if self.is_rtl {
            Au::zero()
        } else {
            clusters.last().map_or(Au::zero(), |last| last.x + last.advance)
        }
    }

    /// The left and right edges, from the fragment's left edge, of the characters in `range` (in
    /// the run's transformed text) that are in this fragment, if any are.
    pub(crate) fn characters_x(&self, range: Range<Utf32CodeUnits>) -> Option<(Au, Au)> {
        let mut edges: Option<(Au, Au)> = None;
        for cluster in self.glyph_clusters() {
            let start = cluster.characters.start.max(range.start);
            let end = cluster.characters.end.min(range.end);
            if start >= end {
                continue;
            }
            // Part of a ligature: its share of the advance.
            let count = (cluster.characters.end.0 - cluster.characters.start.0).max(1) as f32;
            let share = |offset: Utf32CodeUnits| {
                cluster.advance.scale_by((offset.0 - cluster.characters.start.0) as f32 / count)
            };
            let (left, right) = if self.is_rtl {
                (cluster.x + cluster.advance - share(end), cluster.x + cluster.advance - share(start))
            } else {
                (cluster.x + share(start), cluster.x + share(end))
            };
            edges = Some(match edges {
                Some((l, r)) => (l.min(left), r.max(right)),
                None => (left, right),
            });
        }
        edges
    }

    /// Kroma patch: which way this fragment's line runs on the page: rightward inside the cell of
    /// combined text.
    pub(crate) fn line_direction(&self) -> LineDirection {
        if self.combined.is_some() {
            return LineDirection::Rightward;
        }
        LineDirection::of(self.style().writing_mode)
    }

    /// Kroma patch: for combined text in a fragment `width` wide (its cell's extent across the
    /// vertical line), where its glyphs start from the fragment's left edge and their horizontal
    /// scale: the composition is centred in the cell.
    pub(crate) fn combined_placement(&self, width: Au) -> Option<(Au, f32)> {
        let combined = self.combined?;
        let advance: Au = self.glyphs.iter().map(|slice| slice.total_advance()).sum();
        Some(((width - advance.scale_by(combined.scale)) / 2, combined.scale))
    }

    /// Kroma patch: a caret at either end of combined text is a caret of the vertical line, across
    /// it at the cell's top or bottom edge (as the text before or after it places it), not one
    /// inside the cell: the rect of that edge of `rect` (this fragment's rectangle, wherever it is
    /// placed), with no height.
    pub(crate) fn combined_text_edge(
        &self,
        rect: PhysicalRect<Au>,
        character: Utf32CodeUnits,
    ) -> Option<PhysicalRect<Au>> {
        self.combined?;
        let y = if character <= self.character_range_in_dom_node.start {
            rect.min_y()
        } else if character >= self.character_range_in_dom_node.end {
            rect.max_y()
        } else {
            return None;
        };
        Some(Rect::new(
            Point2D::new(rect.min_x(), y),
            Size2D::new(rect.width(), Au::zero()),
        ))
    }

    /// Kroma patch: the part of `rect` (this fragment's rectangle, wherever it is placed) from
    /// `start` to `end` along its line (see [`LineDirection`]), across its whole block extent.
    pub(crate) fn line_span_rect(
        &self,
        rect: PhysicalRect<Au>,
        start: Au,
        end: Au,
    ) -> PhysicalRect<Au> {
        let (start, end) = (start.min(end), start.max(end));
        if let Some((offset, scale)) = self.combined_placement(rect.width()) {
            let (start, end) = (offset + start.scale_by(scale), offset + end.scale_by(scale));
            return Rect::new(
                Point2D::new(rect.min_x() + start, rect.min_y()),
                Size2D::new(end - start, rect.height()),
            );
        }
        match self.line_direction() {
            LineDirection::Rightward => Rect::new(
                Point2D::new(rect.min_x() + start, rect.min_y()),
                Size2D::new(end - start, rect.height()),
            ),
            LineDirection::Downward => Rect::new(
                Point2D::new(rect.min_x(), rect.min_y() + start),
                Size2D::new(rect.width(), end - start),
            ),
            LineDirection::Upward => Rect::new(
                Point2D::new(rect.min_x(), rect.max_y() - end),
                Size2D::new(rect.width(), end - start),
            ),
        }
    }

    /// Kroma patch: a point given from this fragment's top left corner, as (how far along its
    /// line, how far past its block-start edge), and the fragment's block extent. The block-start
    /// edge is the top in horizontal text, the right edge in `vertical-rl` and `sideways-rl`.
    ///
    /// For combined text, how far along its line is measured inside the cell (x from where its
    /// glyphs start, unscaled), and across is across the vertical line, as for other vertical text.
    fn line_coordinates(&self, point_in_fragment: Point2D<Au, CSSPixel>) -> (Au, Au, Au) {
        let size = self.base.rect().size;
        let writing_mode = self.style().writing_mode;
        let across = |extent: Au, offset: Au| {
            if writing_mode.is_vertical() && !writing_mode.is_vertical_lr() {
                extent - offset
            } else {
                offset
            }
        };
        if let Some((offset, scale)) = self.combined_placement(size.width) {
            let along = (point_in_fragment.x - offset).scale_by(1.0 / scale);
            return (along, across(size.width, point_in_fragment.x), size.width);
        }
        match self.line_direction() {
            LineDirection::Rightward => (point_in_fragment.x, point_in_fragment.y, size.height),
            LineDirection::Downward => (
                point_in_fragment.y,
                across(size.width, point_in_fragment.x),
                size.width,
            ),
            LineDirection::Upward => (
                size.height - point_in_fragment.y,
                across(size.width, point_in_fragment.x),
                size.width,
            ),
        }
    }

    /// Kroma patch: the space `line-height` adds on each side of this fragment across its line
    /// (half the leading), so that its line box runs from `-half_leading` to `extent +
    /// half_leading` across it.
    fn half_leading(&self, extent: Au) -> Au {
        let style = self.style();
        let font = style.get_font();
        let line_height: Au = match font.line_height {
            LineHeight::Normal => self.font_metrics.line_gap,
            LineHeight::Number(number) => (font.font_size.computed_size() * number.0).into(),
            LineHeight::Length(length) => length.0.into(),
        };
        ((line_height - extent) / 2).max(Au::zero())
    }

    /// Whether or not the given point, from this fragment's top left corner, is within the
    /// block extent of its line box (between its top and bottom in horizontal text).
    pub(crate) fn point_is_within_vertical_boundaries(
        &self,
        point_in_fragment: Point2D<Au, CSSPixel>,
    ) -> bool {
        let (_, across, extent) = self.line_coordinates(point_in_fragment);
        let half_leading = self.half_leading(extent);
        -half_leading <= across && across <= extent + half_leading
    }

    /// Find the distance between for point relative to a [`TextFragment`] for the
    /// purposes of finding a glyph offset. This is used to identify the most relevant
    /// fragment for glyph offset queries during click handling.
    pub(crate) fn distance_to_point_for_glyph_offset(
        &self,
        point_in_fragment: Point2D<Au, CSSPixel>,
    ) -> Au {
        // point_in_fragment is alerady in a coordinate space where the fragment origin is (0, 0)
        let rect = Rect::new(Point2D::origin(), self.base.rect().size);

        // This is the distance between the closest point on the edge of the rectangle and
        // the point. From <https://stackoverflow.com/a/18157551>.
        let dx = (rect.min_x() - point_in_fragment.x)
            .max(Au::zero())
            .max(point_in_fragment.x - rect.max_x());
        let dy = (rect.min_y() - point_in_fragment.y)
            .max(Au::zero())
            .max(point_in_fragment.y - rect.max_y());
        Au::from_f64_px(dx.to_f64_px().hypot(dy.to_f64_px()))
    }

    /// Given a point relative to this [`TextFragment`], find the most appropriate
    /// character offset.
    ///
    /// Note that the given point may be outside the [`TextFragment`]'s content rect:
    ///
    ///  - If the point is vertically above the [`TextFragment`] the first offset will be returned.
    ///  - If the point is vertically below the [`TextFragment`], `None` will be returned.
    pub(crate) fn character_offset(
        &self,
        point_in_fragment: Point2D<Au, CSSPixel>,
    ) -> Option<Utf32CodeUnits> {
        self.unmapped_character_offset(point_in_fragment)
            .map(|character_offset| {
                self.run_data
                    .map_transformed_offset_to_dom_offset(character_offset)
            })
    }

    /// Like [`Self::character_offset`], but returning the character offset in layout text (after
    /// applying white space collapse and the `text-transform` property), instead of the original DOM
    /// text.
    fn unmapped_character_offset(
        &self,
        point_in_fragment: Point2D<Au, CSSPixel>,
    ) -> Option<Utf32CodeUnits> {
        // Kroma patch: along the line and across it, which in vertical text are y and x.
        let (along, across, extent) = self.line_coordinates(point_in_fragment);

        // If the click was far enough above the top of the fragment's line box (before its
        // block-start edge), then pick the first index.
        let max_vertical_offset = extent.scale_by(0.25) + self.half_leading(extent);
        if across < -max_vertical_offset {
            return Some(self.character_range_in_dom_node.start);
        }

        // If the click was below the fragment, return `None`, which will cause the
        // caller to move the cursor to the end.
        //
        // TODO: It would be nice to just return the last offset here, but <textarea>
        // does not currently make a fragment for all selection indices.
        if across > extent + max_vertical_offset {
            return None;
        }

        // The half of a cluster the point is in: its left half is before its characters in
        // left-to-right text and after them in right-to-left text.
        for cluster in self.glyph_clusters() {
            if cluster.x + cluster.advance.scale_by(0.5) >= along {
                return Some(if self.is_rtl {
                    cluster.characters.end
                } else {
                    cluster.characters.start
                });
            }
        }

        Some(if self.is_rtl {
            self.character_range_in_dom_node.start
        } else {
            self.glyph_clusters()
                .last()
                .map_or(self.character_range_in_dom_node.start, |last| last.characters.end)
        })
    }

    fn scrollable_overflow_for_parent(&self) -> PhysicalRect<Au> {
        let mut rect = self.base.rect();
        let mut hanging_advance = Au::zero();
        for slice in self.glyphs.iter().rev() {
            hanging_advance += slice.hangable_advance();
            if slice.has_non_hangable_non_removable_content() {
                break;
            }
        }

        // Kroma patch: the hanging advance is at the line's end: where its glyphs end as painted,
        // or start in right-to-left text. That is the left, top or bottom (`sideways-lr`) edge,
        // not the right one, in right-to-left text and in `sideways-lr` unless both.
        let direction = self.line_direction();
        let at_min_edge = self.is_rtl != (direction == LineDirection::Upward);
        if direction.is_vertical() {
            if at_min_edge {
                rect.origin.y += hanging_advance;
            }
            rect.size.height -= hanging_advance;
        } else {
            if at_min_edge {
                rect.origin.x += hanging_advance;
            }
            rect.size.width -= hanging_advance;
        }

        rect
    }
}

impl ImageFragment {
    pub fn print(&self, tree: &mut PrintTree) {
        tree.add_item(format!(
            "Image\
                \nrect={:?}",
            self.base.rect()
        ));
    }
}

impl IFrameFragment {
    pub fn print(&self, tree: &mut PrintTree) {
        tree.add_item(format!(
            "IFrame\
                \npipeline={:?} rect={:?}",
            self.pipeline_id,
            self.base.rect()
        ));
    }
}

impl CollapsedBlockMargins {
    pub fn from_margin(margin: &LogicalSides<Au>) -> Self {
        Self {
            collapsed_through: false,
            start: CollapsedMargin::new(margin.block_start),
            end: CollapsedMargin::new(margin.block_end),
        }
    }

    pub fn zero() -> Self {
        Self {
            collapsed_through: false,
            start: CollapsedMargin::zero(),
            end: CollapsedMargin::zero(),
        }
    }
}

impl CollapsedMargin {
    pub fn zero() -> Self {
        Self {
            max_positive: Au::zero(),
            min_negative: Au::zero(),
        }
    }

    pub fn new(margin: Au) -> Self {
        Self {
            max_positive: margin.max(Au::zero()),
            min_negative: margin.min(Au::zero()),
        }
    }

    pub fn adjoin(&self, other: &Self) -> Self {
        Self {
            max_positive: self.max_positive.max(other.max_positive),
            min_negative: self.min_negative.min(other.min_negative),
        }
    }

    pub fn adjoin_assign(&mut self, other: &Self) {
        *self = self.adjoin(other);
    }

    pub fn solve(&self) -> Au {
        self.max_positive + self.min_negative
    }
}

/// A token which ensures the calculation and assignment of cumulative containing
/// blocks to fragments in the fragment tree. This is used because these cumulative
/// containing block offsets are set during stacking context tree construction, but
/// some queries might need them beforehand. If the query is executed before stacking
/// context tree construction, a quick traversal is performed to calculate them for
/// the purpose of the query.
pub(crate) enum CumulativeContentRectCalculation<'a> {
    /// This token variant is for the purpose of a layout query. In this case, if stacking
    /// context tree construction has not yet taken place, a cumulative containing block
    /// calculation traversal will be performed.
    Lazy { layout_thread: &'a LayoutThread },
    /// This token variant is used when the code can guarantee that stacking context
    /// tree construction has already taken place.
    ///
    /// Note: Using this before stacking context tree construction can lead
    /// to incorrect layout or layout query results!
    AlreadyDoneWithStackingContextTree,
}

impl CumulativeContentRectCalculation<'_> {
    pub(crate) fn ensure(&self) {
        match self {
            Self::Lazy { layout_thread } => layout_thread.ensure_containing_block_calculation(),
            Self::AlreadyDoneWithStackingContextTree => {},
        }
    }
}

impl<'a> From<&'a LayoutThread> for CumulativeContentRectCalculation<'a> {
    fn from(layout_thread: &'a LayoutThread) -> Self {
        Self::Lazy { layout_thread }
    }
}
