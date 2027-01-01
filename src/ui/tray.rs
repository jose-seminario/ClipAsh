//! Native Win32 system tray icon (`Shell_NotifyIconW`) with context menu and on-demand Win32
//! Settings & Control Panel.

use super::settings::{show_requirements_window, show_settings_window, try_consume_hotkey_capture};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, IsWindow, LoadIconW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu,
    TranslateMessage, CW_USEDEFAULT, HICON, IDI_APPLICATION, MF_SEPARATOR, MF_STRING, MSG,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
pub const WM_SHOW_SETTINGS_PANEL: u32 = WM_APP + 2;

const ID_CMD_OPEN_PANEL: usize = 1000;
const ID_CMD_SAVE_CLIP: usize = 1001;
const ID_CMD_TOGGLE_PAUSE: usize = 1002;
const ID_CMD_COMPRESS_LAST: usize = 1003;
const ID_CMD_OPEN_CLIPS: usize = 1004;
const ID_CMD_QUIT: usize = 1005;
const ID_CMD_REQUIREMENTS: usize = 1006;

/// Commands sent from the tray context menu or settings panel to the orchestrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    SaveClip,
    TogglePause,
    CompressLastDiscord,
    OpenClipsFolder,
    Quit,
}

/// Lightweight handle allowing background threads to display tray balloon notifications.
#[derive(Clone)]
pub struct TrayNotifier {
    hwnd_raw: usize,
}

impl TrayNotifier {
    /// Creates a no-op notifier for headless diagnostic runs.
    pub const fn noop() -> Self {
        Self { hwnd_raw: 0 }
    }

    /// Displays an info or warning balloon notification from the system tray icon.
    pub fn notify(&self, title: &str, body: &str, warning: bool) {
        if self.hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(self.hwnd_raw as *mut _);
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_INFO,
            dwInfoFlags: if warning { NIIF_WARNING } else { NIIF_INFO },
            ..Default::default()
        };
        copy_utf16_fixed(&mut nid.szInfoTitle, title);
        copy_utf16_fixed(&mut nid.szInfo, body);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

struct TrayContext {
    tx: Sender<TrayCommand>,
    config_path: PathBuf,
    settings_hwnd: Option<HWND>,
    req_hwnd: Option<HWND>,
    taskbar_created_msg: u32,
    icon: HICON,
}

/// Signals an already-running ClipAsh instance to pop open its Settings & Control Panel.
pub fn focus_existing_instance_panel() {
    if let Ok(hwnd) = unsafe { FindWindowW(w!("ClipashTrayWindow"), None) } {
        if !hwnd.0.is_null() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_SHOW_SETTINGS_PANEL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Runs the native Win32 tray icon message loop on the calling thread until Quit.
pub fn run_tray_loop<R>(
    tx: Sender<TrayCommand>,
    config_path: PathBuf,
    open_panel_on_start: bool,
    on_ready: impl FnOnce(TrayNotifier) -> R,
) -> windows::core::Result<R> {
    // Initialize STA COM on the UI thread for modern `IFileOpenDialog` and `ShellExecuteW`.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let class_name = w!("ClipashTrayWindow");

    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let icon: HICON = unsafe { LoadIconW(None, IDI_APPLICATION)? };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let ctx_ptr = Box::into_raw(Box::new(TrayContext {
        tx,
        config_path,
        settings_hwnd: None,
        req_hwnd: None,
        taskbar_created_msg,
        icon,
    }));
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("Clipash"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            Some(ctx_ptr as *const _),
        )?
    };
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_USERDATA};
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
    }

