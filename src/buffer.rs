//! Replay-buffer packet storage, snapshot alignment, and generational `RingManager`
//! (Spec v3.1: B2, I3, I4, I7, I14).

use crate::clock::{HnsTimestamp, HNS_PER_SEC};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Extra seconds retained beyond `clip_duration_secs` to guarantee a preceding IDR keyframe.
pub const RING_SAFETY_MARGIN_SECS: u32 = 2;

/// Video bitstream codec stored in the ring buffer.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// Audio bitstream codec stored in the ring buffer.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    AacLc,
}

/// Immutable encoded media packet referencing shared compressed bytes (`Arc<[u8]>`).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    /// Timestamp captured BEFORE encoding (master HNS timeline).
    pub qpc_hns: HnsTimestamp,
    /// Packet duration in 100-nanosecond units.
    pub duration_hns: i64,
    /// `true` for video IDR keyframes (and always `true` for independent audio frames).
    pub is_keyframe: bool,
    /// Compressed elementary payload (AVCC/HVCC length-prefixed NALUs or raw AAC frame).
    pub data: Arc<[u8]>,
}

/// Codec configuration metadata required by the ISO-BMFF muxer for the video track.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct VideoTrackConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps_list: Vec<Vec<u8>>,
    pub pps_list: Vec<Vec<u8>>,
    /// Required only for HEVC (`hvcC`).
    pub vps_list: Vec<Vec<u8>>,
}

/// Codec configuration metadata required by the ISO-BMFF muxer for an audio track.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AudioTrackConfig {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    /// Measured & cached AAC encoder priming delay in samples (B3, typically ~2112 @ 48 kHz).
    pub priming_samples: u32,
    /// Human-readable track label (e.g. `"Game"`, `"Microphone"`).
    pub label: String,
}

/// Aligned slice of a single audio track inside a [`ClipSnapshot`].
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AudioTrackSnapshot {
    pub config: AudioTrackConfig,
    /// Positive gap in HNS when this track began strictly after `ClipSnapshot::t0_hns`.
    /// When `> 0`, the muxer writes an empty edit (`media_time = -1`) for this duration.
    pub start_offset_hns: i64,
    /// Samples to skip from the start of `packets` via the MP4 `elst` box (includes priming).
    pub skip_samples: u32,
    pub packets: Vec<EncodedPacket>,
}

/// Immutable, lock-free view of a clip handed to the muxer worker thread.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ClipSnapshot {
    /// Exact start timestamp anchored to the chosen video IDR keyframe.
    pub t0_hns: HnsTimestamp,
    /// End timestamp of the last included video packet (`last.qpc_hns + last.duration_hns`).
    pub end_hns: HnsTimestamp,
    pub video_config: VideoTrackConfig,
    pub video_packets: Vec<EncodedPacket>,
    pub audio_tracks: Vec<AudioTrackSnapshot>,
}

#[allow(dead_code)]
impl ClipSnapshot {
    /// Returns the total encoded payload size across video and all audio tracks (for I11).
    pub fn total_payload_bytes(&self) -> u64 {
        let video_bytes: u64 = self.video_packets.iter().map(|p| p.data.len() as u64).sum();
        let audio_bytes: u64 = self
            .audio_tracks
            .iter()
            .flat_map(|t| t.packets.iter())
            .map(|p| p.data.len() as u64)
            .sum();
        video_bytes + audio_bytes
    }

    /// Returns clip duration in 100-nanosecond units.
    pub fn duration_hns(&self) -> i64 {
        self.end_hns.delta_hns(self.t0_hns).max(0)
    }
}

/// Single-threaded ring buffer state storing compressed video and audio packets.
#[allow(dead_code)]
#[derive(Debug)]
pub struct RingState {
    max_window_hns: i64,
    video_config: VideoTrackConfig,
    audio_configs: Vec<AudioTrackConfig>,
    video: VecDeque<EncodedPacket>,
    audio: Vec<VecDeque<EncodedPacket>>,
}

