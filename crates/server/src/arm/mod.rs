//! Armed surveillance (Dashboard): arm the chosen cameras (Watchgrid's own
//! motion detection, recording on motion) while nobody is home; disarm
//! puts each camera back as it was. What arming changed is kept per camera
//! in `armed_cameras`, so a restart in between loses nothing.

mod repo;
mod routes;

use watchgrid_model::ArmState;

pub use routes::router;

use crate::cameras;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

pub async fn state(db: &sqlx::PgPool) -> sqlx::Result<ArmState> {
    let rows = repo::list(db).await?;
    Ok(ArmState { armed: !rows.is_empty(), since: rows.iter().map(|r| r.armed_at).min(), cameras: rows.into_iter().map(|r| r.camera_id).collect() })
}

/// Arm `chosen` (empty = every camera); cameras already armed stay as they are.
pub async fn arm(state: &AppState, chosen: &[String]) -> ApiResult<ArmState> {
    let all: Vec<String> = cameras::all_ids(state).await?.into_iter().map(|(id, _)| id).collect();
    if let Some(unknown) = chosen.iter().find(|id| !all.contains(id)) {
        return Err(ApiError::invalid(format!("There is no camera {unknown}")));
    }
    let chosen = if chosen.is_empty() { all } else { chosen.to_vec() };
    let mut tx = state.db.begin().await?;
    let armed: Vec<String> = repo::list(&mut *tx).await?.into_iter().map(|r| r.camera_id).collect();
    let mut updated = Vec::new();
    for id in chosen.iter().filter(|id| !armed.contains(id)) {
        let Some(before) = cameras::arm_settings(&mut *tx, id).await? else { continue };
        repo::insert(&mut *tx, id, before).await?;
        let enabled = cameras::set_arm_settings_tx(&mut tx, id, before.armed()).await?;
        updated.push((id.clone(), enabled));
    }
    tx.commit().await?;
    for (id, enabled) in updated {
        cameras::notify_arm_changed(state, &id, enabled);
        tracing::info!(camera = %id, "armed");
    }
    Ok(self::state(&state.db).await?)
}

/// Disarm every armed camera: back to its settings from before arming,
/// except what was changed by hand meanwhile.
pub async fn disarm(state: &AppState) -> ApiResult<ArmState> {
    let mut tx = state.db.begin().await?;
    let rows = repo::list(&mut *tx).await?;
    let mut updated = Vec::new();
    for row in rows {
        if let Some(now) = cameras::arm_settings(&mut *tx, &row.camera_id).await? {
            let back = now.disarmed(row.before.0);
            if back != now {
                let enabled = cameras::set_arm_settings_tx(&mut tx, &row.camera_id, back).await?;
                updated.push((row.camera_id.clone(), enabled));
            }
        }
        repo::delete(&mut *tx, &row.camera_id).await?;
        tracing::info!(camera = %row.camera_id, "disarmed");
    }
    tx.commit().await?;
    for (id, enabled) in updated {
        cameras::notify_arm_changed(state, &id, enabled);
    }
    Ok(self::state(&state.db).await?)
}

#[cfg(test)]
mod tests;
