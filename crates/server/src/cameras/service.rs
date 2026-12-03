//! Camera management rules: ids, secrets, uniqueness. Changes apply
//! immediately; later the RTSP supervisor will be notified from here.

use watchgrid_model::{Camera, CameraInput, CameraStatus};

use std::collections::HashMap;

use sqlx::PgPool;

use super::repo::{self, Secret};
use super::{url_credentials, validate};
use crate::bus::BusEvent;
use crate::recordings;
use crate::credentials::CredentialStore;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

fn aad(id: &str, which: &str) -> String {
    format!("camera:{id}:{which}")
}

fn slug(name: &str) -> String {
    let s: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let s = s.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if s.is_empty() { "camera".into() } else { s }
}

async fn new_id(state: &AppState, name: &str) -> ApiResult<String> {
    let base = format!("cam-{}", slug(name));
    let mut id = base.clone();
    let mut n = 2;
    while repo::id_taken(&state.db, &id).await? {
        id = format!("{base}-{n}");
        n += 1;
    }
    Ok(id)
}

fn seal(state: &AppState, id: &str, which: &str, secret: &str) -> ApiResult<Vec<u8>> {
    state.credentials.seal(&aad(id, which), secret.as_bytes()).map_err(ApiError::internal)
}

fn duplicate(name: &str) -> ApiError {
    ApiError::conflict(format!("A camera named \"{}\" already exists", name.trim()))
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// Move any `user:password@` out of the stream and ONVIF URLs into the
/// camera's own username/password, so URLs are stored and returned without secrets.
/// An explicitly entered password wins over one found in a URL.
fn lift_url_credentials(input: &mut CameraInput) {
    let mut found = Vec::new();
    let main = url_credentials::split(&input.main_stream_url);
    input.main_stream_url = main.url.clone();
    found.push(main);
    if let Some(sub) = input.sub_stream_url.as_mut() {
        let s = url_credentials::split(sub);
        *sub = s.url.clone();
        found.push(s);
    }
    for f in found {
        if input.username.trim().is_empty()
            && let Some(u) = f.username
        {
            input.username = u;
        }
        if non_empty(&input.password).is_none()
            && let Some(p) = f.password
        {
            input.password = Some(p);
        }
    }
    if let Some(o) = input.onvif.as_mut() {
        let s = url_credentials::split(&o.url);
        o.url = s.url;
        if o.username.trim().is_empty()
            && let Some(u) = s.username
        {
            o.username = u;
        }
        if non_empty(&o.password).is_none()
            && let Some(p) = s.password
        {
            o.password = Some(p);
        }
    }
}

fn url_host(url: &str) -> Option<String> {
    url::Url::parse(url.trim()).ok()?.host_str().map(str::to_ascii_lowercase)
}

/// What the camera list adds to each stored camera.
struct Extras {
    usage: HashMap<String, u64>,
    last_events: HashMap<String, watchgrid_model::LastEventSummary>,
}

async fn extras(state: &AppState) -> ApiResult<Extras> {
    Ok(Extras { usage: recording_bytes(state).await?, last_events: crate::events::last_events(&state.db, None).await? })
}

/// The same for one camera only (a camera page polls this).
async fn extras_of(state: &AppState, id: &str) -> ApiResult<Extras> {
    let bytes: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(file_size), 0)::bigint FROM recordings WHERE camera_id = $1").bind(id).fetch_one(&state.db).await?;
    Ok(Extras { usage: HashMap::from([(id.to_string(), bytes.max(0) as u64)]), last_events: crate::events::last_events(&state.db, Some(id)).await? })
}

