//! Hand-rolled ISO-BMFF (MP4) writer with 2-pass in-memory faststart (`moov` before `mdat`),
//! ~500 ms chunk interleaving, automatic `stco`/`co64` selection, BT.709 `colr`, per-track `elst`
//! priming/empty-edit support, and AAC `roll` sample grouping (Spec v3.1: B3, I11, M1, M3).

use crate::buffer::{AudioCodec, AudioTrackSnapshot, ClipSnapshot, EncodedPacket, VideoCodec};
use crate::clock::HNS_PER_SEC;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Global movie/video timescale (11.1 us precision; fits >13 hours in `u32`).
const MOVIE_TIMESCALE: u32 = 90_000;
/// Target interleaving chunk duration (500 ms).
const CHUNK_TARGET_HNS: i64 = HNS_PER_SEC / 2;
/// Minimum free disk margin required beyond snapshot payload size (I11).
#[allow(dead_code)]
pub const DISK_SAFETY_MARGIN_BYTES: u64 = 512 * 1024 * 1024;
/// Threshold at which Windows long-path prefixing (`\\?\`) is applied (M3).
#[allow(dead_code)]
const LONG_PATH_THRESHOLD: usize = 240;
/// 32-bit unsigned offset boundary (4 GiB) for `stco` vs `co64` promotion (M1).
const FOUR_GIB: u64 = 1_u64 << 32;

/// Identity 3x3 display matrix for `mvhd` and `tkhd` (ISO/IEC 14496-12).
const IDENTITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// Errors emitted while validating or writing an MP4 file.
#[allow(dead_code)]
#[derive(Debug)]
pub enum MuxError {
    EmptyVideo,
    InvalidCodecConfig(String),
    InsufficientDiskSpace { required: u64, available: u64 },
    Io(io::Error),
}

impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyVideo => f.write_str("snapshot contains no video packets"),
            Self::InvalidCodecConfig(msg) => write!(f, "invalid codec config: {msg}"),
            Self::InsufficientDiskSpace {
                required,
                available,
            } => write!(
                f,
                "insufficient disk space: need {required} bytes, have {available} bytes"
            ),
            Self::Io(err) => write!(f, "muxer I/O error: {err}"),
        }
    }
}

impl std::error::Error for MuxError {}

impl From<io::Error> for MuxError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Summary metrics returned after writing an MP4 clip.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxStats {
    pub file_bytes: u64,
    pub payload_bytes: u64,
    pub used_co64: bool,
    pub chunk_count: usize,
    pub video_frames: usize,
    pub audio_track_count: usize,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct PlannedChunk {
    track_idx: usize, // 0 = video, 1.. = audio tracks
    start_hns: i64,
    packets: Vec<Arc<[u8]>>,
    byte_len: u64,
}

#[allow(dead_code)]
struct VideoPlan {
    track_id: u32,
    duration_mdhd: u32,
    stts: Vec<(u32, u32)>,
    stss: Vec<u32>,
    stsc: Vec<(u32, u32, u32)>,
    stsz: Vec<u32>,
    chunk_global_indices: Vec<usize>,
}

#[allow(dead_code)]
struct AudioPlan {
    track_id: u32,
    sample_rate: u32,
    channels: u16,
    bitrate_bps: u32,
    duration_mdhd: u32,
    start_offset_movie: u32,
    skip_samples: u32,
    visible_duration_movie: u32,
    stts: Vec<(u32, u32)>,
    stsc: Vec<(u32, u32, u32)>,
    stsz: Vec<u32>,
    chunk_global_indices: Vec<usize>,
}

/// Returns `true` when `co64` (64-bit offsets) is required instead of `stco` (M1).
#[allow(dead_code)]
#[inline]
pub fn should_use_co64(mdat_data_start: u64, mdat_payload_len: u64) -> bool {
    mdat_data_start.saturating_add(mdat_payload_len) >= FOUR_GIB
}

/// Checks that `free_bytes` covers the clip payload plus `DISK_SAFETY_MARGIN_BYTES` (I11).
#[allow(dead_code)]
pub fn ensure_disk_space(free_bytes: u64, payload_bytes: u64) -> Result<(), MuxError> {
    let required = payload_bytes.saturating_add(DISK_SAFETY_MARGIN_BYTES);
    if free_bytes < required {
        return Err(MuxError::InsufficientDiskSpace {
            required,
            available: free_bytes,
        });
    }
    Ok(())
}

/// Adds the Windows extended-length path prefix (`\\?\`) for long absolute paths (M3).
#[allow(dead_code)]
pub fn to_long_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with(r"\\?\") || s.len() < LONG_PATH_THRESHOLD {
        return path.to_path_buf();
    }
    if let Some(unc) = s.strip_prefix(r"\\") {
        return PathBuf::from(format!(r"\\?\UNC\{unc}"));
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        return PathBuf::from(format!(r"\\?\{s}"));
    }
    path.to_path_buf()
}

/// Splits an Annex-B H.264/HEVC byte stream into individual NAL units (without start codes).
#[allow(dead_code)]
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut positions = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            positions.push((i, i + 4));
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            positions.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }

    let mut nalus = Vec::with_capacity(positions.len());
    for (idx, &(_, start)) in positions.iter().enumerate() {
        let end = positions
            .get(idx + 1)
            .map_or(data.len(), |&(next_pos, _)| next_pos);
        if start < end {
            nalus.push(&data[start..end]);
        }
    }
    nalus
}

