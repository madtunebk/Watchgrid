//! Recent frames of a feed, kept only while someone asked for pre-record,
//! so an event recording can start a few seconds before the event. Audio
//! is kept alongside for the same time.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::Frame;
use super::audio::AudioFrame;
use super::boxes::TIMESCALE;

/// Video pre-record starts at a keyframe up to one interval earlier than
/// asked; audio keeps this much more so it covers that.
const AUDIO_SLACK_SECS: u32 = 10;
/// Hard per-feed memory cap so a stream without keyframes (or huge bitrate)
/// can never OOM the NVR.
const MAX_VIDEO_BYTES: usize = 32 * 1024 * 1024;
/// Hard per-feed frame cap (~30 s at 60 fps).
const MAX_VIDEO_FRAMES: usize = 1800;
/// Hard per-feed audio packet cap (~50 s at 50 pkt/s).
const MAX_AUDIO_PACKETS: usize = 2500;
/// Backwards PTS jump larger than this resets the buffer.
const PTS_RESET_BACKWARDS: i64 = 5 * TIMESCALE as i64;

#[derive(Default)]
struct VideoBuf {
    frames: VecDeque<Frame>,
    bytes: usize,
}

impl VideoBuf {
    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }

    fn pop_front(&mut self) {
        if let Some(f) = self.frames.pop_front() {
            self.bytes = self.bytes.saturating_sub(f.data.len());
        }
    }

    fn drain_front(&mut self, n: usize) {
        for f in self.frames.drain(..n) {
            self.bytes = self.bytes.saturating_sub(f.data.len());
        }
    }
}

#[derive(Default)]
pub struct Preroll {
    /// Max seconds currently requested across active leases; 0 = keep nothing.
    keep_secs: AtomicU32,
    next_lease: AtomicU64,
    leases: Mutex<HashMap<u64, u32>>,
    frames: Mutex<VideoBuf>,
    audio: Mutex<VecDeque<AudioFrame>>,
}

/// RAII lease keeping `secs` of pre-record buffered; when the last lease
/// drops, `keep_secs` returns to 0 and the buffer is freed immediately.
pub struct PrerollLease {
    preroll: Arc<Preroll>,
    id: u64,
}

impl Drop for PrerollLease {
    fn drop(&mut self) {
        self.preroll.release(self.id);
    }
}

impl Preroll {
    /// Request at least `secs` of pre-record until the returned lease drops.
    pub fn acquire(self: &Arc<Self>, secs: u32) -> PrerollLease {
        let id = self.next_lease.fetch_add(1, Ordering::Relaxed);
        let max_secs = {
            let mut leases = self.leases.lock().expect("preroll lease lock");
            leases.insert(id, secs);
            leases.values().copied().max().unwrap_or(0)
        };
        self.apply_keep(max_secs);
        PrerollLease { preroll: Arc::clone(self), id }
    }

    fn release(&self, id: u64) {
        let max_secs = {
            let mut leases = self.leases.lock().expect("preroll lease lock");
            leases.remove(&id);
            leases.values().copied().max().unwrap_or(0)
        };
        self.apply_keep(max_secs);
    }

    fn apply_keep(&self, secs: u32) {
        self.keep_secs.store(secs, Ordering::Relaxed);
        if secs == 0 {
            self.clear();
        }
    }

    #[cfg(test)]
    pub fn set_keep(&self, secs: u32) {
        self.apply_keep(secs);
    }

    pub fn clear(&self) {
        self.frames.lock().expect("preroll lock").clear();
        self.audio.lock().expect("preroll lock").clear();
    }

    /// Keep audio for as long as video (plus slack for the keyframe start).
    pub fn push_audio(&self, packet: &AudioFrame) {
        let keep = self.keep_secs.load(Ordering::Relaxed);
        if keep == 0 {
            return;
        }
        let mut audio = self.audio.lock().expect("preroll lock");
        if audio.back().is_some_and(|last| packet.pts < last.pts.saturating_sub(PTS_RESET_BACKWARDS)) {
            audio.clear();
        }
        audio.push_back(packet.clone());
        let cutoff = packet.pts.saturating_sub(i64::from(keep.saturating_add(AUDIO_SLACK_SECS)) * i64::from(TIMESCALE));
        while audio.front().is_some_and(|p| p.pts < cutoff) || audio.len() > MAX_AUDIO_PACKETS {
            audio.pop_front();
        }
    }

    /// Audio packets from `from_pts` on (the pre-record's first video frame).
    pub fn audio_since(&self, from_pts: i64) -> Vec<AudioFrame> {
        self.audio.lock().expect("preroll lock").iter().filter(|p| p.pts >= from_pts).cloned().collect()
    }