/// Stored config with the live state (status, stream details) on top.
fn with_live(state: &AppState, row: repo::CameraRow, extras: &Extras) -> Camera {
    let mut camera = row.into_model();
    camera.storage_used = Some(extras.usage.get(&camera.id).copied().unwrap_or(0));
    camera.last_event = extras.last_events.get(&camera.id).cloned();
    state.live.overlay(&mut camera);
    state.recorder.overlay(&mut camera);
    // A camera without a substream serves its main stream on both feeds.
    use crate::media::StreamKind;
    let main_feeds: &[StreamKind] = if camera.sub_stream.is_some() { &[StreamKind::Main] } else { &[StreamKind::Main, StreamKind::Sub] };
    state.media.overlay_stream(&camera.id, main_feeds, &mut camera.main_stream);
    if let Some(sub) = camera.sub_stream.as_mut() {
        state.media.overlay_stream(&camera.id, &[StreamKind::Sub], sub);
    }
    camera.onvif_events = state.onvif.links().status(&camera.id);
    camera
}

/// Start a manual recording on the main stream.
pub async fn start_recording(state: &AppState, id: &str) -> ApiResult<Camera> {
    let camera = get(state, id).await?;
    if !camera.enabled {
        return Err(ApiError::conflict("The camera is disabled"));
    }
    if camera.status != CameraStatus::Online {
        return Err(ApiError::conflict("The camera is not online"));
    }
    state.recorder.start(id);
    tracing::info!(camera = %id, "manual recording requested");
    get(state, id).await
}

/// Stop a manual recording and wait for the file to be finalized.
pub async fn stop_recording(state: &AppState, id: &str) -> ApiResult<Camera> {
    get(state, id).await?;
    tracing::info!(camera = %id, "manual recording stop requested");
    if !state.recorder.stop(id).await {
        return Err(ApiError::conflict("The recording is taking long to finalize. It will appear in Recordings once saved."));
    }
    get(state, id).await
}

pub async fn list(state: &AppState) -> ApiResult<Vec<Camera>> {
    let extras = extras(state).await?;
    Ok(repo::list(&state.db).await?.into_iter().map(|r| with_live(state, r, &extras)).collect())
}

pub async fn get(state: &AppState, id: &str) -> ApiResult<Camera> {
    let row = repo::get(&state.db, id).await?.ok_or_else(|| ApiError::not_found("Camera"))?;
    Ok(with_live(state, row, &extras_of(state, id).await?))
}

/// Stored config plus live state only — no storage totals or last events.
/// For status summaries that poll often and only count cameras.
pub async fn list_live(state: &AppState) -> ApiResult<Vec<Camera>> {
    let none = Extras { usage: HashMap::new(), last_events: HashMap::new() };
    Ok(repo::list(&state.db).await?.into_iter().map(|r| with_live(state, r, &none)).collect())
}

/// Bytes of recordings per camera id.
async fn recording_bytes(state: &AppState) -> ApiResult<HashMap<String, u64>> {
    Ok(recordings::usage_by_camera(&state.db).await?.into_iter().map(|u| (u.camera_id, u.bytes)).collect())
}

/// Ids and enabled flags of all cameras (supervisor start-up).
pub async fn all_ids(state: &AppState) -> ApiResult<Vec<(String, bool)>> {
    Ok(repo::list(&state.db).await?.into_iter().map(|r| r.into_model()).map(|c| (c.id, c.enabled)).collect())
}

/// Values the recorder can't honour are brought to what it does.
fn normalize(input: &mut CameraInput) {
    input.recording.pre_record_seconds = input.recording.pre_record_seconds.min(watchgrid_model::MAX_PRE_RECORD_SECONDS);
    // Free text as typed, without control characters (never secrets).
    input.name = crate::text::one_line(&input.name);
    input.location = crate::text::one_line(&input.location);
    input.description = crate::text::multi_line(&input.description);
    for z in &mut input.motion.zones {
        z.name = crate::text::one_line(&z.name);
    }
}

