/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use atomic_refcell::AtomicRefCell;
use base64::Engine as _;
use cssparser::Parser;
use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::SVGElementData;
use servo_url::ServoUrl;
use style::attr::AttrValue;
use std::hash::{DefaultHasher, Hash, Hasher};

use style::parser::ParserContext;
use style::properties::{ComputedValues, LonghandId, PropertyDeclarationId};
use style::stylesheets::Origin;
use style::values::computed::Display;
use style::values::specified::LengthPercentage;
use style_traits::ParsingMode;
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    // The XML source of subtree rooted at this SVG element, serialized into
    // a base64 encoded `data:` url. This is cached to avoid recomputation
    // on each layout and must be invalidated when the subtree changes.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
    // The root's painting styles (`root_paint`) and its descendants' styles (`descendant_styles`)
    // when it was serialized: when they change (its CSS `color`, a class that sets a path's
    // `fill`…), the image is serialized again.
    #[no_trace]
    serialized_paint: AtomicRefCell<Option<(String, u64)>>,
}

/// The SVG properties an inline `<svg>`'s image takes from the page's CSS, and whether each is
/// inherited. The image is drawn on its own, from a serialization of the subtree, so styles from
/// the page's sheets (`svg.icon { fill: none; stroke: currentColor }`) are written into it.
const PAINT_PROPERTIES: &[(LonghandId, bool)] = &[
    (LonghandId::Color, true),
    (LonghandId::Fill, true),
    (LonghandId::FillOpacity, true),
    (LonghandId::FillRule, true),
    (LonghandId::Stroke, true),
    (LonghandId::StrokeWidth, true),
    (LonghandId::StrokeOpacity, true),
    (LonghandId::StrokeLinecap, true),
    (LonghandId::StrokeLinejoin, true),
    (LonghandId::StrokeMiterlimit, true),
    (LonghandId::StrokeDasharray, true),
    (LonghandId::StrokeDashoffset, true),
    (LonghandId::Visibility, true),
    (LonghandId::FontFamily, true),
    (LonghandId::FontSize, true),
    (LonghandId::FontStyle, true),
    (LonghandId::FontWeight, true),
    (LonghandId::Opacity, false),
];

/// Elements that are never drawn where they are (only referenced): `display` isn't written on them.
const REFERENCED_ONLY: &[&str] = &[
    "symbol", "defs", "clipPath", "mask", "marker", "pattern", "linearGradient", "radialGradient",
    "filter",
];

/// A paint server in this document, `url("<the page's address>#id")` as computed, as the image
/// can resolve it: `url(#id)`.
fn local_paint_url(value: String) -> String {
    let (Some(start), Some(hash)) = (value.find("url("), value.rfind('#')) else {
        return value;
    };
    if hash < start {
        return value;
    }
    let id_end = value[hash..]
        .find(['"', '\'', ')'])
        .map_or(value.len(), |i| hash + i);
    let close = value[id_end..]
        .find(')')
        .map_or(value.len(), |i| id_end + i + 1);
    format!("{}url({}){}", &value[..start], &value[hash..id_end], &value[close..])
}

/// The declarations an element of the image needs to paint as its computed `style` says. The root
/// (`parent` is `None`) gets every inherited property, since nothing in the image is above it to
/// inherit from; an element below gets the inherited ones that differ from its parent's, and the
/// others that aren't initial. `skip` names attributes the element has that Servo doesn't map to
/// style (`font-size`, `color`…): those stay as they are.
fn paint_declarations(
    style: &ComputedValues,
    parent: Option<&ComputedValues>,
    skip: &dyn Fn(&str) -> bool,
) -> String {
    let mut css = String::new();
    for &(id, inherited) in PAINT_PROPERTIES {
        let name = id.name();
        if skip(name) {
            continue;
        }
        let value = style.computed_value_to_string(PropertyDeclarationId::Longhand(id));
        let wanted = match (parent, inherited) {
            (None, inherited) => inherited,
            (Some(parent), true) => {
                parent.computed_value_to_string(PropertyDeclarationId::Longhand(id)) != value
            },
            (Some(_), false) => value != "1",
        };
        if wanted {
            css.push_str(name);
            css.push(':');
            css.push_str(&local_paint_url(value));
            css.push(';');
        }
    }
    css
}

