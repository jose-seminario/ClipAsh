//! WASAPI Loopback (game/system) and Capture (mic) with `AUTOCONVERTPCM` (A3), phase-locked
//! silence filler anchored to `pu64QPCPosition` (`HnsTimestamp`, B4), sample-rate fallback
//! resampling, and `IMMNotificationClient` recovery (I5).

use super::{downmix_to_stereo_f32, resample_stereo_f32};
use crate::clock::{HnsTimestamp, MasterClock, HNS_PER_SEC};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{implement, Result, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u16 = 2;

/// Safety lag cushion (30 ms) behind `clock.now_hns()` used by the idle loopback Silence Filler
/// so synthetic silence never runs ahead of incoming hardware `pu64QPCPosition` timestamps.
const LOOPBACK_SAFE_LAG_HNS: i64 = (HNS_PER_SEC * 30) / 1_000;

/// Native sample encoding negotiated with WASAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

/// Endpoint change listener triggering clean WASAPI reconnection on all 3 events (I5).
#[implement(IMMNotificationClient)]
struct DeviceChangeListener {
    target_flow: EDataFlow,
    dirty: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for DeviceChangeListener_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> Result<()> {
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> Result<()> {
        if flow == self.target_flow {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// Active WASAPI capture stream producing 48 kHz stereo IEEE Float32 PCM tagged with HNS QPC.
pub struct WasapiCapture {
    enumerator: IMMDeviceEnumerator,
    listener: IMMNotificationClient,
    device_dirty: Arc<AtomicBool>,
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    source_sample_rate: u32,
    source_channels: u16,
    sample_format: SampleFormat,
    is_loopback: bool,
    last_packet_end_hns: Option<HnsTimestamp>,
}

impl WasapiCapture {
    /// Opens default render loopback (`is_loopback = true`) or default capture microphone.
    pub fn open(is_loopback: bool) -> Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let flow = if is_loopback { eRender } else { eCapture };
        let device_dirty = Arc::new(AtomicBool::new(false));
        let listener: IMMNotificationClient = DeviceChangeListener {
            target_flow: flow,
            dirty: Arc::clone(&device_dirty),
        }
        .into();
        unsafe {
            enumerator.RegisterEndpointNotificationCallback(&listener)?;
        }

        let (audio_client, capture_client, source_sample_rate, source_channels, sample_format) =
            open_stream(&enumerator, flow, is_loopback)?;

        Ok(Self {
            enumerator,
            listener,
            device_dirty,
            audio_client,
            capture_client,
            source_sample_rate,
            source_channels,
            sample_format,
            is_loopback,
            last_packet_end_hns: None,
        })
    }

    /// Re-opens the WASAPI stream when the default endpoint changed or was invalidated (I5).
    pub fn reconnect(&mut self) -> Result<()> {
        let flow = if self.is_loopback { eRender } else { eCapture };
        let (ac, cc, sr, ch, fmt) = open_stream(&self.enumerator, flow, self.is_loopback)?;
        self.audio_client = ac;
        self.capture_client = cc;
        self.source_sample_rate = sr;
        self.source_channels = ch;
        self.sample_format = fmt;
        self.last_packet_end_hns = None;
        self.device_dirty.store(false, Ordering::Release);
        Ok(())
    }

    /// Drains all currently queued WASAPI packets, inserting phase-locked silence across QPC gaps
    /// and trimming any sub-buffer overlap (B4).
    ///
    /// Returns `(stereo_48khz_f32_samples, first_sample_hns)` blocks.
    pub fn drain_packets(&mut self, clock: &MasterClock) -> Result<Vec<(Vec<f32>, HnsTimestamp)>> {
        if self.device_dirty.load(Ordering::Acquire) {
            let _ = self.reconnect();
        }

        let mut chunks = Vec::new();
        loop {
            let next_size = match unsafe { self.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    self.reconnect()?;
                    break;
                }
                Err(e) => return Err(e),
            };
            if next_size == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            let mut qpc_hns_raw: u64 = 0;

            let get_res = unsafe {
                self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    Some(&mut qpc_hns_raw),
                )
            };
            if let Err(e) = get_res {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    self.reconnect()?;
                    break;
                }
                return Err(e);
            }

            // Per Microsoft Learn (B4), `pu64QPCPosition` is ALREADY in 100 ns units (HNS).
            let pkt_hns = if qpc_hns_raw > 0 {
                HnsTimestamp(qpc_hns_raw as i64)
            } else {
                clock.now_hns()?
            };

            let stereo_native = if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                || data_ptr.is_null()
            {
                vec![0.0_f32; num_frames as usize * 2]
            } else {
                let sample_count = num_frames as usize * usize::from(self.source_channels);
                let f32_samples = decode_wasapi_samples(data_ptr, sample_count, self.sample_format);
                downmix_to_stereo_f32(&f32_samples, usize::from(self.source_channels))
            };

            unsafe {
                let _ = self.capture_client.ReleaseBuffer(num_frames);
            }

            let stereo_48k =
                resample_stereo_f32(&stereo_native, self.source_sample_rate, TARGET_SAMPLE_RATE);
            reconcile_packet_timeline(
                &mut self.last_packet_end_hns,
                &mut chunks,
                stereo_48k,
                pkt_hns,
            );
        }

        // Loopback Silence Filler when WASAPI emits zero packets during quiet screens.
        if chunks.is_empty() && self.is_loopback {
            let now = clock.now_hns()?;
            reconcile_idle_silence(&mut self.last_packet_end_hns, &mut chunks, now);
        }

        Ok(chunks)
    }
}

/// Reconciles an incoming 48 kHz stereo packet against `last_end_hns` so total emitted PCM frames
/// remain 100% phase-locked to the QPC timeline across gaps and overlaps.
fn reconcile_packet_timeline(
    last_end_hns: &mut Option<HnsTimestamp>,
    chunks: &mut Vec<(Vec<f32>, HnsTimestamp)>,
    mut stereo_48k: Vec<f32>,
    pkt_hns: HnsTimestamp,
) {
    let mut effective_hns = pkt_hns;
    if let Some(prev_end) = *last_end_hns {
        let gap_hns = pkt_hns.delta_hns(prev_end);
        if gap_hns > 0 && gap_hns < HNS_PER_SEC * 5 {
            let gap_frames = ((gap_hns as i128 * i64::from(TARGET_SAMPLE_RATE) as i128
                + (HNS_PER_SEC as i128 / 2))
                / HNS_PER_SEC as i128) as usize;
            if gap_frames > 0 {
                chunks.push((vec![0.0_f32; gap_frames * 2], prev_end));
                let filled_hns = (gap_frames as i128 * HNS_PER_SEC as i128)
                    / i64::from(TARGET_SAMPLE_RATE) as i128;
                effective_hns = HnsTimestamp(prev_end.as_hns() + filled_hns as i64);
            }
        } else if gap_hns < 0 && gap_hns > -HNS_PER_SEC {
            // Packet overlaps already-emitted idle silence: trim leading frames cleanly.
            let overlap_frames = (((-gap_hns) as i128 * i64::from(TARGET_SAMPLE_RATE) as i128
                + (HNS_PER_SEC as i128 / 2))
                / HNS_PER_SEC as i128) as usize;
            let total_frames = stereo_48k.len() / 2;
            let trim = overlap_frames.min(total_frames);
            stereo_48k.drain(..trim * 2);
            effective_hns = prev_end;
        }
    }

    let emitted_frames = stereo_48k.len() / 2;
    if emitted_frames == 0 {
        return;
    }
    let dur_hns = ((emitted_frames as i128 * HNS_PER_SEC as i128)
        / i64::from(TARGET_SAMPLE_RATE) as i128) as i64;
    *last_end_hns = Some(HnsTimestamp(effective_hns.as_hns() + dur_hns));
    chunks.push((stereo_48k, effective_hns));
}

/// Emits idle loopback silence up to `now - LOOPBACK_SAFE_LAG_HNS` (never ahead of WASAPI's mixer
/// timestamp horizon).
fn reconcile_idle_silence(
    last_end_hns: &mut Option<HnsTimestamp>,
    chunks: &mut Vec<(Vec<f32>, HnsTimestamp)>,
    now: HnsTimestamp,
) {
    let safe_horizon = HnsTimestamp(now.as_hns().saturating_sub(LOOPBACK_SAFE_LAG_HNS));
    if let Some(prev_end) = *last_end_hns {
        let gap_hns = safe_horizon.delta_hns(prev_end);
        if (HNS_PER_SEC / 20..HNS_PER_SEC * 2).contains(&gap_hns) {
            let gap_frames = ((gap_hns as i128 * i64::from(TARGET_SAMPLE_RATE) as i128)
                / HNS_PER_SEC as i128) as usize;
            if gap_frames > 0 {
                let filled_hns = (gap_frames as i128 * HNS_PER_SEC as i128)
                    / i64::from(TARGET_SAMPLE_RATE) as i128;
                chunks.push((vec![0.0_f32; gap_frames * 2], prev_end));
                *last_end_hns = Some(HnsTimestamp(prev_end.as_hns() + filled_hns as i64));
            }
        } else if gap_hns >= HNS_PER_SEC * 2 {
            // Long stall (> 2 s): re-anchor to safe horizon.
            *last_end_hns = Some(safe_horizon);
        }
    } else {
        *last_end_hns = Some(safe_horizon);
    }
}

impl Drop for WasapiCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.listener);
        }
    }
}