#[allow(dead_code)]
impl RingState {
    /// Creates a new ring buffer retaining `clip_duration_secs + RING_SAFETY_MARGIN_SECS`.
    pub fn new(
        clip_duration_secs: u32,
        video_config: VideoTrackConfig,
        audio_configs: Vec<AudioTrackConfig>,
    ) -> Self {
        let window_secs = u64::from(clip_duration_secs.saturating_add(RING_SAFETY_MARGIN_SECS));
        let max_window_hns = (window_secs as i64).saturating_mul(HNS_PER_SEC);
        let audio_queues = (0..audio_configs.len()).map(|_| VecDeque::new()).collect();
        Self {
            max_window_hns,
            video_config,
            audio_configs,
            video: VecDeque::new(),
            audio: audio_queues,
        }
    }

    /// Appends a compressed video packet and trims expired packets while keeping a leading IDR.
    pub fn push_video(&mut self, pkt: EncodedPacket) {
        self.video.push_back(pkt);
        self.trim_video();
        self.trim_audio();
    }

    /// Appends a compressed audio packet to `track_idx` and trims packets older than the video
    /// floor (preserving one MDCT warm-up packet prior to the oldest retained video IDR).
    pub fn push_audio(&mut self, track_idx: usize, pkt: EncodedPacket) {
        assert!(track_idx < self.audio.len(), "track index out of range");
        self.audio[track_idx].push_back(pkt);
        self.trim_audio();
    }

    /// Returns the number of video packets currently stored.
    pub fn video_len(&self) -> usize {
        self.video.len()
    }

    /// Returns the number of audio packets currently stored for `track_idx`.
    pub fn audio_len(&self, track_idx: usize) -> usize {
        self.audio[track_idx].len()
    }

    /// Returns the retained video duration in 100-nanosecond units.
    pub fn buffered_duration_hns(&self) -> i64 {
        let (Some(first), Some(last)) = (self.video.front(), self.video.back()) else {
            return 0;
        };
        let end = last.qpc_hns.as_hns().saturating_add(last.duration_hns);
        end.saturating_sub(first.qpc_hns.as_hns()).max(0)
    }

    /// Selects the latest IDR keyframe at or before `target_t0_hns` (I4).
    ///
    /// Falls back to the oldest available IDR when the ring holds less than requested.
    pub fn select_keyframe_index(&self, target_t0_hns: HnsTimestamp) -> Option<usize> {
        let mut latest_before = None;
        let mut oldest_idr = None;

        for (idx, pkt) in self.video.iter().enumerate() {
            if !pkt.is_keyframe {
                continue;
            }
            if oldest_idr.is_none() {
                oldest_idr = Some(idx);
            }
            if pkt.qpc_hns <= target_t0_hns {
                latest_before = Some(idx);
            } else {
                break;
            }
        }

        latest_before.or(oldest_idr)
    }

    /// Builds an immutable [`ClipSnapshot`] anchored to the chosen video IDR keyframe.
    ///
    /// Only `Arc<[u8]>` handles are cloned; compressed payloads are never copied.
    pub fn build_snapshot(&self, requested_secs: u32) -> Option<ClipSnapshot> {
        let last_video = self.video.back()?;
        let end_val = last_video
            .qpc_hns
            .as_hns()
            .saturating_add(last_video.duration_hns);
        let end_hns = HnsTimestamp(end_val);
        let requested_hns = i64::from(requested_secs).saturating_mul(HNS_PER_SEC);
        let target_t0 = HnsTimestamp(end_hns.as_hns().saturating_sub(requested_hns));

        let idr_idx = self.select_keyframe_index(target_t0)?;
        let t0_hns = self.video[idr_idx].qpc_hns;

        let video_packets: Vec<EncodedPacket> = self.video.iter().skip(idr_idx).cloned().collect();
        let audio_tracks = self
            .audio_configs
            .iter()
            .zip(self.audio.iter())
            .map(|(cfg, queue)| slice_audio_track(cfg, queue, t0_hns, end_hns))
            .collect();

        Some(ClipSnapshot {
            t0_hns,
            end_hns,
            video_config: self.video_config.clone(),
            video_packets,
            audio_tracks,
        })
    }