pub async fn create(state: &AppState, mut input: CameraInput) -> ApiResult<Camera> {
    lift_url_credentials(&mut input);
    normalize(&mut input);
    validate::check(&input)?;
    // Two cameras added at once may pick the same free id: try again.
    let mut attempts = 0;
    let id = loop {
        let id = new_id(state, &input.name).await?;
        let password = non_empty(&input.password).map(|p| seal(state, &id, "password", p)).transpose()?;
        let onvif_password = input.onvif.as_ref().and_then(|o| non_empty(&o.password)).map(|p| seal(state, &id, "onvif-password", p)).transpose()?;
        match repo::insert(&state.db, &id, &input, password, onvif_password).await {
            Ok(()) => break id,
            Err(e) if repo::is_duplicate_name(&e) => return Err(duplicate(&input.name)),
            Err(e) if repo::is_unique_violation(&e) && attempts < 3 => attempts += 1,
            Err(e) => return Err(e.into()),
        }
    };
    tracing::info!(camera = %id, "camera added");
    state.media.set_single_stream(&id, no_substream(&input));
    changed(state, &id, Some(input.enabled), true);
    get(state, &id).await
}

pub async fn update(state: &AppState, id: &str, mut input: CameraInput) -> ApiResult<Camera> {
    lift_url_credentials(&mut input);
    normalize(&mut input);
    validate::check(&input)?;
    let existing = repo::get(&state.db, id).await?.ok_or_else(|| ApiError::not_found("Camera"))?.into_model();
    // Never forward a saved secret to a different host (mirroring exports/routes.rs:103).
    let password = match non_empty(&input.password) {
        Some(p) => Secret::Set(seal(state, id, "password", p)?),
        None => {
            let saved_hosts = [
                url_host(&existing.main_stream.url),
                existing.sub_stream.as_ref().and_then(|s| url_host(&s.url)),
            ];
            let allowed = |u: &str| url_host(u).is_some_and(|h| saved_hosts.iter().any(|s| s.as_deref() == Some(h.as_str())));
            let host_changed = !allowed(&input.main_stream_url)
                || input.sub_stream_url.as_deref().filter(|u| !u.trim().is_empty()).is_some_and(|u| !allowed(u));
            if host_changed && repo::password_enc(&state.db, id).await?.flatten().is_some() {
                return Err(ApiError::invalid("Enter the password again: a saved password is only sent to the camera it was saved for"));
            }
            Secret::Keep
        }
    };
    let onvif_password = match &input.onvif {
        None => Secret::Clear,
        Some(o) => match non_empty(&o.password) {
            Some(p) => Secret::Set(seal(state, id, "onvif-password", p)?),
            None => {
                let saved_onvif_host = existing.onvif.as_ref().and_then(|prev| url_host(&prev.url));
                let new_onvif_host = url_host(&o.url);
                let host_changed = saved_onvif_host.is_some() && saved_onvif_host != new_onvif_host;
                if host_changed && repo::onvif_password_enc(&state.db, id).await?.flatten().is_some() {
                    return Err(ApiError::invalid("Enter the ONVIF password again: a saved password is only sent to the server it was saved for"));
                }
                Secret::Keep
            }
        },
    };
    let before = connection_key(state, id).await?;
    match repo::update(&state.db, id, &input, password, onvif_password).await {
        Err(e) if repo::is_duplicate_name(&e) => Err(duplicate(&input.name)),
        Err(e) => Err(e.into()),
        Ok(false) => Err(ApiError::not_found("Camera")),
        Ok(true) => {
            // Renaming or tuning motion/recording must not drop the stream.
            let reconnect = before != connection_key(state, id).await?;
            tracing::info!(camera = %id, reconnect, "camera updated");
            state.media.set_single_stream(id, no_substream(&input));
            changed(state, id, Some(input.enabled), reconnect);
            get(state, id).await
        }
    }
}

/// The settings arming changes on a camera; `None` when it's gone.
pub async fn arm_settings(db: impl sqlx::PgExecutor<'_>, id: &str) -> sqlx::Result<Option<watchgrid_model::ArmSettings>> {
    Ok(repo::get(db, id).await?.map(|r| {
        let c = r.into_model();
        watchgrid_model::ArmSettings { motion_enabled: c.motion.enabled, source: c.motion.source, mode: c.recording.mode }
    }))
}

