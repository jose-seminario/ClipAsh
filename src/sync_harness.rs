//! Empirical verification gates (Spec v3.1: B3 AAC priming, V1 clock alignment, V3 WGC rate,
//! and I12 automated flash + 1 kHz impulse A/V sync harness < 15 ms SLO).

use crate::clock::{HnsTimestamp, MasterClock, HNS_PER_SEC};
use crate::encode::mf_audio::MfAacEncoder;
use crate::encode::MfSession;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, UpdateWindow,
    PAINTSTRUCT,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
    PeekMessageW, RegisterClassW, ShowWindow, TranslateMessage, MSG, PM_REMOVE, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;

/// Measures the exact Microsoft AAC-LC MFT priming delay in samples at 48 kHz stereo (B3).
///
/// Feeds silence followed by a sharp 1 kHz step at `IMPULE_OFFSET_FRAMES`, wraps raw AAC frames
/// into ADTS, decodes via `ffmpeg` to raw `f32le`, and reports `detected_onset - expected_onset`.
pub fn measure_aac_priming_samples(bitrate_bps: u32) -> Result<u32, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _mf = MfSession::startup().map_err(|e| format!("MFStartup: {e}"))?;
    let mut enc = MfAacEncoder::new(SAMPLE_RATE, CHANNELS, bitrate_bps, Some(0))
        .map_err(|e| format!("MfAacEncoder: {e}"))?;

    let silence_frames = 8_usize * 1024;
    let tone_frames = 16_usize * 1024;
    let tail_frames = 8_usize * 1024;
    let total_frames = silence_frames + tone_frames + tail_frames;
    let mut pcm = Vec::with_capacity(total_frames * 2);

    for i in 0..total_frames {
        let s = if (silence_frames..silence_frames + tone_frames).contains(&i) {
            let t = (i - silence_frames) as f32 / SAMPLE_RATE as f32;
            0.8 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin()
        } else {
            0.0
        };
        pcm.push(s);
        pcm.push(s);
    }

    let mut adts_bytes = Vec::new();
    let frame_step = 1024 * 2;
    let mut cursor = 0_usize;
    let mut frame_idx = 0_i64;
    let aac_dur_hns = (1024_i64 * HNS_PER_SEC) / i64::from(SAMPLE_RATE);

    while cursor < pcm.len() {
        let end = (cursor + frame_step).min(pcm.len());
        let ts = HnsTimestamp(frame_idx * aac_dur_hns);
        let pkts = enc
            .encode_f32(&pcm[cursor..end], ts)
            .map_err(|e| format!("encode_f32: {e}"))?;
        for pkt in pkts {
            write_adts_frame(&mut adts_bytes, &pkt.data, 3, 2);
        }
        cursor = end;
        frame_idx += 1;
    }

    unsafe {
        CoUninitialize();
    }

    if adts_bytes.is_empty() {
        return Err("AAC encoder produced no packets".to_string());
    }

    let tmp_dir = std::env::temp_dir().join(format!("clipash_prime_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    let adts_path = tmp_dir.join("probe.aac");
    let pcm_path = tmp_dir.join("probe.f32");
    fs::write(&adts_path, &adts_bytes).map_err(|e| e.to_string())?;

    let status = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(&adts_path)
        .args([
            "-f",
            "f32le",
            "-acodec",
            "pcm_f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
        ])
        .arg(&pcm_path)
        .status()
        .map_err(|e| format!("ffmpeg unavailable: {e}"))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err("ffmpeg failed decoding probe.aac".to_string());
    }

    let raw = fs::read(&pcm_path).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&tmp_dir);

    let samples: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let stereo_frames = samples.len() / 2;
    let onset = (0..stereo_frames)
        .find(|&i| samples[i * 2].abs() > 0.15)
        .ok_or_else(|| "could not detect 1 kHz onset in decoded probe".to_string())?;

    let delay = onset.saturating_sub(silence_frames) as u32;
    Ok(delay)
}

fn write_adts_frame(out: &mut Vec<u8>, raw_aac: &[u8], freq_idx: u8, channels: u8) {
    let frame_len = raw_aac.len() + 7;
    let profile: u8 = 1; // AAC-LC - 1
    out.push(0xFF);
    out.push(0xF1); // MPEG-4, no CRC
    out.push((profile << 6) | ((freq_idx & 0x0F) << 2) | ((channels >> 2) & 0x01));
    out.push(((channels & 0x03) << 6) | (((frame_len >> 11) as u8) & 0x03));
    out.push(((frame_len >> 3) & 0xFF) as u8);
    out.push((((frame_len & 0x07) as u8) << 5) | 0x1F);
    out.push(0xFC);
    out.extend_from_slice(raw_aac);
}

