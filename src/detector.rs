//! Event-driven game detector with **dynamic per-PID PDH GPU heuristic** (I6), blacklist (M2),
//! anti-cheat-safe process fallback (Ricochet / Vanguard / EAC), multi-depth launcher child
//! resolution (I8), `FileDescription` UTF-16 decoding (A5/A6), multi-monitor mapping, and
//! rock-solid occlusion freeze (A1).

use crate::capture::dxgi::monitor_index_from_hmonitor;
use crate::config::{
    decode_utf16_description, sanitize_ntfs_name, Config, ALWAYS_NON_GAME_PROCESSES,
};
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhExpandWildCardPathW,
    PdhGetFormattedCounterValue, PdhOpenQueryW, PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER,
    PDH_HQUERY,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, EVENT_SYSTEM_FOREGROUND,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

const FULLSCREEN_COVERAGE_THRESHOLD: f64 = 0.95;
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const KNOWN_LAUNCHERS: &[&str] = &[
    "steam.exe",
    "epicgameslauncher.exe",
    "riotclientservices.exe",
    "battle.net.exe",
    "ea desktop.exe",
    "upc.exe",
    "playnite.fullscreenapp.exe",
];

const HELPER_SUBSTRINGS: &[&str] = &[
    "crash",
    "easyanticheat",
    "eac_",
    "battleye",
    "beservice",
    "webhelper",
    "cefprocess",
    "helper.exe",
    "unins",
];

static FOREGROUND_CHANGED: AtomicBool = AtomicBool::new(true);

/// High-level detector state controlling capture lifecycle, target monitor, and ring freezing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectorState {
    Idle,
    Recording {
        hwnd: isize,
        pid: u32,
        monitor_raw: isize,
        monitor_index: u32,
        game_name: String,
    },
    Frozen {
        hwnd: isize,
        pid: u32,
        monitor_raw: isize,
        monitor_index: u32,
        game_name: String,
    },
}

/// Pure decision outcome when evaluating an already-tracked game window against foreground focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackedGameAction {
    KeepRecording,
    Freeze,
    GameExited,
}

/// Pure decision rule for Spec v3.1 (A1) multi-monitor occlusion & minimize freeze.
pub fn decide_tracked_game_action(
    game_exists: bool,
    game_iconic: bool,
    freeze_on_occlusion: bool,
    fg_same_monitor: bool,
    fg_same_pid: bool,
) -> TrackedGameAction {
    if !game_exists {
        return TrackedGameAction::GameExited;
    }
    if game_iconic {
        return TrackedGameAction::Freeze;
    }
    if freeze_on_occlusion && fg_same_monitor && !fg_same_pid {
        return TrackedGameAction::Freeze;
    }
    TrackedGameAction::KeepRecording
}

/// RAII wrapper for `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` (I9).
pub struct ForegroundHook {
    hook: HWINEVENTHOOK,
}

impl ForegroundHook {
    /// Installs the out-of-context foreground window hook on a thread with a message pump.
    pub fn install() -> Option<Self> {
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if hook.is_invalid() {
            None
        } else {
            Some(Self { hook })
        }
    }
}

impl Drop for ForegroundHook {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.hook);
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    FOREGROUND_CHANGED.store(true, Ordering::Release);
}

/// Dynamic per-PID multi-adapter PDH GPU utilization monitor (`engtype_3D` + `engtype_Compute`).
///
/// Re-expands wildcards specifically for the target `pid` so games launched *after* ClipAsh
/// (such as Call of Duty / Warzone) are detected immediately, while idle desktop apps never
/// falsely inherit another background game's GPU usage.
pub struct GpuUsageMonitor {
    pdh_available: bool,
    tracked_pid: Option<u32>,
    query: Option<PDH_HQUERY>,
    counters: Vec<PDH_HCOUNTER>,
    last_refresh: Instant,
}

impl GpuUsageMonitor {
    /// Probes whether Windows PDH GPU Engine counters are functional on this machine.
    pub fn new() -> Option<Self> {
        let probe = expand_wildcard(r"\GPU Engine(*engtype_3D)\Utilization Percentage");
        if probe.is_empty() {
            return None;
        }
        Some(Self {
            pdh_available: true,
            tracked_pid: None,
            query: None,
            counters: Vec::new(),
            last_refresh: Instant::now() - Duration::from_secs(60),
        })
    }

