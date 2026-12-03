//! SQL for events. No business rules here.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder};
use watchgrid_model::{Event, EventQuery, EventType};

use super::kinds;

/// `thumbnail`: a small JPEG of the event's moment in its saved clip
/// (made once by `thumbs`), for events that have one.
const COLUMNS: &str = "id, camera_id, kind, start_time, end_time, recording_id, source, protected,
    GREATEST(EXTRACT(EPOCH FROM (COALESCE(end_time, now()) - start_time)), 0)::bigint AS duration,
    (SELECT '/api/v1/events/' || events.id || '/thumb' FROM recordings r WHERE r.id = events.recording_id) AS thumbnail";

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    camera_id: String,
    kind: String,
    start_time: DateTime<Utc>,
    end_time: Option<DateTime<Utc>>,
    recording_id: Option<String>,
    source: String,
    protected: bool,
    duration: i64,
    thumbnail: Option<String>,
}

impl Row {
    fn into_model(self) -> Event {
        Event {
            id: self.id,
            camera_id: self.camera_id,
            kind: kinds::parse(&self.kind).unwrap_or(EventType::Api),
            start_time: self.start_time,
            end_time: self.end_time,
            duration: self.duration.max(0) as u32,
            recording_id: self.recording_id,
            thumbnail: self.thumbnail,
            protected: self.protected,
            detections: Vec::new(),
            source: self.source,
        }
    }
}

/// Start an event that lasts (outage, recording). No-op if one of this
/// kind is already open for the camera. Returns whether it was created.
pub async fn open(db: &PgPool, camera_id: &str, kind: EventType, at: DateTime<Utc>, source: &str, recording_id: Option<&str>) -> sqlx::Result<bool> {
    open_from(db, camera_id, kind, at, source, recording_id, "watchgrid").await
}

/// Like [`open`], naming the integration that raised the event.
pub async fn open_from(db: &PgPool, camera_id: &str, kind: EventType, at: DateTime<Utc>, source: &str, recording_id: Option<&str>, origin: &str) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "INSERT INTO events (camera_id, kind, start_time, source, recording_id, origin) VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (camera_id, kind) WHERE end_time IS NULL DO NOTHING",
    )
    .bind(camera_id)
    .bind(kinds::name(kind))
    .bind(at)
    .bind(source)
    .bind(recording_id)
    .bind(origin)
    .execute(db)
    .await?;
    Ok(r.rows_affected() > 0)
}

/// A detection starting this soon after the previous one (same camera and
/// kind) ended continues that event instead of making a new one.
pub const DETECTION_MERGE_SECS: u32 = 10;

/// Start a detection, continuing the camera's last one of this kind when
/// that ended at most [`DETECTION_MERGE_SECS`] before `at`: cheap cameras
/// report one long movement as on/off pulses a few seconds apart. Returns
/// whether anything changed.
pub async fn open_detection(db: &PgPool, camera_id: &str, kind: EventType, at: DateTime<Utc>, source: &str, recording_id: Option<&str>, origin: &str) -> sqlx::Result<bool> {
    let reopened = sqlx::query(
        "UPDATE events SET end_time = NULL, recording_id = COALESCE(recording_id, $4)
         WHERE id = (
             SELECT id FROM events
             WHERE camera_id = $1 AND kind = $2 AND end_time IS NOT NULL
               AND end_time >= $3 - make_interval(secs => $5) AND start_time <= $3
             ORDER BY end_time DESC LIMIT 1)
           AND NOT EXISTS (SELECT 1 FROM events WHERE camera_id = $1 AND kind = $2 AND end_time IS NULL)",
    )
    .bind(camera_id)
    .bind(kinds::name(kind))
    .bind(at)
    .bind(recording_id)
    .bind(f64::from(DETECTION_MERGE_SECS))
    .execute(db)
    .await?;
    if reopened.rows_affected() > 0 {
        return Ok(true);
    }
    open_from(db, camera_id, kind, at, source, recording_id, origin).await
}

/// Record something that happened at one instant.
pub async fn instant(db: &PgPool, camera_id: &str, kind: EventType, at: DateTime<Utc>, source: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO events (camera_id, kind, start_time, end_time, source) VALUES ($1, $2, $3, $3, $4)")
        .bind(camera_id)
        .bind(kinds::name(kind))
        .bind(at)
        .bind(source)
        .execute(db)
        .await
        .map(|_| ())
}