/// Converts an Annex-B bitstream sample into 4-byte length-prefixed AVCC/HVCC format.
#[allow(dead_code)]
pub fn annex_b_to_length_prefixed(data: &[u8]) -> Vec<u8> {
    let nalus = split_annex_b_nalus(data);
    let total: usize = nalus.iter().map(|n| 4 + n.len()).sum();
    let mut out = Vec::with_capacity(total);
    for nalu in nalus {
        let len = u32::try_from(nalu.len()).expect("NALU exceeds 4 GiB");
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

/// Writes `snapshot` as a faststart MP4 file atomically (`.tmp` -> rename) after checking free
/// disk space (I11, M3).
#[allow(dead_code)]
pub fn write_mp4_atomic(dest: &Path, snapshot: &ClipSnapshot) -> Result<MuxStats, MuxError> {
    let payload_bytes = snapshot.total_payload_bytes();
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty());
    let check_dir = parent.unwrap_or_else(|| Path::new("."));
    if let Some(dir) = parent {
        fs::create_dir_all(to_long_path(dir))?;
    }
    let free = query_free_disk_bytes(check_dir)?;
    ensure_disk_space(free, payload_bytes)?;

    let mut tmp_name = dest.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = to_long_path(Path::new(&tmp_name));
    let final_path = to_long_path(dest);

    let write_result = (|| -> Result<MuxStats, MuxError> {
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        let stats = write_mp4(&mut writer, snapshot)?;
        writer.flush()?;
        Ok(stats)
    })();

    match write_result {
        Ok(stats) => {
            if let Err(err) = fs::rename(&tmp_path, &final_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(MuxError::Io(err));
            }
            Ok(stats)
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

/// Enforces `max_disk_quota_gb` across `output_dir` (and 1-level game subfolders) by pruning the
/// oldest `clip_*.mp4` replay files until `total_bytes + incoming_bytes <= quota_bytes`.
pub fn enforce_disk_quota(output_dir: &Path, max_quota_gb: u64, incoming_bytes: u64) {
    let quota_bytes = max_quota_gb.saturating_mul(1024 * 1024 * 1024);
    if quota_bytes == 0 || !output_dir.exists() {
        return;
    }

    let mut clips: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut collect_dir = |dir: &Path| {
        let Ok(entries) = fs::read_dir(to_long_path(dir)) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let lower = name_str.to_ascii_lowercase();
                if (lower.starts_with("clip_") || lower.starts_with("clip numero "))
                    && lower.ends_with(".mp4")
                {
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    clips.push((mtime, meta.len(), path));
                }
            }
        }
    };

    collect_dir(output_dir);
    if let Ok(top) = fs::read_dir(to_long_path(output_dir)) {
        for entry in top.flatten() {
            if entry.metadata().is_ok_and(|m| m.is_dir()) {
                collect_dir(&entry.path());
            }
        }
    }

    let mut total: u64 = clips.iter().map(|(_, len, _)| *len).sum();
    if total.saturating_add(incoming_bytes) <= quota_bytes {
        return;
    }

    clips.sort_by_key(|(mtime, _, _)| *mtime);
    for (_, len, path) in clips {
        if total.saturating_add(incoming_bytes) <= quota_bytes {
            break;
        }
        if fs::remove_file(to_long_path(&path)).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Computes the next persistent sequential clip path inside `dir`:
/// `Clip numero 1.mp4`, `Clip numero 2.mp4`, `Clip numero 3.mp4`, ...
///
/// Scans existing files so numbering survives app restarts and PC reboots without ever
/// overwriting earlier clips.
pub fn next_sequential_clip_path(dir: &Path) -> (PathBuf, String) {
    let mut max_num: u64 = 0;
    if let Ok(entries) = fs::read_dir(to_long_path(dir)) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            let lower = s.to_ascii_lowercase();
            if let Some(rest) = lower
                .strip_prefix("clip numero ")
                .and_then(|r| r.strip_suffix(".mp4"))
            {
                if let Ok(n) = rest.trim().parse::<u64>() {
                    max_num = max_num.max(n);
                }
            }
        }
    }

    let mut next = max_num.saturating_add(1);
    loop {
        let filename = format!("Clip numero {next}.mp4");
        let candidate = dir.join(&filename);
        if !candidate.exists() {
            return (candidate, filename);
        }
        next = next.saturating_add(1);
    }
}

/// Writes `snapshot` as a faststart ISO-BMFF MP4 stream in 2 in-memory header passes plus one
/// sequential payload pass.
#[allow(dead_code)]
pub fn write_mp4<W: Write>(writer: &mut W, snapshot: &ClipSnapshot) -> Result<MuxStats, MuxError> {
    if snapshot.video_packets.is_empty() {
        return Err(MuxError::EmptyVideo);
    }
    validate_video_config(&snapshot.video_config)?;
    for track in &snapshot.audio_tracks {
        if track.config.codec != AudioCodec::AacLc {
            return Err(MuxError::InvalidCodecConfig(
                "only AAC-LC audio is supported".to_string(),
            ));
        }
        let _ = aac_audio_specific_config(track.config.sample_rate, track.config.channels)?;
    }

    let (video_plan, audio_plans, chunks, total_payload) = plan_layout(snapshot);
    let ftyp = build_ftyp(snapshot.video_config.codec);
    let mdat_header_len = if total_payload <= u64::from(u32::MAX) - 8 {
        8_u64
    } else {
        16_u64
    };

    // Pass 1: determine exact `moov` size and whether `co64` promotion is required.
    let dummy_offsets = vec![0_u64; chunks.len()];
    let mut use_co64 = false;
    let mut moov_dummy = build_moov(
        snapshot,
        &video_plan,
        &audio_plans,
        &dummy_offsets,
        use_co64,
    )?;
    let mut mdat_data_start = ftyp.len() as u64 + moov_dummy.len() as u64 + mdat_header_len;

    if should_use_co64(mdat_data_start, total_payload) {
        use_co64 = true;
        moov_dummy = build_moov(
            snapshot,
            &video_plan,
            &audio_plans,
            &dummy_offsets,
            use_co64,
        )?;
        mdat_data_start = ftyp.len() as u64 + moov_dummy.len() as u64 + mdat_header_len;
    }

    // Pass 2: fill final absolute chunk offsets.
    let mut chunk_offsets = Vec::with_capacity(chunks.len());
    let mut cursor = mdat_data_start;
    for chunk in &chunks {
        chunk_offsets.push(cursor);
        cursor = cursor.saturating_add(chunk.byte_len);
    }

    let moov_final = build_moov(
        snapshot,
        &video_plan,
        &audio_plans,
        &chunk_offsets,
        use_co64,
    )?;
    debug_assert_eq!(moov_final.len(), moov_dummy.len());

    // Sequential write: ftyp + moov + mdat.
    writer.write_all(&ftyp)?;
    writer.write_all(&moov_final)?;
    if mdat_header_len == 8 {
        let size = (total_payload + 8) as u32;
        writer.write_all(&size.to_be_bytes())?;
        writer.write_all(b"mdat")?;
    } else {
        writer.write_all(&1_u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&(total_payload + 16).to_be_bytes())?;
    }

    for chunk in &chunks {
        for pkt in &chunk.packets {
            writer.write_all(pkt)?;
        }
    }

    let file_bytes = ftyp.len() as u64 + moov_final.len() as u64 + mdat_header_len + total_payload;
    Ok(MuxStats {
        file_bytes,
        payload_bytes: total_payload,
        used_co64: use_co64,
        chunk_count: chunks.len(),
        video_frames: snapshot.video_packets.len(),
        audio_track_count: audio_plans.len(),
    })
}

#[allow(dead_code)]
fn validate_video_config(cfg: &crate::buffer::VideoTrackConfig) -> Result<(), MuxError> {
    if cfg.width == 0 || cfg.height == 0 {
        return Err(MuxError::InvalidCodecConfig(
            "video width and height must be > 0".to_string(),
        ));
    }
    if cfg.sps_list.is_empty() || cfg.pps_list.is_empty() {
        return Err(MuxError::InvalidCodecConfig(
            "video requires at least one SPS and PPS".to_string(),
        ));
    }
    match cfg.codec {
        VideoCodec::H264 => {
            if cfg.sps_list[0].len() < 4 {
                return Err(MuxError::InvalidCodecConfig(
                    "H.264 SPS must be at least 4 bytes".to_string(),
                ));
            }
        }
        VideoCodec::Hevc => {
            if cfg.vps_list.is_empty() {
                return Err(MuxError::InvalidCodecConfig(
                    "HEVC requires at least one VPS".to_string(),
                ));
            }
            let _ = parse_hevc_sps_ptl(&cfg.sps_list[0])?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn plan_layout(snapshot: &ClipSnapshot) -> (VideoPlan, Vec<AudioPlan>, Vec<PlannedChunk>, u64) {
    let mut raw_chunks: Vec<PlannedChunk> = Vec::new();
    let mut video_raw_indices = Vec::new();
    let mut video_samples_per_chunk = Vec::new();

    // Group video packets into ~500 ms chunks.
    group_into_chunks(
        0,
        &snapshot.video_packets,
        &mut raw_chunks,
        &mut video_raw_indices,
        &mut video_samples_per_chunk,
    );

    let mut video_stts = Vec::new();
    let mut video_stss = Vec::new();
    let mut video_stsz = Vec::with_capacity(snapshot.video_packets.len());
    let mut video_duration_mdhd: u64 = 0;

    let base_video_hns = snapshot.video_packets[0].qpc_hns;
    let mut prev_real_delta: Option<u32> = None;

    for (idx, pkt) in snapshot.video_packets.iter().enumerate() {
        let nominal_delta = hns_to_timescale_rounded(pkt.duration_hns, MOVIE_TIMESCALE).max(1);
        let delta = if let Some(next_pkt) = snapshot.video_packets.get(idx + 1) {
            let elapsed_hns = next_pkt.qpc_hns.delta_hns(base_video_hns).max(0);
            let target_end = hns_to_timescale_u64(elapsed_hns, MOVIE_TIMESCALE);
            let nominal_end = video_duration_mdhd.saturating_add(u64::from(nominal_delta));
            let drift = target_end as i64 - nominal_end as i64;
            let deadband = i64::from(nominal_delta) * 3 / 4;
            let chosen = if drift > deadband {
                // Encoder lagged or dropped frames: stretch delta upward to real QPC time
                // (never below `nominal_delta`, keeping DTS strictly monotonic and CFR-clean
                // when the GPU keeps up, while preventing 2x/3x fast-forward when lagging!).
                target_end
                    .saturating_sub(video_duration_mdhd)
                    .clamp(u64::from(nominal_delta), u64::from(MOVIE_TIMESCALE) * 5)
                    as u32
            } else {
                nominal_delta
            };
            prev_real_delta = Some(chosen);
            chosen
        } else {
            prev_real_delta.unwrap_or(nominal_delta).max(1)
        };
        push_stts(&mut video_stts, delta);
        video_duration_mdhd += u64::from(delta);
        if pkt.is_keyframe {
            video_stss.push((idx + 1) as u32);
        }
        video_stsz.push(pkt.data.len() as u32);
    }

    let mut audio_raw_indices: Vec<Vec<usize>> = Vec::with_capacity(snapshot.audio_tracks.len());
    let mut audio_plans_base: Vec<AudioPlan> = Vec::with_capacity(snapshot.audio_tracks.len());

    for track in &snapshot.audio_tracks {
        if track.packets.is_empty() {
            continue;
        }
        let seq_idx = audio_plans_base.len() + 1;
        let mut indices = Vec::new();
        let mut spc = Vec::new();
        group_into_chunks(
            seq_idx,
            &track.packets,
            &mut raw_chunks,
            &mut indices,
            &mut spc,
        );

        let sr = track.config.sample_rate;
        let mut stts = Vec::new();
        let mut stsz = Vec::with_capacity(track.packets.len());
        let mut total_samples: u64 = 0;
        for pkt in &track.packets {
            let delta = audio_sample_delta(pkt.duration_hns, sr);
            push_stts(&mut stts, delta);
            total_samples += u64::from(delta);
            stsz.push(pkt.data.len() as u32);
        }

        let skip = track.skip_samples.min(total_samples as u32);
        let visible_samples = total_samples.saturating_sub(u64::from(skip));
        let visible_hns = (visible_samples as i128 * HNS_PER_SEC as i128) / i64::from(sr) as i128;
        let visible_movie = hns_to_timescale_rounded(visible_hns as i64, MOVIE_TIMESCALE);
        let start_offset_movie = if track.start_offset_hns > 0 {
            hns_to_timescale_rounded(track.start_offset_hns, MOVIE_TIMESCALE)
        } else {
            0
        };

        let plan = AudioPlan {
            track_id: (seq_idx + 1) as u32,
            sample_rate: sr,
            channels: track.config.channels,
            bitrate_bps: track.config.bitrate_bps,
            duration_mdhd: total_samples.min(u64::from(u32::MAX)) as u32,
            start_offset_movie,
            skip_samples: skip,
            visible_duration_movie: visible_movie,
            stts,
            stsc: compress_stsc(&spc),
            stsz,
            chunk_global_indices: Vec::new(),
        };
        audio_raw_indices.push(indices);
        audio_plans_base.push(plan);
    }

    // Interleave chunks globally by (start_hns, track_idx).
    let mut order: Vec<usize> = (0..raw_chunks.len()).collect();
    order.sort_by_key(|&i| (raw_chunks[i].start_hns, raw_chunks[i].track_idx));

    let mut remap = vec![0_usize; raw_chunks.len()];
    let mut sorted_chunks = Vec::with_capacity(raw_chunks.len());
    let mut total_payload: u64 = 0;

    for (global_idx, old_idx) in order.into_iter().enumerate() {
        remap[old_idx] = global_idx;
        let chunk = raw_chunks[old_idx].clone();
        total_payload = total_payload.saturating_add(chunk.byte_len);
        sorted_chunks.push(chunk);
    }

    let video_plan = VideoPlan {
        track_id: 1,
        duration_mdhd: video_duration_mdhd.min(u64::from(u32::MAX)) as u32,
        stts: video_stts,
        stss: video_stss,
        stsc: compress_stsc(&video_samples_per_chunk),
        stsz: video_stsz,
        chunk_global_indices: video_raw_indices.into_iter().map(|r| remap[r]).collect(),
    };

    let audio_plans = audio_plans_base
        .into_iter()
        .zip(audio_raw_indices)
        .map(|(mut plan, indices)| {
            plan.chunk_global_indices = indices.into_iter().map(|r| remap[r]).collect();
            plan
        })
        .collect();

    (video_plan, audio_plans, sorted_chunks, total_payload)
}

#[allow(dead_code)]
fn group_into_chunks(
    track_idx: usize,
    packets: &[EncodedPacket],
    raw_chunks: &mut Vec<PlannedChunk>,
    track_chunk_indices: &mut Vec<usize>,
    samples_per_chunk: &mut Vec<u32>,
) {
    let mut i = 0;
    while i < packets.len() {
        let start_hns = packets[i].qpc_hns.as_hns();
        let mut chunk_packets = Vec::new();
        let mut byte_len: u64 = 0;

        while i < packets.len() {
            let pkt = &packets[i];
            if !chunk_packets.is_empty()
                && pkt.qpc_hns.as_hns().saturating_sub(start_hns) >= CHUNK_TARGET_HNS
            {
                break;
            }
            byte_len = byte_len.saturating_add(pkt.data.len() as u64);
            chunk_packets.push(Arc::clone(&pkt.data));
            i += 1;
        }

        let chunk_idx = raw_chunks.len();
        samples_per_chunk.push(chunk_packets.len() as u32);
        track_chunk_indices.push(chunk_idx);
        raw_chunks.push(PlannedChunk {
            track_idx,
            start_hns,
            packets: chunk_packets,
            byte_len,
        });
    }
}

#[allow(dead_code)]
fn push_stts(entries: &mut Vec<(u32, u32)>, delta: u32) {
    if let Some(last) = entries.last_mut() {
        if last.1 == delta {
            last.0 += 1;
            return;
        }
    }
    entries.push((1, delta));
}

#[allow(dead_code)]
fn compress_stsc(samples_per_chunk: &[u32]) -> Vec<(u32, u32, u32)> {
    let mut out: Vec<(u32, u32, u32)> = Vec::new();
    let mut prev_spc: Option<u32> = None;
    for (idx, &spc) in samples_per_chunk.iter().enumerate() {
        if prev_spc != Some(spc) {
            out.push(((idx + 1) as u32, spc, 1));
            prev_spc = Some(spc);
        }
    }
    out
}

#[allow(dead_code)]
fn hns_to_timescale_u64(hns: i64, timescale: u32) -> u64 {
    if hns <= 0 {
        return 0;
    }
    let num = i128::from(hns) * i128::from(timescale) + i128::from(HNS_PER_SEC) / 2;
    (num / i128::from(HNS_PER_SEC)).clamp(0, i128::from(u64::MAX)) as u64
}

#[allow(dead_code)]
fn hns_to_timescale_rounded(hns: i64, timescale: u32) -> u32 {
    if hns <= 0 || timescale == 0 {
        return 0;
    }
    let numer = hns as i128 * i64::from(timescale) as i128 + (HNS_PER_SEC as i128 / 2);
    let val = numer / HNS_PER_SEC as i128;
    val.clamp(0, i128::from(u32::MAX)) as u32
}

#[allow(dead_code)]
fn audio_sample_delta(duration_hns: i64, sample_rate: u32) -> u32 {
    if sample_rate == 0 {
        return 1024;
    }
    let expected_aac_hns = (1024_i64 * HNS_PER_SEC) / i64::from(sample_rate);
    let diff = (duration_hns - expected_aac_hns).abs();
    if diff <= expected_aac_hns / 50 {
        1024
    } else {
        hns_to_timescale_rounded(duration_hns, sample_rate).max(1)
    }
}

#[allow(dead_code)]
fn build_ftyp(codec: VideoCodec) -> Vec<u8> {
    let brand = match codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
    };
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&0x0000_0200_u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    body.extend_from_slice(brand);
    body.extend_from_slice(b"mp41");
    wrap_box(b"ftyp", &body)
}

#[allow(dead_code)]
fn build_moov(
    snapshot: &ClipSnapshot,
    video: &VideoPlan,
    audios: &[AudioPlan],
    chunk_offsets: &[u64],
    use_co64: bool,
) -> Result<Vec<u8>, MuxError> {
    let mut movie_duration = video.duration_mdhd;
    for a in audios {
        let a_total = a
            .start_offset_movie
            .saturating_add(a.visible_duration_movie);
        if a_total > movie_duration {
            movie_duration = a_total;
        }
    }
    let next_track_id = (audios.len() + 2) as u32;

    let mut body = Vec::new();
    body.extend_from_slice(&build_mvhd(movie_duration, next_track_id));
    let v_trak = build_video_trak(&snapshot.video_config, video, chunk_offsets, use_co64)?;
    body.extend_from_slice(&v_trak);

    for (plan, snap_track) in audios.iter().zip(
        snapshot
            .audio_tracks
            .iter()
            .filter(|t| !t.packets.is_empty()),
    ) {
        body.extend_from_slice(&build_audio_trak(
            plan,
            snap_track,
            chunk_offsets,
            use_co64,
        )?);
    }

    Ok(wrap_box(b"moov", &body))
}

#[allow(dead_code)]
fn build_mvhd(duration: u32, next_track_id: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(100);
    body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    body.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
    body.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
    body.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x0001_0000_u32.to_be_bytes()); // rate = 1.0
    body.extend_from_slice(&0x0100_u16.to_be_bytes()); // volume = 1.0
    body.extend_from_slice(&[0_u8; 10]); // reserved
    for &m in &IDENTITY_MATRIX {
        body.extend_from_slice(&m.to_be_bytes());
    }
    body.extend_from_slice(&[0_u8; 24]); // pre_defined
    body.extend_from_slice(&next_track_id.to_be_bytes());
    wrap_box(b"mvhd", &body)
}

#[allow(dead_code)]
fn build_tkhd(track_id: u32, duration: u32, width: u32, height: u32, is_audio: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(84);
    body.extend_from_slice(&0x0000_0003_u32.to_be_bytes()); // v0, enabled + in_movie
    body.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
    body.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&[0_u8; 8]); // reserved
    body.extend_from_slice(&0_u16.to_be_bytes()); // layer
    let alt_group: u16 = 0;
    body.extend_from_slice(&alt_group.to_be_bytes());
    let volume: u16 = if is_audio { 0x0100 } else { 0 };
    body.extend_from_slice(&volume.to_be_bytes());
    body.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    for &m in &IDENTITY_MATRIX {
        body.extend_from_slice(&m.to_be_bytes());
    }
    body.extend_from_slice(&(width << 16).to_be_bytes());
    body.extend_from_slice(&(height << 16).to_be_bytes());
    wrap_box(b"tkhd", &body)
}

#[allow(dead_code)]
fn build_edts(entries: &[(u32, i32)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + entries.len() * 12);
    body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(seg_dur, media_time) in entries {
        body.extend_from_slice(&seg_dur.to_be_bytes());
        body.extend_from_slice(&media_time.to_be_bytes());
        body.extend_from_slice(&1_u16.to_be_bytes()); // media_rate_integer
        body.extend_from_slice(&0_u16.to_be_bytes()); // media_rate_fraction
    }
    let elst = wrap_box(b"elst", &body);
    wrap_box(b"edts", &elst)
}

#[allow(dead_code)]
fn build_mdhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    body.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
    body.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x55C4_u16.to_be_bytes()); // language = "und"
    body.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
    wrap_box(b"mdhd", &body)
}