    fn close_query(&mut self) {
        if let Some(q) = self.query.take() {
            unsafe {
                let _ = PdhCloseQuery(q);
            }
        }
        self.counters.clear();
        self.tracked_pid = None;
    }

    fn bind_pid(&mut self, pid: u32) -> bool {
        self.close_query();
        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(None, 0, &mut query) } != 0 {
            self.pdh_available = false;
            return false;
        }

        let mut counters = Vec::new();
        for eng in ["engtype_3D", "engtype_Compute"] {
            let pattern = format!(r"\GPU Engine(pid_{pid}_*{eng})\Utilization Percentage");
            for path in expand_wildcard(&pattern) {
                let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
                let mut counter = PDH_HCOUNTER::default();
                if unsafe { PdhAddEnglishCounterW(query, PCWSTR(wide.as_ptr()), 0, &mut counter) }
                    == 0
                {
                    counters.push(counter);
                }
            }
        }

        if counters.is_empty() {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            self.tracked_pid = Some(pid);
            self.last_refresh = Instant::now();
            return false;
        }

        // PDH utilization percentage requires two samples separated briefly to compute a delta.
        let _ = unsafe { PdhCollectQueryData(query) };
        thread::sleep(Duration::from_millis(120));
        self.query = Some(query);
        self.counters = counters;
        self.tracked_pid = Some(pid);
        self.last_refresh = Instant::now();
        true
    }

    /// Samples `engtype_3D + engtype_Compute` GPU utilization (%) strictly for `pid` across all
    /// GPU adapters. Returns `None` only if PDH itself is unavailable on the OS.
    pub fn sample_pid_pct(&mut self, pid: u32) -> Option<f32> {
        if !self.pdh_available {
            return None;
        }
        // Re-bind if switching to a new candidate PID or if a previously 0-counter process may
        // have just initialized its D3D11/DX12 swapchain.
        let need_rebind = self.tracked_pid != Some(pid)
            || (self.counters.is_empty() && self.last_refresh.elapsed() >= Duration::from_secs(2));
        if need_rebind && !self.bind_pid(pid) {
            return Some(0.0);
        }

        let query = self.query?;
        if unsafe { PdhCollectQueryData(query) } != 0 {
            return None;
        }
        let mut total = 0.0_f64;
        for &counter in &self.counters {
            let mut val = PDH_FMT_COUNTERVALUE::default();
            let res =
                unsafe { PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut val) };
            if res == 0 {
                let v = unsafe { val.Anonymous.doubleValue };
                if v.is_finite() && v > 0.0 {
                    total += v;
                }
            }
        }
        Some(total.min(100.0) as f32)
    }
}

impl Drop for GpuUsageMonitor {
    fn drop(&mut self) {
        self.close_query();
    }
}

