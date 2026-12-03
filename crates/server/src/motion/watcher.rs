//! One detector per camera whose motion source is "software": it follows
//! the camera's substream from the media hub, decodes it on a low-priority
//! thread and publishes DetectionStarted/Ended like the ONVIF watchers do.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use sqlx::PgPool;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use watchgrid_model::{DetectorState, EventType, MotionSource, MotionZone, SoftwareMotionStatus};

use super::analyzer::{Analyzer, Transition, cells};
use super::decoder::H264;
use crate::live::LiveRegistry;
use crate::media::{FeedState, Frame, MediaHub, StreamKind};
use crate::onvif::OnvifLinks;

/// Reported as the detection's topic (the events journal keeps it).
pub const TOPIC: &str = "Watchgrid/SoftwareMotion";
/// Analyse at most this often; decoding still sees every frame.
const ANALYSE_EVERY: i64 = 90_000 / 5;
/// Frames waiting for the decoder; beyond this it is behind and skips
/// ahead to the next keyframe instead of falling further back.
const QUEUE: usize = 32;
const RETRY: Duration = Duration::from_secs(5);
/// No video for this long ends a detection in progress: its end is judged
/// on stream time, which stops when the camera does.
const STALL: Duration = Duration::from_secs(5);
/// Diagnostics every this many analysed pictures (≈ 10 s).
const STATS_EVERY: u32 = 50;
/// How often a stand-in checks whether ONVIF events work (again).
const CHECK: Duration = Duration::from_secs(10);
/// No video this long: detection is reported as not working.
const NO_VIDEO: Duration = Duration::from_secs(15);
/// This many frames in a row that can't be decoded: not working.
const DECODE_FAILURES: u32 = 50;

/// What the decoding thread tells the watcher.
enum Report {
    Motion(Transition),
    /// A picture was decoded and analysed.
    Picture,
    Failing(String),
}

/// Show how Watchgrid's own detection is doing (`None`: not running).
/// Skips updates when `cancelled` is set so an old task being torn down
/// cannot overwrite a replacement task's status.
fn status(deps: &Deps, id: &str, state: Option<(DetectorState, Option<String>)>) {
    deps.live.update(id, |l| l.software_motion = state.map(|(state, detail)| SoftwareMotionStatus { state, detail }));
}

fn status_if_live(deps: &Deps, id: &str, cancelled: &AtomicBool, state: Option<(DetectorState, Option<String>)>) {
    if !cancelled.load(Ordering::Acquire) {
        status(deps, id, state);
    }
}

#[derive(Clone)]
pub struct Deps {
    pub db: PgPool,
    pub hub: Arc<MediaHub>,
    pub live: Arc<LiveRegistry>,
    /// Whether ONVIF cameras' events work (else detection stands in).
    pub links: Arc<OnvifLinks>,
    /// Where detections go (combined with the camera's own).
    pub detections: Arc<super::Detections>,
}

struct Running {
    task: JoinHandle<()>,
    /// A detection is in progress (closed if the task is replaced).
    active: Arc<AtomicBool>,
    /// Set to `true` before aborting so teardown never clobbers a new task.
    cancelled: Arc<AtomicBool>,
}

pub struct Detectors {
    deps: Deps,
    tasks: Mutex<HashMap<String, Running>>,
    /// Tests never decode video.
    enabled: bool,
}

impl Detectors {
    pub fn new(deps: Deps) -> Self {
        Self { deps, tasks: Mutex::new(HashMap::new()), enabled: true }
    }

    #[cfg(test)]
    pub fn inert(deps: Deps) -> Self {
        Self { enabled: false, ..Self::new(deps) }
    }

    /// (Re)start after the camera was added or changed; the task decides
    /// from the settings whether there is anything to do.
    pub fn apply(&self, id: &str, exists: bool) {
        if let Some(old) = self.tasks.lock().expect("detectors lock").remove(id) {
            old.cancelled.store(true, Ordering::Release);
            old.task.abort();
            if old.active.swap(false, Ordering::AcqRel) {
                end(&self.deps, id);
            }
            self.deps.live.update(id, |l| l.motion_fallback = false);
            status(&self.deps, id, None);
        }
        if exists && self.enabled {
            let active = Arc::new(AtomicBool::new(false));
            let cancelled = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(run(self.deps.clone(), id.to_string(), active.clone(), cancelled.clone()));
            self.tasks.lock().expect("detectors lock").insert(id.to_string(), Running { task, active, cancelled });
        }
    }