#[allow(dead_code)]
fn build_hdlr(handler_type: &[u8; 4], name: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(25 + name.len());
    body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    body.extend_from_slice(&0_u32.to_be_bytes()); // pre_defined
    body.extend_from_slice(handler_type);
    body.extend_from_slice(&[0_u8; 12]); // reserved
    body.extend_from_slice(name);
    body.push(0); // NUL terminator
    wrap_box(b"hdlr", &body)
}

#[allow(dead_code)]
fn build_dinf() -> Vec<u8> {
    let url = wrap_box(b"url ", &0x0000_0001_u32.to_be_bytes());
    let mut dref_body = Vec::with_capacity(8 + url.len());
    dref_body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    dref_body.extend_from_slice(&1_u32.to_be_bytes()); // entry_count
    dref_body.extend_from_slice(&url);
    let dref = wrap_box(b"dref", &dref_body);
    wrap_box(b"dinf", &dref)
}

#[allow(dead_code)]
fn build_video_trak(
    cfg: &crate::buffer::VideoTrackConfig,
    plan: &VideoPlan,
    chunk_offsets: &[u64],
    use_co64: bool,
) -> Result<Vec<u8>, MuxError> {
    let tkhd = build_tkhd(
        plan.track_id,
        plan.duration_mdhd,
        cfg.width,
        cfg.height,
        false,
    );
    let edts = build_edts(&[(plan.duration_mdhd, 0)]);

    let mdhd = build_mdhd(MOVIE_TIMESCALE, plan.duration_mdhd);
    let hdlr = build_hdlr(b"vide", b"VideoHandler");
    let vmhd = wrap_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    let dinf = build_dinf();

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&build_video_stsd(cfg)?);
    stbl_body.extend_from_slice(&build_stts(&plan.stts));
    if !plan.stss.is_empty() {
        stbl_body.extend_from_slice(&build_stss(&plan.stss));
    }
    stbl_body.extend_from_slice(&build_stsc(&plan.stsc));
    stbl_body.extend_from_slice(&build_stsz(&plan.stsz));
    stbl_body.extend_from_slice(&build_chunk_offsets(
        &plan.chunk_global_indices,
        chunk_offsets,
        use_co64,
    ));
    let stbl = wrap_box(b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&edts);
    trak_body.extend_from_slice(&mdia);
    Ok(wrap_box(b"trak", &trak_body))
}