/// Update arm settings inside a caller's transaction; returns `camera.enabled`
/// so the caller can invoke [`notify_arm_changed`] after committing.
pub async fn set_arm_settings_tx(tx: &mut sqlx::PgConnection, id: &str, s: watchgrid_model::ArmSettings) -> ApiResult<bool> {
    let mut camera = repo::get(&mut *tx, id).await?.map(repo::CameraRow::into_model).ok_or_else(|| ApiError::not_found("Camera"))?;
    camera.motion.enabled = s.motion_enabled;
    camera.motion.source = s.source;
    camera.recording.mode = s.mode;
    if !repo::set_detection(&mut *tx, id, &camera.motion, &camera.recording).await? {
        return Err(ApiError::not_found("Camera"));
    }
    Ok(camera.enabled)
}

pub fn notify_arm_changed(state: &AppState, id: &str, enabled: bool) {
    changed(state, id, Some(enabled), false);
}

#[cfg(test)]
pub async fn set_arm_settings(state: &AppState, id: &str, s: watchgrid_model::ArmSettings) -> ApiResult<()> {
    let mut tx = state.db.begin().await?;
    let enabled = set_arm_settings_tx(&mut tx, id, s).await?;
    tx.commit().await?;
    notify_arm_changed(state, id, enabled);
    Ok(())
}

/// A camera with only a main stream (its substream requests join the main feed).
fn no_substream(input: &CameraInput) -> bool {
    input.sub_stream_url.as_deref().is_none_or(|u| u.trim().is_empty())
}

/// At startup: tell the media hub which cameras have only one stream.
pub async fn load_stream_layout(state: &AppState) -> ApiResult<()> {
    for row in repo::list(&state.db).await? {
        let camera = row.into_model();
        state.media.set_single_stream(&camera.id, camera.sub_stream.is_none());
    }
    Ok(())
}

pub async fn set_enabled(state: &AppState, id: &str, enabled: bool) -> ApiResult<Camera> {
    if !repo::set_enabled(&state.db, id, enabled).await? {
        return Err(ApiError::not_found("Camera"));
    }
    tracing::info!(camera = %id, enabled, "camera availability changed");
    changed(state, id, Some(enabled), true);
    get(state, id).await
}

pub async fn delete(state: &AppState, id: &str) -> ApiResult<()> {
    if !repo::delete(&state.db, id).await? {
        return Err(ApiError::not_found("Camera"));
    }
    tracing::info!(camera = %id, "camera deleted");
    state.media.set_single_stream(id, false);
    changed(state, id, None, true);
    Ok(())
}

/// What the supervisor needs to connect. Server-internal only: never
/// returned by the HTTP API. `None` when the camera does not exist.
pub struct ConnectionInfo {
    pub enabled: bool,
    pub main_url: String,
    pub sub_url: Option<String>,
    pub username: String,
    pub password: Option<String>,
}

pub async fn connection_info(db: &PgPool, credentials: &CredentialStore, id: &str) -> Result<Option<ConnectionInfo>, String> {
    let Some(row) = repo::get(db, id).await.map_err(|e| e.to_string())? else { return Ok(None) };
    let camera = row.into_model();
    let password = match repo::password_enc(db, id).await.map_err(|e| e.to_string())?.flatten() {
        None => None,
        Some(bytes) => {
            let plain = credentials.open(&aad(id, "password"), &bytes).map_err(|e| e.to_string())?;
            Some(std::str::from_utf8(&plain).map_err(|e| e.to_string())?.to_string())
        }
    };
    Ok(Some(ConnectionInfo {
        enabled: camera.enabled,
        main_url: camera.main_stream.url,
        sub_url: camera.sub_stream.map(|s| s.url).filter(|u| !u.is_empty()),
        username: camera.username,
        password,
    }))
}

/// Stored ONVIF username and password of the camera configured with this
/// ONVIF URL (so "Test ONVIF" works while editing without retyping it).
pub async fn stored_onvif_login(state: &AppState, url: &str) -> ApiResult<Option<(String, Option<String>)>> {
    let Some((id, config, enc)) = repo::onvif_by_url(&state.db, url).await? else { return Ok(None) };
    let password = match enc {
        None => None,
        Some(bytes) => {
            let plain = state.credentials.open(&aad(&id, "onvif-password"), &bytes).map_err(ApiError::internal)?;
            Some(std::str::from_utf8(&plain).map_err(ApiError::internal)?.to_string())
        }
    };
    Ok(Some((config.0.username, password)))
}

