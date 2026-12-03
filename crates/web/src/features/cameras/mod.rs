//! Camera management: list, add/edit form, details, and the camera widgets
//! other features reuse.

mod details;
mod form;
pub(crate) mod labels;
mod list;
mod mutations;
mod widgets;

use std::collections::HashMap;

use leptos::prelude::*;

pub use details::CameraDetailsPage;
pub use form::CameraFormPage;
pub use list::CamerasPage;
pub use widgets::{CameraCard, CameraPreview, NoCameras, PtzPad, RecordButton};

use crate::api::Camera;

/// Reactive per-camera signal backed by a map memo, retaining the last known
/// value while an item is being removed from a `<For>` keyed by `c.id`.
pub fn camera_signal(id: String, by_id: Memo<HashMap<String, Camera>>, initial: Camera) -> Signal<Camera> {
    let last = StoredValue::new(initial);
    Memo::new(move |_| {
        if let Some(found) = by_id.with(|m| m.get(&id).cloned()) {
            last.set_value(found.clone());
            found
        } else {
            last.get_value()
        }
    })
    .into()
}