/// End the open event of this kind. Returns whether there was one.
pub async fn close(db: &PgPool, camera_id: &str, kind: EventType, at: DateTime<Utc>) -> sqlx::Result<bool> {
    let r = sqlx::query("UPDATE events SET end_time = GREATEST($3, start_time) WHERE camera_id = $1 AND kind = $2 AND end_time IS NULL")
        .bind(camera_id)
        .bind(kinds::name(kind))
        .bind(at)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// End an open detection; if it lasted less than `min_secs` (and isn't
/// protected), drop it — too short to matter. Returns whether anything changed.
pub async fn close_detection(db: &PgPool, camera_id: &str, kind: EventType, at: DateTime<Utc>, min_secs: u32) -> sqlx::Result<bool> {
    let closed: Option<(String, f64, bool)> = sqlx::query_as(
        "UPDATE events SET end_time = GREATEST($3, start_time) WHERE camera_id = $1 AND kind = $2 AND end_time IS NULL
         RETURNING id, EXTRACT(EPOCH FROM (end_time - start_time))::float8, protected",
    )
    .bind(camera_id)
    .bind(kinds::name(kind))
    .bind(at)
    .fetch_optional(db)
    .await?;
    let Some((id, secs, protected)) = closed else { return Ok(false) };
    if !protected && secs < f64::from(min_secs) {
        sqlx::query("DELETE FROM events WHERE id = $1").bind(&id).execute(db).await?;
    }
    Ok(true)
}

/// End the open recording event of a camera. Uses the recording's own end
/// time when it was saved; without a file the event loses its recording link.
pub async fn close_recording(db: &PgPool, camera_id: &str, recording_id: Option<&str>, at: DateTime<Utc>, error: Option<&str>) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "UPDATE events e SET
             end_time = GREATEST(COALESCE((SELECT r.end_time FROM recordings r WHERE r.id = $2), $3), e.start_time),
             recording_id = $2,
             source = CASE WHEN $4::text IS NULL THEN e.source ELSE e.source || ' — ended early: ' || $4 END
         WHERE e.camera_id = $1 AND e.kind IN ('manual', 'scheduled') AND e.end_time IS NULL",
    )
    .bind(camera_id)
    .bind(recording_id)
    .bind(at)
    .bind(error)
    .execute(db)
    .await?;
    Ok(r.rows_affected() > 0)
}

/// Attach a starting event recording to the camera's detections in progress.
pub async fn link_open_detections(db: &PgPool, camera_id: &str, recording_id: &str) -> sqlx::Result<bool> {
    let r = sqlx::query("UPDATE events SET recording_id = $2 WHERE camera_id = $1 AND origin <> 'watchgrid' AND end_time IS NULL")
        .bind(camera_id)
        .bind(recording_id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Give a saved recording to the camera's detections that started during it
/// and have no clip yet.
pub async fn link_detections_within(db: &PgPool, recording_id: &str) -> sqlx::Result<u64> {
    let r = sqlx::query(
        "UPDATE events e SET recording_id = r.id FROM recordings r
         WHERE r.id = $1 AND e.camera_id = r.camera_id AND e.recording_id IS NULL AND e.origin <> 'watchgrid'
           AND e.start_time >= r.start_time AND e.start_time <= r.end_time",
    )
    .bind(recording_id)
    .execute(db)
    .await?;
    Ok(r.rows_affected())
}

/// The recording was not saved: drop the links to it.
pub async fn unlink_recording(db: &PgPool, recording_id: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE events SET recording_id = NULL WHERE recording_id = $1").bind(recording_id).execute(db).await.map(|_| ())
}

/// Delete finished, unprotected events older than `days`. Returns how many.
/// How many events `purge_older_than(days)` would delete.
pub async fn count_older_than(db: &PgPool, days: u32) -> sqlx::Result<u64> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE NOT protected AND end_time IS NOT NULL AND end_time < now() - make_interval(days => $1)")
        .bind(days as i32)
        .fetch_one(db)
        .await?;
    Ok(n.max(0) as u64)
}

pub async fn purge_older_than(db: &PgPool, days: u32) -> sqlx::Result<u64> {
    let r = sqlx::query("DELETE FROM events WHERE NOT protected AND end_time IS NOT NULL AND end_time < now() - make_interval(days => $1)")
        .bind(days as i32)
        .execute(db)
        .await?;
    Ok(r.rows_affected())
}

/// After a restart: finish recording events left open by the previous run
/// with their recording's end, and detections at their start (their real
/// end is unknown). Outages stay open — the supervisor closes them when
/// the camera connects again.
/// Detections the journal holds open (camera, kind).
pub async fn open_detections(db: &PgPool) -> sqlx::Result<Vec<(String, EventType)>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT camera_id, kind FROM events WHERE origin <> 'watchgrid' AND end_time IS NULL").fetch_all(db).await?;
    Ok(rows.into_iter().filter_map(|(camera, kind)| Some((camera, kinds::parse(&kind)?))).collect())
}

