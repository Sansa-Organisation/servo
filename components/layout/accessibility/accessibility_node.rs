/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;
use std::fmt::Debug;
use std::sync::LazyLock;

use accesskit::{Action, Affine, Live, NodeId, Role, Toggled};
use app_units::Au;
use bitflags::bitflags;
use euclid::Rect;
use layout_api::{
    ARIA_ROLE_TO_ACCESSKIT_ROLE, AccessibilityDamage, BoxAreaType, LayoutElement, LayoutNode,
    LayoutNodeType, SUPPORTED_ARIA_ROLES,
};
use log::trace;
use num_traits::ToPrimitive;
use rustc_hash::{FxHashMap, FxHashSet};
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use servo_base::print_tree::PrintTree;
use servo_config::pref;
use style::dom::{NodeInfo, OpaqueNode};
use style_traits::CSSPixel;
use web_atoms::{LocalName, local_name, ns};
use webrender_api::units::LayoutVector2D;

use super::accessibility_tree::{AccessibilityTree, AccessibilityUpdate, TreeChange};
use super::editable_text::{HostPosition, editable_text};
use super::text_geometry::field_text_geometry;
use super::text_runs::{FieldTextGeometry, FieldTextRun, field_text_runs, selection_in_utf16};
use crate::ArcRefCell;
use crate::accessibility::AccessibilityContext;
use crate::cell::WeakRefCell;
use crate::query::{BoxAreaInclusion, process_box_area_request};

/// Convert a rectangle as layout reports it into the one [`accesskit`] wants.
fn au_rect_to_accesskit_rect(rect: Rect<Au, CSSPixel>) -> accesskit::Rect {
    accesskit::Rect::new(
        rect.min_x().to_f64_px(),
        rect.min_y().to_f64_px(),
        rect.max_x().to_f64_px(),
        rect.max_y().to_f64_px(),
    )
}

fn scroll_offset_to_affine(layout_vector: LayoutVector2D) -> Affine {
    Affine::translate((
        -layout_vector.x.to_f64().unwrap_or(0.),
        -layout_vector.y.to_f64().unwrap_or(0.),
    ))
}

bitflags! {
    /// Flags tracking an [`AccessibilityNode`]'s dirty state during an update. All flags which are
    /// set during the update should be unset by the end of the update.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) struct DirtyState : u16 {
        /// At least one descendant of this node has unresolved damage from the DOM tree.
        const DescendantHasDamage = 0b0001;
        /// This node has unresolved damage from the DOM tree.
        const HasDamage = 0b0010;
        /// This node's data changed, but it hasn't yet been added to the [`AccessibilityUpdate`].
        const Updated = 0b0100;
    }
}

bitflags! {
    /// Damage which was caused by changes to the accessibility tree. These changes can cause other
    /// properties to need to be re-computed based on the updated values, either on the same node or
    /// on other nodes.
    #[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
    pub(super) struct LocalAccessibilityDamage: u16 {
        /// This node's children changed, and/or any node in its subtree changed.
        const SubtreeChanged = 0b0001;
        /// This node's computed role changed.
        const RoleChanged = 0b0010;
        /// This node's computed label or text value (for a text node) changed.
        const TextChanged = 0b0100;
        /// This node's visibility changed.
        const VisibilityChanged = 0b1000;
    }
}

pub(super) struct AccessibilityNode {
    /// The unique ID for the node. This is used both as a key in [`AccessibilityTree`]'s cache of
    /// nodes, and as an identifier in [`accesskit`] datastructures: [`accesskit::Node`]s,
    /// [`accesskit::TreeUpdate`]s and [`accesskit::ActionRequest`]s.
    id: NodeId,
    /// The computed [`accesskit::Node`] data. This will be copied and serialized into a
    /// [`accesskit::TreeUpdate`] whenever it is changed during an update.
    accesskit_node: accesskit::Node,
    /// This node's parent, if any.
    parent_node: Option<WeakRefCell<AccessibilityNode>>,
    /// All this node's children.
    child_nodes: Vec<ArcRefCell<AccessibilityNode>>,
    /// The [`OpaqueNode`] for the DOM node which corresponds to this accessibility node, if any.
    /// An accessibility node may not correspond to a DOM node if it corresponds to a
    /// pseudo-element, or in a test.
    opaque_node: Option<OpaqueNode>,
    /// This node's scroll offset, if it is a scroll container which has scrolled. This is used to
    /// translate this node's children.
    scroll_offset: Option<LayoutVector2D>,
    /// Any dirty state for the current update.
    dirty_state: DirtyState,
    /// A name the page gave explicitly (`aria-label`, an input button's `value`, `alt`). It takes
    /// precedence over a name computed from contents.
    explicit_label: Option<String>,
    /// Named by other elements (`aria-labelledby`), so not by its own contents.
    labelled_by_reference: bool,
    /// `aria-hidden="true"`: hidden from assistive technology like `display: none` content.
    aria_hidden: bool,
    /// A text field's text as text runs, for moving through it by character, word and line. They
    /// aren't nodes of this tree: they are sent with the field, after its other children.
    text_runs: Vec<FieldTextRun>,
    /// A text field's text, whether it is multiline, and its selection (from the DOM), which its
    /// text runs are made from.
    field_text: Option<(String, bool, Option<(usize, usize)>)>,
    /// Where a text field's characters are laid out (from layout), for its text runs.
    text_geometry: Option<FieldTextGeometry>,
    /// An editing host (`contenteditable`) shown as a text area: its text, geometry and selection
    /// come from layout (see [`super::editable_text`]).
    editing_host: bool,
    /// An editing host's DOM position for each place in its text, to set the selection there.
    editable_positions: Vec<HostPosition>,
}

impl AccessibilityNode {
    pub(super) fn new(id: NodeId) -> Self {
        Self::new_with_role(id, Role::Unknown)
    }

    pub(super) fn new_with_role(id: NodeId, role: Role) -> Self {
        Self {
            id,
            accesskit_node: accesskit::Node::new(role),
            parent_node: None,
            child_nodes: vec![],
            opaque_node: None,
            scroll_offset: None,
            dirty_state: DirtyState::empty(),
            explicit_label: None,
            labelled_by_reference: false,
            aria_hidden: false,
            text_runs: Vec::new(),
            field_text: None,
            text_geometry: None,
            editing_host: false,
            editable_positions: Vec::new(),
        }
    }