/// Stored configuration only (no live state), for background tasks.
pub async fn stored(db: &PgPool, id: &str) -> sqlx::Result<Option<Camera>> {
    Ok(repo::get(db, id).await?.map(repo::CameraRow::into_model))
}

/// What the ONVIF event watcher needs. `None` when the camera is gone.
pub struct OnvifWatch {
    /// Enabled, with ONVIF settings: its events are followed (security
    /// alerts always, detections when `motion`).
    pub active: bool,
    /// Motion is taken from the camera's ONVIF events.
    pub motion: bool,
    pub url: String,
    pub username: String,
    pub password: Option<String>,
}

pub async fn onvif_watch(db: &PgPool, credentials: &CredentialStore, id: &str) -> Result<Option<OnvifWatch>, String> {
    let Some(row) = repo::get(db, id).await.map_err(|e| e.to_string())? else { return Ok(None) };
    let camera = row.into_model();
    let Some(onvif) = camera.onvif.filter(|o| !o.url.trim().is_empty()) else {
        return Ok(Some(OnvifWatch { active: false, motion: false, url: String::new(), username: String::new(), password: None }));
    };
    let active = camera.enabled;
    let motion = camera.motion.enabled && camera.motion.source == watchgrid_model::MotionSource::Onvif;
    let password = match repo::onvif_password_enc(db, id).await.map_err(|e| e.to_string())?.flatten() {
        None => None,
        Some(bytes) => {
            let plain = credentials.open(&aad(id, "onvif-password"), &bytes).map_err(|e| e.to_string())?;
            Some(std::str::from_utf8(&plain).map_err(|e| e.to_string())?.to_string())
        }
    };
    Ok(Some(OnvifWatch { active, motion, url: onvif.url, username: onvif.username, password }))
}

/// Username and decrypted password (for `watchgrid probe`).
pub async fn stream_credentials(state: &AppState, id: &str) -> ApiResult<(String, Option<String>)> {
    let info = connection_info(&state.db, &state.credentials, id).await.map_err(ApiError::internal)?.ok_or_else(|| ApiError::not_found("Camera"))?;
    Ok((info.username, info.password))
}

/// What the RTSP connection depends on; the stream is only reopened when it changes.
async fn connection_key(state: &AppState, id: &str) -> ApiResult<Option<(bool, String, Option<String>, String, Option<String>)>> {
    let info = connection_info(&state.db, &state.credentials, id).await.map_err(ApiError::internal)?;
    Ok(info.map(|i| (i.enabled, i.main_url, i.sub_url, i.username, i.password)))
}

/// Tell the background tasks and UI subscribers that a camera's config
/// changed. `reconnect`: the connection settings changed (or it was
/// added, enabled, disabled or deleted), so the stream is reopened.
fn changed(state: &AppState, id: &str, enabled: Option<bool>, reconnect: bool) {
    if reconnect {
        match enabled {
            Some(enabled) => state.supervisor.apply(id, enabled),
            None => state.supervisor.stop(id),
        }
        state.media.reload(id);
        // Other URLs or another camera: what its streams were no longer holds.
        state.media.forget_facts(id);
    }
    state.onvif.apply(id, enabled.is_some());
    state.motion.apply(id, enabled.is_some());
    state.ptz.forget(id);
    state.auto_record.apply(id, enabled.is_some());
    if enabled != Some(true) {
        state.bus.publish(BusEvent::CameraStopped { camera_id: id.to_string(), at: chrono::Utc::now() });
    }
    state.bus.publish(BusEvent::CamerasChanged);
}

#[cfg(test)]
mod tests {
    use super::slug;

    #[test]
    fn slugs_are_url_safe() {
        assert_eq!(slug("Front Door"), "front-door");
        assert_eq!(slug("  Garage #2 (east) "), "garage-2-east");
        assert_eq!(slug("!!!"), "camera");
    }
}