static FLASH_WHITE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn flash_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let color = if FLASH_WHITE.load(Ordering::Acquire) {
            COLORREF(0x00FF_FFFF)
        } else {
            COLORREF(0x0000_0000)
        };
        let brush = CreateSolidBrush(color);
        let _ = FillRect(hdc, &ps.rcPaint, brush);
        let _ = DeleteObject(brush.into());
        let _ = EndPaint(hwnd, &ps);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Runs a headless fullscreen white-flash + 1 kHz audio impulse generator for `duration_secs`
/// so the caller's capture pipeline can record it and analyze exact A/V sync (I12).
pub fn spawn_stimulus_window(
    duration_secs: u64,
    clock: MasterClock,
    done: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("clipash-sync-stim".to_string())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let hinst = unsafe { GetModuleHandleW(None).unwrap() };
            let class_name = w!("ClipashSyncFlashWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(flash_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            unsafe {
                let _ = RegisterClassW(&wc);
            }
            let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
            let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST,
                    class_name,
                    w!("Clipash Sync Stimulus"),
                    WS_POPUP | WS_VISIBLE,
                    0,
                    0,
                    w,
                    h,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
            };
            let Ok(hwnd) = hwnd else {
                done.store(true, Ordering::Release);
                unsafe { CoUninitialize() };
                return;
            };
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }

            // Open WASAPI render stream for crisp 1 kHz impulse bursts.
            let audio_out = open_render_stream().ok();
            let mut next_pulse = Instant::now() + Duration::from_millis(1200);
            let mut flash_start = None::<Instant>;
            let mut flash_end = None::<Instant>;
            let mut awaiting_flash_sync = false;
            let end_time = Instant::now() + Duration::from_secs(duration_secs);
            let mut msg = MSG::default();
            let mut sample_phase: usize = 0;
            let mut burst_remaining: usize = 0;

            while Instant::now() < end_time && !done.load(Ordering::Acquire) {
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                let now = Instant::now();
                if now >= next_pulse {
                    let _ = clock.now_hns();
                    burst_remaining = (SAMPLE_RATE / 25) as usize; // 40 ms 1 kHz burst
                    awaiting_flash_sync = true;
                    next_pulse = now + Duration::from_secs(1);
                }

                if let Some((ac, rc, buf_frames)) = audio_out.as_ref() {
                    let padding = unsafe { ac.GetCurrentPadding() }.unwrap_or(*buf_frames);
                    let avail = buf_frames.saturating_sub(padding);
                    if avail > 0 {
                        if let Ok(ptr) = unsafe { rc.GetBuffer(avail) } {
                            if !ptr.is_null() {
                                if awaiting_flash_sync {
                                    // Schedule the white flash when these exact audio samples reach
                                    // the Windows audio engine mixer (`padding` frames from now).
                                    let mix_delay = Duration::from_secs_f64(
                                        padding as f64 / f64::from(SAMPLE_RATE),
                                    );
                                    flash_start = Some(now + mix_delay);
                                    awaiting_flash_sync = false;
                                }
                                let out = unsafe {
                                    std::slice::from_raw_parts_mut(
                                        ptr as *mut f32,
                                        avail as usize * 2,
                                    )
                                };
                                for i in 0..avail as usize {
                                    let v = if burst_remaining > 0 {
                                        burst_remaining -= 1;
                                        let t = sample_phase as f32 / SAMPLE_RATE as f32;
                                        sample_phase += 1;
                                        0.85 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin()
                                    } else {
                                        sample_phase = 0;
                                        0.0
                                    };
                                    out[i * 2] = v;
                                    out[i * 2 + 1] = v;
                                }
                                let _ = unsafe { rc.ReleaseBuffer(avail, 0) };
                            }
                        }
                    }
                } else if awaiting_flash_sync {
                    flash_start = Some(now);
                    awaiting_flash_sync = false;
                }

                let now2 = Instant::now();
                if flash_start.is_some_and(|s| now2 >= s) {
                    flash_start = None;
                    FLASH_WHITE.store(true, Ordering::Release);
                    let full = RECT {
                        left: 0,
                        top: 0,
                        right: w,
                        bottom: h,
                    };
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&full), true);
                        let _ = UpdateWindow(hwnd);
                    }
                    // 2 frames (~33 ms) bright white flash so 60 fps captures it unmistakably.
                    flash_end = Some(now2 + Duration::from_millis(34));
                }
                if flash_end.is_some_and(|e| now2 >= e) {
                    FLASH_WHITE.store(false, Ordering::Release);
                    let full = RECT {
                        left: 0,
                        top: 0,
                        right: w,
                        bottom: h,
                    };
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&full), true);
                        let _ = UpdateWindow(hwnd);
                    }
                    flash_end = None;
                }

                thread::sleep(Duration::from_millis(1));
            }

            unsafe {
                if let Some((ac, _, _)) = audio_out {
                    let _ = ac.Stop();
                }
                let _ = DestroyWindow(hwnd);
                CoUninitialize();
            }
            done.store(true, Ordering::Release);
        })
        .expect("spawn stimulus thread")
}

