#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod buffer;
mod capture;
mod clock;
mod compress;
mod config;
mod detector;
mod diagnostics;
mod encode;
mod hotkey;
mod muxer;
mod sync_harness;
mod ui;

use audio::wasapi::WasapiCapture;
use buffer::{RingManager, SnapshotOutcome, SnapshotSource, VideoCodec};
use capture::colorspace::GpuColorConverter;
use capture::{windows_build_number, BackendPreference, CaptureBackend, CaptureError};
use clock::{HnsTimestamp, MasterClock, HNS_PER_SEC};
use compress::compress_for_discord;
use config::{
    sanitize_ntfs_name, CaptureMode, Config, ConfigStore, MonitorTarget, ResolvedVideoCodec,
    VideoCodecPref,
};
use detector::{DetectorState, ForegroundHook, GameDetector};
use encode::mf_audio::MfAacEncoder;
use encode::mf_video::MfVideoEncoder;
use encode::{EncoderProfileCache, MfSession};
use hotkey::HotkeyHandle;
use muxer::{enforce_disk_quota, next_sequential_clip_path, write_mp4_atomic};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ui::tray::{
    focus_existing_instance_panel, open_folder, run_tray_loop, TrayCommand, TrayNotifier,
};
use windows::core::{w, Result};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    CreateMutexW, CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

/// Maximum `clipash.log` size (1 MiB) before automatic rotation to `clipash.old.log`.
const MAX_LOG_FILE_BYTES: u64 = 1024 * 1024;

struct SaveRequest {
    outcome: SnapshotOutcome,
    game_name: String,
    output_dir: PathBuf,
    max_disk_quota_gb: Option<u64>,
}