    fn trim_video(&mut self) {
        let Some(last) = self.video.back() else {
            return;
        };
        let end_hns = last.qpc_hns.as_hns().saturating_add(last.duration_hns);
        let cutoff = HnsTimestamp(end_hns.saturating_sub(self.max_window_hns));

        let mut drop_to = 0;
        for (idx, pkt) in self.video.iter().enumerate() {
            if pkt.qpc_hns > cutoff {
                break;
            }
            if pkt.is_keyframe {
                drop_to = idx;
            }
        }

        if drop_to > 0 {
            self.video.drain(0..drop_to);
        }
    }

    fn trim_audio(&mut self) {
        let Some(oldest_video) = self.video.front() else {
            return;
        };
        let floor = oldest_video.qpc_hns;

        for queue in &mut self.audio {
            // Keep the last packet at or before `floor` as the MDCT warm-up packet.
            let mut drop_to = 0;
            for (idx, pkt) in queue.iter().enumerate() {
                if pkt.qpc_hns <= floor {
                    drop_to = idx;
                } else {
                    break;
                }
            }
            if drop_to > 0 {
                queue.drain(0..drop_to);
            }
        }
    }
}

#[allow(dead_code)]
fn slice_audio_track(
    cfg: &AudioTrackConfig,
    queue: &VecDeque<EncodedPacket>,
    t0_hns: HnsTimestamp,
    end_hns: HnsTimestamp,
) -> AudioTrackSnapshot {
    if queue.is_empty() {
        return AudioTrackSnapshot {
            config: cfg.clone(),
            start_offset_hns: 0,
            skip_samples: cfg.priming_samples,
            packets: Vec::new(),
        };
    }

    let mut warmup_idx = None;
    for (idx, pkt) in queue.iter().enumerate() {
        if pkt.qpc_hns <= t0_hns {
            warmup_idx = Some(idx);
        } else {
            break;
        }
    }

    if let Some(idx) = warmup_idx {
        let first_qpc = queue[idx].qpc_hns;
        let delta_hns = t0_hns.delta_hns(first_qpc).max(0);
        let offset_samples = hns_to_samples_rounded(delta_hns, cfg.sample_rate);
        AudioTrackSnapshot {
            config: cfg.clone(),
            start_offset_hns: 0,
            skip_samples: cfg.priming_samples.saturating_add(offset_samples),
            packets: queue
                .iter()
                .skip(idx)
                .take_while(|pkt| pkt.qpc_hns < end_hns)
                .cloned()
                .collect(),
        }
    } else {
        // Track started strictly after `t0_hns` (e.g., microphone reconnected late).
        let first_qpc = queue[0].qpc_hns;
        if first_qpc >= end_hns {
            return AudioTrackSnapshot {
                config: cfg.clone(),
                start_offset_hns: 0,
                skip_samples: cfg.priming_samples,
                packets: Vec::new(),
            };
        }
        let gap_hns = first_qpc.delta_hns(t0_hns).max(0);
        AudioTrackSnapshot {
            config: cfg.clone(),
            start_offset_hns: gap_hns,
            skip_samples: cfg.priming_samples,
            packets: queue
                .iter()
                .take_while(|pkt| pkt.qpc_hns < end_hns)
                .cloned()
                .collect(),
        }
    }
}

/// Seconds of active ring data required after a resolution change before dropping `previous_ring`
/// (I3, I7).
pub const MIN_ACTIVE_SECS_AFTER_RESIZE: i64 = 10;

/// Identifies which ring supplied a snapshot (I3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotSource {
    Active,
    ActiveReducedDuration,
    PreviousResolution,
}

/// Snapshot returned by [`RingManager::snapshot`] along with provenance metadata.
#[derive(Debug, Clone)]
pub struct SnapshotOutcome {
    pub snapshot: ClipSnapshot,
    pub source: SnapshotSource,
}

/// Generational ring-buffer manager stored under a single `Mutex` (I3, I7, I14, B2).
#[derive(Debug)]
pub struct RingManager {
    clip_duration_secs: u32,
    active_ring: Option<RingState>,
    previous_ring: Option<ClipSnapshot>,
    previous_is_diff_res: bool,
    previous_expires_at: Option<Instant>,
    frozen_until: Option<Instant>,
    last_resolution: Option<(u32, u32)>,
    resized_recently: bool,
}

