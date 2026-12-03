/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! HTML drag and drop inside a document:
//! <https://html.spec.whatwg.org/multipage/#drag-and-drop-processing-model>.
//!
//! A primary-button press on a `draggable="true"` element arms an [`HtmlDrag`]. Once the pointer
//! moves past a small threshold, `dragstart` fires at the source. While the button is held, each
//! pointer move fires `drag` at the source, `dragenter`/`dragleave` when the element under the
//! pointer changes, and `dragover` at the current target. Releasing the button fires `drop` at the
//! current target if it accepted the drag, and then `dragend` at the source. Escape cancels.
//!
//! Not covered: dragging to or from other applications, drag images, dragging selections, links
//! and images by default, and the text-field default action of `drop`.

use std::cell::RefCell;
use std::rc::Rc;

use euclid::Point2D;
use html5ever::local_name;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::inheritance::Castable;
use script_traits::ConstellationInputEvent;
use style::Atom;
use style_traits::CSSPixel;

use crate::dom::bindings::codegen::Bindings::DataTransferBinding::DataTransferMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::datatransfer::DataTransfer;
use crate::dom::dragevent::{DragEvent, DragPosition};
use crate::dom::element::Element;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
use crate::dom::html::form_controls::htmltextareaelement::HTMLTextAreaElement;
use crate::dom::inputevent::HitTestResult;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::window::Window;
use crate::drag::drag_data_store::{DragDataStore, Mode};

/// How far (in CSS pixels) the pointer moves with the button held before a drag starts.
const DRAG_THRESHOLD: f32 = 4.0;

/// A drag of a `draggable` element, armed by a mouse press.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct HtmlDrag {
    /// <https://html.spec.whatwg.org/multipage/#source-node>
    source: Dom<Element>,
    /// Where the press happened.
    #[no_trace]
    start: Point2D<f32, CSSPixel>,
    /// Whether `dragstart` has fired and was not canceled.
    started: bool,
    /// <https://html.spec.whatwg.org/multipage/#drag-data-store>. Taken out while an event that
    /// uses it is being dispatched.
    #[no_trace]
    store: Option<DragDataStore>,
    /// <https://html.spec.whatwg.org/multipage/#current-target-element>
    current_target: Option<Dom<Element>>,
    /// <https://html.spec.whatwg.org/multipage/#current-drag-operation>
    operation: &'static str,
    /// The last pointer position, for the events' coordinates.
    #[no_trace]
    position: DragPosition,
}

/// What a mouse move did to the drag.
pub(crate) enum DragMove {
    /// No drag is in progress: handle the move as usual.
    None,
    /// The drag started with this move: the pointer stream should be canceled.
    Started(DomRoot<Element>),
    /// A drag is in progress and handled the move: don't fire mouse events.
    Dragging,
}

/// The nearest `draggable="true"` element at a pressed node, unless the press is in a text field
/// or editable content inside it (which selects text instead).
pub(crate) fn draggable_element_for_press(node: &Node) -> Option<DomRoot<Element>> {
    for element in node
        .inclusive_ancestors(ShadowIncluding::Yes)
        .filter_map(DomRoot::downcast::<Element>)
    {
        let node = element.upcast::<Node>();
        let is_text_field = element.is::<HTMLTextAreaElement>() ||
            element
                .downcast::<HTMLInputElement>()
                .is_some_and(HTMLInputElement::is_textual_or_password);
        if node.is_editable_or_editing_host() || is_text_field {
            return None;
        }
        match element
            .get_attribute_string_value(&local_name!("draggable"))
            .map(|value| value.to_ascii_lowercase())
            .as_deref()
        {
            Some("true") => return Some(element),
            Some("false") => return None,
            _ => {},
        }
    }
    None
}

fn position_from(
    hit_test_result: &HitTestResult,
    input_event: &ConstellationInputEvent,
) -> DragPosition {
    DragPosition {
        client: hit_test_result.point_in_frame.to_i32(),
        page: hit_test_result
            .point_relative_to_initial_containing_block
            .to_i32(),
        modifiers: input_event.active_keyboard_modifiers,
        buttons: input_event.pressed_mouse_buttons,
    }
}

fn element_at(hit_test_result: &HitTestResult) -> Option<DomRoot<Element>> {
    hit_test_result
        .node
        .inclusive_ancestors(ShadowIncluding::Yes)
        .find_map(DomRoot::downcast::<Element>)
}