fn open_render_stream() -> windows::core::Result<(IAudioClient, IAudioRenderClient, u32)> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? };
    let ac: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(CHANNELS) * 4,
        nBlockAlign: CHANNELS * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        ac.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            HNS_PER_SEC / 10, // 100 ms low-latency render buffer
            0,
            &fmt,
            None,
        )?;
    }
    let buf_frames = unsafe { ac.GetBufferSize()? };
    let rc: IAudioRenderClient = unsafe { ac.GetService()? };
    unsafe {
        ac.Start()?;
    }
    Ok((ac, rc, buf_frames))
}

/// Analyzes a recorded flash+impulse MP4 using `ffmpeg` and returns `(pulse_deltas_ms, max_abs_ms)`.
pub fn analyze_sync_clip(mp4_path: &Path) -> Result<(Vec<f64>, f64), String> {
    let tmp_dir = std::env::temp_dir().join(format!("clipash_sync_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    let raw_v = tmp_dir.join("luma.raw");
    let raw_a = tmp_dir.join("audio.f32");

    // Extract 16x16 grayscale frames at 60 fps.
    let v_ok = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(mp4_path)
        .args([
            "-vf",
            "scale=16:16,format=gray",
            "-fps_mode",
            "cfr",
            "-r",
            "60",
        ])
        .args(["-f", "rawvideo"])
        .arg(&raw_v)
        .status()
        .map_err(|e| format!("ffmpeg video extract: {e}"))?;
    if !v_ok.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err("ffmpeg failed extracting luma frames".to_string());
    }

    // Extract 48 kHz mono f32le audio.
    let a_ok = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(mp4_path)
        .args([
            "-f",
            "f32le",
            "-acodec",
            "pcm_f32le",
            "-ar",
            "48000",
            "-ac",
            "1",
        ])
        .arg(&raw_a)
        .status()
        .map_err(|e| format!("ffmpeg audio extract: {e}"))?;
    if !a_ok.success() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err("ffmpeg failed extracting audio".to_string());
    }

    let v_bytes = fs::read(&raw_v).map_err(|e| e.to_string())?;
    let a_bytes = fs::read(&raw_a).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&tmp_dir);

    let frame_size = 16 * 16;
    let frame_luma: Vec<f64> = v_bytes
        .chunks_exact(frame_size)
        .map(|f| f.iter().map(|&b| f64::from(b)).sum::<f64>() / frame_size as f64)
        .collect();
    let flash_times_ms = detect_rising_events_ms(&frame_luma, 100.0, 1000.0 / 60.0, 30);

    let pcm: Vec<f32> = a_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b).abs())
        .collect();
    let audio_times_ms = detect_rising_events_f32_ms(&pcm, 0.25, 1000.0 / 48_000.0, 24_000);

    let mut deltas = Vec::new();
    for &t_flash in &flash_times_ms {
        if let Some(&t_audio) = audio_times_ms
            .iter()
            .min_by(|a, b| (**a - t_flash).abs().total_cmp(&(**b - t_flash).abs()))
        {
            let d = t_audio - t_flash;
            if d.abs() < 250.0 {
                deltas.push(d);
            }
        }
    }

    let max_abs = deltas.iter().map(|d| d.abs()).fold(0.0_f64, f64::max);
    Ok((deltas, max_abs))
}

fn detect_rising_events_ms(
    values: &[f64],
    threshold: f64,
    step_ms: f64,
    cooldown: usize,
) -> Vec<f64> {
    let mut events = Vec::new();
    let mut i = 1;
    while i < values.len() {
        if values[i] >= threshold && values[i - 1] < threshold {
            events.push(i as f64 * step_ms);
            i += cooldown;
        } else {
            i += 1;
        }
    }
    events
}

fn detect_rising_events_f32_ms(
    values: &[f32],
    threshold: f32,
    step_ms: f64,
    cooldown: usize,
) -> Vec<f64> {
    let mut events = Vec::new();
    let mut i = 0;
    while i < values.len() {
        if values[i] >= threshold {
            events.push(i as f64 * step_ms);
            i += cooldown;
        } else {
            i += 1;
        }
    }
    events
}
