/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The Popover API: <https://html.spec.whatwg.org/multipage/#the-popover-attribute>.
//!
//! Not implemented: the top layer (`:popover-open` is `position: fixed` with the highest
//! `z-index` in the UA stylesheet, which a transformed or clipping ancestor can still affect),
//! `::backdrop`, anchor positioning, and the separate list for `hint` popovers (they behave as
//! `auto` ones).

use std::rc::Rc;

use html5ever::{LocalName, local_name, ns};
use js::context::{JSContext, NoGC};
use script_bindings::inheritance::Castable;
use stylo_dom::ElementState;

use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::closewatcher::internalclosewatcher::{InternalCloseWatcher, InternalCloseWatcherOwner};
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::toggleevent::ToggleEvent;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::focus::FocusTrigger;
use crate::dom::node::{Node, NodeTraits};

/// <https://html.spec.whatwg.org/multipage/#attr-popover>
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopoverState {
    None,
    Auto,
    Manual,
    Hint,
}

impl PopoverState {
    fn from_value(value: Option<&str>) -> Self {
        match value {
            None => Self::None,
            Some(v) if v.is_empty() || v.eq_ignore_ascii_case("auto") => Self::Auto,
            Some(v) if v.eq_ignore_ascii_case("hint") => Self::Hint,
            Some(_) => Self::Manual,
        }
    }

    /// `auto` and `hint` popovers share the showing auto popover list (hints always above the
    /// auto popovers, since showing an auto popover closes them), close each other and are light
    /// dismissed.
    fn is_auto_like(self) -> bool {
        matches!(self, Self::Auto | Self::Hint)
    }
}

/// The per-element popover state, allocated the first time an element is shown as a popover.
#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct PopoverData {
    /// <https://html.spec.whatwg.org/multipage/#popover-invoker>
    invoker: Option<Dom<HTMLElement>>,
    /// <https://html.spec.whatwg.org/multipage/#popover-close-watcher>
    #[conditional_malloc_size_of]
    close_watcher: Option<Rc<InternalCloseWatcher>>,
    /// <https://html.spec.whatwg.org/multipage/#popover-previously-focused-element>
    previously_focused: Option<Dom<Element>>,
    /// <https://html.spec.whatwg.org/multipage/#popover-showing-or-hiding>
    showing_or_hiding: bool,
    /// <https://html.spec.whatwg.org/multipage/#popover-toggle-task-tracker>: the old state of a
    /// queued toggle event, and a counter that makes earlier queued tasks stand down.
    #[ignore_malloc_size_of = "static strings"]
    toggle_task_old_state: Option<&'static str>,
    toggle_task_generation: u64,
    /// The element `popoverTargetElement` was set to (a button's explicit popover target).
    pub(crate) explicit_target: Option<Dom<Element>>,
}

pub(crate) const POPOVER: LocalName = local_name!("popover");