/// The operation a target that canceled `dragover` or `drop` asked for, if the source allows it.
fn allowed_operation(effect_allowed: &str, drop_effect: &str) -> &'static str {
    let allowed = match effect_allowed {
        "all" | "uninitialized" => &["copy", "link", "move"][..],
        "copyLink" => &["copy", "link"][..],
        "copyMove" => &["copy", "move"][..],
        "linkMove" => &["link", "move"][..],
        "copy" => &["copy"][..],
        "link" => &["link"][..],
        "move" => &["move"][..],
        _ => &[][..],
    };
    allowed
        .iter()
        .find(|operation| **operation == drop_effect)
        .copied()
        .unwrap_or("none")
}

/// The initial `dropEffect` of `dragenter` and `dragover`.
fn initial_drop_effect(effect_allowed: &str) -> &'static str {
    match effect_allowed {
        "copy" | "copyLink" | "copyMove" | "all" | "uninitialized" => "copy",
        "link" | "linkMove" => "link",
        "move" => "move",
        _ => "none",
    }
}

/// Owns the drag state of one document (kept by its `DocumentEventHandler`).
#[derive(Default, JSTraceable, MallocSizeOf)]
pub(crate) struct HtmlDragState(DomRefCell<Option<HtmlDrag>>);

impl HtmlDragState {
    /// Arm a drag of `source` after a press that wasn't canceled.
    pub(crate) fn arm(
        &self,
        source: &Element,
        hit_test_result: &HitTestResult,
        input_event: &ConstellationInputEvent,
    ) {
        *self.0.borrow_mut() = Some(HtmlDrag {
            source: Dom::from_ref(source),
            start: hit_test_result.point_in_frame,
            started: false,
            store: None,
            current_target: None,
            operation: "none",
            position: position_from(hit_test_result, input_event),
        });
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.0.borrow().is_some()
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.0.borrow().as_ref().is_some_and(|drag| drag.started)
    }

    /// Forget a drag that never started (the button went up first).
    pub(crate) fn disarm_if_not_started(&self) {
        let mut drag = self.0.borrow_mut();
        if drag.as_ref().is_some_and(|drag| !drag.started) {
            *drag = None;
        }
    }

    fn source(&self) -> Option<DomRoot<Element>> {
        self.0
            .borrow()
            .as_ref()
            .map(|drag| DomRoot::from_ref(&*drag.source))
    }

    fn current_target(&self) -> Option<DomRoot<Element>> {
        self.0
            .borrow()
            .as_ref()
            .and_then(|drag| drag.current_target.as_deref().map(DomRoot::from_ref))
    }

    fn set_current_target(&self, target: Option<&Element>) {
        if let Some(drag) = self.0.borrow_mut().as_mut() {
            drag.current_target = target.map(Dom::from_ref);
        }
    }