impl RingManager {
    /// Creates an empty manager ready for the first game capture session.
    pub fn new(clip_duration_secs: u32) -> Self {
        Self {
            clip_duration_secs,
            active_ring: None,
            previous_ring: None,
            previous_is_diff_res: false,
            previous_expires_at: None,
            frozen_until: None,
            last_resolution: None,
            resized_recently: false,
        }
    }

    /// Updates the requested clip duration (applied on subsequent snapshots and new rings).
    #[allow(dead_code)]
    pub fn set_clip_duration_secs(&mut self, secs: u32) {
        self.clip_duration_secs = secs;
    }

    /// Starts or replaces the active ring. Preserves the prior ring into `previous_ring` (capped
    /// at `min(clip_duration_secs, 60)` seconds per I7) across resolution changes, occlusion
    /// unfreezes, or capture pipeline rebuilds so recent gameplay is never lost.
    pub fn start_or_resize(
        &mut self,
        video_cfg: VideoTrackConfig,
        audio_cfgs: Vec<AudioTrackConfig>,
        now: Instant,
    ) {
        self.expire_if_due(now);
        let new_res = (video_cfg.width, video_cfg.height);
        let is_resize = self.last_resolution.is_some_and(|old| old != new_res);
        let has_prior_gameplay = self
            .active_ring
            .as_ref()
            .is_some_and(|r| r.buffered_duration_hns() >= HNS_PER_SEC);

        if is_resize || has_prior_gameplay {
            let cap_secs = self.clip_duration_secs.min(60);
            if let Some(prev) = self
                .active_ring
                .as_ref()
                .and_then(|r| r.build_snapshot(cap_secs))
            {
                let ttl = Duration::from_secs(u64::from(cap_secs));
                self.previous_ring = Some(prev);
                self.previous_is_diff_res = is_resize;
                self.previous_expires_at = Some(now + ttl);
                self.resized_recently = is_resize;
            }
        } else if self.previous_ring.is_none() {
            self.previous_is_diff_res = false;
            self.previous_expires_at = None;
            self.resized_recently = false;
        }

        self.active_ring = Some(RingState::new(
            self.clip_duration_secs,
            video_cfg,
            audio_cfgs,
        ));
        self.frozen_until = None;
        self.last_resolution = Some(new_res);
    }

    /// Appends a video packet unless the ring is currently frozen. Drops `previous_ring` early
    /// once `active_ring` holds at least 10 s (I7).
    pub fn push_video(&mut self, pkt: EncodedPacket) {
        if self.frozen_until.is_some() {
            return;
        }
        let Some(ring) = self.active_ring.as_mut() else {
            return;
        };
        ring.push_video(pkt);

        if self.previous_ring.is_some()
            && ring.buffered_duration_hns() >= MIN_ACTIVE_SECS_AFTER_RESIZE * HNS_PER_SEC
        {
            self.previous_ring = None;
            self.previous_is_diff_res = false;
            self.previous_expires_at = None;
        }
    }

    /// Appends an audio packet unless the ring is currently frozen.
    pub fn push_audio(&mut self, track_idx: usize, pkt: EncodedPacket) {
        if self.frozen_until.is_some() {
            return;
        }
        if let Some(ring) = self.active_ring.as_mut() {
            ring.push_audio(track_idx, pkt);
        }
    }

    /// Freezes the active ring immediately (stopping pushes) for `clip_duration_secs` (B2, A1).
    pub fn freeze(&mut self, now: Instant) {
        if self.active_ring.is_some() && self.frozen_until.is_none() {
            self.frozen_until = Some(now + Duration::from_secs(u64::from(self.clip_duration_secs)));
        }
    }

    /// Returns `true` when the active ring is currently frozen.
    #[allow(dead_code)]
    pub fn is_frozen(&self) -> bool {
        self.frozen_until.is_some()
    }

    /// Drops expired `previous_ring` and expired frozen `active_ring`.
    pub fn expire_if_due(&mut self, now: Instant) {
        if self.previous_expires_at.is_some_and(|exp| now >= exp) {
            self.previous_ring = None;
            self.previous_is_diff_res = false;
            self.previous_expires_at = None;
        }
        if self.frozen_until.is_some_and(|exp| now >= exp) {
            self.active_ring = None;
            self.frozen_until = None;
            self.last_resolution = None;
            self.resized_recently = false;
        }
    }