/// The root's painting styles, compared to tell when its image must be serialized again, and its
/// CSS size (see `css_size`).
fn root_paint(style: &ComputedValues) -> String {
    let mut paint = paint_declarations(style, None, &|_| false);
    if let Some((width, height)) = css_size(style) {
        paint.push_str(&format!("width:{width};height:{height};"));
    }
    paint
}

/// The root's `width` and `height` when CSS sets both in pixels. An `<svg>` with neither a
/// `viewBox` nor those attributes is drawn in its box's own pixels, so its image gets them (the
/// image has no box to size it).
fn css_size(style: &ComputedValues) -> Option<(String, String)> {
    let px = |id| {
        let value = style.computed_value_to_string(PropertyDeclarationId::Longhand(id));
        value.ends_with("px").then_some(value)
    };
    Some((px(LonghandId::Width)?, px(LonghandId::Height)?))
}

/// Which computed styles an element's styled descendants have (the same styles are the same
/// objects), compared to tell when its image must be serialized again.
fn style_identity(style: &ComputedValues, hasher: &mut DefaultHasher) {
    (style as *const ComputedValues as usize).hash(hasher);
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            cached_serialized_data_url: Default::default(),
            serialized_paint: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) {
        // Serializing again (the computed color changed): drop the old image and rasterization.
        if matches!(*self.cached_serialized_data_url.borrow(), Some(Ok(_))) {
            self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
        }
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return;
        }

        // The image is rendered on its own, without the page's styles: write each element's
        // painting styles into it (`currentColor` as the element's color, `fill` and `stroke` from
        // the page's sheets…), before `<use>` brings in what it refers to.
        let style = self.upcast::<Element>().style_without_reflow();
        let mut descendants = DefaultHasher::new();
        Self::inline_paint_styles(cx, self.upcast(), &cloned_node, None, &mut descendants);
        let element = self.upcast::<Element>();
        let unsized_ = [local_name!("viewBox"), local_name!("width"), local_name!("height")]
            .iter()
            .all(|name| element.get_attribute_string_value(name).is_none());
        if let (true, Some((width, height)), Some(root)) = (
            unsized_,
            style.as_deref().and_then(css_size),
            cloned_node.downcast::<Element>(),
        ) {
            root.set_attribute(cx, &local_name!("width"), AttrValue::String(width));
            root.set_attribute(cx, &local_name!("height"), AttrValue::String(height));
        }
        *self.serialized_paint.borrow_mut() = style
            .as_deref()
            .map(|style| (root_paint(style), descendants.finish()));

        self.process_use_elements(cx, &cloned_node);

        let Ok(xml_source) = cloned_node.xml_serialize(TraversalScope::IncludeNode) else {
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return;
        };

        let xml_source: String = xml_source.into();
        let base64_encoded_source = base64::engine::general_purpose::STANDARD.encode(xml_source);
        let data_url = format!("data:image/svg+xml;base64,{base64_encoded_source}");
        match ServoUrl::parse(&data_url) {
            Ok(url) => *self.cached_serialized_data_url.borrow_mut() = Some(Ok(url)),
            Err(error) => error!("Unable to parse serialized SVG data url: {error}"),
        };
    }

    /// Writes `original`'s painting styles (see `paint_declarations`) into `clone`'s `style`, and
    /// its descendants' into theirs. `parent` is the style the image's `clone` inherits from.
    fn inline_paint_styles(
        cx: &mut JSContext,
        original: &Node,
        clone: &Node,
        parent: Option<&ComputedValues>,
        descendants: &mut DefaultHasher,
    ) {
        let (Some(element), Some(cloned)) =
            (original.downcast::<Element>(), clone.downcast::<Element>())
        else {
            return;
        };
        // Not styled (in a `display: none` subtree, say): it keeps its own attributes.
        let Some(style) = element.style_without_reflow() else {
            return;
        };
        if parent.is_some() {
            style_identity(&style, descendants);
        }
        let has_attribute =
            |name: &str| element.get_attribute_string_value(&LocalName::from(name)).is_some();
        let mapped = |name: &str| {
            !matches!(
                name,
                "color" | "font-family" | "font-size" | "font-style" | "font-weight"
            )
        };
        let mut css = paint_declarations(&style, parent, &|name| {
            !mapped(name) && has_attribute(name)
        });
        let hidden = |s: &ComputedValues| s.get_box().slow_clone_display() == Display::None;
        if parent.is_some_and(|parent| !hidden(parent)) &&
            hidden(&style) &&
            !REFERENCED_ONLY.contains(&&*element.local_name().to_string())
        {
            css.push_str("display:none;");
        }
        if !css.is_empty() {
            let own = cloned.get_string_attribute(&local_name!("style"));
            let own = own.str();
            let own = own.trim();
            let value = if own.is_empty() {
                css
            } else if own.ends_with(';') {
                format!("{own}{css}")
            } else {
                format!("{own};{css}")
            };
            cloned.set_attribute(cx, &local_name!("style"), AttrValue::String(value));
        }
        let originals: Vec<_> = original.children().collect();
        let clones: Vec<_> = clone.children().collect();
        for (original, clone) in originals.iter().zip(clones.iter()) {
            Self::inline_paint_styles(cx, original, clone, Some(&style), descendants);
        }
    }

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        let href = use_element.get_string_attribute(&local_name!("href"));
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        // What it refers to paints with its own styles, inheriting the rest from the `<use>`.
        let referenced_parent = referenced_node
            .GetParentElement()
            .and_then(|parent| parent.style_without_reflow());
        if let Some(parent) = referenced_parent {
            Self::inline_paint_styles(
                cx,
                referenced_node,
                &cloned_node,
                Some(&parent),
                &mut DefaultHasher::new(),
            );
        }
        let _ = root_node.AppendChild(cx, &cloned_node);
    }

    fn invalidate_cached_serialized_subtree_and_rasterization_result(&self, no_gc: &NoGC) {
        let owner_window = self.owner_window();
        owner_window
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        if let Some(Ok(url)) = &*self.cached_serialized_data_url.borrow() {
            owner_window.layout_mut().remove_cached_image(url);
            owner_window.image_cache().evict_completed_image(
                url,
                owner_window.origin().immutable(),
                &None,
            );
        }

        *self.cached_serialized_data_url.borrow_mut() = None;
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }
}