fn expand_wildcard(pattern: &str) -> Vec<String> {
    let wide_pat: Vec<u16> = pattern.encode_utf16().chain(Some(0)).collect();
    let mut buf_len: u32 = 0;
    unsafe {
        let _ = PdhExpandWildCardPathW(None, PCWSTR(wide_pat.as_ptr()), None, &mut buf_len, 0);
    }
    if buf_len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0_u16; buf_len as usize];
    let status = unsafe {
        PdhExpandWildCardPathW(
            None,
            PCWSTR(wide_pat.as_ptr()),
            Some(PWSTR(buf.as_mut_ptr())),
            &mut buf_len,
            0,
        )
    };
    if status != 0 {
        return Vec::new();
    }
    buf.split(|&u| u == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Evaluates game presence and occlusion freeze state without polling aggressively (I9, A1).
pub struct GameDetector {
    state: DetectorState,
    last_sweep: Instant,
    gpu_mon: Option<GpuUsageMonitor>,
}

impl GameDetector {
    pub fn new() -> Self {
        Self {
            state: DetectorState::Idle,
            last_sweep: Instant::now() - SWEEP_INTERVAL,
            gpu_mon: GpuUsageMonitor::new(),
        }
    }

    #[allow(dead_code)]
    pub fn state(&self) -> &DetectorState {
        &self.state
    }

    /// Forces immediate re-evaluation on the next `poll()` (e.g. after `config.toml` hot-reload).
    pub fn mark_dirty(&mut self) {
        FOREGROUND_CHANGED.store(true, Ordering::Release);
    }

    /// Re-evaluates on foreground change event or 5 s fallback timer.
    ///
    /// Returns `Some(new_state)` whenever the detector state changes.
    pub fn poll(&mut self, cfg: &Config) -> Option<DetectorState> {
        let event_fired = FOREGROUND_CHANGED.swap(false, Ordering::AcqRel);
        let due_sweep = self.last_sweep.elapsed() >= SWEEP_INTERVAL;
        if !event_fired && !due_sweep {
            return None;
        }
        self.last_sweep = Instant::now();

        let next = self.evaluate(cfg);
        if next != self.state {
            self.state = next.clone();
            Some(next)
        } else {
            None
        }
    }

    fn evaluate(&mut self, cfg: &Config) -> DetectorState {
        let fg = unsafe { GetForegroundWindow() };
        let (fg_mon, fg_pid) = foreground_info(fg);

        // 1. If the foreground window itself is a qualifying fullscreen/borderless game, record it!
        if !fg.0.is_null() {
            if let Some(cand) = inspect_candidate(fg, cfg) {
                if self.gpu_confirms_game(cfg, cand.pid, &cand.exe_name) {
                    return DetectorState::Recording {
                        hwnd: cand.hwnd,
                        pid: cand.pid,
                        monitor_raw: cand.monitor_raw,
                        monitor_index: cand.monitor_index,
                        game_name: cand.game_name,
                    };
                }
            }
        }

        // 2. Evaluate already-tracked game (in EITHER `Recording` OR `Frozen` state!) so a 5 s
        //    sweep while Alt+Tabbed never unfreezes an occluded borderless game.
        let tracked = match &self.state {
            DetectorState::Recording {
                hwnd,
                pid,
                monitor_raw,
                monitor_index,
                game_name,
            }
            | DetectorState::Frozen {
                hwnd,
                pid,
                monitor_raw,
                monitor_index,
                game_name,
            } => Some((*hwnd, *pid, *monitor_raw, *monitor_index, game_name.clone())),
            DetectorState::Idle => None,
        };

        if let Some((hwnd, pid, monitor_raw, monitor_index, game_name)) = tracked {
            let game_hwnd = HWND(hwnd as *mut c_void);
            let game_exists = unsafe { IsWindow(Some(game_hwnd)) }.as_bool();
            let game_iconic = game_exists && unsafe { IsIconic(game_hwnd) }.as_bool();
            let fg_same_mon = fg_mon != 0 && fg_mon == monitor_raw;
            let fg_same_pid = fg_pid != 0 && fg_pid == pid;

            match decide_tracked_game_action(
                game_exists,
                game_iconic,
                cfg.freeze_on_occlusion,
                fg_same_mon,
                fg_same_pid,
            ) {
                TrackedGameAction::KeepRecording => {
                    if is_hwnd_still_fullscreen(game_hwnd) {
                        let cur_mon =
                            unsafe { MonitorFromWindow(game_hwnd, MONITOR_DEFAULTTONEAREST) }.0
                                as isize;
                        let cur_idx = monitor_index_from_hmonitor(cur_mon).unwrap_or(monitor_index);
                        return DetectorState::Recording {
                            hwnd,
                            pid,
                            monitor_raw: cur_mon,
                            monitor_index: cur_idx,
                            game_name,
                        };
                    }
                }
                TrackedGameAction::Freeze => {
                    return DetectorState::Frozen {
                        hwnd,
                        pid,
                        monitor_raw,
                        monitor_index,
                        game_name,
                    };
                }
                TrackedGameAction::GameExited => {}
            }
        }

        // 3. Fallback sweep across visible fullscreen/borderless windows (e.g. game running on
        //    Monitor 1 while user currently has Discord focused on Monitor 2).
        if let Some(cand) = find_fullscreen_candidate(cfg, fg_mon, fg_pid) {
            if self.gpu_confirms_game(cfg, cand.pid, &cand.exe_name) {
                return DetectorState::Recording {
                    hwnd: cand.hwnd,
                    pid: cand.pid,
                    monitor_raw: cand.monitor_raw,
                    monitor_index: cand.monitor_index,
                    game_name: cand.game_name,
                };
            }
        }

        DetectorState::Idle
    }

    fn gpu_confirms_game(&mut self, cfg: &Config, pid: u32, exe_name: &str) -> bool {
        if cfg
            .include_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case(exe_name))
        {
            return true;
        }
        match self.gpu_mon.as_mut().and_then(|m| m.sample_pid_pct(pid)) {
            Some(pct) => pct >= cfg.gpu_3d_threshold,
            // Per Spec v3.1 (I6): if PDH itself fails, fall back to fullscreen >= 95% && !blacklisted.
            None => true,
        }
    }
}

