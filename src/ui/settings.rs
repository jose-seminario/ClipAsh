//! Pure Win32 native Settings & Control Panel (`CreateWindowExW` + Common Controls v6).
//!
//! Zero external GUI crates (`egui`/`winit`/`wgpu`/Electron). Destroys its HWND on close so
//! background recording consumes 0 extra RAM, while keeping ClipAsh alive in the System Tray.

use crate::config::{CaptureMode, Config, VideoCodecPref};
use crate::ui::tray::{open_folder, TrayCommand};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE,
    DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_BOLD, FW_NORMAL, HBRUSH, HFONT,
    OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumChildWindows, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, IsWindow, LoadCursorW, MessageBoxW, RegisterClassW,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, BM_GETCHECK, BM_SETCHECK,
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_PUSHBUTTON, CBS_DROPDOWNLIST, CB_ADDSTRING,
    CB_GETCURSEL, CB_SETCURSEL, CW_USEDEFAULT, ES_AUTOHSCROLL, ES_NUMBER, GWLP_USERDATA, IDC_ARROW,
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const ID_CMB_MODE: usize = 2001;
const ID_EDT_HOTKEY: usize = 2002;
const ID_EDT_DURATION: usize = 2003;
const ID_CMB_FPS: usize = 2004;
const ID_CMB_CODEC: usize = 2005;
const ID_EDT_VBITRATE: usize = 2006;
const ID_CHK_MIC: usize = 2007;
const ID_CHK_FREEZE: usize = 2008;
const ID_EDT_OUTDIR: usize = 2009;

const ID_BTN_SAVE_CLIP: usize = 2101;
const ID_BTN_DISCORD: usize = 2102;
const ID_BTN_OPEN_DIR: usize = 2103;
const ID_BTN_APPLY: usize = 2104;
const ID_BTN_HIDE: usize = 2105;

const BST_CHECKED_VAL: usize = 1;
const BST_UNCHECKED_VAL: usize = 0;

struct SettingsPanelState {
    tx: Sender<TrayCommand>,
    config_path: PathBuf,
    font_regular: HFONT,
    font_bold: HFONT,
    cmb_mode: HWND,
    edt_hotkey: HWND,
    edt_duration: HWND,
    cmb_fps: HWND,
    cmb_codec: HWND,
    edt_vbitrate: HWND,
    chk_mic: HWND,
    chk_freeze: HWND,
    edt_outdir: HWND,
}

