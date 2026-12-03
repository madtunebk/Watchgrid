//! `/api/v1/settings` endpoints.

use axum::extract::State;
use axum::routing::get;
use axum::{Extension, Json, Router};
use watchgrid_model::{Role, Settings};

use super::{app, applied};
use crate::auth::CurrentUser;
use crate::bus::BusEvent;
use crate::error::ApiResult;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(read).put(update))
}

async fn read(State(s): State<AppState>, Extension(me): Extension<CurrentUser>) -> ApiResult<Json<Settings>> {
    let mut settings = app::load(&s.db, s.bind).await?;
    // Webhook URLs often carry secret tokens; never expose them to read-only Viewers.
    if me.role != Role::Admin {
        settings.notifications.webhook_url = None;
    }
    Ok(Json(settings))
}

async fn update(State(s): State<AppState>, Json(input): Json<Settings>) -> ApiResult<Json<Settings>> {
    // Read what the runtime step needs first: a failure here changes nothing,
    // instead of leaving a new transport half applied.
    let cameras = crate::cameras::all_ids(&s).await?;
    let saved = app::save(&s.db, s.bind, input).await?;
    if applied::apply(&saved.advanced) {
        // New RTSP transport: reopen every camera stream with it.
        tracing::info!(transport = ?saved.advanced.rtsp_transport, "RTSP transport changed; reconnecting cameras");
        for (id, _) in cameras {
            s.media.reload(&id);
        }
    }
    s.bus.publish(BusEvent::SettingsChanged);
    Ok(Json(saved))
}