    let nid = make_tray_nid(hwnd, icon);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }

    let app_state = on_ready(TrayNotifier {
        hwnd_raw: hwnd.0 as usize,
    });

    if open_panel_on_start {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_SHOW_SETTINGS_PANEL, WPARAM(0), LPARAM(0));
        }
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        let settings_hwnd = unsafe { (*ctx_ptr).settings_hwnd };
        if try_consume_hotkey_capture(settings_hwnd, &msg) {
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        let ctx = &mut *ctx_ptr;
        if let Some(sh) = ctx.settings_hwnd.take() {
            if IsWindow(Some(sh)).as_bool() {
                let _ = DestroyWindow(sh);
            }
        }
        if let Some(rh) = ctx.req_hwnd.take() {
            if IsWindow(Some(rh)).as_bool() {
                let _ = DestroyWindow(rh);
            }
        }
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyWindow(hwnd);
        drop(Box::from_raw(ctx_ptr));
        if com_ok {
            CoUninitialize();
        }
    }
    Ok(app_state)
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(ctx) = get_ctx_mut(hwnd) {
        if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
            let nid = make_tray_nid(hwnd, ctx.icon);
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            return LRESULT(0);
        }
    }
    match msg {
        WM_SHOW_SETTINGS_PANEL => {
            if let Some(ctx) = get_ctx_mut(hwnd) {
                show_settings_window(
                    &mut ctx.settings_hwnd,
                    ctx.tx.clone(),
                    ctx.config_path.clone(),
                );
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK if lparam.0 as u32 == WM_LBUTTONUP => {
            if let Some(ctx) = get_ctx_mut(hwnd) {
                show_settings_window(
                    &mut ctx.settings_hwnd,
                    ctx.tx.clone(),
                    ctx.config_path.clone(),
                );
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK if lparam.0 as u32 == WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if let Some(ctx) = get_ctx_mut(hwnd) {
                if id == ID_CMD_OPEN_PANEL {
                    show_settings_window(
                        &mut ctx.settings_hwnd,
                        ctx.tx.clone(),
                        ctx.config_path.clone(),
                    );
                    return LRESULT(0);
                }
                if id == ID_CMD_REQUIREMENTS {
                    let out_dir = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(|d| d.join("Clips")))
                        .unwrap_or_else(|| PathBuf::from("Clips"));
                    show_requirements_window(&mut ctx.req_hwnd, out_dir);
                    return LRESULT(0);
                }
                let cmd = match id {
                    ID_CMD_SAVE_CLIP => Some(TrayCommand::SaveClip),
                    ID_CMD_TOGGLE_PAUSE => Some(TrayCommand::TogglePause),
                    ID_CMD_COMPRESS_LAST => Some(TrayCommand::CompressLastDiscord),
                    ID_CMD_OPEN_CLIPS => Some(TrayCommand::OpenClipsFolder),
                    ID_CMD_QUIT => Some(TrayCommand::Quit),
                    _ => None,
                };
                if let Some(c) = cmd {
                    let _ = ctx.tx.send(c);
                    if c == TrayCommand::Quit {
                        PostQuitMessage(0);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn get_ctx_mut<'a>(hwnd: HWND) -> Option<&'a mut TrayContext> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_USERDATA};
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext;
    if ptr.is_null() {
        None
    } else {
        Some(&mut *ptr)
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_CMD_OPEN_PANEL,
        w!("Panel y Ajustes de ClipAsh..."),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_CMD_REQUIREMENTS,
        w!("Requisitos del PC..."),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, ID_CMD_SAVE_CLIP, w!("Guardar clip ahora"));
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_CMD_TOGGLE_PAUSE,
        w!("Pausar / Reanudar"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_CMD_COMPRESS_LAST,
        w!("Comprimir último (<10 MB Discord)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_CMD_OPEN_CLIPS,
        w!("Abrir carpeta Clips"),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, ID_CMD_QUIT, w!("Salir"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        Some(0),
        hwnd,
        None,
    );
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

fn make_tray_nid(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    copy_utf16_fixed(
        &mut nid.szTip,
        "ClipAsh — Replay Recorder (clic para abrir panel)",
    );
    nid
}

fn copy_utf16_fixed(dst: &mut [u16], src: &str) {
    dst.fill(0);
    let max_chars = dst.len().saturating_sub(1);
    for (slot, unit) in dst.iter_mut().take(max_chars).zip(src.encode_utf16()) {
        *slot = unit;
    }
}

/// Opens a folder path in Windows Explorer.
pub fn open_folder(path: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let _ = std::fs::create_dir_all(path);
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}
