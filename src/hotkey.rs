//! Global hotkey thread using Win32 `RegisterHotKey` (Spec v3.1, I2).

use crate::config::HotkeySpec;
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PostThreadMessageW, MSG, WM_HOTKEY, WM_QUIT,
};

const HOTKEY_ID: i32 = 1;

/// Handle owning the background hotkey listener thread.
pub struct HotkeyHandle {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl HotkeyHandle {
    /// Spawns a lightweight Win32 message thread registering `spec`.
    ///
    /// Calls `on_error` if registration fails (e.g. `ERROR_HOTKEY_ALREADY_REGISTERED` — I2).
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

                let mods = HOT_KEY_MODIFIERS(spec.modifiers);
                let reg_res = unsafe { RegisterHotKey(None, HOTKEY_ID, mods, u32::from(spec.vk)) };
                if let Err(err) = reg_res {
                    let msg = if err.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() {
                        "Hotkey already registered by another app (change it in config.toml)".into()
                    } else {
                        format!("RegisterHotKey failed: {err}")
                    };
                    on_error(msg);
                    return;
                }

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    if msg.message == WM_HOTKEY && msg.wParam == WPARAM(HOTKEY_ID as usize) {
                        let _ = tx.send(());
                    }
                }

                unsafe {
                    let _ = UnregisterHotKey(None, HOTKEY_ID);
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
                let _ = PostThreadMessageW(
                    self.thread_id,
                    WM_QUIT,
                    WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