    /// Update this node and its subtree based on damage from the DOM.
    ///
    /// - First, if this node has damage from the DOM to be resolved, update the node from the DOM
    ///   tree, recursively populating any new children.
    /// - Next, recursively call this method for any children which are dirty, or have dirty
    ///   descendants.
    /// - Finally, update any properties on this node which are may have changed due to other
    ///   changes in the tree.
    ///
    /// At the end of this method, both `has_dirty_descendants` and `is_dirty` should be false for
    /// this node and all its descendants.
    pub(super) fn update_subtree<'update>(
        &mut self,
        ref_self: ArcRefCell<Self>,
        damage_from_parent: AccessibilityDamage,
        hidden: bool,
        context: &AccessibilityContext,
        tree: &mut AccessibilityTree,
        update: &mut AccessibilityUpdate<'update>,
    ) -> LocalAccessibilityDamage {
        let mut local_damage = LocalAccessibilityDamage::empty();

        let dom_node = update.take_dom_node(&self.id);
        let damage = update.take_damage(&self.id) | damage_from_parent;
        let mut children_changed = false;

        if let Some(dom_node) = dom_node {
            local_damage.insert(self.update_properties_and_children_from_dom_node(
                &ref_self, &dom_node, damage, tree, update,
            ));
            local_damage
                .insert(self.update_node_from_layout(&dom_node, damage, hidden, context, update));
            if self.editing_host &&
                !hidden &&
                damage.intersects(AccessibilityDamage::Node | AccessibilityDamage::Layout)
            {
                local_damage.insert(self.update_editable_text(&dom_node, context));
            }

            if local_damage.contains(LocalAccessibilityDamage::SubtreeChanged) {
                children_changed = true;
            }

            self.dirty_state -= DirtyState::HasDamage;
        }

        let layout_damage = damage & AccessibilityDamage::Layout;
        if self.dirty_state.descendant_has_damage() || !layout_damage.is_empty() {
            for child_node in self.children() {
                let child_node_ref = child_node.clone();
                let mut child_node = child_node.borrow_mut();
                let child_local_damage = child_node.update_subtree(
                    child_node_ref,
                    layout_damage,
                    hidden || self.is_hidden(),
                    context,
                    tree,
                    update,
                );
                if !child_local_damage.is_empty() {
                    local_damage.insert(LocalAccessibilityDamage::SubtreeChanged);
                    if child_local_damage.contains(LocalAccessibilityDamage::VisibilityChanged) {
                        children_changed = true;
                    }
                }
            }
        }
        self.dirty_state -= DirtyState::DescendantHasDamage;

        if children_changed && let Some(scroll_offset) = self.scroll_offset {
            // If this node may have new, or newly-visible, children, update their scroll offsets.
            self.set_scroll_offset(scroll_offset, update);
        }

        local_damage.insert(self.update_node_local(local_damage, update));

        if self.dirty_state.updated() {
            update.add(self);
        }

        local_damage
    }

    /// Update each of this node's ancestors based on changes which have already been applied in the
    /// tree.
    pub(super) fn update_ancestors(
        &self,
        local_damage: LocalAccessibilityDamage,
        update: &mut AccessibilityUpdate,
    ) {
        if local_damage.is_empty() {
            return;
        }
        for node in self.ancestors() {
            let mut node = node.borrow_mut();
            node.update_node_local(LocalAccessibilityDamage::SubtreeChanged, update);
            node.dirty_state -= DirtyState::DescendantHasDamage;
            if node.dirty_state.updated() {
                update.add(&mut node);
            }
        }
    }

    pub(super) fn initialize_from_dom_node(&mut self, dom_node: &ServoLayoutNode) {
        self.opaque_node = Some(dom_node.opaque());
        if let Some(dom_element) = dom_node.as_element() {
            let local_name = dom_element.local_name().to_ascii_lowercase();
            self.set_html_tag(&local_name);
        }
    }

    /// Update the given [`AccessibilityNode`] from its corresponding DOM node and
    /// [`AccessibilityDamage`].
    /// If it has new children, those will be created here, but not yet populated.
    // Any changed nodes will be added to the given [`AccessibilityUpdate`].
    fn update_properties_and_children_from_dom_node<'update>(
        &mut self,
        ref_self: &ArcRefCell<Self>,
        dom_node: &ServoLayoutNode<'update>,
        dom_damage: AccessibilityDamage,
        tree: &mut AccessibilityTree,
        update: &mut AccessibilityUpdate<'update>,
    ) -> LocalAccessibilityDamage {
        let mut local_damage = LocalAccessibilityDamage::empty();

        if !dom_damage.intersects(
            AccessibilityDamage::Node | AccessibilityDamage::Children | AccessibilityDamage::Layout,
        ) {
            return local_damage;
        }

        // We check for layout damage here because we need to walk the DOM children of nodes with
        // layout damage in order to be able to recompute their bounds. Text nodes have neither
        // bounds nor child nodes, so if the only damage is layout, we can early return here.
        if dom_damage == AccessibilityDamage::Layout && dom_node.is_text_node() {
            return local_damage;
        }

        update.counters.nodes_updated_from_dom += 1;

        if dom_damage.intersects(AccessibilityDamage::Node) {
            local_damage.insert(self.update_properties_from_dom_node(dom_node, tree));
        }

        if dom_damage.intersects(AccessibilityDamage::Children | AccessibilityDamage::Layout) {
            // If this node has damage from layout, this ensures that all of its children have
            // their corresponding DOM nodes in `update`.
            local_damage
                .insert(self.update_children_from_dom_node(ref_self, dom_node, tree, update));
        }

        local_damage
    }

    /// Update this node's [`Self::children`] from its corresponding DOM node.
    /// If it has new children, those will be created here, but not yet populated.
    fn update_children_from_dom_node<'update>(
        &mut self,
        ref_self: &ArcRefCell<AccessibilityNode>,
        dom_node: &ServoLayoutNode<'update>,
        tree: &mut AccessibilityTree,
        update: &mut AccessibilityUpdate<'update>,
    ) -> LocalAccessibilityDamage {
        let mut remaining_dom_children = dom_node.flat_tree_children().peekable();
        let mut old_child_ids = self.child_ids().iter().peekable();

        // Iterate over existing children and DOM children while they match. No action is necessary
        // for these nodes.
        let mut unchanged_count = 0usize;
        while let Some(&old_id) = old_child_ids.peek() &&
            let Some(dom_child) = remaining_dom_children.peek()
        {
            if tree.existing_id_for_opaque(dom_child.opaque()) == Some(*old_id) {
                update.insert_dom_node(*old_id, *dom_child);
                unchanged_count += 1;
                old_child_ids.next();
                remaining_dom_children.next();
            } else {
                break;
            }
        }

        // If we iterated over all the DOM children without finding any changes, we're done.
        if old_child_ids.peek().is_none() && remaining_dom_children.peek().is_none() {
            return LocalAccessibilityDamage::empty();
        }

        // Remove all child nodes after the first `unchanged_count`.
        self.child_nodes.truncate(unchanged_count);
        let mut new_child_ids = Vec::from(self.child_ids());
        for removed_child_id in new_child_ids.split_off(unchanged_count) {
            update.set_tree_state_change(removed_child_id, TreeChange::Removed);
        }

        // Then, (re-)add all the remaining DOM children. Note that this means that some children
        // may end up being "Moved" even though they haven't changed parents, and may even be in the
        // same position as previously.
        let weak_self = ref_self.downgrade();
        for dom_child in remaining_dom_children {
            let (child_id, child_ref) = tree.get_or_create_node(&dom_child, update);
            // TODO(#47162): Since we need to update bounds for all nodes, we need to ensure every
            // AccessibilityNode has a corresponding DOM node available to be retrieved from the
            // AccessibilityUpdate. Once we no longer update bounds on all nodes, we won't need to
            // add all nodes like this.
            update.insert_dom_node(child_id, dom_child);

            // Update self.child_nodes in place.
            self.child_nodes.push(child_ref.clone());
            new_child_ids.push(child_id);

            let mut child = child_ref.borrow_mut();
            child.parent_node = Some(weak_self.clone());

            if update.is_new(&child_id) {
                self.dirty_state |= DirtyState::DescendantHasDamage;
            } else {
                update.set_tree_state_change(child_id, TreeChange::PendingMove);
            }

            self.dirty_state
                .propagate_descendant_has_damage(child.dirty_state);
        }

        // We can't update the AccessKit node's `children` in place, so we build up the full list
        // and then set it here.
        self.accesskit_node.set_children(new_child_ids);
        self.dirty_state |= DirtyState::Updated;

        LocalAccessibilityDamage::SubtreeChanged
    }

    /// Update this node's properties from its corresponding DOM node.
    fn update_properties_from_dom_node(
        &mut self,
        dom_node: &ServoLayoutNode,
        tree: &mut AccessibilityTree,
    ) -> LocalAccessibilityDamage {
        let mut local_damage = LocalAccessibilityDamage::empty();
        local_damage.insert(self.set_role(role_from_dom_node(dom_node)));
        if let Some(element) = dom_node.as_element() {
            local_damage.insert(self.update_widget_properties_from_element(&element, tree));
        }
        if dom_node.type_id() == Some(LayoutNodeType::Text) {
            let text_content = dom_node.text_content();
            trace!("node text content = {text_content:?}");
            // FIXME: this should take into account editing selection units (grapheme clusters?)
            local_damage.insert(self.set_value(&text_content));
            // Whitespace between elements is no text to read out. (It still separates words in
            // names computed from contents: see `label_from_descendants`.)
            // Text in an editing host is its text runs' (the host is a text area).
            if text_content.trim().is_empty() || dom_node.accessibility_is_editable() {
                local_damage.insert(self.set_hidden());
            } else {
                local_damage.insert(self.clear_hidden());
            }
        }

        local_damage
    }

    /// Update this node's bounds from the current layout geometry.
    fn update_node_from_layout(
        &mut self,
        dom_node: &ServoLayoutNode<'_>,
        layout_damage: AccessibilityDamage,
        hidden: bool,
        context: &AccessibilityContext,
        update: &mut AccessibilityUpdate,
    ) -> LocalAccessibilityDamage {
        let mut local_damage = LocalAccessibilityDamage::empty();

        // Don't update bounds on nodes in hidden subtrees.
        if hidden || !layout_damage.intersects(AccessibilityDamage::Layout) {
            return local_damage;
        }

        if let Some(dom_element) = dom_node.as_element() &&
            dom_element.style_data().is_some()
        {
            let data = dom_element.element_data();
            let style = data.styles.primary();
            if style.get_display().is_none() || self.aria_hidden {
                self.clear_bounds();
                local_damage.insert(self.set_hidden());
            } else {
                local_damage.insert(self.clear_hidden());
            }
        }

        if self.is_hidden() {
            return local_damage;
        }

        update.counters.nodes_updated_bounds += 1;

        // Border box without transforms. Bounds are in CSS pixels, relative to the document origin;
        // scroll containers set translations on their child nodes, and the embedder's graft node
        // carries the transform that composes them into AccessKit's coordinate space (see the
        // "Coordinates" section of
        // <https://docs.rs/accesskit/latest/accesskit/struct.Node.html>).
        // TODO(#47166): This doesn't take any CSS transforms into account.
        let bounds = process_box_area_request(
            context.layout_thread,
            context.stacking_context_tree,
            *dom_node,
            BoxAreaType::Border,
            BoxAreaInclusion::Inlines,
        )
        .map(au_rect_to_accesskit_rect);

        // For now only nodes with a box of their own get bounds; anything else, including
        // `display: none` content, gets its bounds cleared. That leaves two kinds of nodes
        // without geometry which assistive technology would like to have some:
        //
        // TODO(#47164): A text node never has bounds of its own: `LayoutBox::Text` has no
        // `LayoutBoxBase`, and `Fragment::Text` has no box area, so the query above always returns
        // `None` for one. Text nodes should get the union of the rectangles of their own
        // `Fragment::Text` fragments, once `cumulative_box_area_rect()` can handle those.
        //
        // TODO(#47163): A `display: contents` element generates no box either. Other
        // engines (Blink, WebKit, Gecko) compute its bounds as the union of the bounding boxes of
        // its rendered descendants.
        match bounds {
            Some(bounds) => self.set_bounds(bounds),
            None => self.clear_bounds(),
        }

        // A text field's characters, for its text runs' positions and soft-wrapped lines. (An
        // editing host's come with its text: see `update_editable_text`.)
        if self.editing_host {
            return local_damage;
        }
        let character_count = self.field_text.as_ref().map(|(text, ..)| text.chars().count());
        let geometry = character_count
            .and_then(|count| field_text_geometry(dom_node, context, count));
        if geometry != self.text_geometry {
            self.text_geometry = geometry;
            if self.refresh_text_runs() {
                self.dirty_state |= DirtyState::Updated;
            }
        }
        local_damage
    }

    /// Update an editing host's text, geometry and selection from layout, and its text runs.
    fn update_editable_text(
        &mut self,
        dom_node: &ServoLayoutNode<'_>,
        context: &AccessibilityContext,
    ) -> LocalAccessibilityDamage {
        let editable = editable_text(dom_node, context).unwrap_or_default();
        let multiline = self.role() == Role::MultilineTextInput;
        let field_text = Some((editable.text.clone(), multiline, editable.selection));
        if field_text == self.field_text &&
            editable.geometry == self.text_geometry &&
            editable.positions == self.editable_positions
        {
            return LocalAccessibilityDamage::empty();
        }
        if self.accesskit_node.value() != Some(editable.text.as_str()) {
            self.accesskit_node.set_value(editable.text);
            self.dirty_state |= DirtyState::Updated;
        }
        self.field_text = field_text;
        self.text_geometry = editable.geometry;
        self.editable_positions = editable.positions;
        if self.refresh_text_runs() {
            self.dirty_state |= DirtyState::Updated;
        }
        if self.dirty_state.updated() {
            LocalAccessibilityDamage::TextChanged
        } else {
            LocalAccessibilityDamage::empty()
        }
    }

    /// An editing host's DOM positions for a selection in UTF-16 offsets into its text (see
    /// [`Self::text_selection_in_utf16`]): each as its node's index among the host's nodes in tree
    /// order (in `node`) and the offset in that node (in `character_index`), for script.
    pub(super) fn editable_selection_in_dom(
        &self,
        selection: accesskit::TextSelection,
    ) -> Option<accesskit::TextSelection> {
        if !self.editing_host {
            return Some(selection);
        }
        let text = self.accesskit_node.value()?;
        let position = |position: accesskit::TextPosition| {
            let mut units = 0;
            let mut index = text.chars().count();
            for (scalar, character) in text.chars().enumerate() {
                if units >= position.character_index {
                    index = scalar;
                    break;
                }
                units += character.len_utf16();
            }
            let &(node, offset) = self.editable_positions.get(index)?;
            Some(accesskit::TextPosition {
                node: NodeId(node.into()),
                character_index: offset as usize,
            })
        };
        Some(accesskit::TextSelection {
            anchor: position(selection.anchor)?,
            focus: position(selection.focus)?,
        })
    }

    /// Remake a text field's text runs and its text selection from its text and geometry. Returns
    /// whether its runs changed (a change to its selection marks the AccessKit node itself).
    fn refresh_text_runs(&mut self) -> bool {
        let (text_runs, text_selection) = match &self.field_text {
            Some((text, multiline, selection)) => {
                // Geometry from before the text changed is no use; the next layout brings new.
                let geometry = self
                    .text_geometry
                    .as_ref()
                    .filter(|geometry| geometry.characters.len() == text.chars().count());
                field_text_runs(self.id, text, *multiline, *selection, geometry)
            },
            None => (Vec::new(), None),
        };
        match text_selection {
            Some(selection) => {
                if self.accesskit_node.text_selection() != Some(&selection) {
                    self.accesskit_node.set_text_selection(selection);
                    self.dirty_state |= DirtyState::Updated;
                }
            },
            None => {
                if self.accesskit_node.text_selection().is_some() {
                    self.accesskit_node.clear_text_selection();
                    self.dirty_state |= DirtyState::Updated;
                }
            },
        }
        let changed = text_runs != self.text_runs;
        self.text_runs = text_runs;
        changed
    }

    /// Update this node's properties based on changes already made to the accessibility tree.
    /// For example, if there were nodes added or removed in its subtree, its computed text may have
    /// changed, so that will be recomputed here.
    /// If any changes are made, add this node to the given [`AccessibilityUpdate`].
    fn update_node_local(
        &mut self,
        local_damage: LocalAccessibilityDamage,
        update: &mut AccessibilityUpdate,
    ) -> LocalAccessibilityDamage {
        let mut new_damage = LocalAccessibilityDamage::empty();
        if local_damage.is_empty() {
            return new_damage;
        }
        update.counters.nodes_updated_from_tree += 1;

        if local_damage.contains(LocalAccessibilityDamage::SubtreeChanged) ||
            local_damage.contains(LocalAccessibilityDamage::RoleChanged) ||
            local_damage.contains(LocalAccessibilityDamage::TextChanged)
        {
            if self.labelled_by_reference {
                new_damage.insert(self.clear_label());
            } else if let Some(name) = self.explicit_label.clone() {
                new_damage.insert(self.set_label(&name));
            } else if let Some(text) = self.label_from_descendants() {
                new_damage.insert(self.set_label(text.as_str()));
            } else {
                new_damage.insert(self.clear_label());
            }
        }

        new_damage
    }

    fn label_from_descendants(&self) -> Option<String> {
        // A `<label>` element's name is its text: it names the form control it contains.
        if !NAME_FROM_CONTENTS_ROLES.contains(&self.role()) && self.html_tag() != Some("label") {
            return None;
        }
        let mut children = VecDeque::from_iter(self.children().cloned());
        let mut text = String::new();
        while let Some(child) = children.pop_front() {
            let child = child.borrow();
            if child.is_hidden() {
                // Hidden whitespace still separates the words around it.
                if child.role() == Role::Label && child.value().is_some_and(|v| v.trim().is_empty()) {
                    text.push(' ');
                }
                continue;
            }
            match child.role() {
                Role::Label => {
                    if let Some(child_text) = child.value() {
                        text.push_str(child_text);
                    }
                },
                _ => {
                    for node in child.children().rev() {
                        children.push_front(node.clone());
                    }
                },
            }
        }
        // No text is no name (an empty name would hide other sources, such as `labelled_by`).
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then_some(text)
    }

    /// Widget properties: an explicit name, the label of a form control, a text field's text and
    /// placeholder, states (checked, disabled, expanded, selected) and the click action.
    fn update_widget_properties_from_element(
        &mut self,
        element: &ServoLayoutElement,
        tree: &mut AccessibilityTree,
    ) -> LocalAccessibilityDamage {
        let before = self.accesskit_node.clone();
        let attr = |name: &LocalName| element.attribute(&ns!(), name).map(|value| (**value).to_owned());
        let role = self.role();
        let local_name = element.local_name().to_ascii_lowercase();
        let input_type = (local_name == local_name!("input"))
            .then(|| attr(&local_name!("type")).unwrap_or_default().to_ascii_lowercase());

        // Name given by the page.
        let explicit_label = attr(&local_name!("aria-label"))
            .filter(|label| !label.trim().is_empty())
            .or_else(|| match input_type.as_deref() {
                Some("button") => attr(&local_name!("value")),
                Some("submit") => Some(attr(&local_name!("value")).unwrap_or_else(|| "Submit".into())),
                Some("reset") => Some(attr(&local_name!("value")).unwrap_or_else(|| "Reset".into())),
                _ if local_name == local_name!("img") => attr(&local_name!("alt")),
                _ => None,
            });
        self.explicit_label = explicit_label;
        match self.explicit_label.clone() {
            Some(name) => {
                self.accesskit_node.set_label(name);
            },
            None if self.accesskit_node.label().is_some() && !NAME_FROM_CONTENTS_ROLES.contains(&role) &&
                local_name != local_name!("label") =>
            {
                self.accesskit_node.clear_label();
            },
            None => {},
        }

        // `aria-labelledby` names the element by others (it beats `aria-label` and contents).
        // The referenced elements may not have nodes yet (a dialog's title is its descendant),
        // so their ids are created here; the nodes get them when they're built.
        let referenced: Vec<NodeId> = attr(&LocalName::from("aria-labelledby"))
            .map(|ids| element.accessibility_elements_by_id_refs(&ids))
            .unwrap_or_default()
            .into_iter()
            .map(|node| tree.get_or_create_id_for_opaque(node.opaque()))
            .filter(|id| *id != self.id)
            .collect();
        self.labelled_by_reference = !referenced.is_empty();
        if self.labelled_by_reference {
            self.explicit_label = None;
            self.accesskit_node.clear_label();
            self.accesskit_node.set_labelled_by(referenced);
        }

        // `aria-hidden="true"` hides the subtree (Radix and others hide the page behind a modal).
        let aria_hidden = attr(&LocalName::from("aria-hidden")).is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        if aria_hidden {
            self.accesskit_node.set_hidden();
        } else if self.aria_hidden {
            self.accesskit_node.clear_hidden();
        }
        self.aria_hidden = aria_hidden;

        // A form control is named by its `<label for>` elements and the `<label>` around it.
        let is_form_control = matches!(
            role,
            Role::CheckBox | Role::RadioButton | Role::Switch | Role::TextInput | Role::MultilineTextInput |
                Role::SearchInput | Role::PasswordInput | Role::EmailInput | Role::UrlInput |
                Role::PhoneNumberInput | Role::NumberInput | Role::SpinButton | Role::Slider | Role::ComboBox |
                Role::ListBox
        );
        if !self.labelled_by_reference {
            let mut labels = Vec::new();
            if is_form_control && self.explicit_label.is_none() {
                for label in element.accessibility_labels_for().into_iter().chain(element.accessibility_ancestor_label()) {
                    let id = tree.get_or_create_id_for_opaque(label.opaque());
                    if !labels.contains(&id) {
                        labels.push(id);
                    }
                }
            }
            if labels.is_empty() {
                self.accesskit_node.clear_labelled_by();
            } else {
                self.accesskit_node.set_labelled_by(labels);
            }
        }

        // A text field's text and placeholder.
        let is_text_field = matches!(
            role,
            Role::TextInput | Role::MultilineTextInput | Role::SearchInput | Role::EmailInput |
                Role::UrlInput | Role::PhoneNumberInput | Role::NumberInput | Role::SpinButton
        );
        // An editing host is a text area whose text comes from layout (`update_editable_text`).
        let was_editing_host = self.editing_host;
        self.editing_host = is_text_field && element.as_node().accessibility_is_editing_host();
        if !self.editing_host {
            self.editable_positions.clear();
        }
        // A closed `<select>` (a pop-up button) has the option it shows as its value.
        let value = element
            .accessibility_text_value()
            .filter(|_| is_text_field)
            .or_else(|| element.accessibility_select_value().filter(|_| role == Role::ComboBox));
        let mut text_runs_changed = false;
        if !self.editing_host {
            match value.clone() {
                Some(value) => self.accesskit_node.set_value(value),
                None if role != Role::Label => self.accesskit_node.clear_value(),
                None => {},
            }
            // Its text as text runs, and where the caret or selection is (while it has focus).
            self.field_text = value.filter(|_| is_text_field).map(|text| {
                (text, role == Role::MultilineTextInput, element.accessibility_text_selection())
            });
            if was_editing_host {
                self.text_geometry = None;
            }
            text_runs_changed = self.refresh_text_runs();
        }
        match attr(&local_name!("placeholder")).filter(|_| is_text_field || role == Role::PasswordInput) {
            Some(placeholder) => self.accesskit_node.set_placeholder(placeholder),
            None => self.accesskit_node.clear_placeholder(),
        }

        // A slider's value and range.
        // ARIA sliders (and progress bars, meters) give theirs with `aria-valuenow` and friends.
        let aria_number = |name: &str| attr(&LocalName::from(name)).and_then(|v| v.trim().parse::<f64>().ok());
        let range_value = element.accessibility_range_value().or_else(|| {
            let value = aria_number("aria-valuenow")?;
            let min = aria_number("aria-valuemin").unwrap_or(0.0);
            Some((value, min, aria_number("aria-valuemax").unwrap_or(100.0).max(min), None))
        });
        match range_value.filter(|_| matches!(role, Role::Slider | Role::SpinButton | Role::ProgressIndicator | Role::Meter | Role::ScrollBar)) {
            Some((value, min, max, step)) => {
                self.accesskit_node.set_numeric_value(value);
                self.accesskit_node.set_min_numeric_value(min);
                self.accesskit_node.set_max_numeric_value(max);
                match step {
                    Some(step) => self.accesskit_node.set_numeric_value_step(step),
                    None => self.accesskit_node.clear_numeric_value_step(),
                }
            },
            None => {
                self.accesskit_node.clear_numeric_value();
                self.accesskit_node.clear_min_numeric_value();
                self.accesskit_node.clear_max_numeric_value();
                self.accesskit_node.clear_numeric_value_step();
            },
        }

        // States.
        let aria_bool = |name: &str| attr(&LocalName::from(name)).map(|value| value.trim().eq_ignore_ascii_case("true"));
        let toggled = match role {
            Role::CheckBox | Role::RadioButton | Role::Switch => {
                match attr(&LocalName::from("aria-checked")).as_deref().map(str::trim) {
                    Some("mixed") => Some(Toggled::Mixed),
                    Some(value) => Some(if value.eq_ignore_ascii_case("true") { Toggled::True } else { Toggled::False }),
                    None if element.accessibility_is_indeterminate() => Some(Toggled::Mixed),
                    None => Some(if element.accessibility_is_checked() { Toggled::True } else { Toggled::False }),
                }
            },
            Role::Button => aria_bool("aria-pressed").map(|pressed| if pressed { Toggled::True } else { Toggled::False }),
            _ => None,
        };
        match toggled {
            Some(toggled) => self.accesskit_node.set_toggled(toggled),
            None => self.accesskit_node.clear_toggled(),
        }
        let disabled = element.accessibility_is_disabled() || aria_bool("aria-disabled") == Some(true);
        if disabled {
            self.accesskit_node.set_disabled();
        } else {
            self.accesskit_node.clear_disabled();
        }
        // A list box that can select several options says so (`aria-multiselectable` for ARIA).
        let multiselectable = aria_bool("aria-multiselectable")
            .or_else(|| (role == Role::ListBox).then(|| element.accessibility_select_list_box() == Some(true)))
            .unwrap_or(false);
        if multiselectable {
            self.accesskit_node.set_multiselectable();
        } else {
            self.accesskit_node.clear_multiselectable();
        }
        match aria_bool("aria-expanded") {
            Some(expanded) => self.accesskit_node.set_expanded(expanded),
            None => self.accesskit_node.clear_expanded(),
        }
        // An `<option>` of a list box is selected when chosen (`aria-selected` for ARIA options).
        let selected = aria_bool("aria-selected").or_else(|| {
            (role == Role::ListBoxOption && local_name == local_name!("option"))
                .then(|| element.accessibility_is_checked())
        });
        match selected {
            Some(selected) => self.accesskit_node.set_selected(selected),
            None => self.accesskit_node.clear_selected(),
        }

        // A read-only text field can be read but not changed.
        let read_only = (is_text_field || role == Role::PasswordInput) &&
            (attr(&local_name!("readonly")).is_some() || aria_bool("aria-readonly") == Some(true));
        if read_only {
            self.accesskit_node.set_read_only();
        } else {
            self.accesskit_node.clear_read_only();
        }

        // Live regions: their text is announced when it changes (`aria-live`, or the implicit
        // live regions `role="status"`, `"log"` (polite) and `"alert"` (assertive)). Text inside
        // inherits it; the macOS adapter announces a changed or added text in a live region.
        let live = match attr(&LocalName::from("aria-live")).map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("polite") => Some(Live::Polite),
            Some("assertive") => Some(Live::Assertive),
            Some("off") => Some(Live::Off),
            _ => attr(&local_name!("role")).and_then(|roles| {
                roles.split_ascii_whitespace().find_map(|r| match &*r.to_ascii_lowercase() {
                    "status" | "log" => Some(Live::Polite),
                    "alert" => Some(Live::Assertive),
                    "timer" | "marquee" => Some(Live::Off),
                    _ => None,
                })
            }),
        };
        match live {
            Some(live) => self.accesskit_node.set_live(live),
            None => self.accesskit_node.clear_live(),
        }

        // Pressable widgets can be clicked by assistive technology (`Window` turns the action
        // into a click on the element).
        let clickable = !disabled &&
            matches!(
                role,
                Role::Button | Role::Link | Role::CheckBox | Role::RadioButton | Role::Switch | Role::Tab |
                    Role::MenuItem | Role::MenuItemCheckBox | Role::MenuItemRadio | Role::ListBoxOption |
                    Role::ComboBox | Role::DisclosureTriangle
            );
        if clickable {
            self.accesskit_node.add_action(Action::Click);
        } else {
            self.accesskit_node.remove_action(Action::Click);
        }
        // Controls can take keyboard focus from assistive technology, and a native slider can be
        // stepped (`Window` handles both).
        let focusable = !disabled && (clickable || is_form_control || attr(&local_name!("tabindex")).is_some());
        // Assistive technology (Voice Control, Switch Control, VoiceOver's value editing) can set
        // a text field's text or replace its selection (`Window` edits it as typing does).
        let editable = !disabled && !read_only && (is_text_field || role == Role::PasswordInput) && input_type_is_editable(input_type.as_deref());
        for (action, supported) in [
            (Action::Focus, focusable),
            (Action::SetValue, editable),
            (Action::ReplaceSelectedText, editable),
            (Action::Increment, !disabled && role == Role::Slider && input_type.is_some()),
            (Action::Decrement, !disabled && role == Role::Slider && input_type.is_some()),
        ] {
            if supported {
                self.accesskit_node.add_action(action);
            } else {
                self.accesskit_node.remove_action(action);
            }
        }

        if self.accesskit_node == before && !text_runs_changed {
            return LocalAccessibilityDamage::empty();
        }
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::TextChanged
    }

    pub(super) fn print(&self, print_tree: &mut PrintTree, tree: &AccessibilityTree) {
        let focused = if tree.focused_node_id() == Some(self.id) {
            "[focused] "
        } else {
            ""
        };
        let node_string = format!("{focused}{self:?}");

        if self.child_nodes.is_empty() {
            print_tree.add_item(node_string);
            return;
        }

        print_tree.new_level(node_string);

        for child in self.children() {
            child.borrow().print(print_tree, tree);
        }
        print_tree.end_level();
    }

    pub(super) fn clone_accesskit_node(&self) -> accesskit::Node {
        let mut node = self.accesskit_node.clone();
        if !self.text_runs.is_empty() {
            let mut children = node.children().to_vec();
            children.extend(self.text_runs.iter().map(|run| run.id));
            node.set_children(children);
        }
        node
    }

    /// A text field's text runs, to send with it. Without the field's geometry they take its
    /// bounds. A scrolled text area scrolls them, as it does its children.
    pub(super) fn text_run_nodes(&self) -> impl Iterator<Item = (NodeId, accesskit::Node)> + '_ {
        let transform = self
            .scroll_offset
            .map(scroll_offset_to_affine)
            .filter(|transform| *transform != Affine::IDENTITY);
        self.text_runs.iter().map(move |run| {
            let mut node = run.node.clone();
            if node.bounds().is_none() &&
                let Some(bounds) = self.bounds()
            {
                node.set_bounds(bounds);
            }
            if let Some(transform) = transform {
                node.set_transform(transform);
            }
            (run.id, node)
        })
    }

    /// A selection assistive technology asks a text field for, in positions in its text runs, as
    /// UTF-16 offsets into its text (see [`selection_in_utf16`]).
    pub(super) fn text_selection_in_utf16(
        &self,
        selection: accesskit::TextSelection,
    ) -> Option<accesskit::TextSelection> {
        let text = self.accesskit_node.value()?;
        selection_in_utf16(self.id, text, &self.text_runs, selection)
    }

    pub(super) fn id(&self) -> NodeId {
        self.id
    }

    pub(super) fn opaque_node(&self) -> Option<OpaqueNode> {
        self.opaque_node
    }

    pub(super) fn dirty_state(&self) -> DirtyState {
        self.dirty_state
    }

    pub(super) fn add_dirty_state(&mut self, state: DirtyState) {
        self.dirty_state |= state;
    }

    pub(super) fn remove_dirty_state(&mut self, state: DirtyState) {
        self.dirty_state -= state;
    }

    pub(super) fn parent(&self) -> Option<ArcRefCell<AccessibilityNode>> {
        self.parent_node.as_ref().and_then(|weak| weak.upgrade())
    }

    pub(super) fn children(
        &self,
    ) -> impl DoubleEndedIterator<Item = &ArcRefCell<AccessibilityNode>> {
        self.child_nodes.iter()
    }

    #[cfg(test)]
    pub(super) fn set_children_for_testing(
        &mut self,
        child_ids: Vec<NodeId>,
        child_nodes: Vec<ArcRefCell<AccessibilityNode>>,
    ) {
        self.accesskit_node.set_children(child_ids);
        self.child_nodes = child_nodes;
    }

    pub(super) fn ancestors(&self) -> impl Iterator<Item = ArcRefCell<AccessibilityNode>> {
        AccessibilityNodeIterator::new(self.parent(), |node| node.parent_node.clone()?.upgrade())
    }

    pub(super) fn child_ids(&self) -> &[NodeId] {
        self.accesskit_node.children()
    }

    pub(super) fn set_scroll_offset(
        &mut self,
        offset: LayoutVector2D,
        update: &mut AccessibilityUpdate,
    ) {
        // A text field's text runs scroll with it: send them again.
        if !self.text_runs.is_empty() && self.scroll_offset != Some(offset) {
            self.dirty_state |= DirtyState::Updated;
            update.add(self);
        }
        self.scroll_offset = Some(offset);
        let transform = scroll_offset_to_affine(offset);
        for child in self.children() {
            let mut child = child.borrow_mut();
            if child.is_hidden() {
                continue;
            }
            child.set_transform(transform);
            if child.dirty_state.updated() {
                update.add(&mut child);
            }
        }
    }

    pub(super) fn role(&self) -> Role {
        self.accesskit_node.role()
    }

    pub(super) fn set_role(&mut self, role: Role) -> LocalAccessibilityDamage {
        if role == self.accesskit_node.role() {
            return LocalAccessibilityDamage::empty();
        }
        self.accesskit_node.set_role(role);
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::RoleChanged
    }

    fn label(&self) -> Option<&str> {
        self.accesskit_node.label()
    }

    fn set_label(&mut self, label: &str) -> LocalAccessibilityDamage {
        if Some(label) == self.accesskit_node.label() {
            return LocalAccessibilityDamage::empty();
        }
        self.accesskit_node.set_label(label);
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::TextChanged
    }

    fn clear_label(&mut self) -> LocalAccessibilityDamage {
        if self.accesskit_node.label().is_none() {
            return LocalAccessibilityDamage::empty();
        }
        self.accesskit_node.clear_label();
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::TextChanged
    }

    fn html_tag(&self) -> Option<&str> {
        self.accesskit_node.html_tag()
    }

    fn set_html_tag(&mut self, html_tag: &str) {
        if Some(html_tag) == self.accesskit_node.html_tag() {
            return;
        }
        self.accesskit_node.set_html_tag(html_tag);
        self.dirty_state |= DirtyState::Updated;
    }

    fn value(&self) -> Option<&str> {
        self.accesskit_node.value()
    }

    fn set_value(&mut self, value: &str) -> LocalAccessibilityDamage {
        if Some(value) == self.accesskit_node.value() {
            return LocalAccessibilityDamage::empty();
        }
        self.accesskit_node.set_value(value);
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::TextChanged
    }

    fn is_hidden(&self) -> bool {
        self.accesskit_node.is_hidden()
    }

    fn set_hidden(&mut self) -> LocalAccessibilityDamage {
        if self.is_hidden() {
            return LocalAccessibilityDamage::empty();
        }
        self.accesskit_node.set_hidden();
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::VisibilityChanged
    }

    fn clear_hidden(&mut self) -> LocalAccessibilityDamage {
        if !self.is_hidden() {
            return LocalAccessibilityDamage::empty();
        }

        self.accesskit_node.clear_hidden();
        self.dirty_state |= DirtyState::Updated;
        LocalAccessibilityDamage::VisibilityChanged
    }

    fn bounds(&self) -> Option<accesskit::Rect> {
        self.accesskit_node.bounds()
    }

    fn set_bounds(&mut self, bounds: accesskit::Rect) {
        if Some(bounds) == self.accesskit_node.bounds() {
            return;
        }
        self.accesskit_node.set_bounds(bounds);
        self.dirty_state |= DirtyState::Updated;
    }

    fn clear_bounds(&mut self) {
        if self.accesskit_node.bounds().is_none() {
            return;
        }
        self.accesskit_node.clear_bounds();
        self.dirty_state |= DirtyState::Updated;
    }

    fn set_transform(&mut self, transform: Affine) {
        // TODO(#47166): Right now a node will only ever have a single transform from a scroll
        // container, if any. Once we correctly support CSS transforms, a node may have multiple
        // transforms, which we'll need to be able to combine.
        if self.accesskit_node.transform() == Some(&transform) {
            return;
        }
        if transform == Affine::IDENTITY {
            self.clear_transform();
            return;
        }
        self.accesskit_node.set_transform(transform);
        self.dirty_state |= DirtyState::Updated;
    }

    fn clear_transform(&mut self) {
        if self.accesskit_node.transform().is_none() {
            return;
        }
        self.accesskit_node.clear_transform();
        self.dirty_state |= DirtyState::Updated;
    }

    pub(super) fn assert_integrity(&self, expected_parent: Option<WeakRefCell<AccessibilityNode>>) {
        debug_assert!(pref!(expensive_accessibility_test_assertions_enabled));

        if let Some(actual_parent) = &self.parent_node {
            let expected = expected_parent.expect("Actual parent but no expected parent");
            let expected = expected.upgrade().expect("Expected parent was dropped");
            let actual = actual_parent.upgrade().expect("Actual parent was dropped");
            assert!(actual.ptr_eq(&expected));
        } else {
            assert!(
                expected_parent.is_none(),
                "Expected parent but no actual parent"
            );
        }

        assert!(
            self.dirty_state.is_empty(),
            "{self:?} has dirty state {:?}",
            self.dirty_state
        );

        let children_ids: Vec<_> = self.children().map(|child| child.borrow().id).collect();
        assert_eq!(
            children_ids,
            self.child_ids(),
            "children() IDs didn't match child_ids() for {self:?}"
        );
    }
}