fn foreground_info(fg: HWND) -> (isize, u32) {
    if fg.0.is_null() || !unsafe { IsWindowVisible(fg) }.as_bool() {
        return (0, 0);
    }
    let mon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) }.0 as isize;
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(fg, Some(&mut pid));
    }
    (mon, pid)
}

fn is_hwnd_still_fullscreen(hwnd: HWND) -> bool {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return false;
    }
    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return false;
    }
    let hmon: HMONITOR = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return false;
    }
    is_fullscreen_coverage(win_rect, mi.rcMonitor)
}

struct WindowCandidate {
    hwnd: isize,
    pid: u32,
    monitor_raw: isize,
    monitor_index: u32,
    exe_name: String,
    game_name: String,
}

fn inspect_candidate(hwnd: HWND, cfg: &Config) -> Option<WindowCandidate> {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return None;
    }

    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return None;
    }
    let hmon: HMONITOR = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return None;
    }
    if !is_fullscreen_coverage(win_rect, mi.rcMonitor) {
        return None;
    }

    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return None;
    }

    // Try full path first; if an anti-cheat (Vanguard/Ricochet/EAC) blocks `OpenProcess`, fall
    // back cleanly to `Toolhelp32` process name + window title so the game is NEVER skipped!
    let exe_path = query_process_path(pid);
    let exe_name = exe_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .map(|s| s.to_string_lossy().to_string())
        .or_else(|| exe_name_from_toolhelp(pid))
        .unwrap_or_default();
    if exe_name.is_empty() {
        return None;
    }

    let explicitly_included = cfg
        .include_processes
        .iter()
        .any(|p| p.eq_ignore_ascii_case(&exe_name));
    if !explicitly_included
        && (is_blacklisted(&exe_name, &cfg.exclude_processes)
            || ALWAYS_NON_GAME_PROCESSES
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&exe_name)))
    {
        return None;
    }

    // Resolve launcher -> child/descendant game process name if needed (I8).
    let resolved_path = if KNOWN_LAUNCHERS
        .iter()
        .any(|l| l.eq_ignore_ascii_case(&exe_name))
    {
        find_game_descendant_path(pid, &cfg.exclude_processes).or(exe_path)
    } else {
        exe_path
    };

    let raw_name = resolved_path
        .as_deref()
        .and_then(read_file_description)
        .or_else(|| read_window_title(hwnd))
        .or_else(|| {
            resolved_path
                .as_deref()
                .and_then(|p| Path::new(p).file_stem())
                .map(|s| s.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| {
            Path::new(&exe_name)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "Game".to_string())
        });

    let monitor_raw = hmon.0 as isize;
    let monitor_index = monitor_index_from_hmonitor(monitor_raw).unwrap_or(0);

    Some(WindowCandidate {
        hwnd: hwnd.0 as isize,
        pid,
        monitor_raw,
        monitor_index,
        exe_name,
        game_name: sanitize_ntfs_name(&raw_name),
    })
}