pub async fn close_stale(db: &PgPool) -> sqlx::Result<u64> {
    let detections = sqlx::query("UPDATE events SET end_time = start_time WHERE origin <> 'watchgrid' AND end_time IS NULL")
        .execute(db)
        .await?
        .rows_affected();
    sqlx::query(
        "UPDATE events e SET
             end_time = COALESCE((SELECT r.end_time FROM recordings r WHERE r.id = e.recording_id), e.start_time),
             recording_id = (SELECT r.id FROM recordings r WHERE r.id = e.recording_id)
         WHERE e.kind IN ('manual', 'scheduled') AND e.end_time IS NULL",
    )
    .execute(db)
    .await
    .map(|r| r.rows_affected() + detections)
}

/// `tz`: IANA zone for the hours-of-day filter.
fn filtered<'a>(select: &str, q: &'a EventQuery, tz: &'a str) -> QueryBuilder<'a, Postgres> {
    let mut b = QueryBuilder::new(select);
    b.push(" FROM events WHERE TRUE");
    if let Some(camera) = &q.camera_id {
        b.push(" AND camera_id = ").push_bind(camera);
    }
    if !q.kinds.is_empty() {
        let names: Vec<&str> = q.kinds.iter().map(|k| kinds::name(*k)).collect();
        b.push(" AND kind = ANY(").push_bind(names).push(")");
    }
    if let Some(from) = q.from {
        b.push(" AND start_time >= ").push_bind(from);
    }
    if let Some(to) = q.to {
        b.push(" AND start_time < ").push_bind(to);
    }
    if let Some((start, end)) = q.hours {
        b.push(" AND ");
        let hour = |b: &mut QueryBuilder<'a, Postgres>| {
            b.push("EXTRACT(HOUR FROM start_time AT TIME ZONE ").push_bind(tz).push(")");
        };
        // `[start, end)` in local hours; wraps past midnight when start > end.
        let join = if start <= end { " AND " } else { " OR " };
        b.push("(");
        hour(&mut b);
        b.push(" >= ").push_bind(i32::from(start)).push(join);
        hour(&mut b);
        b.push(" < ").push_bind(i32::from(end)).push(")");
    }
    if let Some(min) = q.min_duration {
        b.push(" AND EXTRACT(EPOCH FROM (COALESCE(end_time, now()) - start_time)) >= ").push_bind(f64::from(min));
    }
    if q.protected_only {
        b.push(" AND protected");
    }
    b
}

/// A page of matching events, newest first, and the total count.
pub async fn list(db: &PgPool, q: &EventQuery, tz: &str) -> sqlx::Result<(Vec<Event>, u32)> {
    let total: i64 = filtered("SELECT COUNT(*)", q, tz).build_query_scalar().fetch_one(db).await?;
    let mut b = filtered(&format!("SELECT {COLUMNS}"), q, tz);
    b.push(" ORDER BY start_time DESC, id DESC");
    b.push(" LIMIT ").push_bind(i64::from(q.limit.unwrap_or(100).min(1000)));
    b.push(" OFFSET ").push_bind(i64::from(q.offset.unwrap_or(0)));
    let rows: Vec<Row> = b.build_query_as().fetch_all(db).await?;
    Ok((rows.into_iter().map(Row::into_model).collect(), total as u32))
}

/// Ids of every event matching `q` (paging ignored), newest first, at
/// most `cap`.
pub async fn ids_matching(db: &PgPool, q: &EventQuery, tz: &str, cap: usize) -> sqlx::Result<Vec<String>> {
    let mut b = filtered("SELECT id", q, tz);
    b.push(" ORDER BY start_time DESC, id DESC LIMIT ").push_bind(cap as i64);
    b.build_query_scalar().fetch_all(db).await
}