#[allow(dead_code)]
fn build_video_stsd(cfg: &crate::buffer::VideoTrackConfig) -> Result<Vec<u8>, MuxError> {
    let mut entry = Vec::new();
    entry.extend_from_slice(&[0_u8; 6]); // reserved
    entry.extend_from_slice(&1_u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
    entry.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    entry.extend_from_slice(&[0_u8; 12]); // pre_defined
    entry.extend_from_slice(&(cfg.width as u16).to_be_bytes());
    entry.extend_from_slice(&(cfg.height as u16).to_be_bytes());
    entry.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // horiz res 72 dpi
    entry.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // vert res 72 dpi
    entry.extend_from_slice(&0_u32.to_be_bytes()); // reserved
    entry.extend_from_slice(&1_u16.to_be_bytes()); // frame_count
    entry.extend_from_slice(&[0_u8; 32]); // compressorname
    entry.extend_from_slice(&0x0018_u16.to_be_bytes()); // depth = 24
    entry.extend_from_slice(&(-1_i16).to_be_bytes()); // pre_defined

    let tag = match cfg.codec {
        VideoCodec::H264 => {
            entry.extend_from_slice(&build_avcc(&cfg.sps_list, &cfg.pps_list));
            b"avc1"
        }
        VideoCodec::Hevc => {
            entry.extend_from_slice(&build_hvcc(&cfg.vps_list, &cfg.sps_list, &cfg.pps_list)?);
            b"hvc1"
        }
    };

    // BT.709 color description (`nclx`, primaries=1, transfer=1, matrix=1, full_range=0) +
    // square pixel aspect ratio (`pasp` 1:1) for DaVinci Resolve / Premiere / QuickTime accuracy.
    let mut colr = Vec::with_capacity(11);
    colr.extend_from_slice(b"nclx");
    colr.extend_from_slice(&1_u16.to_be_bytes());
    colr.extend_from_slice(&1_u16.to_be_bytes());
    colr.extend_from_slice(&1_u16.to_be_bytes());
    colr.push(0x00);
    entry.extend_from_slice(&wrap_box(b"colr", &colr));

    let mut pasp = Vec::with_capacity(8);
    pasp.extend_from_slice(&1_u32.to_be_bytes());
    pasp.extend_from_slice(&1_u32.to_be_bytes());
    entry.extend_from_slice(&wrap_box(b"pasp", &pasp));

    let sample_entry = wrap_box(tag, &entry);
    let mut stsd_body = Vec::with_capacity(8 + sample_entry.len());
    stsd_body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    stsd_body.extend_from_slice(&1_u32.to_be_bytes()); // entry_count
    stsd_body.extend_from_slice(&sample_entry);
    Ok(wrap_box(b"stsd", &stsd_body))
}

#[allow(dead_code)]
fn build_avcc(sps_list: &[Vec<u8>], pps_list: &[Vec<u8>]) -> Vec<u8> {
    let sps0 = &sps_list[0];
    let profile_idc = sps0[1];
    let mut body = vec![
        1,           // configurationVersion
        profile_idc, // AVCProfileIndication
        sps0[2],     // profile_compatibility
        sps0[3],     // AVCLevelIndication
        0xFF,        // 0xFC reserved + 3 (4-byte NAL length)
        0xE0 | (sps_list.len() as u8),
    ];
    for sps in sps_list {
        body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        body.extend_from_slice(sps);
    }
    body.push(pps_list.len() as u8);
    for pps in pps_list {
        body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        body.extend_from_slice(pps);
    }
    // Per ISO/IEC 14496-15 §5.3.3.1.2, High/4:2:2/4:4:4 profiles carry chroma & bit-depth trailer.
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 134 | 138 | 139
    ) {
        body.extend_from_slice(&[
            0xFD, // 111111 reserved + chroma_format_idc = 1 (4:2:0)
            0xF8, // 11111 reserved + bit_depth_luma_minus8 = 0
            0xF8, // 11111 reserved + bit_depth_chroma_minus8 = 0
            0x00, // numOfSequenceParameterSetExt = 0
        ]);
    }
    wrap_box(b"avcC", &body)
}