fn find_fullscreen_candidate(cfg: &Config, fg_mon: isize, fg_pid: u32) -> Option<WindowCandidate> {
    struct Ctx<'a> {
        cfg: &'a Config,
        fg_mon: isize,
        fg_pid: u32,
        found: Option<WindowCandidate>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
        if let Some(cand) = inspect_candidate(hwnd, ctx.cfg) {
            let occluded = ctx.cfg.freeze_on_occlusion
                && ctx.fg_mon != 0
                && ctx.fg_mon == cand.monitor_raw
                && ctx.fg_pid != cand.pid;
            if !occluded {
                ctx.found = Some(cand);
                return false.into();
            }
        }
        true.into()
    }
    let mut ctx = Ctx {
        cfg,
        fg_mon,
        fg_pid,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.found
}

/// Checks if `win` covers at least 95% of `monitor` area.
pub fn is_fullscreen_coverage(win: RECT, monitor: RECT) -> bool {
    let mon_w = (monitor.right - monitor.left).max(0) as f64;
    let mon_h = (monitor.bottom - monitor.top).max(0) as f64;
    let mon_area = mon_w * mon_h;
    if mon_area <= 0.0 {
        return false;
    }
    let ix0 = win.left.max(monitor.left);
    let iy0 = win.top.max(monitor.top);
    let ix1 = win.right.min(monitor.right);
    let iy1 = win.bottom.min(monitor.bottom);
    let inter_w = (ix1 - ix0).max(0) as f64;
    let inter_h = (iy1 - iy0).max(0) as f64;
    (inter_w * inter_h) / mon_area >= FULLSCREEN_COVERAGE_THRESHOLD
}

/// Matches an executable name case-insensitively against blacklist entries (supports trailing `*`).
pub fn is_blacklisted(exe_name: &str, patterns: &[String]) -> bool {
    let exe_lower = exe_name.to_ascii_lowercase();
    patterns.iter().any(|pat| {
        let pat_lower = pat.to_ascii_lowercase();
        if let Some(prefix) = pat_lower.strip_suffix('*') {
            exe_lower.starts_with(prefix)
        } else {
            exe_lower == pat_lower
        }
    })
}

/// Returns `true` for crash handlers, anti-cheat bootstrappers, and browser helper processes.
pub fn is_helper_exe(exe_name: &str) -> bool {
    let lower = exe_name.to_ascii_lowercase();
    HELPER_SUBSTRINGS.iter().any(|sub| lower.contains(sub))
}

fn query_process_path(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut buf = vec![0_u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok && len > 0 {
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    } else {
        None
    }
}

fn exe_name_from_toolhelp(target_pid: u32) -> Option<String> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()? };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = None;
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            if entry.th32ProcessID == target_pid {
                found = Some(decode_utf16_description(&entry.szExeFile));
                break;
            }
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    found.filter(|s| !s.trim().is_empty())
}

fn read_window_title(hwnd: HWND) -> Option<String> {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0_u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return None;
    }
    let title = String::from_utf16_lossy(&buf[..copied as usize]);
    let trimmed = title.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Traverses up to 3 process-tree levels under `launcher_pid` to locate the real game executable.
fn find_game_descendant_path(launcher_pid: u32, blacklist: &[String]) -> Option<String> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()? };
    let mut entries = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            entries.push((entry.th32ProcessID, entry.th32ParentProcessID));
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }

    let mut frontier = vec![launcher_pid];
    let mut fallback_path = None;

    for _depth in 0..3 {
        let mut next_frontier = Vec::new();
        for &(pid, ppid) in &entries {
            if pid == 0 || pid == launcher_pid || !frontier.contains(&ppid) {
                continue;
            }
            next_frontier.push(pid);
            let Some(path) = query_process_path(pid) else {
                continue;
            };
            let exe_name = Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if is_blacklisted(&exe_name, blacklist) {
                continue;
            }
            if !is_helper_exe(&exe_name)
                && !KNOWN_LAUNCHERS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(&exe_name))
            {
                return Some(path);
            }
            if fallback_path.is_none() {
                fallback_path = Some(path);
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }

    fallback_path
}

