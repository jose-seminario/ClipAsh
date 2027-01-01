//! Global hotkey listener combining `RegisterHotKey(..., MOD_NOREPEAT)` with a zero-hook Win32
//! Raw Input (`WM_INPUT` + `RIDEV_INPUTSINK`) fallback so hotkeys reliably fire inside
//! exclusive-fullscreen games without `WH_KEYBOARD_LL` keyboard hooks (Spec v3.1, I2 & V4).

use crate::config::{HotkeySpec, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use windows::core::w;
use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEKEYBOARD,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, RI_KEY_BREAK,
    WM_HOTKEY, WM_INPUT, WM_QUIT, WNDCLASSW,
};

const HOTKEY_ID: i32 = 1;
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

/// Handle owning the background hotkey listener thread.
pub struct HotkeyHandle {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl HotkeyHandle {
    /// Spawns a lightweight Win32 message thread registering `spec` via `RegisterHotKey` plus a
    /// `RIDEV_INPUTSINK` Raw Input listener on a message-only window for exclusive-fullscreen games.
    pub fn spawn(
        spec: HotkeySpec,
        tx: Sender<()>,
        on_error: impl FnOnce(String) + Send + 'static,
    ) -> Self {
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let join = thread::Builder::new()
            .name("clipash-hotkey".to_string())
            .spawn(move || {
                let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                let _ = tid_tx.send(tid);

                let mods = HOT_KEY_MODIFIERS(spec.modifiers | MOD_NOREPEAT.0);
                let reg_ok = match unsafe {
                    RegisterHotKey(None, HOTKEY_ID, mods, u32::from(spec.vk))
                } {
                    Ok(()) => true,
                    Err(err) => {
                        let msg = if err.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() {
                            "Atajo ya ocupado por otra app; activado modo Raw Input de respaldo."
                                .into()
                        } else {
                            format!("RegisterHotKey falló ({err}); usando Raw Input.")
                        };
                        on_error(msg);
                        false
                    }
                };

                // Create a message-only window receiving `WM_INPUT` (`RIDEV_INPUTSINK`) as a
                // hook-free fallback when games swallow `WM_HOTKEY`.
                let raw_hwnd = create_raw_input_sink();
                let mut key_currently_down = false;

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    if msg.message == WM_HOTKEY && msg.wParam == WPARAM(HOTKEY_ID as usize) {
                        let _ = tx.send(());
                    } else if msg.message == WM_INPUT {
                        if let Some((vk, is_down)) = decode_raw_key(msg.lParam) {
                            if vk == spec.vk {
                                if is_down && !key_currently_down && modifiers_match(spec.modifiers)
                                {
                                    key_currently_down = true;
                                    let _ = tx.send(());
                                } else if !is_down {
                                    key_currently_down = false;
                                }
                            }
                        }
                    } else {
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }

                if reg_ok {
                    unsafe {
                        let _ = UnregisterHotKey(None, HOTKEY_ID);
                    }
                }
                if let Some(hwnd) = raw_hwnd {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            })
            .expect("failed to spawn hotkey thread");

        let thread_id = tid_rx.recv().unwrap_or(0);
        Self {
            thread_id,
            join: Some(join),
        }
    }
}

impl Drop for HotkeyHandle {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn create_raw_input_sink() -> Option<HWND> {
    let hinst = unsafe { GetModuleHandleW(None).ok()? };
    let class_name = w!("ClipashRawInputSink");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(raw_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("ClipashRawSink"),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?
    };

    let rid = [RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_KEYBOARD,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    }];
    if unsafe { RegisterRawInputDevices(&rid, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }
        .is_err()
    {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return None;
    }
    Some(hwnd)
}

unsafe extern "system" fn raw_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn decode_raw_key(lparam: LPARAM) -> Option<(u16, bool)> {
    let mut size: u32 = 0;
    let header_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let res = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            None,
            &mut size,
            header_sz,
        )
    };
    if res == u32::MAX || size == 0 || size as usize > std::mem::size_of::<RAWINPUT>() * 2 {
        return None;
    }
    let mut buf = vec![0_u8; size as usize];
    let copied = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
            header_sz,
        )
    };
    if copied == u32::MAX || (copied as usize) < std::mem::size_of::<RAWINPUT>() {
        return None;
    }
    let raw = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEKEYBOARD.0 {
        return None;
    }
    let kb = unsafe { raw.data.keyboard };
    let is_break = (u32::from(kb.Flags) & RI_KEY_BREAK) != 0;
    Some((kb.VKey, !is_break))
}

fn modifiers_match(required: u32) -> bool {
    let down = |vk: u16| (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000) != 0;
    let ctrl = down(VK_CONTROL.0);
    let alt = down(VK_MENU.0);
    let shift = down(VK_SHIFT.0);
    let win = down(VK_LWIN.0) || down(VK_RWIN.0);

    let want_ctrl = (required & MOD_CONTROL) != 0;
    let want_alt = (required & MOD_ALT) != 0;
    let want_shift = (required & MOD_SHIFT) != 0;
    let want_win = (required & MOD_WIN) != 0;

    ctrl == want_ctrl && alt == want_alt && shift == want_shift && win == want_win
}
