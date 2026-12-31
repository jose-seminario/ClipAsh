#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod buffer;
mod capture;
mod clock;
mod config;
mod encode;
mod hotkey;
mod muxer;
mod ui;

use audio::wasapi::WasapiCapture;
use buffer::{RingManager, SnapshotOutcome, SnapshotSource, VideoCodec};
use capture::colorspace::GpuColorConverter;
use capture::dxgi::DxgiCapture;
use capture::{windows_build_number, CaptureError};
use clock::{HnsTimestamp, MasterClock, HNS_PER_SEC};
use config::{sanitize_ntfs_name, Config, MonitorTarget, ResolvedVideoCodec};
use encode::mf_audio::MfAacEncoder;
use encode::mf_video::MfVideoEncoder;
use encode::{EncoderProfileCache, MfSession};
use hotkey::HotkeyHandle;
use muxer::write_mp4_atomic;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ui::tray::{open_folder, run_tray_loop, TrayCommand, TrayNotifier};
use windows::core::{w, Result};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    CreateMutexW, CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

fn main() -> Result<()> {
    install_panic_hook();

    // Single-instance guard.
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\Clipash_SingleInstance_Mutex"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return Ok(());
    }

    let clock = MasterClock::new()?;
    let cfg = load_or_create_config();
    let ring = Arc::new(Mutex::new(RingManager::new(cfg.clip_duration_secs)));
    let running = Arc::new(AtomicBool::new(true));
    let paused = Arc::new(AtomicBool::new(false));
    let last_save_at = Arc::new(Mutex::new(None::<Instant>));

    let (save_tx, save_rx) = mpsc::channel::<SnapshotOutcome>();
    let (tray_tx, tray_rx) = mpsc::channel::<TrayCommand>();
    let (hotkey_tx, hotkey_rx) = mpsc::channel::<()>();

    let hotkey_spec = cfg.hotkey_spec().expect("validated hotkey");
    let output_dir = resolve_output_dir(&cfg.output_dir);

    let running_for_workers = Arc::clone(&running);
    let handles = run_tray_loop(tray_tx, move |notifier| {
        // Keep `HotkeyHandle` alive by returning it into `main()` so Drop only runs on exit.
        let err_notifier = notifier.clone();
        let hotkey_handle = HotkeyHandle::spawn(hotkey_spec, hotkey_tx, move |msg| {
            err_notifier.notify("Clipash — Hotkey", &msg, true);
        });

        // Start muxer worker thread.
        let mux_notifier = notifier.clone();
        let mux_dir = output_dir.clone();
        let mux_thread = thread::Builder::new()
            .name("clipash-muxer".to_string())
            .spawn(move || muxer_worker(save_rx, mux_dir, mux_notifier))
            .expect("spawn muxer thread");

        // Start capture + encode + audio pipeline thread.
        let pipe_cfg = cfg.clone();
        let pipe_ring = Arc::clone(&ring);
        let pipe_running = Arc::clone(&running_for_workers);
        let pipe_paused = Arc::clone(&paused);
        let pipe_notifier = notifier.clone();
        let pipe_thread = thread::Builder::new()
            .name("clipash-capture".to_string())
            .spawn(move || {
                capture_pipeline_loop(
                    clock,
                    pipe_cfg,
                    pipe_ring,
                    pipe_running,
                    pipe_paused,
                    pipe_notifier,
                );
            })
            .expect("spawn capture thread");

        // Coordinator thread handling hotkey & tray menu commands.
        let coord_running = Arc::clone(&running_for_workers);
        let coord_paused = Arc::clone(&paused);
        let coord_ring = Arc::clone(&ring);
        let coord_last_save = Arc::clone(&last_save_at);
        let coord_dir = output_dir.clone();
        let coord_notifier = notifier.clone();
        let coord_thread = thread::Builder::new()
            .name("clipash-coord".to_string())
            .spawn(move || {
                let trigger_save = || {
                    // 2 s anti-double-click cooldown.
                    {
                        let mut last = coord_last_save.lock().unwrap();
                        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                            return;
                        }
                        *last = Some(Instant::now());
                    }
                    let outcome = coord_ring.lock().unwrap().snapshot(Instant::now());
                    match outcome {
                        Some(out) => {
                            let _ = save_tx.send(out);
                        }
                        None => {
                            coord_notifier.notify(
                                "Clipash",
                                "Todavía no hay frames suficientes para guardar.",
                                true,
                            );
                        }
                    }
                };

                loop {
                    if !coord_running.load(Ordering::Acquire) {
                        break;
                    }
                    while let Ok(()) = hotkey_rx.try_recv() {
                        trigger_save();
                    }
                    while let Ok(cmd) = tray_rx.try_recv() {
                        match cmd {
                            TrayCommand::SaveClip => trigger_save(),
                            TrayCommand::TogglePause => {
                                let now_paused = !coord_paused.load(Ordering::Acquire);
                                coord_paused.store(now_paused, Ordering::Release);
                                if now_paused {
                                    coord_ring.lock().unwrap().freeze(Instant::now());
                                    coord_notifier.notify("Clipash", "Captura en pausa.", false);
                                } else {
                                    coord_notifier.notify("Clipash", "Captura reanudada.", false);
                                }
                            }
                            TrayCommand::OpenClipsFolder => open_folder(&coord_dir),
                            TrayCommand::Quit => {
                                coord_running.store(false, Ordering::Release);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })
            .expect("spawn coordinator thread");

        notifier.notify(
            "Clipash activo",
            &format!(
                "Pulsa {} para guardar los últimos {} s.",
                cfg.hotkey, cfg.clip_duration_secs
            ),
            false,
        );

        (hotkey_handle, coord_thread, pipe_thread, mux_thread)
    });

    running.store(false, Ordering::Release);
    let res = match handles {
        Ok((hotkey_handle, coord_thread, pipe_thread, mux_thread)) => {
            drop(hotkey_handle);
            let _ = coord_thread.join();
            let _ = pipe_thread.join();
            let _ = mux_thread.join();
            Ok(())
        }
        Err(err) => Err(err),
    };
    unsafe {
        let _ = CloseHandle(mutex);
    }
    res
}

fn capture_pipeline_loop(
    clock: MasterClock,
    cfg: Config,
    ring: Arc<Mutex<RingManager>>,
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    notifier: TrayNotifier,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _mf = match MfSession::startup() {
        Ok(m) => m,
        Err(e) => {
            notifier.notify("Clipash — Error MF", &format!("MFStartup falló: {e}"), true);
            unsafe { CoUninitialize() };
            return;
        }
    };

    let os_build = windows_build_number();
    let mut cache = EncoderProfileCache::load();
    let monitor_idx = match cfg.monitor {
        MonitorTarget::Auto => None,
        MonitorTarget::Index(i) => Some(i),
    };

    let timer = unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .ok()
    };
    let frame_period_hns = HNS_PER_SEC / i64::from(cfg.fps.max(1));

    while running.load(Ordering::Acquire) {
        if paused.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        let mut cap = match DxgiCapture::new(monitor_idx) {
            Ok(c) => c,
            Err(CaptureError::HdrNotSupported(fmt)) => {
                notifier.notify(
                    "Clipash — HDR activo",
                    &format!("HDR detectado ({fmt:?}). Desactiva HDR para grabar SDR."),
                    true,
                );
                thread::sleep(Duration::from_secs(5));
                continue;
            }
            Err(e) => {
                notifier.notify("Clipash — Captura", &e.to_string(), true);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        let converter =
            match GpuColorConverter::new(&cap.device, &cap.context, cap.width, cap.height, cfg.fps)
            {
                Ok(c) => c,
                Err(e) => {
                    notifier.notify("Clipash — Color", &e.to_string(), true);
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };

        // Lazy encoder probe cached per (os_build, adapter_luid) (B3).
        let v_key = EncoderProfileCache::video_key(
            os_build,
            cap.adapter_info.luid_high,
            cap.adapter_info.luid_low,
        );
        let hevc_supported = *cache
            .video_hevc_support
            .entry(v_key)
            .or_insert_with(|| MfVideoEncoder::probe_hardware_codec(VideoCodec::Hevc));

        let resolved = cfg.resolve_video_codec(cap.height, hevc_supported);
        let codec = match resolved {
            ResolvedVideoCodec::H264 => VideoCodec::H264,
            ResolvedVideoCodec::Hevc => VideoCodec::Hevc,
        };
        let bitrate_bps = cfg
            .effective_video_bitrate_mbps(cap.width, cap.height)
            .saturating_mul(1_000_000);

        let mut v_enc = match MfVideoEncoder::new(
            &cap.device,
            codec,
            cap.width,
            cap.height,
            cfg.fps,
            bitrate_bps,
        ) {
            Ok(e) => e,
            Err(e) => {
                notifier.notify("Clipash — Encoder", &format!("Falló encoder: {e}"), true);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        // Audio setup (Game loopback + optional Mic) with cached AAC priming (B3).
        let a_key = EncoderProfileCache::audio_key(os_build, 48_000, 2);
        let cached_priming = cache.aac_priming_samples.get(&a_key).copied();
        let mut game_audio = WasapiCapture::open(true).ok();
        let mut game_enc =
            MfAacEncoder::new(48_000, 2, cfg.audio_bitrate_kbps * 1_000, cached_priming).ok();
        let mut mic_audio = if cfg.record_mic {
            WasapiCapture::open(false).ok()
        } else {
            None
        };
        let mut mic_enc = if cfg.record_mic {
            MfAacEncoder::new(48_000, 2, cfg.audio_bitrate_kbps * 1_000, cached_priming).ok()
        } else {
            None
        };

        if let Some(enc) = game_enc.as_ref() {
            cache
                .aac_priming_samples
                .entry(a_key)
                .or_insert_with(|| enc.priming_samples());
        }
        cache.save();

        let mut ring_armed = false;
        let mut next_tick_hns = clock.now_hns().unwrap_or(HnsTimestamp(0)).as_hns();

        while running.load(Ordering::Acquire) && !paused.load(Ordering::Acquire) {
            let acquired = cap.acquire_frame(&clock, 0);
            let frame_ts = match acquired {
                Ok(Some(f)) => f.qpc_hns,
                Ok(None) => clock.now_hns().unwrap_or(HnsTimestamp(next_tick_hns)),
                Err(CaptureError::HdrNotSupported(fmt)) => {
                    notifier.notify(
                        "Clipash — HDR activo",
                        &format!("HDR detectado ({fmt:?}). Desactiva HDR para grabar SDR."),
                        true,
                    );
                    break;
                }
                Err(CaptureError::AccessLost | CaptureError::DeviceRemoved(_)) => {
                    break;
                }
                Err(_) => {
                    break;
                }
            };

            if let Some(bgra_tex) = cap.last_texture() {
                if let Ok(nv12_tex) = converter.convert(&bgra_tex) {
                    if let Ok(v_pkts) = v_enc.encode_frame(&nv12_tex, frame_ts) {
                        if !ring_armed && v_enc.has_codec_headers() {
                            let mut audio_cfgs = Vec::new();
                            if let Some(ge) = game_enc.as_ref() {
                                audio_cfgs.push(ge.track_config("Game"));
                            }
                            if let Some(me) = mic_enc.as_ref() {
                                audio_cfgs.push(me.track_config("Mic"));
                            }
                            ring.lock().unwrap().start_or_resize(
                                v_enc.track_config(),
                                audio_cfgs,
                                Instant::now(),
                            );
                            ring_armed = true;
                        }
                        if ring_armed {
                            let mut guard = ring.lock().unwrap();
                            for pkt in v_pkts {
                                guard.push_video(pkt);
                            }
                        }
                    }
                }
            }

            // Drain audio tracks and push into ring.
            if ring_armed {
                if let (Some(ac), Some(enc)) = (game_audio.as_mut(), game_enc.as_mut()) {
                    if let Ok(blocks) = ac.drain_packets(&clock) {
                        let mut guard = ring.lock().unwrap();
                        for (pcm, ts) in blocks {
                            if let Ok(pkts) = enc.encode_f32(&pcm, ts) {
                                for p in pkts {
                                    guard.push_audio(0, p);
                                }
                            }
                        }
                    }
                }
                let mic_idx = usize::from(game_enc.is_some());
                if let (Some(ac), Some(enc)) = (mic_audio.as_mut(), mic_enc.as_mut()) {
                    if let Ok(blocks) = ac.drain_packets(&clock) {
                        let mut guard = ring.lock().unwrap();
                        for (pcm, ts) in blocks {
                            if let Ok(pkts) = enc.encode_f32(&pcm, ts) {
                                for p in pkts {
                                    guard.push_audio(mic_idx, p);
                                }
                            }
                        }
                    }
                }
            }

            // High-resolution CFR pacer sleep.
            next_tick_hns += frame_period_hns;
            let now_hns = clock
                .now_hns()
                .unwrap_or(HnsTimestamp(next_tick_hns))
                .as_hns();
            let remain_hns = next_tick_hns - now_hns;
            if remain_hns > 0 {
                if let Some(t) = timer {
                    let due = -remain_hns;
                    unsafe {
                        let _ = SetWaitableTimer(t, &due, 0, None, None, false);
                        let _ = WaitForSingleObject(t, INFINITE);
                    }
                } else {
                    thread::sleep(Duration::from_nanos((remain_hns as u64) * 100));
                }
            } else if remain_hns < -frame_period_hns * 4 {
                next_tick_hns = now_hns;
            }
        }

        if !running.load(Ordering::Acquire) {
            break;
        }
    }

    if let Some(t) = timer {
        unsafe {
            let _ = CloseHandle(t);
        }
    }
    unsafe {
        CoUninitialize();
    }
}

fn muxer_worker(rx: Receiver<SnapshotOutcome>, output_dir: PathBuf, notifier: TrayNotifier) {
    while let Ok(outcome) = rx.recv() {
        let slug = sanitize_ntfs_name("Clip");
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let filename = format!("clip_{ts}_{slug}.mp4");
        let mut dest = output_dir.join(&filename);
        let mut counter = 1_u32;
        while dest.exists() {
            dest = output_dir.join(format!("clip_{ts}_{slug}_{counter:02}.mp4"));
            counter += 1;
        }

        match write_mp4_atomic(&dest, &outcome.snapshot) {
            Ok(stats) => {
                let extra = match outcome.source {
                    SnapshotSource::Active => "",
                    SnapshotSource::ActiveReducedDuration => " (duración reducida)",
                    SnapshotSource::PreviousResolution => " (resolución anterior)",
                };
                let secs = outcome.snapshot.duration_hns() as f64 / HNS_PER_SEC as f64;
                let mb = stats.file_bytes as f64 / (1024.0 * 1024.0);
                notifier.notify(
                    "Clip guardado",
                    &format!("{filename} — {secs:.1} s · {mb:.1} MB{extra}"),
                    false,
                );
            }
            Err(err) => {
                notifier.notify("Clipash — Error al guardar", &err.to_string(), true);
            }
        }
    }
}

fn resolve_output_dir(configured: &std::path::Path) -> PathBuf {
    if configured.is_absolute() {
        return configured.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.join(configured);
        }
    }
    configured.to_path_buf()
}

fn load_or_create_config() -> Config {
    let path = if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("Clipash").join("config.toml")
    } else {
        PathBuf::from("config.toml")
    };
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(cfg) = Config::from_toml_str(&raw) {
            return cfg;
        }
    }
    let cfg = Config::default();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(serialized) = toml::to_string_pretty(&cfg) {
        let _ = fs::write(&path, serialized);
    }
    cfg
}

fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let log_dir = PathBuf::from(local).join("Clipash").join("logs");
            let _ = fs::create_dir_all(&log_dir);
            let log_file = log_dir.join("crash.log");
            let _ = fs::write(log_file, format!("{info}\n"));
        }
        default(info);
    }));
}
