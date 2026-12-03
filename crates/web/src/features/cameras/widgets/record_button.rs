//! Manual record toggle. Stays mounted across camera status refreshes and
//! resets `busy` cleanly once the mutation completes.

use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::api::RecordingReason;
use crate::api::session::can_change;
use crate::features::cameras::mutations;
use crate::ui::{I, Icon};

#[component]
pub fn RecordButton(
    camera_id: String,
    #[prop(into)] recording: Signal<bool>,
    /// Why the running clip records (automatic clips aren't stopped here).
    #[prop(default = Signal::stored(None), into)]
    reason: Signal<Option<RecordingReason>>,
    /// False when the camera cannot record (offline / disabled).
    #[prop(into)] available: Signal<bool>,
    #[prop(optional)] compact: bool,
) -> impl IntoView {
    let busy = RwSignal::new(false);
    let failed = RwSignal::new(None::<String>);
    let id = StoredValue::new(camera_id);

    let toggle = move |_| {
        let cam_id = id.get_value();
        let next = !recording.get_untracked();
        busy.set(true);
        failed.set(None);
        spawn_local(async move {
            if let Err(e) = mutations::set_recording(cam_id, next).await {
                let _ = failed.try_set(Some(e.to_string()));
            }
            let _ = busy.try_set(false);
        });
    };

    let auto_kind = Memo::new(move |_| {
        if recording.get() && matches!(reason.get(), Some(RecordingReason::Continuous | RecordingReason::Scheduled)) {
            Some(if reason.get() == Some(RecordingReason::Scheduled) { "scheduled" } else { "continuous" })
        } else {
            None
        }
    });

    view! {
        {move || {
            if let Some(what) = auto_kind.get() {
                return view! {
                    <span class="btn btn--sm btn--record rec-btn rec-btn--auto" role="status"
                        title=format!("Recording automatically ({what}). Change the camera's recording mode to stop it.")>
                        <Icon icon=I::RecordDot class="icon icon--sm rec-btn__icon" />
                        {(!compact).then_some("Auto")}
                    </span>
                }
                .into_any();
            }
            if !can_change() {
                return ().into_any();
            }
            let title = move || {
                failed.get().unwrap_or_else(|| {
                    if !available.get() {
                        "Camera is not online".into()
                    } else if recording.get() {
                        "Stop recording".into()
                    } else {
                        "Start manual recording".into()
                    }
                })
            };
            view! {
                <button
                    class="btn btn--sm rec-btn"
                    class:btn--record=move || recording.get()
                    class:btn--secondary=move || !recording.get()
                    class:rec-btn--error=move || failed.get().is_some()
                    // Stop stays possible when the camera dropped mid-recording.
                    disabled=move || busy.get() || (!recording.get() && !available.get())
                    aria-pressed=move || recording.get().to_string()
                    title=title
                    on:click=toggle
                >
                    {move || if recording.get() {
                        view! { <Icon icon=I::StopSquare class="icon icon--sm rec-btn__icon" /> }.into_any()
                    } else {
                        view! { <Icon icon=I::RecordDot class="icon icon--sm rec-btn__icon" /> }.into_any()
                    }}
                    {move || (!compact).then_some(if recording.get() { "Stop" } else { "Record" })}
                </button>
            }
            .into_any()
        }}
    }
}