#[allow(dead_code)]
struct HevcPtl {
    num_temporal_layers: u8,
    temporal_id_nested: u8,
    general_profile_space_tier_idc: u8,
    general_profile_compatibility_flags: [u8; 4],
    general_constraint_indicator_flags: [u8; 6],
    general_level_idc: u8,
}

#[allow(dead_code)]
fn parse_hevc_sps_ptl(sps: &[u8]) -> Result<HevcPtl, MuxError> {
    if sps.len() < 15 {
        return Err(MuxError::InvalidCodecConfig(
            "HEVC SPS too short for profile_tier_level".to_string(),
        ));
    }
    // Strip 2-byte NAL header and emulation-prevention bytes (0x00 0x00 0x03).
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0_usize;
    for &b in &sps[2..] {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
        if rbsp.len() >= 13 {
            break;
        }
    }
    if rbsp.len() < 13 {
        return Err(MuxError::InvalidCodecConfig(
            "HEVC SPS RBSP truncated".to_string(),
        ));
    }

    let max_sub_layers_minus1 = (rbsp[0] >> 1) & 0x07;
    let temporal_id_nested = rbsp[0] & 0x01;
    let mut compat = [0_u8; 4];
    compat.copy_from_slice(&rbsp[2..6]);
    let mut constraints = [0_u8; 6];
    constraints.copy_from_slice(&rbsp[6..12]);

    Ok(HevcPtl {
        num_temporal_layers: max_sub_layers_minus1 + 1,
        temporal_id_nested,
        general_profile_space_tier_idc: rbsp[1],
        general_profile_compatibility_flags: compat,
        general_constraint_indicator_flags: constraints,
        general_level_idc: rbsp[12],
    })
}

#[allow(dead_code)]
fn build_hvcc(
    vps_list: &[Vec<u8>],
    sps_list: &[Vec<u8>],
    pps_list: &[Vec<u8>],
) -> Result<Vec<u8>, MuxError> {
    let ptl = parse_hevc_sps_ptl(&sps_list[0])?;
    // configurationVersion = 1
    let mut body = vec![1, ptl.general_profile_space_tier_idc];
    body.extend_from_slice(&ptl.general_profile_compatibility_flags);
    body.extend_from_slice(&ptl.general_constraint_indicator_flags);
    body.push(ptl.general_level_idc);
    body.extend_from_slice(&0xF000_u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    body.push(0xFC); // parallelismType = 0
    body.push(0xFD); // chromaFormat = 1 (4:2:0)
    body.push(0xF8); // bitDepthLumaMinus8 = 0
    body.push(0xF8); // bitDepthChromaMinus8 = 0
    body.extend_from_slice(&0_u16.to_be_bytes()); // avgFrameRate
    let packed_layers =
        ((ptl.num_temporal_layers & 0x07) << 3) | ((ptl.temporal_id_nested & 0x01) << 2) | 0x03;
    body.push(packed_layers);
    body.push(3); // numOfArrays: VPS, SPS, PPS

    for (nal_type, list) in [(32_u8, vps_list), (33_u8, sps_list), (34_u8, pps_list)] {
        body.push(0x80 | nal_type); // array_completeness=1
        body.extend_from_slice(&(list.len() as u16).to_be_bytes());
        for nalu in list {
            body.extend_from_slice(&(nalu.len() as u16).to_be_bytes());
            body.extend_from_slice(nalu);
        }
    }

    Ok(wrap_box(b"hvcC", &body))
}

#[allow(dead_code)]
fn build_audio_trak(
    plan: &AudioPlan,
    snap: &AudioTrackSnapshot,
    chunk_offsets: &[u64],
    use_co64: bool,
) -> Result<Vec<u8>, MuxError> {
    let tkhd_duration = plan
        .start_offset_movie
        .saturating_add(plan.visible_duration_movie);
    let tkhd = build_tkhd(plan.track_id, tkhd_duration, 0, 0, true);

    let edts = if plan.start_offset_movie > 0 {
        build_edts(&[
            (plan.start_offset_movie, -1),
            (plan.visible_duration_movie, plan.skip_samples as i32),
        ])
    } else {
        build_edts(&[(plan.visible_duration_movie, plan.skip_samples as i32)])
    };

    let mdhd = build_mdhd(plan.sample_rate, plan.duration_mdhd);
    let hdlr = build_hdlr(b"soun", snap.config.label.as_bytes());
    let smhd = wrap_box(b"smhd", &[0_u8; 8]);
    let dinf = build_dinf();

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&build_audio_stsd(plan)?);
    stbl_body.extend_from_slice(&build_stts(&plan.stts));
    stbl_body.extend_from_slice(&build_stsc(&plan.stsc));
    stbl_body.extend_from_slice(&build_stsz(&plan.stsz));
    stbl_body.extend_from_slice(&build_chunk_offsets(
        &plan.chunk_global_indices,
        chunk_offsets,
        use_co64,
    ));
    stbl_body.extend_from_slice(&build_sgpd_roll());
    stbl_body.extend_from_slice(&build_sbgp_roll(plan.stsz.len() as u32));
    let stbl = wrap_box(b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&smhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&edts);
    trak_body.extend_from_slice(&mdia);
    Ok(wrap_box(b"trak", &trak_body))
}

