//! Video area with live-state overlays. With the real server (`live-api`)
//! a streaming camera shows live video; the mock build shows a placeholder.

use std::time::Duration;

use leptos::prelude::*;

use crate::api::{Camera, CameraStatus};
use crate::clock::use_now;
use crate::features::cameras::labels;
use crate::ui::{I, Icon};

#[derive(Clone, PartialEq)]
enum SurfaceKind {
    Disabled,
    Connecting,
    Offline,
    Live { id: String, substream: bool },
}

#[component]
pub fn CameraPreview(
    #[prop(into)] camera: Signal<Camera>,
    /// Play the substream (small tiles). Ignored when the camera has none.
    #[prop(optional)]
    substream: bool,
    /// Live sound off (default on-muted).
    #[prop(optional, into)]
    muted: Option<Signal<bool>>,
    /// Set to whether the live stream has sound.
    #[prop(optional)]
    has_audio: Option<RwSignal<bool>>,
) -> impl IntoView {
    let now = use_now(Duration::from_secs(1));
    // LIVE means pictures are arriving, not just that the camera is online.
    // (The mock build has no player: its demo surface counts as playing.)
    let playing = RwSignal::new(!cfg!(feature = "live-api"));

    // Only remount the underlying `<LiveVideo>` when the camera's stream state
    // or stream kind actually changes — never on 5 s fps/motion/rec ticks.
    let surface_kind = Memo::new(move |_| {
        camera.with(|c| {
            if !c.enabled {
                SurfaceKind::Disabled
            } else if c.status == CameraStatus::Connecting {
                SurfaceKind::Connecting
            } else if c.status != CameraStatus::Online {
                SurfaceKind::Offline
            } else {
                SurfaceKind::Live { id: c.id.clone(), substream: substream && c.sub_stream.is_some() }
            }
        })
    });

    let streaming = Memo::new(move |_| camera.with(|c| c.streaming()));
    let motion_active = Memo::new(move |_| camera.with(|c| c.motion_active));
    let recording_active = Memo::new(move |_| camera.with(|c| c.recording_active));
    let name = Memo::new(move |_| camera.with(|c| c.name.clone()));
    let summary = Memo::new(move |_| {
        camera.with(|c| {
            let sub = c.sub_stream.as_ref().filter(|_| substream);
            labels::stream_summary(sub.unwrap_or(&c.main_stream)).map(|s| if sub.is_some() { format!("{s} · SUB") } else { s })
        })
    });

    view! {
        <div class="preview" class:preview--live=move || streaming.get()>
            {move || match surface_kind.get() {
                SurfaceKind::Disabled => view! { <div class="preview__state"><Icon icon=I::VideoOff class="icon icon--xl" /><span>"Camera disabled"</span></div> }.into_any(),
                SurfaceKind::Connecting => view! { <div class="preview__state"><Icon icon=I::Loader class="icon icon--xl spin" /><span>"Connecting…"</span><small>"Opening the RTSP stream"</small></div> }.into_any(),
                SurfaceKind::Offline => view! { <div class="preview__state preview__state--offline"><Icon icon=I::VideoOff class="icon icon--xl" /><span>"Camera offline"</span><small>"Reconnecting…"</small></div> }.into_any(),
                SurfaceKind::Live { id, substream } => live_surface(id, substream, muted, has_audio, playing),
            }}
            <div class="preview__tags">
                {move || (streaming.get() && playing.get()).then(|| view! { <span class="ptag ptag--live">"LIVE"</span> })}
                {move || motion_active.get().then(|| view! { <span class="ptag ptag--motion">"MOTION"</span> })}
                {move || recording_active.get().then(|| view! { <span class="ptag ptag--rec"><span class="ptag__dot pulse"></span>"REC"</span> })}
            </div>
            {move || streaming.get().then(|| view! {
                <div class="preview__osd">
                    <span>{move || name.get()}</span>
                    <span>{move || crate::format::date_time(now.get())}</span>
                </div>
                {move || summary.get().map(|s| view! { <span class="preview__res">{s}</span> })}
            })}
        </div>
    }
}

#[cfg(feature = "live-api")]
fn live_surface(camera_id: String, substream: bool, muted: Option<Signal<bool>>, has_audio: Option<RwSignal<bool>>, playing: RwSignal<bool>) -> AnyView {
    use crate::live_video::LiveVideo;
    view! { <LiveVideo camera_id substream muted has_audio playing=Some(playing) /> }.into_any()
}

#[cfg(not(feature = "live-api"))]
fn live_surface(_camera_id: String, _substream: bool, _muted: Option<Signal<bool>>, _has_audio: Option<RwSignal<bool>>, _playing: RwSignal<bool>) -> AnyView {
    view! { <div class="preview__state preview__state--live"><Icon icon=I::Cctv class="icon icon--xl" /></div> }.into_any()
}