    fn operation(&self) -> &'static str {
        self.0
            .borrow()
            .as_ref()
            .map_or("none", |drag| drag.operation)
    }

    fn set_operation(&self, operation: &'static str) {
        if let Some(drag) = self.0.borrow_mut().as_mut() {
            drag.operation = operation;
        }
    }

    fn allowed_effects(&self) -> String {
        self.0
            .borrow()
            .as_ref()
            .and_then(|drag| drag.store.as_ref())
            .map_or_else(
                || "uninitialized".to_owned(),
                |store| store.allowed_effects_state().to_owned(),
            )
    }

    /// <https://html.spec.whatwg.org/multipage/#fire-a-dnd-event>
    ///
    /// Returns whether the event was not canceled, and the `DataTransfer` it carried.
    fn fire_dnd_event(
        &self,
        cx: &mut JSContext,
        window: &Window,
        name: &'static str,
        target: &EventTarget,
        related_target: Option<&EventTarget>,
        drop_effect: &str,
    ) -> (bool, DomRoot<DataTransfer>) {
        let (mut store, position) = {
            let mut drag = self.0.borrow_mut();
            let Some(drag) = drag.as_mut() else {
                unreachable!("fire_dnd_event without a drag");
            };
            (
                drag.store.take().unwrap_or_else(DragDataStore::new),
                drag.position,
            )
        };

        // Step 3. The drag data store mode: read/write for dragstart, read-only for drop,
        // protected otherwise.
        store.set_mode(match name {
            "dragstart" => Mode::ReadWrite,
            "drop" => Mode::ReadOnly,
            _ => Mode::Protected,
        });
        let effect_allowed = if name == "dragstart" {
            "uninitialized".to_owned()
        } else {
            store.allowed_effects_state().to_owned()
        };

        // Steps 4–7. A new DataTransfer associated with the drag data store.
        let shared_store = Rc::new(RefCell::new(Some(store)));
        let data_transfer = DataTransfer::new(cx, window, Rc::clone(&shared_store));
        data_transfer.set_effects(drop_effect, &effect_allowed);

        let cancelable = if matches!(name, "dragleave" | "dragend") {
            EventCancelable::NotCancelable
        } else {
            EventCancelable::Cancelable
        };
        let event = DragEvent::new_trusted(
            cx,
            window,
            Atom::from(name),
            EventBubbles::Bubbles,
            cancelable,
            &position,
            related_target,
            Some(&data_transfer),
        );
        let not_canceled = event.upcast::<Event>().fire(cx, target);

        // Steps 9–10. Back to protected mode, and break the association with the store.
        let mut store = shared_store
            .borrow_mut()
            .take()
            .unwrap_or_else(DragDataStore::new);
        store.set_mode(Mode::Protected);
        if let Some(drag) = self.0.borrow_mut().as_mut() {
            drag.store = Some(store);
        }
        (not_canceled, data_transfer)
    }

    /// Handle a pointer move. `hit_test_result` is what is under the pointer.
    pub(crate) fn mouse_moved(
        &self,
        cx: &mut JSContext,
        window: &Window,
        hit_test_result: &HitTestResult,
        input_event: &ConstellationInputEvent,
    ) -> DragMove {
        let Some((started, start)) = self
            .0
            .borrow()
            .as_ref()
            .map(|drag| (drag.started, drag.start))
        else {
            return DragMove::None;
        };

        // The button was released without us seeing it (outside the window): cancel.
        if !input_event.primary_button_is_pressed() {
            if started {
                self.cancel(cx, window);
                return DragMove::Dragging;
            }
            *self.0.borrow_mut() = None;
            return DragMove::None;
        }

        if let Some(drag) = self.0.borrow_mut().as_mut() {
            drag.position = position_from(hit_test_result, input_event);
        }

        if !started {
            if start.distance_to(hit_test_result.point_in_frame) < DRAG_THRESHOLD {
                return DragMove::None;
            }
            let Some(source) = self.source() else {
                return DragMove::None;
            };
            // <https://html.spec.whatwg.org/multipage/#drag-and-drop-processing-model> step 9:
            // fire dragstart at the source node; if it's canceled, there is no drag.
            let (not_canceled, data_transfer) =
                self.fire_dnd_event(cx, window, "dragstart", source.upcast(), None, "none");
            if !not_canceled || !self.is_armed() {
                *self.0.borrow_mut() = None;
                return DragMove::None;
            }
            // The allowed effects state is what dragstart left in effectAllowed.
            let effect_allowed = data_transfer.EffectAllowed().to_string();
            if let Some(drag) = self.0.borrow_mut().as_mut() {
                drag.started = true;
                if let Some(store) = drag.store.as_mut() {
                    store.set_allowed_effects_state(effect_allowed);
                }
            }
            // The caller ends the pointer stream, then calls `update` for this move.
            return DragMove::Started(source);
        }

        self.update(cx, window, hit_test_result);
        DragMove::Dragging
    }

    /// One iteration of the drag-and-drop processing model: `drag`, then `dragenter`/`dragleave`
    /// if the target changes, then `dragover`.
    pub(crate) fn update(
        &self,
        cx: &mut JSContext,
        window: &Window,
        hit_test_result: &HitTestResult,
    ) {
        let Some(source) = self.source() else {
            return;
        };

        // Step 1. Fire drag at the source node; if it's canceled, cancel the drag operation.
        let (not_canceled, _) =
            self.fire_dnd_event(cx, window, "drag", source.upcast(), None, "none");
        if !not_canceled {
            self.cancel(cx, window);
            return;
        }
        if !self.is_dragging() {
            return;
        }

        // Step 2. The immediate user selection is the element under the pointer.
        let immediate = element_at(hit_test_result);
        let previous = self.current_target();
        if immediate.as_deref() != previous.as_deref() {
            // Like browsers (and unlike the spec's fallback to the body when dragenter isn't
            // canceled), the element under the pointer becomes the current target, so pages that
            // only cancel dragover accept drops.
            if let Some(immediate) = immediate.as_deref() {
                self.fire_dnd_event(
                    cx,
                    window,
                    "dragenter",
                    immediate.upcast(),
                    previous.as_deref().map(|element| element.upcast()),
                    initial_drop_effect(&self.allowed_effects()),
                );
            }
            self.set_current_target(immediate.as_deref());

            // Step 3. If the current target changed, fire dragleave at the previous one.
            let current = self.current_target();
            if let Some(previous) = previous.as_deref() {
                if current.as_deref() != Some(previous) {
                    self.fire_dnd_event(
                        cx,
                        window,
                        "dragleave",
                        previous.upcast(),
                        current.as_deref().map(|element| element.upcast()),
                        "none",
                    );
                }
            }
        }
        if !self.is_dragging() {
            return;
        }

        // Step 4. Fire dragover at the current target. If it's canceled, the target accepts the
        // operation it asked for in dropEffect (if the source allows it).
        let Some(current) = self.current_target() else {
            self.set_operation("none");
            return;
        };
        let effect_allowed = self.allowed_effects();
        let (not_canceled, data_transfer) = self.fire_dnd_event(
            cx,
            window,
            "dragover",
            current.upcast(),
            None,
            initial_drop_effect(&effect_allowed),
        );
        let operation = if not_canceled {
            "none"
        } else {
            allowed_operation(&effect_allowed, &data_transfer.DropEffect().to_string())
        };
        self.set_operation(operation);
    }

    /// The pointer left the window: nothing in the document is the target any more.
    pub(crate) fn mouse_left(&self, cx: &mut JSContext, window: &Window) {
        if !self.is_dragging() {
            return;
        }
        if let Some(previous) = self.current_target() {
            self.set_current_target(None);
            self.fire_dnd_event(cx, window, "dragleave", previous.upcast(), None, "none");
        }
        self.set_operation("none");
    }

    /// The primary button went up during a drag: drop on the current target if it accepted the
    /// drag, then fire dragend at the source.
    pub(crate) fn mouse_released(
        &self,
        cx: &mut JSContext,
        window: &Window,
        hit_test_result: &HitTestResult,
        input_event: &ConstellationInputEvent,
    ) {
        if let Some(drag) = self.0.borrow_mut().as_mut() {
            drag.position = position_from(hit_test_result, input_event);
        }
        let current = self.current_target();
        let operation = self.operation();
        let mut final_operation = "none";
        if let Some(current) = current.as_deref() {
            if operation == "none" {
                // The drag failed: the target gets dragleave.
                self.fire_dnd_event(cx, window, "dragleave", current.upcast(), None, "none");
            } else {
                // Fire drop. If it's canceled, the drop effect is what the handler left in
                // dropEffect; otherwise (no default action outside text fields) it's none.
                let effect_allowed = self.allowed_effects();
                let (not_canceled, data_transfer) =
                    self.fire_dnd_event(cx, window, "drop", current.upcast(), None, operation);
                if !not_canceled {
                    final_operation =
                        allowed_operation(&effect_allowed, &data_transfer.DropEffect().to_string());
                }
            }
        }
        self.finish(cx, window, final_operation);
    }

    /// Cancel the drag (Escape, or a canceled `drag` event): the current target gets
    /// `dragleave`, and the source `dragend` with no operation.
    pub(crate) fn cancel(&self, cx: &mut JSContext, window: &Window) {
        if !self.is_dragging() {
            *self.0.borrow_mut() = None;
            return;
        }
        if let Some(current) = self.current_target() {
            self.set_current_target(None);
            self.fire_dnd_event(cx, window, "dragleave", current.upcast(), None, "none");
        }
        self.finish(cx, window, "none");
    }

    /// Fire dragend at the source node and forget the drag.
    fn finish(&self, cx: &mut JSContext, window: &Window, operation: &'static str) {
        if let Some(source) = self.source() {
            self.set_operation(operation);
            self.fire_dnd_event(cx, window, "dragend", source.upcast(), None, operation);
        }
        *self.0.borrow_mut() = None;
    }
}
