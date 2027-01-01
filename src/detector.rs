//! Event-driven game detector with PDH GPU heuristic (I6), blacklist (M2), launcher child
//! resolution (I8), `FileDescription` UTF-16 decoding (A5/A6), and occlusion freeze (A1).

use crate::config::{decode_utf16_description, sanitize_ntfs_name, Config};
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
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
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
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

static FOREGROUND_CHANGED: AtomicBool = AtomicBool::new(true);

/// High-level detector state controlling capture lifecycle and ring freezing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectorState {
    Idle,
    Recording {
        hwnd: isize,
        pid: u32,
        monitor_raw: isize,
        game_name: String,
    },
    Frozen {
        hwnd: isize,
        monitor_raw: isize,
        game_name: String,
    },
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

/// Multi-adapter PDH GPU utilization monitor (`engtype_3D` + `engtype_Compute`, I6).
pub struct GpuUsageMonitor {
    query: PDH_HQUERY,
    counters: Vec<PDH_HCOUNTER>,
    primed: bool,
}

impl GpuUsageMonitor {
    pub fn new() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(None, 0, &mut query) };
        if status != 0 {
            return None;
        }
        let mut counters = Vec::new();
        for pattern in [
            r"\GPU Engine(*engtype_3D)\Utilization Percentage",
            r"\GPU Engine(*engtype_Compute)\Utilization Percentage",
        ] {
            for path in expand_wildcard(pattern) {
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
            return None;
        }
        let _ = unsafe { PdhCollectQueryData(query) };
        Some(Self {
            query,
            counters,
            primed: true,
        })
    }

    /// Samples total `engtype_3D` + `engtype_Compute` GPU utilization (%) across all adapters.
    pub fn sample_total_pct(&mut self) -> Option<f32> {
        if !self.primed {
            return None;
        }
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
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
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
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
        if !fg.0.is_null() {
            if let Some(cand) = inspect_candidate(fg, cfg) {
                if self.gpu_confirms_game(cfg, &cand.exe_name) {
                    return DetectorState::Recording {
                        hwnd: cand.hwnd,
                        pid: cand.pid,
                        monitor_raw: cand.monitor_raw,
                        game_name: cand.game_name,
                    };
                }
            }
        }

        // Occlusion freeze check (A1): if a game was active and another window now holds focus
        // on the SAME HMONITOR (or the game is minimized), freeze immediately!
        if cfg.freeze_on_occlusion {
            if let DetectorState::Recording {
                hwnd,
                monitor_raw,
                game_name,
                ..
            } = &self.state
            {
                let game_hwnd = HWND(*hwnd as *mut c_void);
                let game_iconic = unsafe { IsIconic(game_hwnd) }.as_bool();
                let fg_mon = if !fg.0.is_null() {
                    unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) }.0 as isize
                } else {
                    0
                };
                if game_iconic || fg != game_hwnd || fg_mon == *monitor_raw {
                    return DetectorState::Frozen {
                        hwnd: *hwnd,
                        monitor_raw: *monitor_raw,
                        game_name: game_name.clone(),
                    };
                }
            }
        }

        // Fallback sweep across visible fullscreen/borderless windows.
        if let Some(cand) = find_fullscreen_candidate(cfg) {
            if self.gpu_confirms_game(cfg, &cand.exe_name) {
                return DetectorState::Recording {
                    hwnd: cand.hwnd,
                    pid: cand.pid,
                    monitor_raw: cand.monitor_raw,
                    game_name: cand.game_name,
                };
            }
        }

        DetectorState::Idle
    }

    fn gpu_confirms_game(&mut self, cfg: &Config, exe_name: &str) -> bool {
        if cfg
            .include_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case(exe_name))
        {
            return true;
        }
        match self
            .gpu_mon
            .as_mut()
            .and_then(GpuUsageMonitor::sample_total_pct)
        {
            Some(pct) => pct >= cfg.gpu_3d_threshold,
            // Per Spec v3.1 (I6): if PDH fails, fall back to fullscreen >= 95% && !blacklisted.
            None => true,
        }
    }
}

struct WindowCandidate {
    hwnd: isize,
    pid: u32,
    monitor_raw: isize,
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
    if pid == 0 {
        return None;
    }

    let exe_path = query_process_path(pid)?;
    let exe_name = Path::new(&exe_path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    let explicitly_included = cfg
        .include_processes
        .iter()
        .any(|p| p.eq_ignore_ascii_case(&exe_name));
    if !explicitly_included && is_blacklisted(&exe_name, &cfg.exclude_processes) {
        return None;
    }

    // Resolve launcher -> child process name if needed (I8).
    let resolved_path = if KNOWN_LAUNCHERS
        .iter()
        .any(|l| l.eq_ignore_ascii_case(&exe_name))
    {
        find_child_process_path(pid).unwrap_or(exe_path)
    } else {
        exe_path
    };

    let raw_name = read_file_description(&resolved_path).unwrap_or_else(|| {
        Path::new(&resolved_path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "Game".to_string())
    });

    Some(WindowCandidate {
        hwnd: hwnd.0 as isize,
        pid,
        monitor_raw: hmon.0 as isize,
        exe_name,
        game_name: sanitize_ntfs_name(&raw_name),
    })
}

fn find_fullscreen_candidate(cfg: &Config) -> Option<WindowCandidate> {
    struct Ctx<'a> {
        cfg: &'a Config,
        found: Option<WindowCandidate>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
        if let Some(cand) = inspect_candidate(hwnd, ctx.cfg) {
            ctx.found = Some(cand);
            return false.into();
        }
        true.into()
    }
    let mut ctx = Ctx { cfg, found: None };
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

fn find_child_process_path(parent_pid: u32) -> Option<String> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()? };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut best = None;
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            if entry.th32ParentProcessID == parent_pid {
                if let Some(path) = query_process_path(entry.th32ProcessID) {
                    best = Some(path);
                    break;
                }
            }
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    best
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

    // Query translation table (`\VarFileInfo\Translation`).
    let trans_key: Vec<u16> = r"\VarFileInfo\Translation"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len: u32 = 0;
    let (lang, codepage) = if unsafe {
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
        let words = unsafe { std::slice::from_raw_parts(ptr as *const u16, 2) };
        (words[0], words[1])
    } else {
        (0x0409, 0x04B0)
    };

    let desc_key: Vec<u16> = format!(r"\StringFileInfo\{lang:04X}{codepage:04X}\FileDescription")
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
    } == 0
        || desc_ptr.is_null()
        || desc_len == 0
    {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(desc_ptr as *const u16, desc_len as usize) };
    let decoded = decode_utf16_description(units);
    if decoded.trim().is_empty() {
        None
    } else {
        Some(decoded)
    }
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
}