    /// Abort every software motion detector task (used on shutdown).
    pub fn stop_all(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().expect("detectors lock"));
        for (_, running) in tasks {
            running.cancelled.store(true, Ordering::Release);
            running.task.abort();
        }
    }
}

/// What the detector needs from the camera's settings.
struct Settings {
    sensitivity: u8,
    zones: Vec<MotionZone>,
}

enum Mode {
    /// Motion source "software": always detect.
    Always,
    /// Motion source "ONVIF": detect only while the camera's events don't work.
    StandIn,
}

async fn settings(db: &PgPool, id: &str) -> Result<Option<(Settings, Mode)>, String> {
    let camera = crate::cameras::repo_get(db, id).await.map_err(|e| e.to_string())?;
    Ok(camera.filter(|c| c.enabled && c.motion.enabled).and_then(|c| {
        let has_onvif = c.onvif.as_ref().is_some_and(|o| !o.url.trim().is_empty());
        let mode = match c.motion.source {
            MotionSource::Software => Mode::Always,
            MotionSource::Onvif if has_onvif => Mode::StandIn,
            _ => return None,
        };
        Some((Settings { sensitivity: c.motion.sensitivity, zones: c.motion.zones }, mode))
    }))
}

async fn run(deps: Deps, id: String, active: Arc<AtomicBool>, cancelled: Arc<AtomicBool>) {
    let (cfg, mode) = loop {
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        match settings(&deps.db, &id).await {
            Ok(Some(found)) => break found,
            Ok(None) => return, // gone, disabled, or no motion to detect here
            Err(e) => {
                tracing::warn!(camera = %id, "cannot load motion settings: {e}");
                tokio::time::sleep(RETRY).await;
            }
        }
    };
    match mode {
        Mode::Always => {
            tracing::info!(camera = %id, "software motion detection started");
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                follow(&deps, &id, &cfg, &active, &cancelled).await;
                if !cancelled.load(Ordering::Acquire) && active.swap(false, Ordering::AcqRel) {
                    end(&deps, &id);
                }
                tokio::time::sleep(RETRY).await;
            }
        }
        Mode::StandIn => stand_in(&deps, &id, &cfg, &active, &cancelled).await,
    }
}

/// For a camera whose motion should come from ONVIF: detect in software
/// while its events don't work, stop once they have worked for a while.
async fn stand_in(deps: &Deps, id: &str, cfg: &Settings, active: &AtomicBool, cancelled: &AtomicBool) {
    loop {
        while !deps.links.failing(id) {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            tokio::time::sleep(CHECK).await;
        }
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        tracing::warn!(camera = %id, "ONVIF motion events are not working: software motion detection stands in");
        deps.live.update(id, |l| l.motion_fallback = true);
        loop {
            let recovered = tokio::select! {
                () = follow(deps, id, cfg, active, cancelled) => false,
                () = until_working(deps, id) => true,
            };
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            if active.swap(false, Ordering::AcqRel) {
                end(deps, id);
            }
            if recovered {
                break;
            }
            tokio::time::sleep(RETRY).await;
        }
        if !cancelled.load(Ordering::Acquire) {
            deps.live.update(id, |l| l.motion_fallback = false);
            status_if_live(deps, id, cancelled, None);
            tracing::info!(camera = %id, "ONVIF motion events work again: software motion detection stopped");
        }
    }
}

async fn until_working(deps: &Deps, id: &str) {
    while deps.links.failing(id) {
        tokio::time::sleep(CHECK).await;
    }
}

/// Messages to the decoding thread.
enum Work {
    Track(Vec<u8>),
    Frame(Frame),
    /// The detection was closed because the stream stalled.
    Forget,
}

