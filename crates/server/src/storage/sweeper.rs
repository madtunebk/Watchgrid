//! Applies the retention policy: periodically, and right after the policy
//! changes.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use sqlx::PgPool;
use tokio::sync::Notify;

use watchgrid_model::RetentionPolicy;

use super::plan::{self, Usage};
use super::{disk, retention};
use crate::bus::{Bus, BusEvent};
use crate::recorder::live::LiveClips;
use crate::recordings::{self, RecordingFiles};

const INTERVAL: Duration = Duration::from_secs(600);
/// Minimum spacing between clip-publish retention wakes so high-camera
/// setups don't run a retention pass on every single finished clip.
const PUBLISH_KICK_GAP: Duration = Duration::from_secs(60);
/// Stale `.partial/` files older than this (and not in `live`) are removed.
const STALE_PARTIAL_AGE: Duration = Duration::from_secs(600);

pub struct Sweeper {
    db: PgPool,
    files: Arc<RecordingFiles>,
    bus: Bus,
    live: Arc<LiveClips>,
    wake: Notify,
    last_publish_kick: Mutex<Option<Instant>>,
}

impl Sweeper {
    pub fn new(db: PgPool, files: Arc<RecordingFiles>, bus: Bus, live: Arc<LiveClips>) -> Self {
        Self { db, files, bus, live, wake: Notify::new(), last_publish_kick: Mutex::new(None) }
    }

    /// Run a pass soon (e.g. after the policy changed or on `StorageFull`).
    pub fn kick(&self) {
        self.wake.notify_one();
    }

    /// Nudge retention after a clip is published, rate-limited so bursts of
    /// clip completions coalesce into at most one pass per minute.
    pub fn note_clip_published(&self) {
        let mut last = self.last_publish_kick.lock().expect("sweeper kick lock");
        if last.is_none_or(|t| t.elapsed() >= PUBLISH_KICK_GAP) {
            *last = Some(Instant::now());
            self.wake.notify_one();
        }
    }

    /// The background loop; passes never overlap.
    pub async fn run(self: Arc<Self>) {
        loop {
            match self.pass().await {
                Ok(0) => tracing::debug!("retention pass: nothing to delete"),
                Ok(n) => {
                    tracing::info!("retention pass: deleted {n} recording(s)");
                    self.bus.publish(BusEvent::RecordingsChanged);
                }
                Err(e) => tracing::warn!("retention pass failed: {e}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(INTERVAL) => {}
                _ = self.wake.notified() => {}
            }
        }
    }

    pub(super) async fn pass(&self) -> Result<usize, String> {
        let policy = retention::load(&self.db).await.map_err(|e| format!("{e:?}"))?;
        // Its own rule, else the recordings' age limit, else a year.
        let event_days = policy.event_days();
        match crate::events::purge_events_older_than(&self.db, event_days).await {
            Ok(0) => {}
            Ok(n) => {
                tracing::info!("retention pass: deleted {n} event(s) older than {event_days} days");
                self.bus.publish(BusEvent::EventsChanged);
            }
            Err(e) => tracing::warn!("event retention failed: {e}"),
        }
        match crate::thumbs::prune(&self.db, &self.files).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("retention pass: removed {n} unused thumbnail(s)"),
            Err(e) => tracing::warn!("thumbnail cleanup failed: {e}"),
        }
        self.prune_partials().await;
        let doomed = self.doomed(&policy).await?;
        let mut deleted = 0;
        for (id, _) in doomed {
            match self.delete(&id).await {
                Ok(()) => deleted += 1,
                Err(e) => tracing::warn!(recording = %id, "retention could not delete: {e}"),
            }
        }
        Ok(deleted)
    }

    /// The recordings `policy` deletes now, with their sizes (what a pass
    /// would do; also the preview before saving a policy).
    pub async fn doomed(&self, policy: &RetentionPolicy) -> Result<Vec<(String, u64)>, String> {
        let candidates = recordings::retention_candidates(&self.db).await.map_err(|e| e.to_string())?;
        if *policy == retention::default_policy() && candidates.iter().all(|c| c.camera_max_days.is_none()) {
            return Ok(Vec::new());
        }
        let recordings_bytes = recordings::usage_by_camera(&self.db).await.map_err(|e| e.to_string())?.iter().map(|u| u.bytes).sum();
        let (candidates, free) = self.volumes(candidates).await?;
        let ids = plan::plan(policy, &candidates, Usage { recordings_bytes, free }, Utc::now());
        Ok(ids.into_iter().filter_map(|id| candidates.iter().find(|c| c.id == id).map(|c| (id, c.bytes))).collect())
    }

    /// Events a pass with `policy` removes from the history now.
    pub async fn doomed_events(&self, policy: &RetentionPolicy) -> Result<u64, String> {
        let days = policy.event_days();
        crate::events::count_events_older_than(&self.db, days).await.map_err(|e| e.to_string())
    }

    async fn prune_partials(&self) {
        let active: HashSet<String> = self.live.all().into_iter().map(|c| c.recording_id.clone()).collect();
        let roots = [self.files.root(), self.files.base().to_path_buf()];
        let removed = tokio::task::spawn_blocking(move || {
            let mut seen = HashSet::new();
            let mut count = 0usize;
            for root in roots {
                if seen.insert(root.clone()) {
                    count += RecordingFiles::prune_stale_partials(&root, &active, STALE_PARTIAL_AGE);
                }
            }
            count
        })
        .await
        .unwrap_or(0);
        if removed > 0 {
            tracing::info!("retention pass: removed {removed} stale partial recording file(s)");
        }
    }

    /// Tag each candidate with the filesystem it is on; returns the free
    /// space of every such volume (and of the current recordings folder).
    /// Runs `metadata` and `statvfs` on the blocking pool so slow NAS mounts
    /// cannot stall Tokio workers.
    async fn volumes(&self, mut candidates: Vec<plan::Candidate>) -> Result<(Vec<plan::Candidate>, Vec<(u64, u64)>), String> {
        let default = self.files.base().to_path_buf();
        let current = self.files.root();
        tokio::task::spawn_blocking(move || {
            let mut devices: HashMap<Option<String>, Option<u64>> = HashMap::new();
            let mut device_of = |root: &Option<String>| {
                *devices.entry(root.clone()).or_insert_with(|| {
                    let dir = root.as_ref().map_or_else(|| default.clone(), PathBuf::from);
                    std::fs::metadata(dir).ok().map(|m| m.dev())
                })
            };
            let mut free: Vec<(u64, u64)> = Vec::new();
            let add = |volume: Option<u64>, dir: PathBuf, free: &mut Vec<(u64, u64)>| {
                if let Some(v) = volume.filter(|v| !free.iter().any(|(seen, _)| seen == v))
                    && let Ok(d) = disk::space(&dir)
                {
                    free.push((v, d.free));
                }
            };
            add(device_of(&Some(current.to_string_lossy().into_owned())), current.clone(), &mut free);
            add(device_of(&None), default.clone(), &mut free);
            for c in candidates.iter_mut() {
                c.volume = device_of(&c.root);
                let dir = c.root.as_ref().map_or_else(|| default.clone(), PathBuf::from);
                add(c.volume, dir, &mut free);
            }
            (candidates, free)
        })
        .await
        .map_err(|e| e.to_string())
    }

    async fn delete(&self, id: &str) -> Result<(), String> {
        recordings::delete_recording(&self.db, &self.files, id).await.map_err(|e| e.to_string())?;
        tracing::info!(recording = %id, "deleted by retention");
        Ok(())
    }
}
