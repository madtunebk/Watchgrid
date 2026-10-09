use leptos::ev;
use leptos::html;
use leptos::prelude::*;

/// Floating panel anchored to its parent (`.popover-anchor`). Closes on
/// outside click (via a transparent backdrop) and on Escape. Opens upwards
/// when it would run past the bottom of the window and there is more room
/// above the anchor; taller than the room it gets, it scrolls inside.
#[component]
pub fn Popover(open: RwSignal<bool>, #[prop(default = "")] class: &'static str, children: ChildrenFn) -> impl IntoView {
    let esc = window_event_listener(ev::keydown, move |e| {
        if e.key() == "Escape" {
            open.set(false);
        }
    });
    on_cleanup(move || esc.remove());

    let panel = NodeRef::<html::Div>::new();
    let up = RwSignal::new(false);
    let max_height = RwSignal::new(None::<f64>);
    Effect::new(move |_| {
        if !open.get() {
            up.set(false);
            max_height.set(None);
            return;
        }
        let (Some(el), Some(vh)) = (panel.get(), window().inner_height().ok().and_then(|h| h.as_f64())) else { return };
        let Some(anchor) = el.parent_element().map(|a| a.get_bounding_client_rect()) else { return };
        let panel_rect = el.get_bounding_client_rect();
        let below = vh - anchor.bottom();
        let flip = panel_rect.bottom() > vh && anchor.top() > below;
        // Gap to the anchor plus a margin to the window's edge.
        let room = if flip { anchor.top() } else { below } - 16.0;
        up.set(flip);
        max_height.set((panel_rect.height() > room).then_some(room.max(120.0)));
    });

    view! {
        <Show when=move || open.get()>
            <div class="popover-backdrop" on:click=move |_| open.set(false)></div>
            <div node_ref=panel class=format!("popover {class}") class:popover--up=up
                style:max-height=move || max_height.get().map(|h| format!("{h}px"))
                style:overflow-y=move || max_height.get().map(|_| "auto")>{children()}</div>
        </Show>
    }
}