    /// Add a frame, dropping what is older than needed and enforcing hard
    /// byte/frame caps. Keeps one extra keyframe interval when within limits
    /// so a clip can always start on a keyframe.
    pub fn push(&self, frame: &Frame) {
        let keep = self.keep_secs.load(Ordering::Relaxed);
        if keep == 0 {
            return;
        }
        let mut buf = self.frames.lock().expect("preroll lock");
        if buf.frames.back().is_some_and(|last| frame.pts < last.pts.saturating_sub(PTS_RESET_BACKWARDS)) {
            buf.clear();
        }
        buf.bytes = buf.bytes.saturating_add(frame.data.len());
        buf.frames.push_back(frame.clone());
        let cutoff = frame.pts.saturating_sub(i64::from(keep) * i64::from(TIMESCALE));
        // Drop from the front while the *next* keyframe is still old enough.
        while let Some(next_key) = buf.frames.iter().skip(1).position(|f| f.keyframe).map(|i| i + 1) {
            if buf.frames[next_key].pts <= cutoff {
                buf.drain_front(next_key);
            } else {
                break;
            }
        }
        // Hard RAM/count guard: prefer dropping whole GOPs, fall back to front pop.
        while buf.bytes > MAX_VIDEO_BYTES || buf.frames.len() > MAX_VIDEO_FRAMES {
            if let Some(next_key) = buf.frames.iter().skip(1).position(|f| f.keyframe).map(|i| i + 1) {
                buf.drain_front(next_key);
            } else if buf.frames.len() > 1 {
                buf.pop_front();
            } else {
                break;
            }
        }
    }

    /// Frames from the last keyframe at or before `secs` ago up to now.
    pub fn snapshot(&self, secs: u32) -> Vec<Frame> {
        let buf = self.frames.lock().expect("preroll lock");
        let Some(newest) = buf.frames.back().map(|f| f.pts) else { return Vec::new() };
        let cutoff = newest.saturating_sub(i64::from(secs) * i64::from(TIMESCALE));
        let start = buf.frames.iter().rposition(|f| f.keyframe && f.pts <= cutoff).or_else(|| buf.frames.iter().position(|f| f.keyframe));
        start.map(|i| buf.frames.iter().skip(i).cloned().collect()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 fps with a keyframe every 4 s.
    fn frames(n: i64) -> Vec<Frame> {
        (0..n).map(|s| Frame { pts: s * i64::from(TIMESCALE), keyframe: s % 4 == 0, data: vec![0u8; 4].into() }).collect()
    }

    #[test]
    fn keeps_enough_to_start_on_a_keyframe() {
        let p = Preroll::default();
        for f in frames(20) {
            p.push(&f); // nothing kept yet
        }
        assert!(p.snapshot(5).is_empty());
        p.set_keep(5);
        for f in frames(20) {
            p.push(&f);
        }
        // Newest is 19 s; 5 s back is 14 s; the keyframe at or before it is 12 s.
        let snap = p.snapshot(5);
        assert_eq!(snap.first().map(|f| f.pts / i64::from(TIMESCALE)), Some(12));
        assert!(snap[0].keyframe);
        assert_eq!(snap.last().map(|f| f.pts / i64::from(TIMESCALE)), Some(19));
        p.set_keep(0);
        assert!(p.snapshot(5).is_empty());
    }

    #[test]
    fn audio_is_kept_as_long_as_video_and_cut_at_the_clip_start() {
        let p = Preroll::default();
        p.set_keep(5);
        for s in 0..30 {
            p.push_audio(&AudioFrame { pts: s * i64::from(TIMESCALE), data: vec![1].into() });
        }
        // Newest 29 s; 5 + 10 s kept.
        assert_eq!(p.audio_since(0).first().map(|a| a.pts / i64::from(TIMESCALE)), Some(14));
        assert_eq!(p.audio_since(20 * i64::from(TIMESCALE)).len(), 10);
        p.set_keep(0);
        assert!(p.audio_since(0).is_empty());
    }

    #[test]
    fn leases_track_max_keep_and_clear_on_last_drop() {
        let p = Arc::new(Preroll::default());
        let l1 = p.acquire(5);
        let l2 = p.acquire(12);
        assert_eq!(p.keep_secs.load(Ordering::Relaxed), 12);
        for f in frames(10) {
            p.push(&f);
        }
        assert!(!p.snapshot(5).is_empty());
        drop(l2);
        assert_eq!(p.keep_secs.load(Ordering::Relaxed), 5);
        assert!(!p.snapshot(5).is_empty());
        drop(l1);
        assert_eq!(p.keep_secs.load(Ordering::Relaxed), 0);
        assert!(p.snapshot(5).is_empty(), "buffer freed when last lease drops");
    }

    #[test]
    fn enforces_hard_frame_and_byte_caps_without_keyframes() {
        let p = Preroll::default();
        p.set_keep(30);
        // Push more frames than MAX_VIDEO_FRAMES with no keyframes after frame 0.
        for i in 0..(MAX_VIDEO_FRAMES + 200) {
            p.push(&Frame { pts: i as i64 * 1000, keyframe: i == 0, data: vec![0u8; 64].into() });
        }
        let buf = p.frames.lock().unwrap();
        assert!(buf.frames.len() <= MAX_VIDEO_FRAMES);
        assert!(buf.bytes <= MAX_VIDEO_BYTES);
    }
}