impl Debug for AccessibilityNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_hidden() {
            write!(f, "[hidden] ")?;
        }
        write!(f, "{:?}: {:?}", self.id, self.role())?;
        if let Some(html_tag) = self.html_tag() {
            write!(f, " (html_tag: {html_tag:?})")?;
        }
        if let Some(label) = self.label() {
            write!(f, "\nlabel: {label:?}")?;
        }
        if let Some(bounds) = self.bounds() {
            write!(f, "\nbounds: {bounds:?}")?;
        }
        if !self.child_ids().is_empty() {
            write!(f, "\nchildren: {:?}", self.child_ids())?;
        }
        Ok(())
    }
}

/// ARIA widget roles (<https://w3c.github.io/aria/#widget_roles>), which the shared
/// `ARIA_ROLE_TO_ACCESSKIT_ROLE` table doesn't cover yet. The first one the element names wins.
/// Whether an `<input>` of this type (`None`: not an input) holds editable text.
fn input_type_is_editable(input_type: Option<&str>) -> bool {
    !matches!(input_type, Some("range" | "color" | "checkbox" | "radio" | "file" | "button" | "submit" | "reset" | "image" | "hidden"))
}

fn aria_widget_role(dom_element: &ServoLayoutElement<'_>) -> Option<Role> {
    let role_attribute = dom_element.attribute(&ns!(), &local_name!("role"))?;
    role_attribute.as_tokens().iter().find_map(|token| {
        Some(match &*token.to_ascii_lowercase() {
            "button" => Role::Button,
            "checkbox" => Role::CheckBox,
            "radio" => Role::RadioButton,
            "radiogroup" => Role::RadioGroup,
            "switch" => Role::Switch,
            "textbox" => Role::TextInput,
            "searchbox" => Role::SearchInput,
            "combobox" => Role::ComboBox,
            "listbox" => Role::ListBox,
            "option" => Role::ListBoxOption,
            "slider" => Role::Slider,
            "spinbutton" => Role::SpinButton,
            "progressbar" => Role::ProgressIndicator,
            "tab" => Role::Tab,
            "tablist" => Role::TabList,
            "tabpanel" => Role::TabPanel,
            "menu" => Role::Menu,
            "menubar" => Role::MenuBar,
            "menuitem" => Role::MenuItem,
            "menuitemcheckbox" => Role::MenuItemCheckBox,
            "menuitemradio" => Role::MenuItemRadio,
            "dialog" => Role::Dialog,
            "alertdialog" => Role::AlertDialog,
            "tooltip" => Role::Tooltip,
            "tree" => Role::Tree,
            "treeitem" => Role::TreeItem,
            "grid" => Role::Grid,
            "row" => Role::Row,
            "gridcell" | "cell" => Role::Cell,
            "img" | "image" => Role::Image,
            "list" => Role::List,
            "listitem" => Role::ListItem,
            _ => return None,
        })
    })
}

