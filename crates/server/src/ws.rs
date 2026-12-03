//! `GET /api/v1/ws` — pushes "something changed" notices to the web UI so
//! it refreshes the affected data. Only topics are sent, never data or
//! secrets; the UI refetches through the normal (authorized) API.

use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::Response;
use tokio::sync::broadcast::error::RecvError;

use crate::auth::{self, CurrentUser, WsGuard, WsKind};
use crate::bus::BusEvent;
use crate::error::ApiResult;
use crate::state::AppState;

const SESSION_RECHECK: Duration = Duration::from_secs(30);

pub async fn upgrade(ws: WebSocketUpgrade, State(state): State<AppState>, headers: HeaderMap, Extension(me): Extension<CurrentUser>) -> ApiResult<Response> {
    auth::check_ws_origin(&headers)?;
    let guard = state.ws_sessions.register(me.user_id, me.session_id, WsKind::Push)?;
    Ok(ws.on_upgrade(move |socket| serve(socket, state, guard)))
}

/// UI query topics affected by an event.
fn topics(event: &BusEvent) -> &'static [&'static str] {
    match event {
        BusEvent::CameraOnline { .. } | BusEvent::CameraOffline { .. } | BusEvent::CameraStopped { .. } => &["cameras", "system"],
        // Cameras show their last event.
        BusEvent::EventsChanged => &["events", "cameras"],
        BusEvent::NotificationsChanged => &["notifications"],
        BusEvent::DetectionStarted { .. } | BusEvent::DetectionEnded { .. } => &["cameras"],
        BusEvent::SecurityAlert { .. } => &["events"],
        BusEvent::SettingsChanged => &["settings", "server"],
        BusEvent::CamerasChanged => &["cameras", "system", "storage"],
        BusEvent::StorageChanged => &["storage"],
        BusEvent::RecordingsChanged => &["recordings", "storage", "cameras"],
        BusEvent::RecordingStarted { .. } => &["cameras"],
        BusEvent::RecordingStopped { .. } => &["cameras", "recordings", "storage"],
    }
}

async fn serve(mut socket: WebSocket, state: AppState, mut guard: WsGuard) {
    let mut events = state.bus.subscribe();
    let mut recheck = tokio::time::interval(SESSION_RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await; // first tick is immediate; skip it
    loop {
        tokio::select! {
            () = guard.revoked() => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
            _ = recheck.tick() => {
                if matches!(auth::session_is_active(&state.db, guard.session_id()).await, Ok(false)) {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
            }
            event = events.recv() => {
                let names = match event {
                    Ok(e) => topics(&e),
                    // Missed some events: refresh everything the UI shows.
                    Err(RecvError::Lagged(_)) => &["cameras", "system", "storage", "recordings", "events"][..],
                    Err(RecvError::Closed) => return,
                };
                let msg = format!(r#"{{"topics":["{}"]}}"#, names.join("\",\""));
                if socket.send(Message::Text(msg.into())).await.is_err() {
                    return;
                }
            }
            incoming = socket.recv() => match incoming {
                // The UI never sends commands here; close or error ends the session.
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_refresh_cameras() {
        assert!(topics(&BusEvent::CameraOnline { camera_id: "x".into(), at: chrono::Utc::now() }).contains(&"cameras"));
        assert!(topics(&BusEvent::CamerasChanged).contains(&"storage"));
    }
}
