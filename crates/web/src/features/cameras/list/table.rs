use std::collections::HashMap;

use leptos::prelude::*;
use leptos_router::components::A;

use crate::api::{Camera, CameraStatus, StreamStatus};
use crate::features::cameras::{camera_signal, labels};
use crate::features::cameras::widgets::{ActionsMenu, RecordButton};
use crate::features::events;
use crate::format;
use crate::ui::{Badge, Dot, I, Icon, Tone};

/// Dense list view: one row per camera with every state column.
#[component]
pub fn CameraTable(#[prop(into)] cameras: Signal<Vec<Camera>>) -> impl IntoView {
    let ids = Memo::new(move |_| cameras.with(|list| list.iter().map(|c| c.id.clone()).collect::<Vec<_>>()));
    let by_id = Memo::new(move |_| {
        cameras.with(|list| list.iter().map(|c| (c.id.clone(), c.clone())).collect::<HashMap<_, _>>())
    });

    view! {
        <div class="table-wrap">
            <table class="table">
                <thead>
                    <tr>
                        <th>"Camera"</th>
                        <th>"Status"</th>
                        <th class="col-host">"Host"</th>
                        <th class="col-rtsp">"RTSP"</th>
                        <th>"Recording"</th>
                        <th class="col-mode">"Mode"</th>
                        <th>"Motion"</th>
                        <th class="col-last">"Last event"</th>
                        <th class="num col-storage">"Storage"</th>
                        <th class="actions"><span class="sr-only">"Actions"</span></th>
                    </tr>
                </thead>
                <tbody>
                    <For each=move || ids.get() key=|id| id.clone() let:id>
                        {move || {
                            let initial = by_id.with_untracked(|m| m.get(&id).cloned());
                            initial.map(|cam| {
                                let sig = camera_signal(id.clone(), by_id, cam);
                                view! { <Row camera=sig /> }
                            })
                        }}
                    </For>
                </tbody>
            </table>
        </div>
    }
}

fn stream_tone(s: StreamStatus) -> Tone {
    match s {
        StreamStatus::Active => Tone::Stream,
        StreamStatus::Idle | StreamStatus::Unconfigured => Tone::Offline,
        StreamStatus::Error => Tone::Danger,
    }
}

/// What a stream's dot means; an idle substream is normal (opened on demand).
fn stream_title(name: &str, s: StreamStatus) -> String {
    let state = match s {
        StreamStatus::Active => "in use",
        StreamStatus::Idle => "idle, opened only when something needs it",
        StreamStatus::Unconfigured => "not set up",
        StreamStatus::Error => "error",
    };
    format!("{name}: {state}")
}

#[component]
fn Row(#[prop(into)] camera: Signal<Camera>) -> impl IntoView {
    let id = camera.with_untracked(|c| c.id.clone());
    let href = format!("/cameras/{id}");
    let edit_href = format!("/cameras/{id}/edit");

    let enabled = Memo::new(move |_| camera.with(|c| c.enabled));
    let name = Memo::new(move |_| camera.with(|c| c.name.clone()));
    let location = Memo::new(move |_| camera.with(|c| c.location.clone()));
    let host = Memo::new(move |_| camera.with(|c| c.host.clone()));
    let tone = Signal::derive(move || camera.with(|c| labels::connection(c).0));
    let status = Signal::derive(move || camera.with(|c| labels::connection(c).1));
    let recording = Memo::new(move |_| camera.with(|c| c.recording_active));
    let reason = Memo::new(move |_| camera.with(|c| c.recording_reason));
    let can_record = Memo::new(move |_| camera.with(|c| c.enabled && c.status == CameraStatus::Online));
    let main_status = Memo::new(move |_| camera.with(|c| c.main_stream.status));
    let sub_status = Memo::new(move |_| camera.with(|c| c.sub_stream.as_ref().map(|s| s.status)));
    let mode = Memo::new(move |_| camera.with(|c| labels::mode_tag(c.recording.mode)));
    let motion = Memo::new(move |_| camera.with(|c| (c.motion.enabled, c.motion_active)));
    let last = Memo::new(move |_| {
        camera.with(|c| c.last_event.as_ref().map(|e| (events::title(e.kind), format::relative(e.time))))
    });
    let storage = Memo::new(move |_| camera.with(|c| c.storage_used.map(format::bytes).unwrap_or_else(|| "—".into())));

    view! {
        <tr class:row--disabled=move || !enabled.get()>
            <td>
                <A href=href.clone() attr:class="table__primary">{move || name.get()}</A>
                <div class="table__secondary">{move || location.get()}</div>
            </td>
            <td><Badge tone label=status dot=true /></td>
            <td class="mono col-host">{move || host.get()}</td>
            <td class="col-rtsp">
                <span class="rtsp">
                    <span class="rtsp__item" title=move || stream_title("Main stream", main_status.get())>
                        <Dot tone=Signal::derive(move || stream_tone(main_status.get())) />"Main"
                    </span>
                    {move || match sub_status.get() {
                        Some(s) => view! {
                            <span class="rtsp__item" title=stream_title("Substream", s)><Dot tone=stream_tone(s) />"Sub"</span>
                        }.into_any(),
                        None => view! { <span class="rtsp__item rtsp__item--none" title="No substream configured">"—"</span> }.into_any(),
                    }}
                </span>
            </td>
            <td>
                {move || if recording.get() {
                    view! { <Badge tone=Tone::Recording label="REC" dot=true pulse=true /> }.into_any()
                } else {
                    view! { <span class="muted">"Idle"</span> }.into_any()
                }}
            </td>
            <td class="col-mode">{move || mode.get()}</td>
            <td>
                {move || match motion.get() {
                    (true, true) => view! { <Badge tone=Tone::Motion label="MOTION" dot=true /> }.into_any(),
                    (true, false) => view! { <span class="text-online">"ON"</span> }.into_any(),
                    (false, _) => view! { <span class="muted">"OFF"</span> }.into_any(),
                }}
            </td>
            <td class="col-last">
                {move || match last.get() {
                    Some((title, when)) => view! { <div>{title}</div><div class="table__secondary">{when}</div> }.into_any(),
                    None => view! { <span class="muted">"—"</span> }.into_any(),
                }}
            </td>
            <td class="num mono col-storage">{move || storage.get()}</td>
            <td class="actions">
                <div class="row-actions">
                    <A href=href attr:class="icon-btn icon-btn--sm" attr:title="Live view" attr:aria-label="Live view">
                        <Icon icon=I::MonitorPlay />
                    </A>
                    <RecordButton camera_id=id.clone() recording reason available=can_record compact=true />
                    <A href=edit_href attr:class="icon-btn icon-btn--sm row-actions__secondary" attr:title="Edit" attr:aria-label="Edit">
                        <Icon icon=I::Pencil />
                    </A>
                    <ActionsMenu camera_id=id camera_name=name enabled />
                </div>
            </td>
        </tr>
    }
}