/// Opens (or brings to front if already open) the native Win32 ClipAsh control & settings window.
pub fn show_settings_window(
    existing_hwnd: &mut Option<HWND>,
    tx: Sender<TrayCommand>,
    config_path: PathBuf,
) {
    if let Some(hwnd) = *existing_hwnd {
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            return;
        }
        *existing_hwnd = None;
    }

    let Ok(hinst) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    let class_name = w!("ClipashSettingsWindow");
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(settings_wnd_proc),
        hInstance: hinst.into(),
        hCursor: cursor,
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as *mut _),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let cfg = fs::read_to_string(&config_path)
        .ok()
        .and_then(|s| Config::from_toml_str(&s).ok())
        .unwrap_or_default();

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("ClipAsh — Panel de Control y Ajustes"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            500,
            490,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }) else {
        return;
    };

    let font_regular = create_ui_font(16, FW_NORMAL.0 as i32);
    let font_bold = create_ui_font(18, FW_BOLD.0 as i32);

    // Header banner
    let lbl_title = create_ctrl(
        hwnd,
        w!("STATIC"),
        "ClipAsh · Instant Replay Ultra-Ligero (NVENC / WGC)",
        0,
        20,
        16,
        445,
        24,
        0,
    );
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Cerrar esta ventana deja a ClipAsh activo en la bandeja del sistema (0% bloat).",
        0,
        20,
        40,
        445,
        18,
        0,
    );

    // Quick actions group
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Acciones rápidas",
        BS_GROUPBOX as u32,
        16,
        66,
        452,
        66,
        0,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Guardar Clip Ahora",
        (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0,
        28,
        88,
        142,
        32,
        ID_BTN_SAVE_CLIP,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Discord (<10 MB)",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
        178,
        88,
        136,
        32,
        ID_BTN_DISCORD,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Abrir Carpeta Clips",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
        322,
        88,
        134,
        32,
        ID_BTN_OPEN_DIR,
    );

    // Settings group
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Configuración de grabación",
        BS_GROUPBOX as u32,
        16,
        142,
        452,
        252,
        0,
    );

    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Modo de captura:",
        0,
        30,
        168,
        175,
        22,
        0,
    );
    let cmb_mode = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        215,
        164,
        238,
        120,
        ID_CMB_MODE,
    );
    combo_add(cmb_mode, "Automático (solo juegos)");
    combo_add(cmb_mode, "Siempre activo (escritorio + juegos)");
    combo_add(cmb_mode, "En pausa");
    let mode_idx = match cfg.mode {
        CaptureMode::Auto => 0,
        CaptureMode::AlwaysOn => 1,
        CaptureMode::Paused => 2,
    };
    combo_set_sel(cmb_mode, mode_idx);

    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Atajo global (Hotkey):",
        0,
        30,
        200,
        175,
        22,
        0,
    );
    let edt_hotkey = create_edit(hwnd, &cfg.hotkey, false, 215, 197, 238, 24, ID_EDT_HOTKEY);

    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Duración del clip (5-120 s):",
        0,
        30,
        232,
        175,
        22,
        0,
    );
    let edt_duration = create_edit(
        hwnd,
        &cfg.clip_duration_secs.to_string(),
        true,
        215,
        229,
        80,
        24,
        ID_EDT_DURATION,
    );

    let _ = create_ctrl(hwnd, w!("STATIC"), "FPS:", 0, 315, 232, 40, 22, 0);
    let cmb_fps = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        358,
        229,
        95,
        120,
        ID_CMB_FPS,
    );
    combo_add(cmb_fps, "30 FPS");
    combo_add(cmb_fps, "60 FPS");
    combo_add(cmb_fps, "120 FPS");
    let fps_idx = match cfg.fps {
        30 => 0,
        120 => 2,
        _ => 1,
    };
    combo_set_sel(cmb_fps, fps_idx);

    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Códec GPU + Bitrate:",
        0,
        30,
        264,
        175,
        22,
        0,
    );
    let cmb_codec = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        215,
        261,
        145,
        120,
        ID_CMB_CODEC,
    );
    combo_add(cmb_codec, "Auto (HEVC >=1440p)");
    combo_add(cmb_codec, "H.264 (AVC)");
    combo_add(cmb_codec, "HEVC (H.265)");
    let codec_idx = match cfg.video_codec {
        VideoCodecPref::Auto => 0,
        VideoCodecPref::H264 => 1,
        VideoCodecPref::Hevc => 2,
    };
    combo_set_sel(cmb_codec, codec_idx);

    let vbit_str = cfg
        .video_bitrate_mbps
        .map(|v| v.to_string())
        .unwrap_or_default();
    let edt_vbitrate = create_edit(hwnd, &vbit_str, true, 368, 261, 48, 24, ID_EDT_VBITRATE);
    let _ = create_ctrl(hwnd, w!("STATIC"), "Mbps", 0, 420, 264, 38, 22, 0);

    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Carpeta de salida:",
        0,
        30,
        296,
        175,
        22,
        0,
    );
    let edt_outdir = create_edit(
        hwnd,
        &cfg.output_dir.to_string_lossy(),
        false,
        215,
        293,
        238,
        24,
        ID_EDT_OUTDIR,
    );

    let chk_mic = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Grabar micrófono en pista de audio separada (48 kHz AAC-LC)",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
        30,
        328,
        420,
        22,
        ID_CHK_MIC,
    );
    set_checked(chk_mic, cfg.record_mic);

    let chk_freeze = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Congelar búfer al hacer Alt+Tab / minimizar juego (0% GPU)",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
        30,
        356,
        420,
        22,
        ID_CHK_FREEZE,
    );
    set_checked(chk_freeze, cfg.freeze_on_occlusion);

    // Bottom buttons
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Guardar Ajustes",
        (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0,
        218,
        406,
        122,
        32,
        ID_BTN_APPLY,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Ocultar en Bandeja",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
        348,
        406,
        120,
        32,
        ID_BTN_HIDE,
    );

    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(apply_font_proc),
            LPARAM(font_regular.0 as isize),
        );
        let _ = SendMessageW(
            lbl_title,
            WM_SETFONT,
            Some(WPARAM(font_bold.0 as usize)),
            Some(LPARAM(1)),
        );
    }

    let state = Box::new(SettingsPanelState {
        tx,
        config_path,
        font_regular,
        font_bold,
        cmb_mode,
        edt_hotkey,
        edt_duration,
        cmb_fps,
        cmb_codec,
        edt_vbitrate,
        chk_mic,
        chk_freeze,
        edt_outdir,
    });
    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }

    *existing_hwnd = Some(hwnd);
}