impl HTMLElement {
    pub(crate) fn popover_state(&self) -> PopoverState {
        PopoverState::from_value(
            self.upcast::<Element>()
                .get_attribute_string_value(&POPOVER)
                .as_deref(),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#popover-showing-state>
    pub(crate) fn is_popover_showing(&self) -> bool {
        self.upcast::<Element>()
            .state()
            .contains(ElementState::POPOVER_OPEN)
    }

    fn with_popover_data<R>(&self, f: impl FnOnce(&mut PopoverData) -> R) -> R {
        let mut data = self.popover_data().borrow_mut();
        f(data.get_or_insert_with(Box::default))
    }

    /// The `popover` IDL attribute: the attribute's state as a keyword, or null.
    pub(crate) fn popover_idl_value(&self) -> Option<DOMString> {
        match self.popover_state() {
            PopoverState::None => None,
            PopoverState::Auto => Some(DOMString::from_static("auto")),
            PopoverState::Manual => Some(DOMString::from_static("manual")),
            PopoverState::Hint => Some(DOMString::from_static("hint")),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#check-popover-validity>
    fn check_popover_validity(
        &self,
        expected_to_be_showing: bool,
        throw_exceptions: bool,
        expected_document: Option<&Document>,
    ) -> Fallible<bool> {
        // Step 1. If element's popover attribute is in the No Popover state, then throw a
        // "NotSupportedError" DOMException if throwExceptions is true, and return false.
        if self.popover_state() == PopoverState::None {
            if throw_exceptions {
                return Err(Error::NotSupported(Some(
                    "The element doesn't have a popover attribute.".into(),
                )));
            }
            return Ok(false);
        }
        // Step 2. If the element isn't in the expected showing state, return false.
        if expected_to_be_showing != self.is_popover_showing() {
            return Ok(false);
        }
        // Step 3. Not connected, document not fully active, another document, or a modal
        // dialog: throw an "InvalidStateError" DOMException if throwExceptions, return false.
        let node = self.upcast::<Node>();
        let document = self.owner_document();
        let invalid = !node.is_connected() ||
            !document.is_fully_active() ||
            expected_document.is_some_and(|expected| *expected != *document) ||
            self.upcast::<Element>().state().contains(ElementState::MODAL);
        if invalid {
            if throw_exceptions {
                return Err(Error::InvalidState(Some(
                    "The popover isn't connected, or is a modal dialog.".into(),
                )));
            }
            return Ok(false);
        }
        // Step 4. Return true.
        Ok(true)
    }

    fn fire_beforetoggle(
        &self,
        cx: &mut JSContext,
        opening: bool,
        source: Option<&HTMLElement>,
    ) -> bool {
        let (old_state, new_state) = if opening {
            ("closed", "open")
        } else {
            ("open", "closed")
        };
        let event = ToggleEvent::new(
            cx,
            &self.owner_window(),
            atom!("beforetoggle"),
            EventBubbles::DoesNotBubble,
            if opening {
                EventCancelable::Cancelable
            } else {
                EventCancelable::NotCancelable
            },
            DOMString::from_static(old_state),
            DOMString::from_static(new_state),
            source.map(|s| s.upcast::<Element>()),
        );
        event.upcast::<Event>().fire(cx, self.upcast::<EventTarget>())
    }

    /// <https://html.spec.whatwg.org/multipage/#queue-a-popover-toggle-event-task>
    fn queue_popover_toggle_event_task(
        &self,
        old_state: &'static str,
        new_state: &'static str,
        source: Option<&HTMLElement>,
    ) {
        // Step 1. If a toggle task is already queued, keep its old state and cancel it.
        let (old_state, generation) = self.with_popover_data(|data| {
            let old_state = data.toggle_task_old_state.unwrap_or(old_state);
            data.toggle_task_old_state = Some(old_state);
            data.toggle_task_generation += 1;
            (old_state, data.toggle_task_generation)
        });
        // Step 2. Queue an element task on the DOM manipulation task source to fire toggle.
        let this = Trusted::new(self);
        let source = source.map(Trusted::new);
        self.owner_global()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(fire_popover_toggle_event: move |cx| {
                let this = this.root();
                let current = this.with_popover_data(|data| {
                    let current = data.toggle_task_generation == generation;
                    if current {
                        data.toggle_task_old_state = None;
                    }
                    current
                });
                if !current {
                    return;
                }
                let source = source.map(|s| s.root());
                let event = ToggleEvent::new(
                    cx,
                    &this.owner_window(),
                    atom!("toggle"),
                    EventBubbles::DoesNotBubble,
                    EventCancelable::NotCancelable,
                    DOMString::from_static(old_state),
                    DOMString::from_static(new_state),
                    source.as_deref().map(|s| s.upcast::<Element>()),
                );
                event.upcast::<Event>().fire(cx, this.upcast::<EventTarget>());
            }));
    }

    /// <https://html.spec.whatwg.org/multipage/#show-popover>
    pub(crate) fn show_popover(
        &self,
        cx: &mut JSContext,
        throw_exceptions: bool,
        source: Option<&HTMLElement>,
    ) -> ErrorResult {
        // Step 1. If check popover validity given element, false, throwExceptions and null is
        // false, then return.
        if !self.check_popover_validity(false, throw_exceptions, None)? {
            return Ok(());
        }
        // Step 2. Let document be element's node document.
        let document = self.owner_document();
        // Step 5. Let originalType be element's popover attribute's state.
        let original_type = self.popover_state();
        // Step 7. Fire beforetoggle (cancelable, closed → open); if canceled, return.
        if !self.fire_beforetoggle(cx, true, source) {
            return Ok(());
        }
        // Step 8. Check validity again (an event listener may have changed things).
        if !self.check_popover_validity(false, throw_exceptions, Some(&document))? {
            return Ok(());
        }
        let mut should_restore_focus = false;
        if original_type.is_auto_like() {
            // Step 10.2. Hide the popovers that aren't this one's ancestors. A hint popover
            // leaves the auto popovers open (a tooltip over a menu) and closes the other hints,
            // unless it was opened from inside one; an auto popover closes the hints first.
            if original_type == PopoverState::Hint {
                match self.topmost_popover_ancestor(source) {
                    Some(ancestor) if ancestor.popover_state() == PopoverState::Hint => {
                        document.hide_all_popovers_until(cx, Some(&ancestor), false, true);
                    },
                    _ => document.hide_hint_popovers(cx),
                }
            } else {
                document.hide_hint_popovers(cx);
                let ancestor = self.topmost_popover_ancestor(source);
                document.hide_all_popovers_until(cx, ancestor.as_deref(), false, true);
            }
            // Step 10.3. If the popover changed type meanwhile, throw or return.
            if self.popover_state() != original_type {
                if throw_exceptions {
                    return Err(Error::InvalidState(Some(
                        "The popover attribute changed while showing the popover.".into(),
                    )));
                }
                return Ok(());
            }
            // Step 10.4. Check validity again.
            if !self.check_popover_validity(false, throw_exceptions, Some(&document))? {
                return Ok(());
            }
            // Step 10.6. Restore focus when an auto popover hides.
            should_restore_focus = true;
        }
        // Step 12. Remember what had focus, to give it back when the popover hides.
        let previously_focused = should_restore_focus
            .then(|| {
                document
                    .focus_handler()
                    .focused_area()
                    .element()
                    .map(Dom::from_ref)
            })
            .flatten();
        // Step 13–14. Add to the showing auto popover list and set up a close watcher (Escape).
        let close_watcher = original_type.is_auto_like().then(|| {
            document.add_showing_auto_popover(cx.no_gc(), self);
            InternalCloseWatcher::establish(
                cx.no_gc(),
                &self.owner_window(),
                &InternalCloseWatcherOwner::Popover(Dom::from_ref(self)),
            )
        });
        self.with_popover_data(|data| {
            data.previously_focused = previously_focused;
            data.close_watcher = close_watcher;
            // Step 16. Set element's popover invoker to source.
            data.invoker = source.map(Dom::from_ref);
        });
        // Step 14. Add element to the top layer.
        document.add_to_top_layer(cx.no_gc(), self.upcast());
        // Step 15. Set element's popover visibility state to showing.
        self.upcast::<Element>()
            .set_state(cx.no_gc(), ElementState::POPOVER_OPEN, true);
        // Step 18. Run the popover focusing steps given element.
        self.run_popover_focusing_steps(cx);
        // Step 20. Queue a popover toggle event task given element, "closed", "open" and source.
        self.queue_popover_toggle_event_task("closed", "open", source);
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#popover-focusing-steps>
    fn run_popover_focusing_steps(&self, cx: &mut JSContext) {
        let autofocus = LocalName::from("autofocus");
        let element = self.upcast::<Element>();
        let control = if element.has_attribute(&autofocus) {
            Some(DomRoot::from_ref(element))
        } else {
            self.upcast::<Node>()
                .traverse_preorder(ShadowIncluding::No)
                .skip(1)
                .filter_map(DomRoot::downcast::<Element>)
                .find(|e| e.has_attribute(&autofocus))
        };
        if let Some(control) = control {
            control
                .upcast::<Node>()
                .run_the_focusing_steps(cx, None, FocusTrigger::Script);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#hide-popover-algorithm>
    pub(crate) fn hide_popover(
        &self,
        cx: &mut JSContext,
        focus_previous_element: bool,
        fire_events: bool,
        throw_exceptions: bool,
        source: Option<&HTMLElement>,
    ) -> ErrorResult {
        // Step 1. If check popover validity given element, true, throwExceptions and null is
        // false, then return.
        if !self.check_popover_validity(true, throw_exceptions, None)? {
            return Ok(());
        }
        // Step 2. Let document be element's node document.
        let document = self.owner_document();
        // Step 3–5. A nested hide doesn't fire events.
        let nested_hide = self.with_popover_data(|data| {
            std::mem::replace(&mut data.showing_or_hiding, true)
        });
        let fire_events = fire_events && !nested_hide;
        let result = self.hide_popover_steps(cx, &document, focus_previous_element, fire_events, throw_exceptions, source);
        // Step 6 (cleanup). Set element's popover showing or hiding to false.
        if !nested_hide {
            self.with_popover_data(|data| data.showing_or_hiding = false);
        }
        result
    }

    fn hide_popover_steps(
        &self,
        cx: &mut JSContext,
        document: &Document,
        focus_previous_element: bool,
        fire_events: bool,
        throw_exceptions: bool,
        source: Option<&HTMLElement>,
    ) -> ErrorResult {
        // Step 7. For an auto popover, first hide the popovers opened after it.
        if self.popover_state().is_auto_like() {
            document.hide_all_popovers_until(cx, Some(self), focus_previous_element, fire_events);
            if !self.check_popover_validity(true, throw_exceptions, None)? {
                return Ok(());
            }
        }
        // Step 8. Let autoPopoverListContainsElement be whether the list contains element.
        let in_auto_list = document.showing_auto_popovers_contains(self);
        // Step 9. Fire beforetoggle (open → closed), then hide anything a listener opened.
        if fire_events {
            self.fire_beforetoggle(cx, false, source);
            if in_auto_list && !document.is_last_showing_auto_popover(self) {
                document.hide_all_popovers_until(cx, Some(self), focus_previous_element, false);
            }
            if !self.check_popover_validity(true, throw_exceptions, None)? {
                return Ok(());
            }
        }
        // Step 10–11. Remove it from the list, and destroy its close watcher.
        document.remove_showing_auto_popover(cx.no_gc(), self);
        let (close_watcher, previously_focused) = self.with_popover_data(|data| {
            // Step 12. Set element's popover invoker to null.
            data.invoker = None;
            (data.close_watcher.take(), data.previously_focused.take())
        });
        if let Some(close_watcher) = close_watcher {
            close_watcher.destroy(cx.no_gc());
        }
        // Step 13. Request an element to be removed from the top layer given element (it stays
        // while an `overlay` transition runs).
        document.request_top_layer_removal(cx.no_gc(), self.upcast());
        // Step 14. Set element's popover visibility state to hidden.
        self.upcast::<Element>()
            .set_state(cx.no_gc(), ElementState::POPOVER_OPEN, false);
        // Step 15. If fireEvents, queue a popover toggle event task ("open", "closed").
        if fire_events {
            self.queue_popover_toggle_event_task("open", "closed", source);
        }
        // Step 16–17. Give focus back if it was inside the popover.
        if let Some(previous) = previously_focused.filter(|_| focus_previous_element) {
            let focus_inside = document
                .focus_handler()
                .focused_area()
                .element()
                .is_some_and(|focused| {
                    self.upcast::<Node>()
                        .is_shadow_including_inclusive_ancestor_of(focused.upcast::<Node>())
                });
            if focus_inside {
                previous
                    .upcast::<Node>()
                    .run_the_focusing_steps(cx, None, FocusTrigger::Script);
            }
        }
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-togglepopover>
    pub(crate) fn toggle_popover(
        &self,
        cx: &mut JSContext,
        force: Option<bool>,
        source: Option<&HTMLElement>,
    ) -> Fallible<bool> {
        let showing = self.is_popover_showing();
        // Step 4. If element is showing and force is not true, hide it.
        if showing && force != Some(true) {
            self.hide_popover(cx, true, true, true, None)?;
        }
        // Step 5. Otherwise, if force is not false, show it.
        else if !showing && force != Some(false) {
            self.show_popover(cx, true, source)?;
        }
        // Step 6. If check popover validity given element, false, false and null is true,
        // return false; otherwise return true (the popover is showing).
        Ok(!self.check_popover_validity(false, false, None)?)
    }

    /// <https://html.spec.whatwg.org/multipage/#nearest-inclusive-open-popover>: the nearest
    /// showing auto popover that is `node` or an ancestor of it.
    fn nearest_inclusive_open_popover(node: &Node) -> Option<DomRoot<HTMLElement>> {
        node.inclusive_ancestors(ShadowIncluding::Yes)
            .filter_map(DomRoot::downcast::<HTMLElement>)
            .find(|e| e.popover_state().is_auto_like() && e.is_popover_showing())
    }

    /// <https://html.spec.whatwg.org/multipage/#nearest-inclusive-target-popover-for-invoker>:
    /// the showing auto popover a button at or above `node` targets.
    fn nearest_inclusive_target_popover_for_invoker(no_gc: &NoGC, node: &Node) -> Option<DomRoot<HTMLElement>> {
        node.inclusive_ancestors(ShadowIncluding::Yes)
            .filter_map(DomRoot::downcast::<HTMLElement>)
            .find_map(|e| {
                e.popover_target_element(no_gc)
                    .or_else(|| e.command_popover_target(no_gc))
                    .filter(|p| p.popover_state().is_auto_like() && p.is_popover_showing())
            })
    }

    /// The popover a `commandfor` button with a popover command (`toggle-popover`, …) controls.
    /// Such a button counts as the popover's invoker for light dismiss, like a `popovertarget`
    /// one, so pressing it to close the popover doesn't first light-dismiss it.
    fn command_popover_target(&self, no_gc: &NoGC) -> Option<DomRoot<HTMLElement>> {
        use crate::dom::html::form_controls::htmlbuttonelement::HTMLButtonElement;
        let element = self.upcast::<Element>();
        if !self.is::<HTMLButtonElement>() || element.is_actually_disabled() {
            return None;
        }
        let command = element.get_string_attribute(&local_name!("command"));
        if !["toggle-popover", "show-popover", "hide-popover"]
            .iter()
            .any(|c| command.eq_ignore_ascii_case(c))
        {
            return None;
        }
        let target = idref_target(no_gc, element, &local_name!("commandfor"))?;
        let target = DomRoot::downcast::<HTMLElement>(target)?;
        (target.popover_state() != PopoverState::None).then_some(target)
    }

    /// <https://html.spec.whatwg.org/multipage/#topmost-popover-ancestor>
    fn topmost_popover_ancestor(&self, invoker: Option<&HTMLElement>) -> Option<DomRoot<HTMLElement>> {
        let document = self.owner_document();
        let mut topmost: Option<(usize, DomRoot<HTMLElement>)> = None;
        let mut check = |candidate: Option<&Node>| {
            let Some(candidate) = candidate else { return };
            let Some(ancestor) = Self::nearest_inclusive_open_popover(candidate) else {
                return;
            };
            if &*ancestor == self {
                return;
            }
            let Some(position) = document.showing_auto_popover_position(&ancestor) else {
                return;
            };
            if topmost.as_ref().is_none_or(|(top, _)| *top < position) {
                topmost = Some((position, ancestor));
            }
        };
        let parent = self.upcast::<Node>().inclusive_ancestors(ShadowIncluding::Yes).nth(1);
        check(parent.as_deref());
        check(invoker.map(|i| i.upcast::<Node>()));
        topmost.map(|(_, popover)| popover)
    }

    /// <https://html.spec.whatwg.org/multipage/#topmost-clicked-popover>
    pub(crate) fn topmost_clicked_popover(no_gc: &NoGC, node: &Node) -> Option<DomRoot<HTMLElement>> {
        let clicked = Self::nearest_inclusive_open_popover(node);
        let invoker_popover = Self::nearest_inclusive_target_popover_for_invoker(no_gc, node);
        let document = node.owner_doc();
        let position = |p: &Option<DomRoot<HTMLElement>>| {
            p.as_ref()
                .and_then(|p| document.showing_auto_popover_position(p))
        };
        if position(&clicked) >= position(&invoker_popover) {
            clicked
        } else {
            invoker_popover
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#popover-target-element>: the popover a button
    /// shows and hides (`popovertarget`).
    pub(crate) fn popover_target_element(&self, no_gc: &NoGC) -> Option<DomRoot<HTMLElement>> {
        use crate::dom::html::form_controls::htmlbuttonelement::HTMLButtonElement;
        use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
        use crate::dom::html::form_controls::input_type::InputType;
        use crate::dom::html::htmlformelement::FormControl;
        let element = self.upcast::<Element>();
        // Step 1. If node is not a button, then return null.
        let (is_submit, has_form_owner) = if let Some(button) = self.downcast::<HTMLButtonElement>() {
            (button.is_submit_button(), button.form_owner().is_some())
        } else if let Some(input) = self.downcast::<HTMLInputElement>() {
            let is_button = matches!(
                *input.input_type(),
                InputType::Submit(_) | InputType::Reset(_) | InputType::Button(_) | InputType::Image(_)
            );
            if !is_button {
                return None;
            }
            (input.is_submit_button(), input.form_owner().is_some())
        } else {
            return None;
        };
        // Step 2. If node is disabled, then return null.
        if element.is_actually_disabled() {
            return None;
        }
        // Step 3. If node has a form owner and node is a submit button, then return null.
        if is_submit && has_form_owner {
            return None;
        }
        // Step 4–5. The element `popovertarget` refers to, if it is a popover.
        let explicit = self
            .popover_data()
            .borrow()
            .as_ref()
            .and_then(|data| data.explicit_target.as_deref().map(DomRoot::from_ref));
        let target = explicit.or_else(|| idref_target(no_gc, element, &local_name!("popovertarget")))?;
        let target = DomRoot::downcast::<HTMLElement>(target)?;
        (target.popover_state() != PopoverState::None).then_some(target)
    }

    /// <https://html.spec.whatwg.org/multipage/#popover-target-attribute-activation-behavior>
    pub(crate) fn popover_target_attribute_activation_behavior(
        &self,
        cx: &mut JSContext,
        event_target: &EventTarget,
    ) {
        // Step 2. Let popover be node's popover target element; if null, return.
        let Some(popover) = self.popover_target_element(cx.no_gc()) else {
            return;
        };
        // Step 3. A button inside its own popover doesn't toggle it from inside.
        if let Some(target_node) = event_target.downcast::<Node>() &&
            popover
                .upcast::<Node>()
                .is_shadow_including_inclusive_ancestor_of(target_node) &&
            self.upcast::<Node>()
                .is_shadow_including_inclusive_ancestor_of(popover.upcast::<Node>())
        {
            return;
        }
        let action = self.popover_target_action();
        // Step 4. If popover is showing and the action isn't "show", hide it.
        if popover.is_popover_showing() && action != "show" {
            let _ = popover.hide_popover(cx, true, true, false, Some(self));
        }
        // Step 5. Otherwise, if it is hidden and the action isn't "hide", show it.
        else if !popover.is_popover_showing() && action != "hide" {
            let _ = popover.show_popover(cx, false, Some(self));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#attr-popovertargetaction>: "toggle", "show" or
    /// "hide" (invalid and missing values are "toggle").
    pub(crate) fn popover_target_action(&self) -> &'static str {
        let value = self
            .upcast::<Element>()
            .get_attribute_string_value(&local_name!("popovertargetaction"))
            .unwrap_or_default();
        if value.eq_ignore_ascii_case("show") {
            "show"
        } else if value.eq_ignore_ascii_case("hide") {
            "hide"
        } else {
            "toggle"
        }
    }

    /// The popover attribute changed: a showing popover whose type changed is hidden.
    pub(crate) fn popover_attribute_mutated(&self, cx: &mut JSContext, old_value: Option<&str>) {
        if self.is_popover_showing() && PopoverState::from_value(old_value) != self.popover_state() {
            let _ = self.hide_popover(cx, true, true, false, None);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#node-remove-ext>: a removed popover is hidden.
    /// It is no longer connected, so it is hidden directly, without events or focus changes.
    pub(crate) fn popover_removed(&self, cx: &mut JSContext) {
        if !self.is_popover_showing() {
            return;
        }
        let document = self.owner_document();
        document.remove_showing_auto_popover(cx.no_gc(), self);
        document.remove_from_top_layer(cx.no_gc(), self.upcast());
        let close_watcher = self.with_popover_data(|data| {
            data.invoker = None;
            data.previously_focused = None;
            data.close_watcher.take()
        });
        if let Some(close_watcher) = close_watcher {
            close_watcher.destroy(cx.no_gc());
        }
        self.upcast::<Element>()
            .set_state(cx.no_gc(), ElementState::POPOVER_OPEN, false);
    }

    /// `popoverTargetElement`: the explicitly set element, or the one `popovertarget` names.
    pub(crate) fn popover_target_element_idl(&self, no_gc: &NoGC) -> Option<DomRoot<Element>> {
        let explicit = self
            .popover_data()
            .borrow()
            .as_ref()
            .and_then(|data| data.explicit_target.as_deref().map(DomRoot::from_ref));
        explicit.or_else(|| idref_target(no_gc, self.upcast::<Element>(), &local_name!("popovertarget")))
    }

    /// Setting `popoverTargetElement`: the attribute becomes empty (or is removed) and the
    /// element is remembered.
    pub(crate) fn set_popover_target_element_idl(&self, cx: &mut JSContext, target: Option<&Element>) {
        let element = self.upcast::<Element>();
        match target {
            Some(_) => element.set_string_attribute(cx, &local_name!("popovertarget"), DOMString::new()),
            None => {
                element.remove_attribute(cx, &ns!(), &local_name!("popovertarget"));
            },
        }
        self.with_popover_data(|data| data.explicit_target = target.map(Dom::from_ref));
    }

    /// The popover close watcher's close action (Escape).
    pub(crate) fn popover_close_watcher_close(&self, cx: &mut JSContext) {
        let _ = self.hide_popover(cx, true, true, false, None);
    }
}

impl Document {
    /// <https://html.spec.whatwg.org/multipage/#hide-all-popovers-until> (`None`: the document,
    /// so all auto popovers).
    pub(crate) fn hide_all_popovers_until(
        &self,
        cx: &mut JSContext,
        endpoint: Option<&HTMLElement>,
        focus_previous_element: bool,
        mut fire_events: bool,
    ) {
        // Step 1. If endpoint is an HTML element that isn't showing, then return.
        if endpoint.is_some_and(|e| !e.is_popover_showing()) {
            return;
        }
        let close_all = |cx: &mut JSContext, fire_events: bool| {
            // Hide the last auto popover until none is left (bounded, in case one won't hide).
            for _ in 0..self.showing_auto_popovers_len() {
                let Some(last) = self.last_showing_auto_popover() else { break };
                let _ = last.hide_popover(cx, focus_previous_element, fire_events, false, None);
            }
        };
        let Some(endpoint) = endpoint else {
            close_all(cx, fire_events);
            return;
        };
        loop {
            // Find the first popover after endpoint in the list.
            let list = self.showing_auto_popovers();
            let Some(position) = list.iter().position(|p| **p == *endpoint) else {
                // Endpoint isn't an auto popover in the list: hide them all.
                close_all(cx, fire_events);
                return;
            };
            let Some(last_to_hide) = list.get(position + 1).cloned() else {
                return;
            };
            // Hide from the end of the list until lastToHide is hidden.
            for _ in 0..list.len() {
                if !last_to_hide.is_popover_showing() {
                    break;
                }
                let Some(last) = self.last_showing_auto_popover() else { break };
                let _ = last.hide_popover(cx, focus_previous_element, fire_events, false, None);
            }
            // A listener may have shown more popovers after endpoint: repeat without events.
            let repeat = self.showing_auto_popovers_contains(endpoint) &&
                !self.is_last_showing_auto_popover(endpoint);
            if !repeat {
                return;
            }
            fire_events = false;
        }
    }

    /// Hide the showing hint popovers (they are at the top of the showing auto popover list).
    pub(crate) fn hide_hint_popovers(&self, cx: &mut JSContext) {
        for _ in 0..self.showing_auto_popovers_len() {
            let Some(last) = self.last_showing_auto_popover() else { break };
            if last.popover_state() != PopoverState::Hint {
                break;
            }
            let _ = last.hide_popover(cx, false, true, false, None);
            if last.is_popover_showing() {
                break;
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#popover-light-dismiss>: a trusted pointer down
    /// or up at `target`. A press and release outside a popover (or its button) hides the auto
    /// popovers above the one clicked in.
    pub(crate) fn popover_light_dismiss(&self, cx: &mut JSContext, target: &Node, down: bool) {
        if self.showing_auto_popovers_len() == 0 {
            self.set_popover_pointerdown_target(None);
            return;
        }
        let ancestor = HTMLElement::topmost_clicked_popover(cx.no_gc(), target);
        if down {
            self.set_popover_pointerdown_target(Some(ancestor.as_deref()));
            return;
        }
        let same_target = self.take_popover_pointerdown_target() == Some(ancestor.clone());
        if same_target {
            self.hide_all_popovers_until(cx, ancestor.as_deref(), false, true);
        }
    }
}

/// The element in `element`'s tree (document or shadow root) whose id is the attribute's value.
fn idref_target(no_gc: &NoGC, element: &Element, attribute: &LocalName) -> Option<DomRoot<Element>> {
    let id = element.get_attribute_string_value(attribute)?;
    if id.is_empty() {
        return None;
    }
    let node = element.upcast::<Node>();
    if let Some(shadow_root) = node.containing_shadow_root() {
        return shadow_root
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
            .filter_map(DomRoot::downcast::<Element>)
            .find(|e| e.get_attribute_string_value(&local_name!("id")).as_deref() == Some(&*id));
    }
    node.is_connected()
        .then(|| node.owner_doc().get_element_by_id(no_gc, &stylo_atoms::Atom::from(id)))
        .flatten()
}