fn detect_sample_format(fmt: &WAVEFORMATEX) -> SampleFormat {
    let bits = fmt.wBitsPerSample;
    match (fmt.wFormatTag, bits) {
        (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleFormat::Float32,
        (WAVE_FORMAT_PCM, 16) => SampleFormat::Pcm16,
        (WAVE_FORMAT_PCM, 24) => SampleFormat::Pcm24,
        (WAVE_FORMAT_PCM, 32) => SampleFormat::Pcm32,
        (WAVE_FORMAT_EXTENSIBLE, _) if fmt.cbSize >= 22 => {
            let ptr = fmt as *const WAVEFORMATEX as *const u8;
            let data1 = unsafe {
                u32::from_le_bytes(std::ptr::read_unaligned(ptr.add(24) as *const [u8; 4]))
            };
            match (data1, bits) {
                (0x0000_0003, 32) => SampleFormat::Float32,
                (0x0000_0001, 16) => SampleFormat::Pcm16,
                (0x0000_0001, 24) => SampleFormat::Pcm24,
                (0x0000_0001, 32) => SampleFormat::Pcm32,
                _ => SampleFormat::Float32,
            }
        }
        _ => SampleFormat::Float32,
    }
}

fn decode_wasapi_samples(data_ptr: *const u8, sample_count: usize, fmt: SampleFormat) -> Vec<f32> {
    match fmt {
        SampleFormat::Float32 => {
            unsafe { std::slice::from_raw_parts(data_ptr as *const f32, sample_count) }.to_vec()
        }
        SampleFormat::Pcm16 => {
            let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const i16, sample_count) };
            slice.iter().map(|&s| f32::from(s) / 32768.0).collect()
        }
        SampleFormat::Pcm24 => {
            let bytes = unsafe { std::slice::from_raw_parts(data_ptr, sample_count * 3) };
            bytes
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| {
                    let raw =
                        (i32::from(c[2]) << 24) | (i32::from(c[1]) << 16) | (i32::from(c[0]) << 8);
                    (raw >> 8) as f32 / 8_388_608.0
                })
                .collect()
        }
        SampleFormat::Pcm32 => {
            let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const i32, sample_count) };
            slice.iter().map(|&s| s as f32 / 2_147_483_648.0).collect()
        }
    }
}