    /// Builds a snapshot obeying the I3 resolution-change & freeze-retention rules.
    pub fn snapshot(&mut self, now: Instant) -> Option<SnapshotOutcome> {
        self.expire_if_due(now);
        let min_active_hns = MIN_ACTIVE_SECS_AFTER_RESIZE * HNS_PER_SEC;
        let prev_source = if self.previous_is_diff_res {
            SnapshotSource::PreviousResolution
        } else {
            SnapshotSource::Active
        };

        if let Some(active) = self.active_ring.as_ref() {
            let buffered = active.buffered_duration_hns();
            if buffered < min_active_hns {
                if let Some(prev) = self.previous_ring.clone() {
                    return Some(SnapshotOutcome {
                        snapshot: prev,
                        source: prev_source,
                    });
                }
            }
            if let Some(snap) = active.build_snapshot(self.clip_duration_secs) {
                let source = if self.resized_recently && buffered < min_active_hns {
                    SnapshotSource::ActiveReducedDuration
                } else {
                    SnapshotSource::Active
                };
                return Some(SnapshotOutcome {
                    snapshot: snap,
                    source,
                });
            }
        }

        self.previous_ring.clone().map(|prev| SnapshotOutcome {
            snapshot: prev,
            source: prev_source,
        })
    }
}