/// Events linked to a recording, oldest first.
pub async fn of_recording(db: &PgPool, recording_id: &str) -> sqlx::Result<Vec<Event>> {
    let rows: Vec<Row> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM events WHERE recording_id = $1 ORDER BY start_time, id")).bind(recording_id).fetch_all(db).await?;
    Ok(rows.into_iter().map(Row::into_model).collect())
}

pub async fn get(db: impl sqlx::PgExecutor<'_>, id: &str) -> sqlx::Result<Option<Event>> {
    let row: Option<Row> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM events WHERE id = $1")).bind(id).fetch_optional(db).await?;
    Ok(row.map(Row::into_model))
}

/// Ids of the events just before and after this one in time (any camera).
pub async fn neighbours(db: &PgPool, e: &Event) -> sqlx::Result<(Option<String>, Option<String>)> {
    let previous = sqlx::query_scalar(
        "SELECT id FROM events WHERE (start_time, id) < ($1, $2) ORDER BY start_time DESC, id DESC LIMIT 1",
    )
    .bind(e.start_time)
    .bind(&e.id)
    .fetch_optional(db)
    .await?;
    let next = sqlx::query_scalar("SELECT id FROM events WHERE (start_time, id) > ($1, $2) ORDER BY start_time, id LIMIT 1")
        .bind(e.start_time)
        .bind(&e.id)
        .fetch_optional(db)
        .await?;
    Ok((previous, next))
}

pub async fn set_protected(db: impl sqlx::PgExecutor<'_>, id: &str, protected: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE events SET protected = $2 WHERE id = $1").bind(id).bind(protected).execute(db).await.map(|_| ())
}

pub async fn set_protected_many(db: impl sqlx::PgExecutor<'_>, ids: &[String], protected: bool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("UPDATE events SET protected = $2 WHERE id = ANY($1) RETURNING id")
        .bind(ids)
        .bind(protected)
        .fetch_all(db)
        .await
}

/// Atomically delete one event only if it is neither protected nor an
/// in-progress event with a recording. Returns `true` when deleted.
pub async fn delete(db: &PgPool, id: &str) -> sqlx::Result<bool> {
    let r = sqlx::query("DELETE FROM events WHERE id = $1 AND NOT protected AND NOT (end_time IS NULL AND recording_id IS NOT NULL)")
        .bind(id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// The selected events, as a bulk action plans them.
pub(super) async fn bulk_rows(db: &PgPool, ids: &[String]) -> sqlx::Result<Vec<super::bulk::EventRow>> {
    let rows: Vec<(String, Option<String>, bool, bool)> =
        sqlx::query_as("SELECT id, recording_id, protected, end_time IS NOT NULL FROM events WHERE id = ANY($1)").bind(ids).fetch_all(db).await?;
    Ok(rows.into_iter().map(|(id, recording_id, protected, ended)| super::bulk::EventRow { id, recording_id, protected, ended }).collect())
}

/// Delete these events unless protected or still going on (with a clip).
/// Returns the ids actually deleted.
pub async fn delete_many(db: &PgPool, ids: &[String]) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("DELETE FROM events WHERE id = ANY($1) AND NOT protected AND NOT (end_time IS NULL AND recording_id IS NOT NULL) RETURNING id")
        .bind(ids)
        .fetch_all(db)
        .await
}

/// Each camera's newest event, in one query: one index lookup per camera
/// (`events_camera_start`), however long the history.
/// `only`: just that camera.
pub async fn last_per_camera(db: &PgPool, only: Option<&str>) -> sqlx::Result<std::collections::HashMap<String, watchgrid_model::LastEventSummary>> {
    let rows: Vec<(String, String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT c.id, e.id, e.kind, e.start_time FROM cameras c
         CROSS JOIN LATERAL (
             SELECT id, kind, start_time FROM events WHERE camera_id = c.id ORDER BY start_time DESC, id DESC LIMIT 1
         ) e
         WHERE $1::text IS NULL OR c.id = $1",
    )
    .bind(only)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(camera, id, kind, time)| Some((camera, watchgrid_model::LastEventSummary { event_id: id, kind: kinds::parse(&kind)?, time })))
        .collect())
}