/// Implicit roles of HTML form controls, images and lists
/// (<https://www.w3.org/TR/html-aam-1.0/#html-element-role-mappings>).
fn html_control_role(dom_element: &ServoLayoutElement<'_>) -> Option<Role> {
    let local_name = dom_element.local_name().to_ascii_lowercase();
    Some(match local_name {
        local_name!("button") => Role::Button,
        local_name!("textarea") => Role::MultilineTextInput,
        // A `<select>` is a pop-up button showing its choice that opens a menu, or a list box
        // (`multiple`, or `size` above 1) drawn as a list of its options.
        local_name!("select") if dom_element.accessibility_select_list_box().is_some() => Role::ListBox,
        local_name!("select") => Role::ComboBox,
        local_name!("option") => Role::ListBoxOption,
        local_name!("img") => Role::Image,
        local_name!("ul") | local_name!("ol") | local_name!("menu") => Role::List,
        local_name!("li") => Role::ListItem,
        local_name!("progress") => Role::ProgressIndicator,
        local_name!("dialog") => Role::Dialog,
        local_name!("input") => {
            let input_type = dom_element
                .attribute(&ns!(), &local_name!("type"))
                .map(|t| t.to_ascii_lowercase())
                .unwrap_or_default();
            match &*input_type {
                "button" | "submit" | "reset" | "image" => Role::Button,
                "checkbox" => Role::CheckBox,
                "radio" => Role::RadioButton,
                "range" => Role::Slider,
                "number" => Role::SpinButton,
                "search" => Role::SearchInput,
                "password" => Role::PasswordInput,
                "email" => Role::EmailInput,
                "url" => Role::UrlInput,
                "tel" => Role::PhoneNumberInput,
                "color" => Role::ColorWell,
                "date" => Role::DateInput,
                "time" => Role::TimeInput,
                "hidden" => return None,
                _ => Role::TextInput,
            }
        },
        _ => return None,
    })
}

