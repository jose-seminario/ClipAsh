//! WASAPI Loopback (game/system) and Capture (mic) with `AUTOCONVERTPCM` (A3), silence filler
//! anchored to `pu64QPCPosition` (`HnsTimestamp`, B4), and `IMMNotificationClient` recovery (I5).

use super::downmix_to_stereo_f32;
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

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u16 = 2;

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
    source_channels: u16,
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

        let (audio_client, capture_client, source_channels) =
            open_stream(&enumerator, flow, is_loopback)?;

        Ok(Self {
            enumerator,
            listener,
            device_dirty,
            audio_client,
            capture_client,
            source_channels,
            is_loopback,
            last_packet_end_hns: None,
        })
    }

    /// Re-opens the WASAPI stream when the default endpoint changed or was invalidated (I5).
    pub fn reconnect(&mut self) -> Result<()> {
        let flow = if self.is_loopback { eRender } else { eCapture };
        let (ac, cc, ch) = open_stream(&self.enumerator, flow, self.is_loopback)?;
        self.audio_client = ac;
        self.capture_client = cc;
        self.source_channels = ch;
        self.device_dirty.store(false, Ordering::Release);
        Ok(())
    }

    /// Drains all currently queued WASAPI packets, inserting silence across QPC gaps (B4).
    ///
    /// Returns `(stereo_f32_samples, first_sample_hns)` blocks.
    pub fn drain_packets(
        &mut self,
        clock: &MasterClock,
    ) -> Result<Vec<(Vec<f32>, HnsTimestamp)>> {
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

            // Silence Filler: fill gaps > 10 ms between previous packet end and `pkt_hns`.
            if let Some(prev_end) = self.last_packet_end_hns {
                let gap_hns = pkt_hns.delta_hns(prev_end);
                if gap_hns > HNS_PER_SEC / 100 && gap_hns < HNS_PER_SEC * 5 {
                    let gap_frames = ((gap_hns as i128 * i64::from(TARGET_SAMPLE_RATE) as i128)
                        / HNS_PER_SEC as i128) as usize;
                    if gap_frames > 0 {
                        chunks.push((vec![0.0_f32; gap_frames * 2], prev_end));
                    }
                }
            }

            let stereo = if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                || data_ptr.is_null()
            {
                vec![0.0_f32; num_frames as usize * 2]
            } else {
                let sample_count = num_frames as usize * usize::from(self.source_channels);
                let slice =
                    unsafe { std::slice::from_raw_parts(data_ptr as *const f32, sample_count) };
                downmix_to_stereo_f32(slice, usize::from(self.source_channels))
            };

            unsafe {
                let _ = self.capture_client.ReleaseBuffer(num_frames);
            }

            let pkt_dur_hns =
                (i64::from(num_frames) * HNS_PER_SEC) / i64::from(TARGET_SAMPLE_RATE);
            self.last_packet_end_hns = Some(HnsTimestamp(pkt_hns.as_hns() + pkt_dur_hns));
            chunks.push((stereo, pkt_hns));
        }

        // Loopback Silence Filler when WASAPI emits zero packets during quiet screens.
        if chunks.is_empty() && self.is_loopback {
            if let Some(prev_end) = self.last_packet_end_hns {
                let now = clock.now_hns()?;
                let gap_hns = now.delta_hns(prev_end);
                if gap_hns >= HNS_PER_SEC / 20 && gap_hns < HNS_PER_SEC * 2 {
                    let gap_frames = ((gap_hns as i128 * i64::from(TARGET_SAMPLE_RATE) as i128)
                        / HNS_PER_SEC as i128) as usize;
                    if gap_frames > 0 {
                        chunks.push((vec![0.0_f32; gap_frames * 2], prev_end));
                        self.last_packet_end_hns = Some(now);
                    }
                }
            }
        }

        Ok(chunks)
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

fn open_stream(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    is_loopback: bool,
) -> Result<(IAudioClient, IAudioCaptureClient, u16)> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole)? };
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };

    let mut target_fmt = WAVEFORMATEX {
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

    let mut chosen_channels = TARGET_CHANNELS;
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
        // Fallback: open in native mix format and rely on ITU-R BS.775 software downmix (A3).
        let mix_ptr = unsafe { audio_client.GetMixFormat()? };
        let mix = unsafe { *mix_ptr };
        chosen_channels = mix.nChannels;
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                buffer_duration_hns,
                0,
                mix_ptr,
                None,
            )?;
            windows::Win32::System::Com::CoTaskMemFree(Some(mix_ptr as *const _));
        }
        // Keep `target_fmt` referenced cleanly only when primary succeeded.
        target_fmt.nChannels = chosen_channels;
    }

    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService()? };
    unsafe {
        audio_client.Start()?;
    }
    let _ = target_fmt;
    Ok((audio_client, capture_client, chosen_channels))
}