#[allow(dead_code)]
fn build_audio_stsd(plan: &AudioPlan) -> Result<Vec<u8>, MuxError> {
    let asc = aac_audio_specific_config(plan.sample_rate, plan.channels)?;
    let mut entry = Vec::new();
    entry.extend_from_slice(&[0_u8; 6]); // reserved
    entry.extend_from_slice(&1_u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&[0_u8; 8]); // reserved
    entry.extend_from_slice(&plan.channels.to_be_bytes());
    entry.extend_from_slice(&16_u16.to_be_bytes()); // samplesize
    entry.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
    entry.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    entry.extend_from_slice(&(plan.sample_rate << 16).to_be_bytes());
    entry.extend_from_slice(&build_esds(plan.track_id as u16, plan.bitrate_bps, &asc));

    let mp4a = wrap_box(b"mp4a", &entry);
    let mut stsd_body = Vec::with_capacity(8 + mp4a.len());
    stsd_body.extend_from_slice(&0_u32.to_be_bytes());
    stsd_body.extend_from_slice(&1_u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    Ok(wrap_box(b"stsd", &stsd_body))
}

/// Computes the 2-byte ISO/IEC 14496-3 `AudioSpecificConfig` for AAC-LC (e.g. `[0x11, 0x90]` for
/// 48 kHz stereo).
#[allow(dead_code)]
pub fn aac_audio_specific_config(sample_rate: u32, channels: u16) -> Result<[u8; 2], MuxError> {
    let freq_idx: u16 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => {
            return Err(MuxError::InvalidCodecConfig(format!(
                "unsupported AAC sample rate: {sample_rate}"
            )));
        }
    };
    if !(1..=7).contains(&channels) {
        return Err(MuxError::InvalidCodecConfig(format!(
            "unsupported AAC channel count: {channels}"
        )));
    }
    let aot: u16 = 2; // AAC-LC
    let val = (aot << 11) | (freq_idx << 7) | (channels << 3);
    Ok(val.to_be_bytes())
}

#[allow(dead_code)]
fn build_esds(es_id: u16, bitrate_bps: u32, asc: &[u8; 2]) -> Vec<u8> {
    let dec_spec_len = 2 + asc.len();
    let dec_cfg_len = 13 + dec_spec_len;
    let sl_len = 3;
    let es_len = 3 + 2 + dec_cfg_len + sl_len;

    let mut body = Vec::with_capacity(4 + 2 + es_len);
    body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags

    // ES_Descriptor (tag 0x03)
    body.push(0x03);
    body.push(es_len as u8);
    body.extend_from_slice(&es_id.to_be_bytes());
    body.push(0x00); // flags

    // DecoderConfigDescriptor (tag 0x04)
    body.push(0x04);
    body.push(dec_cfg_len as u8);
    body.push(0x40); // MPEG-4 Audio
    body.push(0x15); // AudioStream (5 << 2) | 1
    body.extend_from_slice(&[0_u8; 3]); // bufferSizeDB
    body.extend_from_slice(&bitrate_bps.to_be_bytes()); // maxBitrate
    body.extend_from_slice(&bitrate_bps.to_be_bytes()); // avgBitrate

    // DecoderSpecificInfo (tag 0x05)
    body.push(0x05);
    body.push(asc.len() as u8);
    body.extend_from_slice(asc);

    // SLConfigDescriptor (tag 0x06)
    body.push(0x06);
    body.push(0x01);
    body.push(0x02);

    wrap_box(b"esds", &body)
}

/// Audio pre-roll sample group description (`sgpd`, `roll`, distance = -1) for QuickTime/DaVinci.
#[allow(dead_code)]
fn build_sgpd_roll() -> Vec<u8> {
    let mut body = Vec::with_capacity(18);
    body.push(1); // version = 1
    body.extend_from_slice(&[0_u8; 3]); // flags
    body.extend_from_slice(b"roll");
    body.extend_from_slice(&2_u32.to_be_bytes()); // default_length = 2 bytes (i16)
    body.extend_from_slice(&1_u32.to_be_bytes()); // entry_count = 1
    body.extend_from_slice(&(-1_i16).to_be_bytes()); // roll_distance = -1
    wrap_box(b"sgpd", &body)
}

/// Audio pre-roll sample-to-group mapping (`sbgp`, `roll`).
#[allow(dead_code)]
fn build_sbgp_roll(sample_count: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(20);
    body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    body.extend_from_slice(b"roll");
    body.extend_from_slice(&1_u32.to_be_bytes()); // entry_count = 1
    body.extend_from_slice(&sample_count.to_be_bytes());
    body.extend_from_slice(&1_u32.to_be_bytes()); // group_description_index = 1
    wrap_box(b"sbgp", &body)
}

#[allow(dead_code)]
fn build_stts(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + entries.len() * 8);
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(count, delta) in entries {
        body.extend_from_slice(&count.to_be_bytes());
        body.extend_from_slice(&delta.to_be_bytes());
    }
    wrap_box(b"stts", &body)
}

#[allow(dead_code)]
fn build_stss(keyframes_1based: &[u32]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + keyframes_1based.len() * 4);
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&(keyframes_1based.len() as u32).to_be_bytes());
    for &num in keyframes_1based {
        body.extend_from_slice(&num.to_be_bytes());
    }
    wrap_box(b"stss", &body)
}

#[allow(dead_code)]
fn build_stsc(entries: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + entries.len() * 12);
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(first_chunk, spc, sdi) in entries {
        body.extend_from_slice(&first_chunk.to_be_bytes());
        body.extend_from_slice(&spc.to_be_bytes());
        body.extend_from_slice(&sdi.to_be_bytes());
    }
    wrap_box(b"stsc", &body)
}

#[allow(dead_code)]
fn build_stsz(sizes: &[u32]) -> Vec<u8> {
    let mut body = Vec::with_capacity(12 + sizes.len() * 4);
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&0_u32.to_be_bytes()); // variable sample_size
    body.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        body.extend_from_slice(&sz.to_be_bytes());
    }
    wrap_box(b"stsz", &body)
}

#[allow(dead_code)]
fn build_chunk_offsets(global_indices: &[usize], all_offsets: &[u64], use_co64: bool) -> Vec<u8> {
    let entry_bytes = if use_co64 { 8 } else { 4 };
    let mut body = Vec::with_capacity(8 + global_indices.len() * entry_bytes);
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&(global_indices.len() as u32).to_be_bytes());
    for &g_idx in global_indices {
        let off = all_offsets[g_idx];
        if use_co64 {
            body.extend_from_slice(&off.to_be_bytes());
        } else {
            body.extend_from_slice(&(off as u32).to_be_bytes());
        }
    }
    if use_co64 {
        wrap_box(b"co64", &body)
    } else {
        wrap_box(b"stco", &body)
    }
}

#[allow(dead_code)]
fn wrap_box(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = 8 + body.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    out
}