/// <https://w3c.github.io/aria/#host_general_role>
fn role_from_role_attribute(dom_element: &ServoLayoutElement<'_>) -> Option<Role> {
    let role_attribute = dom_element.attribute(&ns!(), &local_name!("role"))?;
    role_attribute
        .as_tokens()
        .iter()
        .filter_map(|role_name_in_attribute| SUPPORTED_ARIA_ROLES.get(role_name_in_attribute))
        .next()
        .and_then(|aria_role| ARIA_ROLE_TO_ACCESSKIT_ROLE.get(aria_role))
        .cloned()
}

fn role_from_dom_node(dom_node: &ServoLayoutNode<'_>) -> Role {
    if let Some(dom_element) = dom_node.as_element() {
        aria_widget_role(&dom_element)
            .or_else(|| role_from_role_attribute(&dom_element))
            // An editing host (`contenteditable`) is a text area, as in other engines.
            .or_else(|| dom_node.accessibility_is_editing_host().then_some(Role::MultilineTextInput))
            .or_else(|| html_control_role(&dom_element))
            .unwrap_or_else(|| {
                let local_name = dom_element.local_name().to_ascii_lowercase();
                *HTML_ELEMENT_ROLE_MAPPINGS
                    .get(&local_name)
                    .unwrap_or(&Role::GenericContainer)
            })
    } else if dom_node.type_id() == Some(LayoutNodeType::Text) {
        // A text node is static text: AccessKit's `Label`, whose text is its value. (`TextRun` is
        // for the runs inside a text container, with per-character data; platform adapters drop a
        // bare one, so the text never reached screen readers.)
        Role::Label
    } else {
        Role::GenericContainer
    }
}