fn read_file_description(path: &str) -> Option<String> {
    let wide_path: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut handle: u32 = 0;
    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0_u8; size as usize];
    if unsafe { GetFileVersionInfoW(wide_path.as_ptr(), 0, size, buf.as_mut_ptr() as *mut c_void) }
        == 0
    {
        return None;
    }

    let mut candidates = Vec::with_capacity(4);
    let trans_key: Vec<u16> = r"\VarFileInfo\Translation"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len: u32 = 0;
    if unsafe {
        VerQueryValueW(
            buf.as_ptr() as *const c_void,
            trans_key.as_ptr(),
            &mut ptr,
            &mut len,
        )
    } != 0
        && len >= 4
        && !ptr.is_null()
    {
        let pair_count = (len as usize) / 4;
        let words = unsafe { std::slice::from_raw_parts(ptr as *const u16, pair_count * 2) };
        for &[w0, w1] in words.as_chunks::<2>().0 {
            candidates.push((w0, w1));
        }
    }
    candidates.push((0x0409, 0x04B0));
    candidates.push((0x0409, 0x04E4));
    candidates.push((0x0000, 0x04B0));

    for (lang, codepage) in candidates {
        let desc_key: Vec<u16> =
            format!(r"\StringFileInfo\{lang:04X}{codepage:04X}\FileDescription")
                .encode_utf16()
                .chain(Some(0))
                .collect();
        let mut desc_ptr: *mut c_void = std::ptr::null_mut();
        let mut desc_len: u32 = 0;
        if unsafe {
            VerQueryValueW(
                buf.as_ptr() as *const c_void,
                desc_key.as_ptr(),
                &mut desc_ptr,
                &mut desc_len,
            )
        } != 0
            && !desc_ptr.is_null()
            && desc_len > 0
        {
            let units =
                unsafe { std::slice::from_raw_parts(desc_ptr as *const u16, desc_len as usize) };
            let decoded = decode_utf16_description(units);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        }
    }

    None
}

#[link(name = "version")]
extern "system" {
    fn GetFileVersionInfoSizeW(lptstr_filename: *const u16, lpdw_handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        lptstr_filename: *const u16,
        dw_handle: u32,
        dw_len: u32,
        lp_data: *mut c_void,
    ) -> i32;
    fn VerQueryValueW(
        p_block: *const c_void,
        lp_sub_block: *const u16,
        lplp_buffer: *mut *mut c_void,
        pu_len: *mut u32,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blacklist_matches_exact_and_wildcard() {
        let bl = vec!["chrome.exe".to_string(), "PotPlayer*".to_string()];
        assert!(is_blacklisted("CHROME.EXE", &bl));
        assert!(is_blacklisted("PotPlayerMini64.exe", &bl));
        assert!(!is_blacklisted("Valorant-Win64-Shipping.exe", &bl));
    }

    #[test]
    fn helper_filter_rejects_anticheat_and_crashhandlers() {
        assert!(is_helper_exe("UnityCrashHandler64.exe"));
        assert!(is_helper_exe("EasyAntiCheat_EOS.exe"));
        assert!(is_helper_exe("BEService_x64.exe"));
        assert!(!is_helper_exe("cs2.exe"));
        assert!(!is_helper_exe("cod.exe"));
    }

    #[test]
    fn fullscreen_coverage_threshold_is_95_percent() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(is_fullscreen_coverage(mon, mon));
        let bordered = RECT {
            left: 10,
            top: 10,
            right: 1910,
            bottom: 1070,
        };
        assert!(is_fullscreen_coverage(bordered, mon));
        let small = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        assert!(!is_fullscreen_coverage(small, mon));
    }

    #[test]
    fn occlusion_decision_rules_cover_single_and_dual_monitor() {
        assert_eq!(
            decide_tracked_game_action(true, false, true, true, false),
            TrackedGameAction::Freeze
        );
        assert_eq!(
            decide_tracked_game_action(true, false, true, false, false),
            TrackedGameAction::KeepRecording
        );
        assert_eq!(
            decide_tracked_game_action(true, false, true, true, true),
            TrackedGameAction::KeepRecording
        );
        assert_eq!(
            decide_tracked_game_action(true, true, false, false, false),
            TrackedGameAction::Freeze
        );
        assert_eq!(
            decide_tracked_game_action(false, false, true, false, false),
            TrackedGameAction::GameExited
        );
    }
}
