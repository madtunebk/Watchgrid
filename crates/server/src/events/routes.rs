//! `/api/v1/events` endpoints.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use watchgrid_model::{EVENT_BULK_MAX, EVENT_MATCHING_MAX, EventBulkRequest, EventBulkSummary, EventDetail, EventPage, EventQuery, NvrDays};

use super::{kinds, repo};
use crate::bus::BusEvent;
use crate::error::{ApiError, ApiResult};
use crate::recordings;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/bulk/preview", post(bulk_preview))
        .route("/bulk", post(bulk_apply))
        .route("/{id}", get(one).delete(remove))
        .route("/{id}/protected", put(protect))
        .route("/{id}/thumb", get(thumb))
}

/// The event's thumbnail (JPEG), made on first request.
async fn thumb(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<axum::response::Response> {
    use axum::http::header;
    use axum::response::IntoResponse;
    match crate::thumbs::for_event(&s.db, &s.recording_files, &id).await {
        Ok(Some(jpeg)) => Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=86400")], jpeg).into_response()),
        Ok(None) => Err(ApiError::not_found("Thumbnail")),
        Err(e) => {
            tracing::debug!(event = %id, "no thumbnail: {e}");
            Err(ApiError::not_found("Thumbnail"))
        }
    }
}

/// The events a bulk request is about: its ids, or every event matching
/// its filter (worked out now, so the preview and the action agree with
/// the list as it is).
async fn bulk_ids(s: &AppState, req: &EventBulkRequest) -> ApiResult<Vec<String>> {
    let Some(q) = &req.matching else {
        if req.ids.is_empty() || req.ids.len() > EVENT_BULK_MAX {
            return Err(ApiError::invalid(format!("Select between 1 and {EVENT_BULK_MAX} events")));
        }
        return Ok(req.ids.clone());
    };
    let tz = crate::settings::load_app(&s.db, s.bind).await?.general.timezone;
    let mut q = q.clone();
    if let Some(days) = q.days {
        let (from, to) = super::days::bounds(&s.db, &tz, days).await?;
        (q.from, q.to) = (Some(from), Some(to));
    }
    let ids = repo::ids_matching(&s.db, &q, &tz, EVENT_MATCHING_MAX + 1).await?;
    if ids.len() > EVENT_MATCHING_MAX {
        return Err(ApiError::invalid(format!("More than {EVENT_MATCHING_MAX} events match: narrow the filters first")));
    }
    if ids.is_empty() {
        return Err(ApiError::invalid("No events match these filters any more"));
    }
    Ok(ids)
}

/// What a bulk action would do; changes nothing.
async fn bulk_preview(State(s): State<AppState>, Json(req): Json<EventBulkRequest>) -> ApiResult<Json<EventBulkSummary>> {
    let ids = bulk_ids(&s, &req).await?;
    Ok(Json(super::bulk::preview(&s, req.action, &ids).await?))
}

/// Protect, unprotect or delete many events; the summary says what happened.
async fn bulk_apply(State(s): State<AppState>, Json(req): Json<EventBulkRequest>) -> ApiResult<Json<EventBulkSummary>> {
    let ids = bulk_ids(&s, &req).await?;
    let done = super::bulk::apply(&s, req.action, &ids).await?;
    tracing::info!(action = ?req.action, events = done.events, recordings = done.recordings, "bulk event action");
    s.bus.publish(BusEvent::EventsChanged);
    s.bus.publish(BusEvent::RecordingsChanged);
    Ok(Json(done))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    camera: Option<String>,
    /// Comma-separated event types.
    kinds: Option<String>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    /// `today`, `yesterday`, `week` or a date, in the NVR's time zone.
    days: Option<String>,
    /// `start-end` local hours, e.g. `22-6`.
    hours: Option<String>,
    min_duration: Option<u32>,
    #[serde(default)]
    protected_only: bool,
    limit: Option<u32>,
    offset: Option<u32>,
}

impl ListQuery {
    fn into_query(self) -> ApiResult<EventQuery> {
        let kinds = match self.kinds.as_deref().filter(|k| !k.is_empty()) {
            None => Vec::new(),
            Some(list) => list.split(',').map(|k| kinds::parse(k).ok_or_else(|| ApiError::invalid(format!("unknown event type `{k}`")))).collect::<ApiResult<_>>()?,
        };
        let hours = match self.hours.as_deref() {
            None => None,
            Some(h) => Some(parse_hours(h).ok_or_else(|| ApiError::invalid("hours must look like 22-6 (0–24)"))?),
        };
        let days = match self.days.as_deref() {
            None => None,
            Some(d) => Some(NvrDays::parse(d).ok_or_else(|| ApiError::invalid("days must be today, yesterday, week or a date like 2026-09-27"))?),
        };
        Ok(EventQuery {
            camera_id: self.camera.filter(|c| !c.is_empty()),
            days,
            kinds,
            from: self.from,
            to: self.to,
            hours,
            min_duration: self.min_duration,
            protected_only: self.protected_only,
            limit: self.limit,
            offset: self.offset,
        })
    }
}

fn parse_hours(s: &str) -> Option<(u8, u8)> {
    let (a, b) = s.split_once('-')?;
    let (a, b): (u8, u8) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (a <= 24 && b <= 24).then_some((a, b))
}

async fn list(State(s): State<AppState>, Query(q): Query<ListQuery>) -> ApiResult<Json<EventPage>> {
    let tz = crate::settings::load_app(&s.db, s.bind).await?.general.timezone;
    let mut q = q.into_query()?;
    if let Some(days) = q.days {
        let (from, to) = super::days::bounds(&s.db, &tz, days).await?;
        (q.from, q.to) = (Some(from), Some(to));
    }
    let (events, total) = repo::list(&s.db, &q, &tz).await?;
    Ok(Json(EventPage { events, total }))
}

async fn one(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<EventDetail>> {
    let event = repo::get(&s.db, &id).await?.ok_or_else(|| ApiError::not_found("Event"))?;
    let recording = match &event.recording_id {
        // Saved, or still being written.
        Some(r) => match recordings::get(&s.db, r).await? {
            Some(saved) => Some(saved),
            None => recordings::live_recording(&s, r).await,
        },
        None => None,
    };
    let (previous, next) = repo::neighbours(&s.db, &event).await?;
    Ok(Json(EventDetail { event, recording, previous, next }))
}

#[derive(Deserialize)]
struct Protect {
    protected: bool,
}

/// A protected event also keeps its recording from deletion (worked out
/// from the events each time, so unprotecting one event never exposes a
/// clip another protected event shares).
async fn protect(State(s): State<AppState>, Path(id): Path<String>, Json(body): Json<Protect>) -> ApiResult<StatusCode> {
    let mut tx = s.db.begin().await?;
    let event = repo::get(&mut *tx, &id).await?.ok_or_else(|| ApiError::not_found("Event"))?;
    // Wait for a delete of the clip in progress, so none can start from a
    // stale view of the protection.
    if let Some(r) = &event.recording_id {
        recordings::lock_clip(&mut tx, r).await?;
    }
    repo::set_protected(&mut *tx, &id, body.protected).await?;
    tx.commit().await?;
    s.bus.publish(BusEvent::EventsChanged);
    s.bus.publish(BusEvent::RecordingsChanged);
    if body.protected {
        s.exports.on_protected(&id).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes the event from the history. Its recording stays: other events
/// may share the clip, and the video has its own delete in Recordings.
/// Refused while protected or while the detection is still going on.
async fn remove(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    if !repo::delete(&s.db, &id).await? {
        let Some(event) = repo::get(&s.db, &id).await? else {
            return Err(ApiError::not_found("Event"));
        };
        if event.protected {
            return Err(ApiError::conflict("This event is protected. Remove protection before deleting it."));
        }
        if event.end_time.is_none() && event.recording_id.is_some() {
            return Err(ApiError::conflict("This event is still going on. Delete it once it has ended."));
        }
        return Err(ApiError::not_found("Event"));
    }
    tracing::info!(event = %id, "event deleted");
    s.bus.publish(BusEvent::EventsChanged);
    // The clip lost an event (and maybe its protection).
    s.bus.publish(BusEvent::RecordingsChanged);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::parse_hours;

    #[test]
    fn hours_parse_and_validate() {
        assert_eq!(parse_hours("22-6"), Some((22, 6)));
        assert_eq!(parse_hours("8-18"), Some((8, 18)));
        assert_eq!(parse_hours("25-3"), None);
        assert_eq!(parse_hours("8"), None);
    }
}