fn open_stream(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    is_loopback: bool,
) -> Result<(IAudioClient, IAudioCaptureClient, u32, u16, SampleFormat)> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole)? };
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };

    let target_fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: TARGET_CHANNELS,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * u32::from(TARGET_CHANNELS) * 4,
        nBlockAlign: TARGET_CHANNELS * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    let base_flags = if is_loopback {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        0
    };
    let auto_flags =
        base_flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let buffer_duration_hns = HNS_PER_SEC; // 1 s buffer margin

    let mut chosen_rate = TARGET_SAMPLE_RATE;
    let mut chosen_channels = TARGET_CHANNELS;
    let mut sample_format = SampleFormat::Float32;
    let init_res = unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            auto_flags,
            buffer_duration_hns,
            0,
            &target_fmt,
            None,
        )
    };

    if init_res.is_err() {
        // Fallback: open in native mix format and rely on ITU-R BS.775 downmix + resampling (A3).
        let mix_ptr = unsafe { audio_client.GetMixFormat()? };
        let mix_fmt = unsafe { std::ptr::read_unaligned(mix_ptr) };
        chosen_rate = mix_fmt.nSamplesPerSec.max(8_000);
        chosen_channels = mix_fmt.nChannels.max(1);
        sample_format = detect_sample_format(unsafe { &*mix_ptr });
        let fallback_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                buffer_duration_hns,
                0,
                mix_ptr,
                None,
            )
        };
        unsafe {
            windows::Win32::System::Com::CoTaskMemFree(Some(mix_ptr as *const _));
        }
        fallback_res?;
    }

    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService()? };
    unsafe {
        audio_client.Start()?;
    }
    Ok((
        audio_client,
        capture_client,
        chosen_rate,
        chosen_channels,
        sample_format,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_to_gunshot_transitions_never_accumulate_drift() {
        let mut last_end: Option<HnsTimestamp> = None;
        let mut total_stereo_frames: usize = 0;
        let t_start_ms = 1_000_i64;
        let mut now_ms = t_start_ms;

        // Anchor idle loopback at t = 1000 ms (safe_horizon = 970 ms).
        let mut init_chunks = Vec::new();
        reconcile_idle_silence(
            &mut last_end,
            &mut init_chunks,
            HnsTimestamp(now_ms * 10_000),
        );
        let anchor_hns = last_end.unwrap().as_hns();

        // Simulate 50 cycles of: 200 ms total silence -> sudden 20 ms gunshot lagging `now` by 20 ms
        // (and even 40 ms lag to exercise overlap trimming!).
        for cycle in 0..50 {
            for _ in 0..12 {
                now_ms += 16;
                let mut chunks = Vec::new();
                reconcile_idle_silence(&mut last_end, &mut chunks, HnsTimestamp(now_ms * 10_000));
                for (pcm, _) in chunks {
                    total_stereo_frames += pcm.len() / 2;
                }
            }

            now_ms += 10;
            let lag_ms = if cycle % 2 == 0 { 15 } else { 40 }; // 15 ms gap vs 10 ms overlap
            let pkt_hns = HnsTimestamp((now_ms - lag_ms) * 10_000);
            let pkt_pcm = vec![0.75_f32; 960 * 2]; // 20 ms @ 48 kHz
            let mut chunks = Vec::new();
            reconcile_packet_timeline(&mut last_end, &mut chunks, pkt_pcm, pkt_hns);
            for (pcm, _) in chunks {
                total_stereo_frames += pcm.len() / 2;
            }
        }

        let elapsed_hns = last_end.unwrap().as_hns() - anchor_hns;
        let expected_frames = ((elapsed_hns as i128 * 48_000) / HNS_PER_SEC as i128) as isize;
        let drift_frames = (total_stereo_frames as isize - expected_frames).abs();
        // Zero cumulative drift (< 2 samples = 0.04 ms across 50 silence/gunshot transitions!).
        assert!(
            drift_frames <= 2,
            "cumulative audio drift={drift_frames} frames (got {total_stereo_frames}, expected {expected_frames})"
        );
    }
}