/// Converts a non-negative HNS duration to samples with round-to-nearest integer math.
#[allow(dead_code)]
fn hns_to_samples_rounded(hns: i64, sample_rate: u32) -> u32 {
    if hns <= 0 || sample_rate == 0 {
        return 0;
    }
    let numer = hns as i128 * i64::from(sample_rate) as i128 + (HNS_PER_SEC as i128 / 2);
    let samples = numer / HNS_PER_SEC as i128;
    samples.clamp(0, i128::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_video_cfg() -> VideoTrackConfig {
        VideoTrackConfig {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            sps_list: vec![vec![0x67, 0x64, 0x00, 0x2A]],
            pps_list: vec![vec![0x68, 0xEE, 0x3C, 0x80]],
            vps_list: Vec::new(),
        }
    }

    fn test_audio_cfg(label: &str, priming_samples: u32) -> AudioTrackConfig {
        AudioTrackConfig {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            priming_samples,
            label: label.to_string(),
        }
    }

    fn mk_pkt(qpc_ms: i64, dur_ms: i64, is_keyframe: bool, bytes: usize) -> EncodedPacket {
        EncodedPacket {
            qpc_hns: HnsTimestamp(qpc_ms * 10_000),
            duration_hns: dur_ms * 10_000,
            is_keyframe,
            data: Arc::from(vec![0xAA; bytes]),
        }
    }

    #[test]
    fn prefers_idr_at_or_before_target_never_shorter() {
        let mut ring = RingState::new(5, test_video_cfg(), vec![]);
        // Push 8 seconds of 1 fps GOP = 1s (one IDR per second) with 500 ms P-frames.
        for sec in 0..8 {
            ring.push_video(mk_pkt(sec * 1_000, 500, true, 100));
            ring.push_video(mk_pkt(sec * 1_000 + 500, 500, false, 50));
        }

        // end = 8000 ms, requested = 4500 ms? Use 5 s -> target = 3000 ms -> IDR at 3000 ms.
        let snap = ring.build_snapshot(5).unwrap();
        assert_eq!(snap.t0_hns, HnsTimestamp(3_000 * 10_000));
        assert_eq!(snap.end_hns, HnsTimestamp(8_000 * 10_000));
        assert_eq!(snap.duration_hns(), 5 * HNS_PER_SEC);

        // Request 4 s when end = 8500 ms -> target = 4500 ms -> picks 4000 ms IDR (4.5 s clip).
        ring.push_video(mk_pkt(8_000, 500, true, 100));
        let snap2 = ring.build_snapshot(4).unwrap();
        assert_eq!(snap2.t0_hns, HnsTimestamp(4_000 * 10_000));
        assert!(snap2.duration_hns() >= 4 * HNS_PER_SEC);
    }

    #[test]
    fn falls_back_to_oldest_idr_when_buffer_is_short() {
        let mut ring = RingState::new(30, test_video_cfg(), vec![]);
        ring.push_video(mk_pkt(0, 500, false, 20)); // orphan P-frame before first IDR
        ring.push_video(mk_pkt(500, 500, true, 100));
        ring.push_video(mk_pkt(1_000, 500, false, 50));

        let snap = ring.build_snapshot(30).unwrap();
        assert_eq!(snap.t0_hns, HnsTimestamp(500 * 10_000));
        assert_eq!(snap.video_packets.len(), 2);
        assert!(snap.video_packets[0].is_keyframe);
    }

    #[test]
    fn trim_retains_leading_idr_and_window() {
        let mut ring = RingState::new(5, test_video_cfg(), vec![]);
        // Window = 7 s. Push 15 s (one IDR per second).
        for sec in 0..15 {
            ring.push_video(mk_pkt(sec * 1_000, 1_000, true, 10));
        }

        assert!(ring.video[0].is_keyframe);
        let retained = ring.buffered_duration_hns();
        assert!(retained >= 7 * HNS_PER_SEC);
        assert!(retained <= 9 * HNS_PER_SEC);
    }

    #[test]
    fn audio_alignment_includes_priming_and_mdct_warmup() {
        let game = test_audio_cfg("Game", 2112);
        let mut ring = RingState::new(5, test_video_cfg(), vec![game]);

        ring.push_video(mk_pkt(1_000, 1_000, true, 100));
        ring.push_video(mk_pkt(2_000, 1_000, true, 100));

        // Audio packet starts 10 ms before video IDR at 1000 ms.
        ring.push_audio(0, mk_pkt(900, 21, true, 10));
        ring.push_audio(0, mk_pkt(990, 21, true, 10));
        ring.push_audio(0, mk_pkt(1_011, 21, true, 10));

        let snap = ring.build_snapshot(5).unwrap();
        let a = &snap.audio_tracks[0];
        assert_eq!(a.start_offset_hns, 0);
        // 10 ms @ 48 kHz = 480 samples + 2112 priming = 2592.
        assert_eq!(a.skip_samples, 2112 + 480);
        assert_eq!(a.packets[0].qpc_hns, HnsTimestamp(990 * 10_000));
        assert_eq!(a.packets.len(), 2);
    }

    #[test]
    fn late_audio_track_sets_empty_edit_offset() {
        let mic = test_audio_cfg("Mic", 2112);
        let mut ring = RingState::new(5, test_video_cfg(), vec![mic]);

        ring.push_video(mk_pkt(1_000, 1_000, true, 100));
        ring.push_video(mk_pkt(2_000, 1_000, true, 100));
        // Mic started 250 ms after T_0.
        ring.push_audio(0, mk_pkt(1_250, 21, true, 15));

        let snap = ring.build_snapshot(5).unwrap();
        let m = &snap.audio_tracks[0];
        assert_eq!(m.start_offset_hns, 250 * 10_000);
        assert_eq!(m.skip_samples, 2112);
        assert_eq!(m.packets.len(), 1);
    }

    #[test]
    fn total_payload_bytes_sums_all_tracks() {
        let game = test_audio_cfg("Game", 2112);
        let mic = test_audio_cfg("Mic", 2112);
        let mut ring = RingState::new(5, test_video_cfg(), vec![game, mic]);

        ring.push_video(mk_pkt(0, 1_000, true, 500));
        ring.push_video(mk_pkt(1_000, 1_000, false, 200));
        ring.push_audio(0, mk_pkt(0, 21, true, 40));
        ring.push_audio(1, mk_pkt(0, 21, true, 60));

        let snap = ring.build_snapshot(5).unwrap();
        assert_eq!(snap.total_payload_bytes(), 800);
    }

    #[test]
    fn ring_manager_handles_resize_and_early_drop() {
        let mut mgr = RingManager::new(30);
        let t0 = Instant::now();
        let mut v1080 = test_video_cfg();
        v1080.width = 1920;
        v1080.height = 1080;
        mgr.start_or_resize(v1080, vec![], t0);
        for sec in 0..12 {
            mgr.push_video(mk_pkt(sec * 1_000, 1_000, true, 50));
        }

        // Resize to 1440p: old 1080p ring stays in `previous_ring`.
        let mut v1440 = test_video_cfg();
        v1440.width = 2560;
        v1440.height = 1440;
        mgr.start_or_resize(v1440, vec![], t0 + Duration::from_secs(12));
        mgr.push_video(mk_pkt(0, 1_000, true, 50));
        mgr.push_video(mk_pkt(1_000, 1_000, true, 50));

        // Active < 10 s -> returns previous 1080p snapshot.
        let out = mgr.snapshot(t0 + Duration::from_secs(14)).unwrap();
        assert_eq!(out.source, SnapshotSource::PreviousResolution);
        assert_eq!(out.snapshot.video_config.height, 1080);

        // Push up to 10 s of active 1440p -> `previous_ring` is dropped immediately (I7).
        for sec in 2..11 {
            mgr.push_video(mk_pkt(sec * 1_000, 1_000, true, 50));
        }
        assert!(mgr.previous_ring.is_none());
        let out2 = mgr.snapshot(t0 + Duration::from_secs(23)).unwrap();
        assert_eq!(out2.source, SnapshotSource::Active);
        assert_eq!(out2.snapshot.video_config.height, 1440);
    }

    #[test]
    fn ring_manager_freeze_blocks_new_pushes_until_expiry() {
        let mut mgr = RingManager::new(5);
        let t0 = Instant::now();
        mgr.start_or_resize(test_video_cfg(), vec![], t0);
        mgr.push_video(mk_pkt(0, 1_000, true, 100));
        mgr.push_video(mk_pkt(1_000, 1_000, true, 100));

        mgr.freeze(t0 + Duration::from_secs(2));
        assert!(mgr.is_frozen());
        // Desktop frames pushed while frozen are ignored.
        mgr.push_video(mk_pkt(2_000, 1_000, true, 100));

        let snap = mgr.snapshot(t0 + Duration::from_secs(4)).unwrap();
        assert_eq!(snap.snapshot.video_packets.len(), 2);

        // After clip_duration expires, frozen ring is released.
        assert!(mgr.snapshot(t0 + Duration::from_secs(8)).is_none());
    }

    #[test]
    fn ring_manager_preserves_frozen_gameplay_across_same_res_resume() {
        let mut mgr = RingManager::new(30);
        let t0 = Instant::now();
        mgr.start_or_resize(test_video_cfg(), vec![], t0);
        for sec in 0..25 {
            mgr.push_video(mk_pkt(sec * 1_000, 1_000, true, 100));
        }

        // User Alt+Tabs for 4 s and returns to the same 1080p game.
        mgr.freeze(t0 + Duration::from_secs(25));
        mgr.start_or_resize(test_video_cfg(), vec![], t0 + Duration::from_secs(29));
        mgr.push_video(mk_pkt(0, 1_000, true, 100));
        mgr.push_video(mk_pkt(1_000, 1_000, true, 100));

        // Pressing hotkey 2 s after returning still delivers the 25 s pre-Alt+Tab clip!
        let out = mgr.snapshot(t0 + Duration::from_secs(31)).unwrap();
        assert_eq!(out.source, SnapshotSource::Active);
        assert_eq!(out.snapshot.video_packets.len(), 25);
    }

    #[test]
    fn audio_tail_beyond_video_end_is_trimmed() {
        let game = test_audio_cfg("Game", 0);
        let mut ring = RingState::new(5, test_video_cfg(), vec![game]);
        ring.push_video(mk_pkt(1_000, 1_000, true, 100)); // video ends at 2000 ms

        ring.push_audio(0, mk_pkt(1_000, 21, true, 10));
        ring.push_audio(0, mk_pkt(1_500, 21, true, 10));
        ring.push_audio(0, mk_pkt(2_500, 21, true, 10)); // past video end_hns (2000 ms)

        let snap = ring.build_snapshot(5).unwrap();
        assert_eq!(snap.audio_tracks[0].packets.len(), 2);
    }
}
