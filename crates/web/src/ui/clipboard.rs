//! Copy text to the system clipboard.

use wasm_bindgen_futures::JsFuture;

/// Resolves to `true` when the browser accepted the text.
/// Plain HTTP LAN pages have no `navigator.clipboard` (non-secure context);
/// check before calling so WASM never throws a TypeError.
pub async fn copy(text: &str) -> bool {
    let Some(window) = web_sys::window() else { return false };
    let clipboard = window.navigator().clipboard();
    if clipboard.is_undefined() || clipboard.is_null() {
        return false;
    }
    JsFuture::from(clipboard.write_text(text)).await.is_ok()
}
