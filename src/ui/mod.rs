//! Minimal native Win32 UI module (`Shell_NotifyIconW` system tray + native settings panel).

pub mod settings;
pub mod tray;

use windows::core::PCWSTR;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, LoadIconW, LoadImageW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
    LR_SHARED, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
};

/// Embedded `RT_GROUP_ICON` resource ID compiled into `clipash.exe` by `build.rs`.
pub const APP_ICON_RES_ID: usize = 1;

/// Loads ClipAsh's embedded fluffy mascot icon at crisp DPI-appropriate size (`small` = 16/20/24
/// px for tray & titlebar; `!small` = 32/48 px for taskbar & Alt+Tab).
pub fn load_app_icon(small: bool) -> HICON {
    unsafe {
        if let Ok(hinst) = GetModuleHandleW(None) {
            let cx = GetSystemMetrics(if small { SM_CXSMICON } else { SM_CXICON });
            let cy = GetSystemMetrics(if small { SM_CYSMICON } else { SM_CYICON });
            if let Ok(handle) = LoadImageW(
                Some(hinst.into()),
                PCWSTR(APP_ICON_RES_ID as *const u16),
                IMAGE_ICON,
                cx,
                cy,
                LR_DEFAULTCOLOR | LR_SHARED,
            ) {
                if !handle.is_invalid() {
                    return HICON(handle.0);
                }
            }
        }
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}