/// `style_identity` of each styled element below `node`, in tree order, as serializing visits them.
fn descendant_styles(node: LayoutDom<'_, Node>, hasher: &mut DefaultHasher) {
    let mut child = node.first_child_ref();
    while let Some(node) = child {
        if let Some(element) = node.downcast::<Element>() &&
            let Some(data) = element.style_data() &&
            let Some(style) = data.element_data.borrow().styles.get_primary()
        {
            style_identity(style, hasher);
            descendant_styles(node, hasher);
        }
        child = node.next_sibling_ref();
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box = element.get_attr_for_layout(&ns!(), &local_name!("viewBox"));
        // If the root's painting styles changed since serialization, report the image as not
        // serialized, so that layout asks for it again (with the new styles).
        let current_paint = element.style_data().and_then(|data| {
            data.element_data
                .borrow()
                .styles
                .get_primary()
                .map(|style| {
                    let mut descendants = DefaultHasher::new();
                    descendant_styles(self.upcast::<Node>(), &mut descendants);
                    (root_paint(style), descendants.finish())
                })
        });
        let source = self.unsafe_get().cached_serialized_data_url.borrow().clone();
        let source = match source {
            Some(Ok(_)) if *self.unsafe_get().serialized_paint.borrow() != current_paint => None,
            source => source,
        };
        SVGElementData {
            source,
            width,
            height,
            view_box,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}