struct AccessibilityNodeIterator<I>
where
    I: Fn(&AccessibilityNode) -> Option<ArcRefCell<AccessibilityNode>>,
{
    next_value: Option<ArcRefCell<AccessibilityNode>>,
    next_fn: I,
}

impl<I> AccessibilityNodeIterator<I>
where
    I: Fn(&AccessibilityNode) -> Option<ArcRefCell<AccessibilityNode>>,
{
    fn new(next_value: Option<ArcRefCell<AccessibilityNode>>, next_fn: I) -> Self {
        AccessibilityNodeIterator {
            next_value,
            next_fn,
        }
    }
}

impl<I> Iterator for AccessibilityNodeIterator<I>
where
    I: Fn(&AccessibilityNode) -> Option<ArcRefCell<AccessibilityNode>>,
{
    type Item = ArcRefCell<AccessibilityNode>;

    fn next(&mut self) -> Option<Self::Item> {
        let next_value = self.next_value.take();
        self.next_value = next_value
            .as_ref()
            .and_then(|node| (self.next_fn)(&node.borrow()));
        next_value
    }
}

impl DirtyState {
    pub(super) fn updated(&self) -> bool {
        self.contains(DirtyState::Updated)
    }

    pub(super) fn descendant_has_damage(&self) -> bool {
        self.contains(DirtyState::DescendantHasDamage)
    }

