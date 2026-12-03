use leptos::prelude::*;
use leptos_router::components::A;

use super::actions_menu::ActionsMenu;
use super::preview::CameraPreview;
use super::record_button::RecordButton;
use crate::api::{Camera, CameraStatus};
use crate::features::cameras::labels;
use crate::features::events;
use crate::format;
use crate::ui::{Badge, I, Icon};

/// Overview card: identity, live preview, key settings, quick actions.
/// Mounted stably by camera ID; all fields update reactively so open menus,
/// dialogs and `IntersectionObserver`s stay intact across refreshes.
#[component]
pub fn CameraCard(#[prop(into)] camera: Signal<Camera>) -> impl IntoView {
    let id = camera.with_untracked(|c| c.id.clone());
    let href = format!("/cameras/{id}");
    let frame = NodeRef::<leptos::html::Div>::new();
    let on_screen = crate::ui::use_on_screen(frame);

    let name = Memo::new(move |_| camera.with(|c| c.name.clone()));
    let open_label = Signal::derive(move || format!("Open {}", name.get()));
    let tone = Signal::derive(move || camera.with(|c| labels::connection(c).0));
    let status = Signal::derive(move || camera.with(|c| labels::connection(c).1));
    let host = Memo::new(move |_| camera.with(|c| c.host.clone()));
    let enabled = Memo::new(move |_| camera.with(|c| c.enabled));
    let motion_on = Memo::new(move |_| camera.with(|c| c.motion.enabled));
    let mode = Memo::new(move |_| camera.with(|c| labels::mode_tag(c.recording.mode)));
    let recording = Memo::new(move |_| camera.with(|c| c.recording_active));
    let reason = Memo::new(move |_| camera.with(|c| c.recording_reason));
    let can_record = Memo::new(move |_| camera.with(|c| c.enabled && c.status == CameraStatus::Online));
    let last_event = Memo::new(move |_| {
        camera.with(|c| {
            c.last_event
                .as_ref()
                .map(|e| format!("{} · {}", events::title(e.kind), format::relative(e.time)))
                .unwrap_or_else(|| "None yet".into())
        })
    });

    view! {
        <article class="cam-card">
            <header class="cam-card__head">
                <A href=href.clone() attr:class="cam-card__name truncate">{move || name.get()}</A>
                <Badge tone label=status dot=true />
            </header>

            <A href=href.clone() attr:class="cam-card__preview" attr:aria-label=open_label>
                // Live video only while the card can be seen (dashboards and
                // long camera lists would otherwise stream every camera).
                <div class="cam-card__frame" node_ref=frame>
                    {move || if on_screen.get() {
                        view! { <CameraPreview camera substream=true /> }.into_any()
                    } else {
                        view! { <div class="preview"></div> }.into_any()
                    }}
                </div>
            </A>

            <dl class="cam-card__facts">
                <div class="fact fact--wide">
                    <dt>"Host"</dt>
                    <dd class="mono">{move || host.get()}</dd>
                </div>
                <div class="fact">
                    <dt>"Motion detection"</dt>
                    <dd class:fact--on=move || motion_on.get()>{move || if motion_on.get() { "ON" } else { "OFF" }}</dd>
                </div>
                <div class="fact">
                    <dt>"Recording mode"</dt>
                    <dd>{move || mode.get()}</dd>
                </div>
                <div class="fact fact--wide">
                    <dt>"Last event"</dt>
                    <dd class="truncate">{move || last_event.get()}</dd>
                </div>
            </dl>

            <footer class="cam-card__actions">
                <A href=href attr:class="btn btn--sm btn--secondary">
                    <Icon icon=I::MonitorPlay class="icon icon--sm" />"Live"
                </A>
                <RecordButton camera_id=id.clone() recording reason available=can_record />
                <span class="cam-card__spacer"></span>
                <ActionsMenu camera_id=id camera_name=name enabled />
            </footer>
        </article>
    }
}