/// Feed the substream to a decoding thread until the feed ends.
async fn follow(deps: &Deps, id: &str, cfg: &Settings, active: &AtomicBool, cancelled: &AtomicBool) {
    // The hub serves the main stream when a camera has no substream.
    let mut sub = deps.hub.subscribe(id, StreamKind::Sub);
    // The feed may already be streaming: look at its current state first.
    sub.state.mark_changed();
    let (work, queue) = sync_channel::<Work>(QUEUE);
    let (report, mut transitions) = unbounded_channel::<Report>();
    status_if_live(deps, id, cancelled, Some((DetectorState::Starting, None)));
    let mut working = false;
    let working_reported = Arc::new(AtomicBool::new(false));
    let mut no_video_reported = false;
    let (sensitivity, zones, camera, worker_reported) = (cfg.sensitivity, cfg.zones.clone(), id.to_string(), working_reported.clone());
    let thread = std::thread::Builder::new()
        .name(format!("motion-{id}"))
        .spawn(move || decode_loop(&camera, queue, Analyzer::new(sensitivity, &zones), report, worker_reported));
    if let Err(e) = thread {
        tracing::error!(camera = %id, "cannot start motion detection: {e}");
        return;
    }
    let mut avcc: Option<Vec<u8>> = None;
    let mut pending_track: Option<Vec<u8>> = None;
    let mut unsupported_logged = false;
    // After a drop the decoder can only resume at a keyframe.
    let mut need_keyframe = true;
    let mut last_frame = Instant::now();
    let mut forget = false;
    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    loop {
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        tokio::select! {
            _ = watchdog.tick() => {
                if last_frame.elapsed() >= NO_VIDEO && !no_video_reported {
                    no_video_reported = true;
                    working = false;
                    working_reported.store(false, Ordering::Relaxed);
                    status_if_live(deps, id, cancelled, Some((DetectorState::Failing, Some(format!("no video from the substream for {} s", NO_VIDEO.as_secs())))));
                }
                if active.load(Ordering::Relaxed) && last_frame.elapsed() >= STALL {
                    tracing::debug!(camera = %id, "no video for {} s: software motion ended", STALL.as_secs());
                    active.store(false, Ordering::Relaxed);
                    if !cancelled.load(Ordering::Acquire) {
                        end(deps, id);
                    }
                    forget = true;
                }
                // Never block Tokio workers: retry pending track/forget non-blockingly.
                if let Some(cfg_bytes) = pending_track.take() {
                    match work.try_send(Work::Track(cfg_bytes)) {
                        Ok(()) => {}
                        Err(TrySendError::Full(Work::Track(cfg_bytes))) => pending_track = Some(cfg_bytes),
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
                if forget {
                    match work.try_send(Work::Forget) {
                        Ok(()) => forget = false,
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            }
            changed = sub.state.changed() => {
                if changed.is_err() {
                    return;
                }
                let FeedState::Streaming(info) = sub.state.borrow_and_update().clone() else { continue };
                if !info.is_h264() {
                    if !unsupported_logged {
                        tracing::warn!(camera = %id, codec = %info.codec, "software motion detection needs H.264; this stream is not");
                        unsupported_logged = true;
                        working = false;
                        working_reported.store(false, Ordering::Relaxed);
                        status_if_live(deps, id, cancelled, Some((DetectorState::Failing, Some(format!("the stream is {}; software detection needs H.264", info.codec_label())))));
                    }
                    avcc = None;
                    pending_track = None;
                    continue;
                }
                if avcc.as_deref() != Some(&info.track.decoder_config) {
                    avcc = Some(info.track.decoder_config.clone());
                    need_keyframe = true;
                    match work.try_send(Work::Track(info.track.decoder_config.clone())) {
                        Ok(()) => pending_track = None,
                        Err(TrySendError::Full(Work::Track(cfg_bytes))) => pending_track = Some(cfg_bytes),
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            }
            frame = sub.frames.recv() => match frame {
                Ok(frame) => {
                    last_frame = Instant::now();
                    no_video_reported = false;
                    if let Some(cfg_bytes) = pending_track.take() {
                        match work.try_send(Work::Track(cfg_bytes)) {
                            Ok(()) => {}
                            Err(TrySendError::Full(Work::Track(cfg_bytes))) => {
                                pending_track = Some(cfg_bytes);
                                need_keyframe = true;
                                continue;
                            }
                            Err(TrySendError::Full(_)) => continue,
                            Err(TrySendError::Disconnected(_)) => return,
                        }
                    }
                    if avcc.is_none() || (need_keyframe && !frame.keyframe) {
                        continue;
                    }
                    need_keyframe = false;
                    match work.try_send(Work::Frame(frame)) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => need_keyframe = true,
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
                Err(RecvError::Lagged(_)) => need_keyframe = true,
                Err(RecvError::Closed) => return,
            },
            report = transitions.recv() => match report {
                Some(Report::Picture) => {
                    if !working {
                        working = true;
                        status_if_live(deps, id, cancelled, Some((DetectorState::Working, None)));
                    }
                }
                Some(Report::Failing(why)) => {
                    working = false;
                    status_if_live(deps, id, cancelled, Some((DetectorState::Failing, Some(why))));
                }
                Some(Report::Motion(Transition::Started)) => {
                    if !cancelled.load(Ordering::Acquire) {
                        tracing::debug!(camera = %id, "software motion started");
                        active.store(true, Ordering::Relaxed);
                        deps.detections.start(id, EventType::Motion, super::Source::Software, TOPIC, Utc::now());
                    }
                }
                Some(Report::Motion(Transition::Ended)) => {
                    if !cancelled.load(Ordering::Acquire) {
                        tracing::debug!(camera = %id, "software motion ended");
                        active.store(false, Ordering::Relaxed);
                        end(deps, id);
                    }
                }
                None => return, // the thread gave up
            },
        }
    }
}

fn end(deps: &Deps, id: &str) {
    deps.detections.end(id, EventType::Motion, super::Source::Software, Utc::now());
}

/// Decode frames and analyse pictures until the sender goes away.
fn decode_loop(id: &str, queue: Receiver<Work>, mut analyzer: Analyzer, report: UnboundedSender<Report>, working_reported: Arc<AtomicBool>) {
    lower_priority();
    let mut decoder: Option<H264> = None;
    let mut last_analysed: Option<i64> = None;
    let mut errors = 0u32;
    let mut pictures = 0u32;
    // The stream carries B-frames (they explain a decoder that fails).
    let mut b_frames = false;
    while let Ok(work) = queue.recv() {
        let frame = match work {
            Work::Track(avcc) => {
                working_reported.store(false, Ordering::Relaxed);
                decoder = match H264::new(&avcc) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        tracing::warn!(camera = %id, "motion detection: {e}");
                        if report.send(Report::Failing(format!("the stream can't be decoded ({e})"))).is_err() {
                            return;
                        }
                        None
                    }
                };
                analyzer.reset();
                last_analysed = None;
                continue;
            }
            Work::Frame(frame) => frame,
            Work::Forget => {
                analyzer.forget();
                last_analysed = None;
                continue;
            }
        };
        let Some(h264) = decoder.as_mut() else { continue };
        b_frames = b_frames || super::slices::has_b_slice(&frame.data);
        match h264.decode(&frame.data, |p| cells(p.y, p.width, p.height, p.stride)) {
            Ok(Some(grid)) => {
                errors = 0;
                if last_analysed.is_some_and(|t| frame.pts < t) {
                    // The camera session restarted and with it the clock.
                    analyzer.reset();
                    last_analysed = None;
                }
                if last_analysed.is_some_and(|t| frame.pts - t < ANALYSE_EVERY) {
                    continue;
                }
                last_analysed = Some(frame.pts);
                pictures += 1;
                // Only notify once per working transition (no 5x/s channel spam).
                if !working_reported.swap(true, Ordering::Relaxed) && report.send(Report::Picture).is_err() {
                    return;
                }
                if pictures.is_multiple_of(STATS_EVERY) {
                    let (peak, trigger) = analyzer.take_peak();
                    tracing::debug!(camera = %id, "motion: {pictures} pictures analysed, largest change {:.2}% (triggers at {:.2}%)", peak * 100.0, trigger * 100.0);
                }
                if let Some(t) = analyzer.push(&grid, frame.pts as f64 / 90_000.0)
                    && report.send(Report::Motion(t)).is_err()
                {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                errors += 1;
                if errors == 1 || errors.is_multiple_of(500) {
                    tracing::debug!(camera = %id, "motion detection: cannot decode a frame: {e}");
                }
                let why = if b_frames { B_FRAMES.to_string() } else { format!("frames can't be decoded ({e})") };
                if errors == DECODE_FAILURES {
                    working_reported.store(false, Ordering::Relaxed);
                    if report.send(Report::Failing(why)).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// Why detection fails on a stream with B-frames, and what to do about it.
const B_FRAMES: &str = "the camera sends B-frames, which software motion detection can't decode. Turn off B-frames in the camera's video settings for this stream (often called Smart Codec or H.264+)";

/// Recording and live video matter more than motion analysis: run the
/// decoder at a lower CPU priority (nice 10, this thread only).
fn lower_priority() {
    // SAFETY: plain syscalls on the calling thread.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 10);
    }
}
