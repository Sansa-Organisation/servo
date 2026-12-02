/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Kroma patch: the sizes container queries are evaluated against.
//!
//! Layout records each size container's content-box size after it lays a document out
//! ([`update`]); style reads them back through `TElement::query_container_size` ([`get`]).
//! Keyed by the element's `OpaqueNode`, which both sides already use. Stylo evaluates
//! container queries during style, before layout, so it sees the sizes from the previous
//! layout; layout runs style and layout again when a container's size changed (as Gecko does).

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

use app_units::Au;

/// A container's content-box `(width, height)`; `height` is `None` for `inline-size` containers.
pub type ContainerSize = (Option<Au>, Option<Au>);

static SIZES: LazyLock<RwLock<HashMap<usize, ContainerSize>>> = LazyLock::new(Default::default);

/// The recorded size of the container `node` (its `OpaqueNode` value), if it has been laid out.
pub fn get(node: usize) -> ContainerSize {
    SIZES
        .read()
        .ok()
        .and_then(|sizes| sizes.get(&node).copied())
        .unwrap_or((None, None))
}

/// Forget `removed` and record `sizes` (both keyed by `OpaqueNode` value).
pub fn update(removed: impl IntoIterator<Item = usize>, sizes: impl IntoIterator<Item = (usize, ContainerSize)>) {
    if let Ok(mut map) = SIZES.write() {
        for node in removed {
            map.remove(&node);
        }
        map.extend(sizes);
    }
}