unsafe extern "system" fn apply_font_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let _ = SendMessageW(
        hwnd,
        WM_SETFONT,
        Some(WPARAM(lparam.0 as usize)),
        Some(LPARAM(1)),
    );
    true.into()
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsPanelState;
            if !ptr.is_null() {
                let st = &*ptr;
                match id {
                    ID_BTN_SAVE_CLIP => {
                        let _ = st.tx.send(TrayCommand::SaveClip);
                    }
                    ID_BTN_DISCORD => {
                        let _ = st.tx.send(TrayCommand::CompressLastDiscord);
                    }
                    ID_BTN_OPEN_DIR => {
                        let raw_dir = read_window_text(st.edt_outdir);
                        let p = PathBuf::from(if raw_dir.trim().is_empty() {
                            "Clips"
                        } else {
                            raw_dir.trim()
                        });
                        if p.is_absolute() {
                            open_folder(&p);
                        } else {
                            let _ = st.tx.send(TrayCommand::OpenClipsFolder);
                        }
                    }
                    ID_BTN_APPLY => {
                        save_form_to_config(hwnd, st);
                    }
                    ID_BTN_HIDE => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut SettingsPanelState;
            if !ptr.is_null() {
                let st = Box::from_raw(ptr);
                if !st.font_regular.is_invalid() {
                    let _ = DeleteObject(st.font_regular.into());
                }
                if !st.font_bold.is_invalid() {
                    let _ = DeleteObject(st.font_bold.into());
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn save_form_to_config(hwnd: HWND, st: &SettingsPanelState) {
    let mut base = fs::read_to_string(&st.config_path)
        .ok()
        .and_then(|s| Config::from_toml_str(&s).ok())
        .unwrap_or_default();

    base.mode = match combo_get_sel(st.cmb_mode) {
        1 => CaptureMode::AlwaysOn,
        2 => CaptureMode::Paused,
        _ => CaptureMode::Auto,
    };
    base.hotkey = read_window_text(st.edt_hotkey).trim().to_string();

    let dur_txt = read_window_text(st.edt_duration);
    match dur_txt.trim().parse::<u32>() {
        Ok(d) => base.clip_duration_secs = d,
        Err(_) => {
            show_msg(
                hwnd,
                "ClipAsh — Error",
                "La duración debe ser un número entre 5 y 120 segundos.",
                true,
            );
            return;
        }
    }

    base.fps = match combo_get_sel(st.cmb_fps) {
        0 => 30,
        2 => 120,
        _ => 60,
    };
    base.video_codec = match combo_get_sel(st.cmb_codec) {
        1 => VideoCodecPref::H264,
        2 => VideoCodecPref::Hevc,
        _ => VideoCodecPref::Auto,
    };

    let vbit_txt = read_window_text(st.edt_vbitrate);
    if vbit_txt.trim().is_empty() {
        base.video_bitrate_mbps = None;
    } else {
        match vbit_txt.trim().parse::<u32>() {
            Ok(mbps) => base.video_bitrate_mbps = Some(mbps),
            Err(_) => {
                show_msg(
                    hwnd,
                    "ClipAsh — Error",
                    "El bitrate manual debe estar vacío (auto) o entre 5 y 150 Mbps.",
                    true,
                );
                return;
            }
        }
    }

    let out_txt = read_window_text(st.edt_outdir);
    base.output_dir = PathBuf::from(out_txt.trim());
    base.record_mic = is_checked(st.chk_mic);
    base.freeze_on_occlusion = is_checked(st.chk_freeze);

    if let Err(err) = base.validate() {
        show_msg(
            hwnd,
            "ClipAsh — Configuración inválida",
            &format!("{err}"),
            true,
        );
        return;
    }

    if let Some(parent) = st.config_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match toml::to_string_pretty(&base)
        .and_then(|s| fs::write(&st.config_path, s).map_err(serde::ser::Error::custom))
    {
        Ok(()) => {
            show_msg(
                hwnd,
                "ClipAsh",
                "Ajustes guardados y aplicados en caliente.",
                false,
            );
        }
        Err(e) => {
            show_msg(
                hwnd,
                "ClipAsh — Error al escribir config.toml",
                &format!("{e}"),
                true,
            );
        }
    }
}

fn show_msg(hwnd: HWND, title: &str, body: &str, error: bool) {
    let t_wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let b_wide: Vec<u16> = body.encode_utf16().chain(Some(0)).collect();
    let flags = if error {
        MB_OK | MB_ICONERROR
    } else {
        MB_OK | MB_ICONINFORMATION
    };
    unsafe {
        let _ = MessageBoxW(
            Some(hwnd),
            PCWSTR(b_wide.as_ptr()),
            PCWSTR(t_wide.as_ptr()),
            flags,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn create_ctrl(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    extra_style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
) -> HWND {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let style =
        WS_CHILD | WS_VISIBLE | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(extra_style);
    unsafe {
        CreateWindowExW(
            Default::default(),
            class,
            PCWSTR(wide.as_ptr()),
            style,
            x,
            y,
            w,
            h,
            Some(parent),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _)),
            None,
            None,
        )
        .unwrap_or_default()
    }
}

#[allow(clippy::too_many_arguments)]
fn create_edit(
    parent: HWND,
    text: &str,
    numeric: bool,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
) -> HWND {
    let mut style = (ES_AUTOHSCROLL as u32) | WS_BORDER.0 | WS_TABSTOP.0;
    if numeric {
        style |= ES_NUMBER as u32;
    }
    create_ctrl(parent, w!("EDIT"), text, style, x, y, w, h, id)
}

fn create_ui_font(height_px: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Segoe UI"),
        )
    }
}

fn combo_add(cmb: HWND, item: &str) {
    let wide: Vec<u16> = item.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SendMessageW(
            cmb,
            CB_ADDSTRING,
            Some(WPARAM(0)),
            Some(LPARAM(wide.as_ptr() as isize)),
        );
    }
}

fn combo_set_sel(cmb: HWND, idx: usize) {
    unsafe {
        let _ = SendMessageW(cmb, CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));
    }
}

fn combo_get_sel(cmb: HWND) -> isize {
    unsafe { SendMessageW(cmb, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 }
}

fn set_checked(chk: HWND, checked: bool) {
    let val = if checked {
        BST_CHECKED_VAL
    } else {
        BST_UNCHECKED_VAL
    };
    unsafe {
        let _ = SendMessageW(chk, BM_SETCHECK, Some(WPARAM(val)), Some(LPARAM(0)));
    }
}

fn is_checked(chk: HWND) -> bool {
    unsafe {
        SendMessageW(chk, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0
            == BST_CHECKED_VAL as isize
    }
}

fn read_window_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0_u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}