    pub(super) fn propagate_descendant_has_damage(&mut self, child_dirty_state: DirtyState) {
        if child_dirty_state.self_or_descendant_has_damage() {
            self.insert(DirtyState::DescendantHasDamage)
        }
    }

    pub(super) fn self_or_descendant_has_damage(&self) -> bool {
        self.intersects(DirtyState::HasDamage | DirtyState::DescendantHasDamage)
    }
}

static HTML_ELEMENT_ROLE_MAPPINGS: LazyLock<FxHashMap<LocalName, Role>> = LazyLock::new(|| {
    [
        // FIXME: only a with href!
        (local_name!("a"), Role::Link),
        (local_name!("article"), Role::Article),
        (local_name!("aside"), Role::Complementary),
        (local_name!("body"), Role::RootWebArea),
        (local_name!("footer"), Role::ContentInfo),
        (local_name!("h1"), Role::Heading),
        (local_name!("h2"), Role::Heading),
        (local_name!("h3"), Role::Heading),
        (local_name!("h4"), Role::Heading),
        (local_name!("h5"), Role::Heading),
        (local_name!("h6"), Role::Heading),
        (local_name!("header"), Role::Banner),
        (local_name!("hr"), Role::Splitter),
        (local_name!("main"), Role::Main),
        (local_name!("nav"), Role::Navigation),
        (local_name!("p"), Role::Paragraph),
    ]
    .into_iter()
    .collect()
});

/// <https://w3c.github.io/aria/#namefromcontent>
static NAME_FROM_CONTENTS_ROLES: LazyLock<FxHashSet<Role>> = LazyLock::new(|| {
    [
        Role::Heading,
        Role::Link,
        Role::Button,
        Role::CheckBox,
        Role::RadioButton,
        Role::Switch,
        Role::Tab,
        Role::MenuItem,
        Role::MenuItemCheckBox,
        Role::MenuItemRadio,
        Role::ListBoxOption,
        Role::TreeItem,
        Role::Cell,
        Role::Tooltip,
    ]
    .into_iter()
    .collect()
});