fn main() -> Result<()> {
    install_panic_hook();

    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--diag-record") => {
            let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
            let out_path = args
                .get(3)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("diag_clip.mp4"));
            let codec_override = args.get(4).map(String::as_str);
            let backend_pref = parse_backend_pref(args.get(5).map(String::as_str));
            let record_mic = args.get(6).map(String::as_str) == Some("mic");
            let fps_override: Option<u32> = args.get(7).and_then(|s| s.parse().ok());
            return run_diag_record(
                secs,
                out_path,
                codec_override,
                backend_pref,
                record_mic,
                fps_override,
            );
        }
        Some("--probe-priming") => return run_probe_priming(),
        Some("--sync-test") => {
            let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(7);
            let out_path = args
                .get(3)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("sync_test.mp4"));
            let backend_pref = parse_backend_pref(args.get(4).map(String::as_str));
            return run_sync_test(secs, out_path, backend_pref);
        }
        _ => {}
    }
    let open_panel_on_start = args.iter().any(|a| a == "--ui");

    // Single-instance guard: if already running, bring the existing instance's panel to front!
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\Clipash_SingleInstance_Mutex"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        focus_existing_instance_panel();
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return Ok(());
    }

    let clock = MasterClock::new()?;
    let (cfg, cfg_warning) = load_or_create_config();
    let cfg_path = config_file_path();
    let cfg_store = Arc::new(Mutex::new(
        ConfigStore::new(cfg.clone()).expect("default/validated config"),
    ));
    log_line(&format!(
        "Clipash start: qpf={} os_build={} mode={:?} hotkey={} dur={}s fps={}",
        clock.frequency(),
        windows_build_number(),
        cfg.mode,
        cfg.hotkey,
        cfg.clip_duration_secs,
        cfg.fps
    ));

    let ring = Arc::new(Mutex::new(RingManager::new(cfg.clip_duration_secs)));
    let running = Arc::new(AtomicBool::new(true));
    let paused = Arc::new(AtomicBool::new(matches!(cfg.mode, CaptureMode::Paused)));
    let frozen_by_detector = Arc::new(AtomicBool::new(!matches!(cfg.mode, CaptureMode::AlwaysOn)));
    let detected_monitor_idx = Arc::new(AtomicU32::new(0));
    let pipeline_restart_needed = Arc::new(AtomicBool::new(false));
    let active_game_name = Arc::new(Mutex::new("Clip".to_string()));
    let last_saved_clip = Arc::new(Mutex::new(None::<PathBuf>));
    let last_save_at = Arc::new(Mutex::new(None::<Instant>));

    let (save_tx, save_rx) = mpsc::channel::<SaveRequest>();
    let (tray_tx, tray_rx) = mpsc::channel::<TrayCommand>();
    let (hotkey_tx, hotkey_rx) = mpsc::channel::<()>();

    let initial_hotkey_spec = cfg.hotkey_spec().expect("validated hotkey");

    let running_for_workers = Arc::clone(&running);
    let cfg_path_for_tray = cfg_path.clone();
    let handles = run_tray_loop(
        tray_tx,
        cfg_path_for_tray,
        open_panel_on_start,
        move |notifier| {
            // Install event-driven foreground window hook on the Win32 message thread (I9).
            let fg_hook = ForegroundHook::install();

            // Start muxer worker thread.
            let mux_notifier = notifier.clone();
            let mux_last_clip = Arc::clone(&last_saved_clip);
            let mux_thread = thread::Builder::new()
                .name("clipash-muxer".to_string())
                .spawn(move || muxer_worker(save_rx, mux_last_clip, mux_notifier))
                .expect("spawn muxer thread");

            // Start capture + encode + audio pipeline thread.
            let pipe_cfg_store = Arc::clone(&cfg_store);
            let pipe_ring = Arc::clone(&ring);
            let pipe_running = Arc::clone(&running_for_workers);
            let pipe_paused = Arc::clone(&paused);
            let pipe_det_frozen = Arc::clone(&frozen_by_detector);
            let pipe_det_mon = Arc::clone(&detected_monitor_idx);
            let pipe_restart = Arc::clone(&pipeline_restart_needed);
            let pipe_notifier = notifier.clone();
            let pipe_thread = thread::Builder::new()
                .name("clipash-capture".to_string())
                .spawn(move || {
                    capture_pipeline_loop(
                        clock,
                        pipe_cfg_store,
                        pipe_ring,
                        pipe_running,
                        pipe_paused,
                        pipe_det_frozen,
                        pipe_det_mon,
                        pipe_restart,
                        pipe_notifier,
                        BackendPreference::Auto,
                    );
                })
                .expect("spawn capture thread");

            // Coordinator thread: hotkey lifecycle, tray commands, config hot-reload, and game detector.
            let coord_running = Arc::clone(&running_for_workers);
            let coord_paused = Arc::clone(&paused);
            let coord_det_frozen = Arc::clone(&frozen_by_detector);
            let coord_det_mon = Arc::clone(&detected_monitor_idx);
            let coord_restart = Arc::clone(&pipeline_restart_needed);
            let coord_game_name = Arc::clone(&active_game_name);
            let coord_ring = Arc::clone(&ring);
            let coord_cfg_store = Arc::clone(&cfg_store);
            let coord_last_save = Arc::clone(&last_save_at);
            let coord_last_clip = Arc::clone(&last_saved_clip);
            let coord_notifier = notifier.clone();
            let coord_thread = thread::Builder::new()
            .name("clipash-coord".to_string())
            .spawn(move || {
                let err_notifier = coord_notifier.clone();
                let mut active_hotkey_spec = initial_hotkey_spec;
                let mut hotkey_handle = Some(HotkeyHandle::spawn(
                    active_hotkey_spec,
                    hotkey_tx.clone(),
                    move |msg| {
                        err_notifier.notify("Clipash — Hotkey", &msg, true);
                    },
                ));

                let mut detector = GameDetector::new();
                let mut last_cfg_mtime = fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
                let mut pending_reload_at: Option<Instant> = None;
                let mut last_expiry_tick = Instant::now();

                let trigger_save = |cfg_snap: &Config| {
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
                            let game_name = coord_game_name.lock().unwrap().clone();
                            let _ = save_tx.send(SaveRequest {
                                outcome: out,
                                game_name,
                                output_dir: resolve_output_dir(&cfg_snap.output_dir),
                                max_disk_quota_gb: cfg_snap.max_disk_quota_gb,
                            });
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

                    // Periodically release expired frozen/previous ring buffers even when no clip
                    // is saved (prevents holding RAM indefinitely after game exit).
                    if last_expiry_tick.elapsed() >= Duration::from_secs(1) {
                        last_expiry_tick = Instant::now();
                        coord_ring.lock().unwrap().expire_if_due(last_expiry_tick);
                    }

                    // Hot-reload config.toml with 200 ms debounce (I10).
                    let cur_mtime = fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
                    if cur_mtime != last_cfg_mtime {
                        last_cfg_mtime = cur_mtime;
                        pending_reload_at = Some(Instant::now() + Duration::from_millis(200));
                    }
                    if pending_reload_at.is_some_and(|t| Instant::now() >= t) {
                        pending_reload_at = None;
                        if let Ok(raw) = fs::read_to_string(&cfg_path) {
                            let prev_cfg = coord_cfg_store.lock().unwrap().current();
                            let res = coord_cfg_store.lock().unwrap().reload_from_str(&raw);
                            match res {
                                Ok(new_cfg) => {
                                    coord_ring
                                        .lock()
                                        .unwrap()
                                        .set_clip_duration_secs(new_cfg.clip_duration_secs);

                                    // Re-register global hotkey if changed.
                                    if let Ok(new_spec) = new_cfg.hotkey_spec() {
                                        if new_spec != active_hotkey_spec {
                                            drop(hotkey_handle.take());
                                            active_hotkey_spec = new_spec;
                                            let err_n = coord_notifier.clone();
                                            hotkey_handle = Some(HotkeyHandle::spawn(
                                                new_spec,
                                                hotkey_tx.clone(),
                                                move |msg| {
                                                    err_n.notify("Clipash — Hotkey", &msg, true);
                                                },
                                            ));
                                        }
                                    }

                                    // Rebuild capture/encoder session if media parameters changed.
                                    if pipeline_params_changed(&prev_cfg, &new_cfg) {
                                        coord_restart.store(true, Ordering::Release);
                                    }
                                    detector.mark_dirty();

                                    log_line("config.toml hot-reloaded OK");
                                    coord_notifier.notify(
                                        "Clipash",
                                        "config.toml recargado correctamente.",
                                        false,
                                    );
                                }
                                Err(e) => {
                                    let msg = format!("config.toml inválido ({e}); se mantiene la config anterior.");
                                    log_line(&msg);
                                    coord_notifier.notify("Clipash — config.toml", &msg, true);
                                }
                            }
                        }
                    }

                    // Run event-driven game detector & occlusion freeze (I9, A1).
                    let cur_cfg = coord_cfg_store.lock().unwrap().current();
                    match cur_cfg.mode {
                        CaptureMode::Auto => {
                            if let Some(state) = detector.poll(&cur_cfg) {
                                match state {
                                    DetectorState::Recording {
                                        game_name,
                                        monitor_index,
                                        ..
                                    } => {
                                        log_line(&format!(
                                            "detector -> Recording('{game_name}', mon={monitor_index})"
                                        ));
                                        let prev_mon =
                                            coord_det_mon.swap(monitor_index, Ordering::AcqRel);
                                        if prev_mon != monitor_index
                                            && matches!(cur_cfg.monitor, MonitorTarget::Auto)
                                        {
                                            coord_restart.store(true, Ordering::Release);
                                        }
                                        *coord_game_name.lock().unwrap() = game_name;
                                        coord_det_frozen.store(false, Ordering::Release);
                                    }
                                    DetectorState::Frozen { game_name, .. } => {
                                        log_line(&format!("detector -> Frozen('{game_name}')"));
                                        *coord_game_name.lock().unwrap() = game_name;
                                        coord_det_frozen.store(true, Ordering::Release);
                                        coord_ring.lock().unwrap().freeze(Instant::now());
                                    }
                                    DetectorState::Idle => {
                                        log_line("detector -> Idle");
                                        coord_det_frozen.store(true, Ordering::Release);
                                        coord_ring.lock().unwrap().freeze(Instant::now());
                                    }
                                }
                            }
                        }
                        CaptureMode::AlwaysOn => {
                            coord_det_frozen.store(false, Ordering::Release);
                        }
                        CaptureMode::Paused => {
                            if !coord_det_frozen.swap(true, Ordering::AcqRel) {
                                coord_ring.lock().unwrap().freeze(Instant::now());
                            }
                        }
                    }

                    while let Ok(()) = hotkey_rx.try_recv() {
                        trigger_save(&cur_cfg);
                    }
                    while let Ok(cmd) = tray_rx.try_recv() {
                        match cmd {
                            TrayCommand::SaveClip => trigger_save(&cur_cfg),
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
                            TrayCommand::CompressLastDiscord => {
                                let maybe_clip = coord_last_clip.lock().unwrap().clone();
                                let n = coord_notifier.clone();
                                if let Some(path) = maybe_clip {
                                    thread::spawn(move || match compress_for_discord(&path) {
                                        Ok(out) => {
                                            let mb = fs::metadata(&out).map_or(0.0, |m| {
                                                m.len() as f64 / (1024.0 * 1024.0)
                                            });
                                            let name = out
                                                .file_name()
                                                .map(|s| s.to_string_lossy().to_string())
                                                .unwrap_or_default();
                                            n.notify(
                                                "Listo para Discord",
                                                &format!("{name} ({mb:.1} MB)"),
                                                false,
                                            );
                                        }
                                        Err(e) => {
                                            n.notify("Clipash — Discord", &e, true);
                                        }
                                    });
                                } else {
                                    n.notify(
                                        "Clipash — Discord",
                                        "Guarda un clip primero antes de comprimir.",
                                        true,
                                    );
                                }
                            }
                            TrayCommand::OpenClipsFolder => {
                                open_folder(&resolve_output_dir(&cur_cfg.output_dir));
                            }
                            TrayCommand::Quit => {
                                coord_running.store(false, Ordering::Release);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }

                drop(hotkey_handle);
            })
            .expect("spawn coordinator thread");

            if let Some(warn) = cfg_warning {
                notifier.notify("Clipash — config.toml", &warn, true);
            } else {
                notifier.notify(
                    "Clipash activo",
                    &format!(
                        "Pulsa {} para guardar los últimos {} s.",
                        cfg.hotkey, cfg.clip_duration_secs
                    ),
                    false,
                );
            }

            (fg_hook, coord_thread, pipe_thread, mux_thread)
        },
    );

    running.store(false, Ordering::Release);
    let res = match handles {
        Ok((fg_hook, coord_thread, pipe_thread, mux_thread)) => {
            drop(fg_hook);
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

fn pipeline_params_changed(old: &Config, new: &Config) -> bool {
    old.monitor != new.monitor
        || old.fps != new.fps
        || old.quality_preset != new.quality_preset
        || old.video_codec != new.video_codec
        || old.video_bitrate_mbps != new.video_bitrate_mbps
        || old.audio_bitrate_kbps != new.audio_bitrate_kbps
        || old.record_mic != new.record_mic
}

fn parse_backend_pref(arg: Option<&str>) -> BackendPreference {
    match arg {
        Some("dxgi") => BackendPreference::Dxgi,
        Some("wgc") => BackendPreference::Wgc,
        _ => BackendPreference::Auto,
    }
}

fn run_probe_priming() -> Result<()> {
    let os_build = windows_build_number();
    match sync_harness::measure_aac_priming_samples(192_000) {
        Ok(priming) => {
            let mut cache = EncoderProfileCache::load();
            let key = EncoderProfileCache::audio_key(os_build, 48_000, 2);
            cache.aac_priming_samples.insert(key.clone(), priming);
            cache.save();
            log_line(&format!(
                "probe-priming OK: os_build={os_build} key={key} measured_priming_samples={priming}"
            ));
            Ok(())
        }
        Err(e) => {
            log_line(&format!("probe-priming ERR: {e}"));
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ))
        }
    }
}

fn run_diag_record(
    secs: u64,
    out_path: PathBuf,
    codec_override: Option<&str>,
    backend_pref: BackendPreference,
    record_mic_override: bool,
    fps_override: Option<u32>,
) -> Result<()> {
    let clock = MasterClock::new()?;
    let (mut cfg, _) = load_or_create_config();
    cfg.clip_duration_secs = (secs as u32).clamp(5, 120);
    if record_mic_override {
        cfg.record_mic = true;
    }
    if let Some(fps) = fps_override {
        cfg.fps = fps;
    }
    match codec_override {
        Some("hevc") => cfg.video_codec = VideoCodecPref::Hevc,
        Some("h264") => cfg.video_codec = VideoCodecPref::H264,
        _ => {}
    }
    let cfg_store = Arc::new(Mutex::new(
        ConfigStore::new(cfg.clone()).expect("validated diag cfg"),
    ));
    let ring = Arc::new(Mutex::new(RingManager::new(cfg.clip_duration_secs)));
    let running = Arc::new(AtomicBool::new(true));
    let paused = Arc::new(AtomicBool::new(false));
    let det_frozen = Arc::new(AtomicBool::new(false));
    let det_mon = Arc::new(AtomicU32::new(0));
    let restart = Arc::new(AtomicBool::new(false));
    let notifier = TrayNotifier::noop();

    log_line(&format!(
        "diag-record start: secs={secs} out={} qpf={} os_build={} backend={backend_pref:?} mic={}",
        out_path.display(),
        clock.frequency(),
        windows_build_number(),
        cfg.record_mic
    ));

    let pipe_ring = Arc::clone(&ring);
    let pipe_running = Arc::clone(&running);
    let pipe_paused = Arc::clone(&paused);
    let pipe_det_frozen = Arc::clone(&det_frozen);
    let pipe_det_mon = Arc::clone(&det_mon);
    let pipe_restart = Arc::clone(&restart);
    let pipe_thread = thread::spawn(move || {
        capture_pipeline_loop(
            clock,
            cfg_store,
            pipe_ring,
            pipe_running,
            pipe_paused,
            pipe_det_frozen,
            pipe_det_mon,
            pipe_restart,
            notifier,
            backend_pref,
        );
    });

    thread::sleep(Duration::from_secs(secs));
    let outcome = ring.lock().unwrap().snapshot(Instant::now());
    running.store(false, Ordering::Release);
    let _ = pipe_thread.join();

    match outcome {
        Some(out) => match write_mp4_atomic(&out_path, &out.snapshot) {
            Ok(stats) => {
                log_line(&format!(
                    "diag-record OK: file={} bytes={} video_frames={} audio_tracks={} dur_s={:.3}",
                    out_path.display(),
                    stats.file_bytes,
                    stats.video_frames,
                    stats.audio_track_count,
                    out.snapshot.duration_hns() as f64 / HNS_PER_SEC as f64
                ));
                Ok(())
            }
            Err(e) => {
                log_line(&format!("diag-record MUX ERR: {e}"));
                Err(windows::core::Error::from_hresult(
                    windows::Win32::Foundation::E_FAIL,
                ))
            }
        },
        None => {
            log_line("diag-record ERR: no snapshot frames captured");
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ))
        }
    }
}

fn run_sync_test(secs: u64, out_path: PathBuf, backend_pref: BackendPreference) -> Result<()> {
    let clock = MasterClock::new()?;
    let stim_done = Arc::new(AtomicBool::new(false));
    let stim_handle = sync_harness::spawn_stimulus_window(secs + 1, clock, Arc::clone(&stim_done));
    thread::sleep(Duration::from_millis(300));

    let rec_res = run_diag_record(
        secs,
        out_path.clone(),
        Some("h264"),
        backend_pref,
        false,
        None,
    );
    stim_done.store(true, Ordering::Release);
    let _ = stim_handle.join();
    rec_res?;

    match sync_harness::analyze_sync_clip(&out_path) {
        Ok((deltas, max_abs)) => {
            log_line(&format!(
                "I12 sync-test RESULT: backend={backend_pref:?} pulses={} deltas_ms={deltas:?} max_abs_ms={max_abs:.2}",
                deltas.len()
            ));
            Ok(())
        }
        Err(e) => {
            log_line(&format!("I12 sync-test ERR: {e}"));
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_pipeline_loop(
    clock: MasterClock,
    cfg_store: Arc<Mutex<ConfigStore>>,
    ring: Arc<Mutex<RingManager>>,
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    detector_frozen: Arc<AtomicBool>,
    detected_monitor_idx: Arc<AtomicU32>,
    pipeline_restart_needed: Arc<AtomicBool>,
    notifier: TrayNotifier,
    backend_pref: BackendPreference,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _mf = match MfSession::startup() {
        Ok(m) => m,
        Err(e) => {
            log_line(&format!("MFStartup failed: {e}"));
            notifier.notify("Clipash — Error MF", &format!("MFStartup falló: {e}"), true);
            unsafe { CoUninitialize() };
            return;
        }
    };

    let os_build = windows_build_number();
    let mut cache = EncoderProfileCache::load();

    let timer = unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .ok()
    };

    while running.load(Ordering::Acquire) {
        if paused.load(Ordering::Acquire) || detector_frozen.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        pipeline_restart_needed.store(false, Ordering::Release);
        let cfg = (*cfg_store.lock().unwrap().current()).clone();

        let monitor_idx = match cfg.monitor {
            MonitorTarget::Auto => Some(detected_monitor_idx.load(Ordering::Acquire)),
            MonitorTarget::Index(i) => Some(i),
        };
        let mut active_fps = cfg.fps.max(1);
        let mut frame_period_hns = HNS_PER_SEC / i64::from(active_fps);

        let mut cap =
            match CaptureBackend::open(backend_pref, os_build, monitor_idx, active_fps, &clock) {
                Ok(c) => c,
                Err(CaptureError::HdrNotSupported(fmt)) => {
                    log_line(&format!("HDR detected at init: {fmt:?}"));
                    notifier.notify(
                        "Clipash — HDR activo",
                        &format!("HDR detectado ({fmt:?}). Desactiva HDR para grabar SDR."),
                        true,
                    );
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }
                Err(e) => {
                    log_line(&format!("CaptureBackend::open failed: {e}"));
                    notifier.notify("Clipash — Captura", &e.to_string(), true);
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };

        let converter = match GpuColorConverter::new(
            cap.device(),
            cap.context(),
            cap.width(),
            cap.height(),
            cfg.fps,
        ) {
            Ok(c) => c,
            Err(e) => {
                log_line(&format!("GpuColorConverter::new failed: {e}"));
                notifier.notify("Clipash — Color", &e.to_string(), true);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        // Lazy encoder probe cached per (os_build, adapter_luid) (B3).
        let ai = cap.adapter_info().clone();
        let v_key = EncoderProfileCache::video_key(os_build, ai.luid_high, ai.luid_low);
        let hevc_supported = *cache
            .video_hevc_support
            .entry(v_key)
            .or_insert_with(|| MfVideoEncoder::probe_hardware_codec(VideoCodec::Hevc));

        let resolved = cfg.resolve_video_codec(cap.height(), hevc_supported);
        let codec = match resolved {
            ResolvedVideoCodec::H264 => VideoCodec::H264,
            ResolvedVideoCodec::Hevc => VideoCodec::Hevc,
        };
        let bitrate_bps = cfg
            .effective_video_bitrate_mbps(cap.width(), cap.height())
            .saturating_mul(1_000_000);
        log_line(&format!(
            "capture session: backend={} mon={monitor_idx:?} adapter='{}' res={}x{} hevc_supported={} codec={codec:?} bitrate={}bps",
            cap.name(), ai.description, cap.width(), cap.height(), hevc_supported, bitrate_bps
        ));

        let mut v_enc = match MfVideoEncoder::new(
            cap.device(),
            codec,
            cap.width(),
            cap.height(),
            active_fps,
            bitrate_bps,
        ) {
            Ok(e) => e,
            Err(first_err) if active_fps > 120 => {
                // Graceful fallback for older GPUs whose H.264/HEVC level rejects 144/240 FPS.
                let alt_codec = if codec == VideoCodec::H264 && hevc_supported {
                    Some(VideoCodec::Hevc)
                } else {
                    None
                };
                if let Some(alt) = alt_codec {
                    if let Ok(e) = MfVideoEncoder::new(
                        cap.device(),
                        alt,
                        cap.width(),
                        cap.height(),
                        active_fps,
                        bitrate_bps,
                    ) {
                        log_line(&format!(
                            "MfVideoEncoder::new fallback {codec:?}->{alt:?} @ {active_fps}fps OK (orig err: {first_err})"
                        ));
                        e
                    } else {
                        active_fps = 120;
                        frame_period_hns = HNS_PER_SEC / i64::from(active_fps);
                        match MfVideoEncoder::new(
                            cap.device(),
                            codec,
                            cap.width(),
                            cap.height(),
                            active_fps,
                            bitrate_bps,
                        ) {
                            Ok(e) => {
                                log_line(&format!(
                                    "MfVideoEncoder::new fallback to 120 FPS OK (orig err: {first_err})"
                                ));
                                notifier.notify(
                                    "ClipAsh — FPS ajustados",
                                    "Tu GPU no soporta el encoder a estos FPS; se ajustó a 120 FPS sin perder calidad.",
                                    false,
                                );
                                e
                            }
                            Err(e) => {
                                log_line(&format!("MfVideoEncoder::new failed: {e}"));
                                notifier.notify(
                                    "Clipash — Encoder",
                                    &format!("Falló encoder: {e}"),
                                    true,
                                );
                                thread::sleep(Duration::from_secs(2));
                                continue;
                            }
                        }
                    }
                } else {
                    active_fps = 120;
                    frame_period_hns = HNS_PER_SEC / i64::from(active_fps);
                    match MfVideoEncoder::new(
                        cap.device(),
                        codec,
                        cap.width(),
                        cap.height(),
                        active_fps,
                        bitrate_bps,
                    ) {
                        Ok(e) => {
                            log_line(&format!(
                                "MfVideoEncoder::new fallback to 120 FPS OK (orig err: {first_err})"
                            ));
                            notifier.notify(
                                "ClipAsh — FPS ajustados",
                                "Tu GPU no soporta el encoder a estos FPS; se ajustó a 120 FPS sin perder calidad.",
                                false,
                            );
                            e
                        }
                        Err(e) => {
                            log_line(&format!("MfVideoEncoder::new failed: {e}"));
                            notifier.notify(
                                "Clipash — Encoder",
                                &format!("Falló encoder: {e}"),
                                true,
                            );
                            thread::sleep(Duration::from_secs(2));
                            continue;
                        }
                    }
                }
            }
            Err(e) => {
                log_line(&format!("MfVideoEncoder::new failed: {e}"));
                notifier.notify("Clipash — Encoder", &format!("Falló encoder: {e}"), true);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        {
            let vc = v_enc.track_config();
            log_line(&format!(
                "MfVideoEncoder::new OK (fps={active_fps} initial headers: vps={} sps={} pps={})",
                vc.vps_list.len(),
                vc.sps_list.len(),
                vc.pps_list.len()
            ));
        }

        // Audio setup (Game loopback + optional Mic) with cached AAC priming (B3).
        let a_key = EncoderProfileCache::audio_key(os_build, 48_000, 2);
        let cached_priming = cache.aac_priming_samples.get(&a_key).copied();
        let eff_audio_bps = cfg.effective_audio_bitrate_kbps() * 1_000;
        let mut game_audio = match WasapiCapture::open(true) {
            Ok(a) => {
                log_line("WASAPI loopback opened OK");
                Some(a)
            }
            Err(e) => {
                log_line(&format!("WASAPI loopback failed: {e}"));
                None
            }
        };
        let mut game_enc = match MfAacEncoder::new(48_000, 2, eff_audio_bps, cached_priming) {
            Ok(e) => {
                log_line(&format!(
                    "MF AAC game encoder OK (bitrate={eff_audio_bps}bps priming={})",
                    e.priming_samples()
                ));
                Some(e)
            }
            Err(e) => {
                log_line(&format!("MF AAC game encoder failed: {e}"));
                None
            }
        };
        let mut mic_audio = if cfg.record_mic {
            match WasapiCapture::open(false) {
                Ok(a) => {
                    log_line("WASAPI mic opened OK");
                    Some(a)
                }
                Err(e) => {
                    log_line(&format!("WASAPI mic unavailable: {e}"));
                    None
                }
            }
        } else {
            None
        };
        let mut mic_enc = if mic_audio.is_some() {
            MfAacEncoder::new(48_000, 2, eff_audio_bps, cached_priming).ok()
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
        let session_start_hns = clock.now_hns().unwrap_or(HnsTimestamp(0));
        let mut last_frame_ts: Option<HnsTimestamp> = None;
        let mut next_tick_hns = session_start_hns.as_hns();
        let mut logged_v1_audio = false;
        let mut total_audio_pkts: u64 = 0;
        let mut total_mic_pkts: u64 = 0;
        let mut perf_window_start = Instant::now();
        let mut perf_window_frames: u32 = 0;
        let mut slow_windows: u32 = 0;
        let mut warned_slow_gpu = false;

        while running.load(Ordering::Acquire)
            && !paused.load(Ordering::Acquire)
            && !detector_frozen.load(Ordering::Acquire)
            && !pipeline_restart_needed.load(Ordering::Acquire)
        {
            let acquired = cap.acquire_frame(&clock, 0);
            let now_ts = clock.now_hns().unwrap_or(HnsTimestamp(next_tick_hns));
            let raw_ts = match acquired {
                Ok(Some(f)) => {
                    if f.qpc_hns < session_start_hns {
                        now_ts
                    } else {
                        f.qpc_hns
                    }
                }
                Ok(None) => now_ts,
                Err(CaptureError::HdrNotSupported(fmt)) => {
                    log_line(&format!("HDR detected mid-capture: {fmt:?}"));
                    notifier.notify(
                        "Clipash — HDR activo",
                        &format!("HDR detectado ({fmt:?}). Desactiva HDR para grabar SDR."),
                        true,
                    );
                    break;
                }
                Err(CaptureError::AccessLost | CaptureError::DeviceRemoved(_)) => {
                    log_line("Capture access lost / device removed; rebuilding pipeline");
                    break;
                }
                Err(e) => {
                    log_line(&format!("Capture acquire_frame error: {e}"));
                    break;
                }
            };
            let min_step = (frame_period_hns / 2).max(1);
            let frame_ts = match last_frame_ts {
                Some(prev) if raw_ts.as_hns() < prev.as_hns().saturating_add(min_step) => {
                    HnsTimestamp(now_ts.as_hns().max(prev.as_hns().saturating_add(min_step)))
                }
                _ => raw_ts,
            };
            last_frame_ts = Some(frame_ts);

            if let Some(bgra_tex) = cap.last_texture() {
                match converter.convert(&bgra_tex) {
                    Ok(nv12_tex) => match v_enc.encode_frame(&nv12_tex, frame_ts) {
                        Ok(v_pkts) => {
                            if !ring_armed && v_enc.has_codec_headers() {
                                let vc = v_enc.track_config();
                                log_line(&format!(
                                    "video encoder armed: headers ready (vps={} sps={} pps={})",
                                    vc.vps_list.len(),
                                    vc.sps_list.len(),
                                    vc.pps_list.len()
                                ));
                                let mut audio_cfgs = Vec::new();
                                if let Some(ge) = game_enc.as_ref() {
                                    audio_cfgs.push(ge.track_config("Game"));
                                }
                                if let Some(me) = mic_enc.as_ref() {
                                    audio_cfgs.push(me.track_config("Mic"));
                                }
                                ring.lock().unwrap().start_or_resize(
                                    vc,
                                    audio_cfgs,
                                    Instant::now(),
                                );
                                ring_armed = true;
                            }
                            if ring_armed {
                                let mut guard = ring.lock().unwrap();
                                for pkt in v_pkts {
                                    perf_window_frames = perf_window_frames.saturating_add(1);
                                    guard.push_video(pkt);
                                }
                                if active_fps >= 120
                                    && perf_window_start.elapsed() >= Duration::from_secs(5)
                                {
                                    let secs = perf_window_start.elapsed().as_secs_f64();
                                    let actual_fps = f64::from(perf_window_frames) / secs.max(0.1);
                                    perf_window_start = Instant::now();
                                    perf_window_frames = 0;
                                    if actual_fps < f64::from(active_fps) * 0.65 {
                                        slow_windows += 1;
                                        if slow_windows >= 2 && !warned_slow_gpu {
                                            warned_slow_gpu = true;
                                            let codec_name = match codec {
                                                VideoCodec::H264 => "H.264",
                                                VideoCodec::Hevc => "HEVC",
                                            };
                                            log_line(&format!(
                                                "encoder throughput warning: actual_fps={actual_fps:.1} target={active_fps} codec={codec_name}"
                                            ));
                                            notifier.notify(
                                                "ClipAsh — GPU al límite",
                                                &format!(
                                                    "Tu GPU rinde ~{actual_fps:.0} FPS en {codec_name} {active_fps} FPS (velocidad real protegida). Usa Códec 'Auto' o 60 FPS para fluidez máxima."
                                                ),
                                                false,
                                            );
                                        }
                                    } else {
                                        slow_windows = 0;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            log_line(&format!("encode_frame error: {e}"));
                            break;
                        }
                    },
                    Err(e) => {
                        log_line(&format!("color convert error: {e}"));
                        break;
                    }
                }
            }

            if ring_armed {
                if let (Some(ac), Some(enc)) = (game_audio.as_mut(), game_enc.as_mut()) {
                    if let Ok(blocks) = ac.drain_packets(&clock) {
                        let mut guard = ring.lock().unwrap();
                        for (pcm, ts) in blocks {
                            if !logged_v1_audio && pcm.iter().any(|&s| s.abs() > 0.01) {
                                let now_check = clock.now_hns().unwrap_or(ts);
                                let delta_ms = now_check.delta_hns(ts) as f64 / 10_000.0;
                                log_line(&format!(
                                    "V1 WASAPI live audio check: qpc_minus_wasapi_ms={delta_ms:.2}"
                                ));
                                logged_v1_audio = true;
                            }
                            if let Ok(pkts) = enc.encode_f32(&pcm, ts) {
                                for p in pkts {
                                    total_audio_pkts += 1;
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
                                    total_mic_pkts += 1;
                                    guard.push_audio(mic_idx, p);
                                }
                            }
                        }
                    }
                }
            }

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

        if let Some((border_off, min_int, frames, v1_ms)) = cap.wgc_metrics() {
            log_line(&format!(
                "WGC metrics: border_disabled={border_off} min_update_interval_hns={min_int} valid_frames={frames} v1_first_delta_ms={v1_ms:?}"
            ));
        }
        log_line(&format!(
            "capture session ended: backend={} game_audio_pkts={total_audio_pkts} mic_pkts={total_mic_pkts}",
            cap.name()
        ));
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

fn muxer_worker(
    rx: Receiver<SaveRequest>,
    last_saved_clip: Arc<Mutex<Option<PathBuf>>>,
    notifier: TrayNotifier,
) {
    while let Ok(req) = rx.recv() {
        if let Some(quota_gb) = req.max_disk_quota_gb {
            enforce_disk_quota(
                &req.output_dir,
                quota_gb,
                req.outcome.snapshot.total_payload_bytes(),
            );
        }

        let slug = sanitize_ntfs_name(&req.game_name);
        let game_dir = if slug.eq_ignore_ascii_case("Clip") {
            req.output_dir.clone()
        } else {
            req.output_dir.join(&slug)
        };
        let (dest, filename) = next_sequential_clip_path(&game_dir);

        match write_mp4_atomic(&dest, &req.outcome.snapshot) {
            Ok(stats) => {
                *last_saved_clip.lock().unwrap() = Some(dest);
                let extra = match req.outcome.source {
                    SnapshotSource::Active => "",
                    SnapshotSource::ActiveReducedDuration => " (duración reducida)",
                    SnapshotSource::PreviousResolution => " (resolución anterior)",
                };
                let secs = req.outcome.snapshot.duration_hns() as f64 / HNS_PER_SEC as f64;
                let mb = stats.file_bytes as f64 / (1024.0 * 1024.0);
                notifier.notify(
                    "Clip guardado",
                    &format!("{filename} — {secs:.1} s · {mb:.1} MB{extra}"),
                    false,
                );
            }
            Err(err) => {
                log_line(&format!("muxer error: {err}"));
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

fn config_file_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("Clipash").join("config.toml")
    } else {
        PathBuf::from("config.toml")
    }
}

fn log_line(msg: &str) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let line = format!("[{ts:.3}] {msg}\n");
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let log_dir = PathBuf::from(local).join("Clipash").join("logs");
        let _ = fs::create_dir_all(&log_dir);
        let log_file = log_dir.join("clipash.log");
        if fs::metadata(&log_file).is_ok_and(|m| m.len() >= MAX_LOG_FILE_BYTES) {
            let old_file = log_dir.join("clipash.old.log");
            let _ = fs::remove_file(&old_file);
            let _ = fs::rename(&log_file, &old_file);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_file) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn load_or_create_config() -> (Config, Option<String>) {
    let path = config_file_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        match Config::from_toml_str(&raw) {
            Ok(cfg) => return (cfg, None),
            Err(err) => {
                let msg = format!("Error en config.toml ({err}); usando valores por defecto.");
                log_line(&msg);
                return (Config::default(), Some(msg));
            }
        }
    }
    let cfg = Config::default();
    let _ = cfg.save_atomic(&path);
    (cfg, None)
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