#[cfg(windows)]
#[allow(dead_code)]
fn query_free_disk_bytes(dir: &Path) -> Result<u64, MuxError> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let long_dir = to_long_path(dir);
    let wide: Vec<u16> = long_dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free_available: u64 = 0;

    // SAFETY: `wide` is NUL-terminated UTF-16 and `free_available` is a valid mutable pointer.
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_available), None, None)
            .map_err(|e| MuxError::Io(io::Error::other(e.to_string())))?;
    }
    Ok(free_available)
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn query_free_disk_bytes(_dir: &Path) -> Result<u64, MuxError> {
    Ok(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{AudioTrackConfig, VideoTrackConfig};
    use crate::clock::HnsTimestamp;
    use std::process::Command;

    fn top_level_boxes(data: &[u8]) -> Vec<[u8; 4]> {
        let mut tags = Vec::new();
        let mut off = 0;
        let mut bytes = [0_u8; 4];
        while off + 8 <= data.len() {
            bytes.copy_from_slice(&data[off..off + 4]);
            let size = u32::from_be_bytes(bytes) as usize;
            let tag = [data[off + 4], data[off + 5], data[off + 6], data[off + 7]];
            tags.push(tag);
            if size < 8 {
                break;
            }
            off += size;
        }
        tags
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn synthetic_snapshot() -> ClipSnapshot {
        let video_cfg = VideoTrackConfig {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            sps_list: vec![vec![0x67, 0x64, 0x00, 0x2A, 0xAC]],
            pps_list: vec![vec![0x68, 0xEE, 0x3C, 0x80]],
            vps_list: Vec::new(),
        };
        let audio_cfg = AudioTrackConfig {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            priming_samples: 2112,
            label: "Game".to_string(),
        };
        let mic_cfg = AudioTrackConfig {
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            priming_samples: 2112,
            label: "Mic".to_string(),
        };

        let video_packets = vec![
            EncodedPacket {
                qpc_hns: HnsTimestamp(0),
                duration_hns: 166_667,
                is_keyframe: true,
                data: Arc::from(vec![0, 0, 0, 4, 0x65, 1, 2, 3]),
            },
            EncodedPacket {
                qpc_hns: HnsTimestamp(166_667),
                duration_hns: 166_667,
                is_keyframe: false,
                data: Arc::from(vec![0, 0, 0, 4, 0x41, 4, 5, 6]),
            },
        ];
        let aac_pkt = |ms: i64| EncodedPacket {
            qpc_hns: HnsTimestamp(ms * 10_000),
            duration_hns: 213_333,
            is_keyframe: true,
            data: Arc::from(vec![0xDE, 0xAD, 0xBE, 0xEF]),
        };

        ClipSnapshot {
            t0_hns: HnsTimestamp(0),
            end_hns: HnsTimestamp(333_334),
            video_config: video_cfg,
            video_packets,
            audio_tracks: vec![
                AudioTrackSnapshot {
                    config: audio_cfg,
                    start_offset_hns: 0,
                    skip_samples: 2112,
                    packets: vec![aac_pkt(0), aac_pkt(21), aac_pkt(43)],
                },
                AudioTrackSnapshot {
                    config: mic_cfg,
                    start_offset_hns: 100 * 10_000,
                    skip_samples: 2112,
                    packets: vec![aac_pkt(100), aac_pkt(121)],
                },
            ],
        }
    }

    #[test]
    fn faststart_box_order_and_required_atoms() {
        let snap = synthetic_snapshot();
        let mut buf = Vec::new();
        let stats = write_mp4(&mut buf, &snap).unwrap();

        assert_eq!(top_level_boxes(&buf), vec![*b"ftyp", *b"moov", *b"mdat"]);
        assert!(!stats.used_co64);
        assert!(contains_bytes(&buf, b"stco"));
        assert!(!contains_bytes(&buf, b"co64"));
        assert!(contains_bytes(&buf, b"colrnclx"));
        assert!(contains_bytes(&buf, b"stss"));
        assert!(contains_bytes(&buf, b"elst"));
        assert!(contains_bytes(&buf, b"sgpd"));
        assert!(contains_bytes(&buf, b"sbgp"));
        assert!(contains_bytes(&buf, b"roll"));
        assert!(contains_bytes(&buf, &[0xFF, 0xFF, 0xFF, 0xFF])); // empty edit -1
    }

    #[test]
    fn aac_asc_48khz_stereo_is_exact() {
        assert_eq!(aac_audio_specific_config(48_000, 2).unwrap(), [0x11, 0x90]);
        assert_eq!(aac_audio_specific_config(44_100, 2).unwrap(), [0x12, 0x10]);
        assert!(aac_audio_specific_config(12_345, 2).is_err());
    }

    #[test]
    fn stco_promotes_to_co64_at_4gib() {
        assert!(!should_use_co64(1024, FOUR_GIB - 1025));
        assert!(should_use_co64(1024, FOUR_GIB - 1024));
        assert!(should_use_co64(FOUR_GIB, 1));
    }

    #[test]
    fn annex_b_conversion_handles_3_and_4_byte_start_codes() {
        let raw = [0, 0, 0, 1, 0x67, 0x64, 0, 0, 1, 0x68, 0xEE];
        let conv = annex_b_to_length_prefixed(&raw);
        let expected = [0, 0, 0, 2, 0x67, 0x64, 0, 0, 0, 2, 0x68, 0xEE];
        assert_eq!(conv, expected);
    }

    #[test]
    fn disk_space_check_enforces_512mib_margin() {
        assert!(ensure_disk_space(DISK_SAFETY_MARGIN_BYTES + 100, 100).is_ok());
        assert!(ensure_disk_space(DISK_SAFETY_MARGIN_BYTES + 99, 100).is_err());
    }

    #[test]
    fn long_path_prefix_rules() {
        let short = Path::new(r"C:\Clips\a.mp4");
        assert_eq!(to_long_path(short), short);

        let long_str = format!(r"C:\Clips\{}.mp4", "a".repeat(250));
        let prefixed = to_long_path(Path::new(&long_str));
        assert!(prefixed.to_string_lossy().starts_with(r"\\?\C:\Clips\"));

        let already = format!(r"\\?\C:\Clips\{}.mp4", "a".repeat(250));
        assert_eq!(to_long_path(Path::new(&already)), Path::new(&already));
    }

    #[test]
    fn disk_quota_prunes_oldest_clips_only() {
        let dir = std::env::temp_dir().join(format!("clipash_quota_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sub = dir.join("Valorant");
        fs::create_dir_all(&sub).unwrap();

        let old_clip = dir.join("clip_100_Clip.mp4");
        let mid_clip = sub.join("clip_200_Valorant.mp4");
        let user_note = dir.join("notes.txt");

        fs::write(&old_clip, vec![0_u8; 600 * 1024]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&mid_clip, vec![0_u8; 600 * 1024]).unwrap();
        fs::write(&user_note, b"keep me").unwrap();

        let one_gib = 1024 * 1024 * 1024_u64;
        enforce_disk_quota(&dir, 1, one_gib - 700 * 1024);

        assert!(!old_clip.exists(), "oldest clip should be pruned");
        assert!(mid_clip.exists(), "newer clip should remain");
        assert!(user_note.exists(), "non-clip files must never be touched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_frames_preserve_realtime_duration_and_never_speed_up() {
        // Simulate a GPU set to 120 FPS (nominal 8.33 ms/frame) that only managed 40 FPS
        // (25 ms between real QPC timestamps) over a 60 s clip (2400 frames).
        // Previously this produced a 20 s video at 3x speed that froze for 40 s!
        let mut snap = synthetic_snapshot();
        snap.video_config.fps = 120;
        let nominal_hns = HNS_PER_SEC / 120; // 83_333
        let real_step_hns = HNS_PER_SEC / 40; // 250_000 (40 FPS actual)
        snap.video_packets = (0..2400_i64)
            .map(|i| EncodedPacket {
                qpc_hns: HnsTimestamp(i * real_step_hns),
                duration_hns: nominal_hns,
                is_keyframe: i % 40 == 0,
                data: Arc::from(vec![0, 0, 0, 2, 0x65, 0x88]),
            })
            .collect();
        snap.t0_hns = HnsTimestamp(0);
        snap.end_hns = HnsTimestamp(2400 * real_step_hns);

        let (v_plan, _, _, _) = plan_layout(&snap);
        let dur_secs = v_plan.duration_mdhd as f64 / f64::from(MOVIE_TIMESCALE);
        assert!(
            (dur_secs - 60.0).abs() < 0.1,
            "video must stay ~60.0 s real-time (got {dur_secs:.3} s, not 20 s at 3x speed)"
        );
    }

    #[test]
    fn sequential_clip_numbering_increments_persistently() {
        let dir = std::env::temp_dir().join(format!("clipash_seq_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (p1, n1) = next_sequential_clip_path(&dir);
        assert_eq!(n1, "Clip numero 1.mp4");
        fs::write(&p1, b"1").unwrap();

        let (p2, n2) = next_sequential_clip_path(&dir);
        assert_eq!(n2, "Clip numero 2.mp4");
        fs::write(&p2, b"2").unwrap();

        // Even if Clip numero 1 is deleted, numbering advances to 3 without collisions.
        fs::remove_file(&p1).unwrap();
        let (_, n3) = next_sequential_clip_path(&dir);
        assert_eq!(n3, "Clip numero 3.mp4");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_h264_aac_mp4_validates_with_ffmpeg_and_ffprobe() {
        let has_ffmpeg = Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        let has_ffprobe = Command::new("ffprobe")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_ffmpeg || !has_ffprobe {
            return;
        }

        let dir = std::env::temp_dir().join(format!("clipash_mux_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let raw_v = dir.join("test.h264");
        let raw_a = dir.join("test.aac");
        let out_mp4 = dir.join("out.mp4");

        // Generate 2 s of 320x240 30 fps H.264 (0 B-frames, GOP=30, 1 slice/frame).
        let v_status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", "testsrc=duration=2:size=320x240:rate=30"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-bf", "0"])
            .args(["-x264-params", "slices=1:keyint=30:min-keyint=30"])
            .args(["-f", "h264"])
            .arg(&raw_v)
            .status()
            .unwrap();
        assert!(v_status.success());

        // Generate 2 s of 48 kHz stereo AAC-LC ADTS.
        let a_status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", "sine=frequency=1000:duration=2"])
            .args(["-c:a", "aac", "-ar", "48000", "-ac", "2", "-b:a", "192k"])
            .args(["-f", "adts"])
            .arg(&raw_a)
            .status()
            .unwrap();
        assert!(a_status.success());

        let v_bytes = fs::read(&raw_v).unwrap();
        let mut sps_list = Vec::new();
        let mut pps_list = Vec::new();
        let mut video_packets = Vec::new();
        let frame_dur_hns = HNS_PER_SEC / 30;
        let mut v_idx: i64 = 0;

        for nalu in split_annex_b_nalus(&v_bytes) {
            let nal_type = nalu[0] & 0x1F;
            match nal_type {
                7 => {
                    if sps_list.is_empty() {
                        sps_list.push(nalu.to_vec());
                    }
                }
                8 => {
                    if pps_list.is_empty() {
                        pps_list.push(nalu.to_vec());
                    }
                }
                1 | 5 => {
                    let mut sample = Vec::with_capacity(4 + nalu.len());
                    sample.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                    sample.extend_from_slice(nalu);
                    video_packets.push(EncodedPacket {
                        qpc_hns: HnsTimestamp(v_idx * frame_dur_hns),
                        duration_hns: frame_dur_hns,
                        is_keyframe: nal_type == 5,
                        data: Arc::from(sample),
                    });
                    v_idx += 1;
                }
                _ => {}
            }
        }
        assert!(!sps_list.is_empty() && !pps_list.is_empty());
        assert!(video_packets.len() >= 30);

        let a_bytes = fs::read(&raw_a).unwrap();
        let a_frames = parse_adts_frames(&a_bytes);
        assert!(a_frames.len() >= 40);
        let aac_dur_hns = (1024_i64 * HNS_PER_SEC) / 48_000;
        let make_audio_pkts = |start_hns: i64| -> Vec<EncodedPacket> {
            a_frames
                .iter()
                .enumerate()
                .map(|(i, raw)| EncodedPacket {
                    qpc_hns: HnsTimestamp(start_hns + i as i64 * aac_dur_hns),
                    duration_hns: aac_dur_hns,
                    is_keyframe: true,
                    data: Arc::from(raw.as_slice()),
                })
                .collect()
        };

        let snap = ClipSnapshot {
            t0_hns: HnsTimestamp(0),
            end_hns: HnsTimestamp(v_idx * frame_dur_hns),
            video_config: VideoTrackConfig {
                codec: VideoCodec::H264,
                width: 320,
                height: 240,
                fps: 30,
                sps_list,
                pps_list,
                vps_list: Vec::new(),
            },
            video_packets,
            audio_tracks: vec![
                AudioTrackSnapshot {
                    config: AudioTrackConfig {
                        codec: AudioCodec::AacLc,
                        sample_rate: 48_000,
                        channels: 2,
                        bitrate_bps: 192_000,
                        priming_samples: 1024,
                        label: "Game".to_string(),
                    },
                    start_offset_hns: 0,
                    skip_samples: 1024,
                    packets: make_audio_pkts(0),
                },
                AudioTrackSnapshot {
                    config: AudioTrackConfig {
                        codec: AudioCodec::AacLc,
                        sample_rate: 48_000,
                        channels: 2,
                        bitrate_bps: 192_000,
                        priming_samples: 1024,
                        label: "Mic".to_string(),
                    },
                    start_offset_hns: 250 * 10_000,
                    skip_samples: 1024,
                    packets: make_audio_pkts(250 * 10_000),
                },
            ],
        };

        let stats = write_mp4_atomic(&out_mp4, &snap).unwrap();
        assert!(!stats.used_co64);
        assert_eq!(stats.audio_track_count, 2);

        // Full decode verification with ffmpeg (must exit 0 with empty stderr).
        let decode = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&out_mp4)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&decode.stderr);
        assert!(decode.status.success(), "ffmpeg decode failed: {stderr}");
        assert!(stderr.trim().is_empty(), "ffmpeg stderr: {stderr}");

        // Stream & color metadata verification with ffprobe.
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-show_entries"])
            .arg("stream=codec_name,codec_type,width,height,color_space,sample_rate,channels")
            .args(["-of", "default=noprint_wrappers=1"])
            .arg(&out_mp4)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let stdout = String::from_utf8_lossy(&probe.stdout);
        assert!(stdout.contains("codec_name=h264"));
        assert!(stdout.contains("color_space=bt709"));
        assert!(stdout.contains("width=320"));
        assert!(stdout.contains("height=240"));
        assert_eq!(stdout.matches("codec_name=aac").count(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn avcc_high_profile_includes_extension_trailer_and_tkhd_alt_group_zero() {
        let avcc_high = build_avcc(&[vec![0x67, 100, 0x00, 0x2A]], &[vec![0x68, 0xEE]]);
        assert_eq!(&avcc_high[avcc_high.len() - 4..], &[0xFD, 0xF8, 0xF8, 0x00]);

        let avcc_main = build_avcc(&[vec![0x67, 77, 0x00, 0x2A]], &[vec![0x68, 0xEE]]);
        assert_ne!(&avcc_main[avcc_main.len() - 4..], &[0xFD, 0xF8, 0xF8, 0x00]);

        let tkhd_audio = build_tkhd(2, 90_000, 0, 0, true);
        // `alternate_group` lives at byte offset 8 (header) + 34 = 42..44 inside `tkhd` v0.
        assert_eq!(&tkhd_audio[42..44], &[0, 0]);
    }

    #[test]
    fn empty_first_audio_track_keeps_valid_mvhd_next_track_id() {
        let mut snap = synthetic_snapshot();
        // Empty track 0 (Game), non-empty track 1 (Mic).
        snap.audio_tracks[0].packets.clear();

        let (v_plan, a_plans, _, _) = plan_layout(&snap);
        assert_eq!(v_plan.track_id, 1);
        assert_eq!(a_plans.len(), 1);
        assert_eq!(a_plans[0].track_id, 2);
        let next_track_id = (a_plans.len() + 2) as u32;
        assert!(next_track_id > a_plans[0].track_id);
    }

    fn parse_adts_frames(data: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let mut off = 0;
        while off + 7 <= data.len() {
            if data[off] != 0xFF || (data[off + 1] & 0xF0) != 0xF0 {
                break;
            }
            let has_crc = (data[off + 1] & 0x01) == 0;
            let header_len = if has_crc { 9 } else { 7 };
            let frame_len = ((usize::from(data[off + 3] & 0x03)) << 11)
                | (usize::from(data[off + 4]) << 3)
                | (usize::from(data[off + 5]) >> 5);
            if frame_len <= header_len || off + frame_len > data.len() {
                break;
            }
            frames.push(data[off + header_len..off + frame_len].to_vec());
            off += frame_len;
        }
        frames
    }
}
