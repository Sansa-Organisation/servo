/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefMut};
use std::rc::Rc;

use js::context::NoGC;
use script_bindings::cell::DomRefCell;

use crate::dom::internalclosewatcher::InternalCloseWatcher;

/// <https://html.spec.whatwg.org/multipage/#close-watcher-manager>
#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct CloseWatcherManager {
    /// <https://html.spec.whatwg.org/multipage/#close-watcher-manager-groups>
    #[conditional_malloc_size_of]
    groups: DomRefCell<Vec<Vec<Rc<InternalCloseWatcher>>>>,
    /// <https://html.spec.whatwg.org/multipage/#close-watcher-manager-allowed-number-of-groups>
    allowed_number_of_groups: Cell<usize>,
    /// <https://html.spec.whatwg.org/multipage/#close-watcher-manager-next>
    next_user_interaction_allows_a_new_group: Cell<bool>,
}

impl CloseWatcherManager {
    pub(crate) fn new() -> Self {
        Self {
            groups: Default::default(),
            allowed_number_of_groups: Cell::new(1),
            next_user_interaction_allows_a_new_group: Cell::new(true),
        }
    }

    pub(crate) fn groups(&self) -> Ref<'_, Vec<Vec<Rc<InternalCloseWatcher>>>> {
        self.groups.borrow()
    }

    pub(crate) fn groups_mut<'a: 'r, 'no_gc: 'r, 'r>(
        &'a self,
        no_gc: &'no_gc NoGC,
    ) -> RefMut<'r, Vec<Vec<Rc<InternalCloseWatcher>>>> {
        self.groups.safe_borrow_mut(no_gc)
    }

    pub(crate) fn allowed_number_of_groups(&self) -> usize {
        self.allowed_number_of_groups.get()
    }

    pub(crate) fn increment_allowed_number_of_groups(&self) {
        self.allowed_number_of_groups
            .update(|allowed_number_of_groups| allowed_number_of_groups + 1);
    }

    pub(crate) fn next_user_interaction_allows_a_new_group(&self) -> bool {
        self.next_user_interaction_allows_a_new_group.get()
    }

    pub(crate) fn set_next_user_interaction_allows_a_new_group(&self, value: bool) {
        self.next_user_interaction_allows_a_new_group.set(value);
    }

    /// <https://html.spec.whatwg.org/multipage/#process-close-watchers>: run when the user
    /// presses Escape (the close request). Returns whether a close watcher handled it.
    pub(crate) fn process_close_watchers(&self, cx: &mut js::context::JSContext) -> bool {
        // Step 1. Let processedACloseWatcher be false.
        let mut processed = false;
        // Step 2. If window's close watcher manager's groups is not empty:
        let group = self.groups.borrow().last().cloned();
        if let Some(group) = group {
            // Step 2.1–2.2. For each closeWatcher of the last group, in reverse order:
            for close_watcher in group.iter().rev() {
                // Step 2.2.1. If closeWatcher is not active, continue.
                if !close_watcher.is_active() {
                    continue;
                }
                // Step 2.2.2. Set processedACloseWatcher to true.
                processed = true;
                // Step 2.2.3–4. Request to close; stop if it was canceled.
                if !close_watcher.request_to_close(cx, true) {
                    break;
                }
            }
        }
        // Step 3. If the allowed number of groups is greater than 1, decrement it by 1.
        if self.allowed_number_of_groups.get() > 1 {
            self.allowed_number_of_groups.update(|n| n - 1);
        }
        // Step 4. Return processedACloseWatcher.
        processed
    }
}
