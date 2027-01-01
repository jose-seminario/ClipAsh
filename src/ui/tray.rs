//! Native Win32 system tray icon (`Shell_NotifyIconW`) with minimal context menu.

use std::sync::mpsc::Sender;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT,
    HICON, IDI_APPLICATION, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_COMMAND,
    WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const ID_CMD_SAVE_CLIP: usize = 1001;
const ID_CMD_TOGGLE_PAUSE: usize = 1002;
const ID_CMD_COMPRESS_LAST: usize = 1003;
const ID_CMD_OPEN_CLIPS: usize = 1004;
const ID_CMD_QUIT: usize = 1005;

/// Commands sent from the tray context menu to the orchestrator.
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
    taskbar_created_msg: u32,
    icon: HICON,
}

/// Runs the native Win32 tray icon message loop on the calling thread until Quit.
pub fn run_tray_loop<R>(
    tx: Sender<TrayCommand>,
    on_ready: impl FnOnce(TrayNotifier) -> R,
) -> windows::core::Result<R> {
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let class_name = w!("ClipashTrayWindow");

    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let icon: HICON = unsafe { LoadIconW(None, IDI_APPLICATION)? };

    let ctx_ptr = Box::into_raw(Box::new(TrayContext {
        tx,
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

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyWindow(hwnd);
        drop(Box::from_raw(ctx_ptr));
    }
    Ok(app_state)
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(ctx) = get_ctx(hwnd) {
        if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
            let nid = make_tray_nid(hwnd, ctx.icon);
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            return LRESULT(0);
        }
    }
    match msg {
        WM_TRAY_CALLBACK if lparam.0 as u32 == WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_TRAY_CALLBACK if lparam.0 as u32 == WM_LBUTTONDBLCLK => {
            if let Some(ctx) = get_ctx(hwnd) {
                let _ = ctx.tx.send(TrayCommand::OpenClipsFolder);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if let Some(ctx) = get_ctx(hwnd) {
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

unsafe fn get_ctx<'a>(hwnd: HWND) -> Option<&'a TrayContext> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_USERDATA};
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayContext;
    if ptr.is_null() {
        None
    } else {
        Some(&*ptr)
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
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
    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
        Some(hwnd),
        windows::Win32::UI::WindowsAndMessaging::WM_NULL,
        WPARAM(0),
        LPARAM(0),
    );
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
    copy_utf16_fixed(&mut nid.szTip, "Clipash — Replay Recorder");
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
