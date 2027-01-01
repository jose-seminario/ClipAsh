//! Pure Win32 native Settings & Control Panel (`CreateWindowExW` + Common Controls v6)
//! with a pulsing owner-drawn "Requisitos" button and live system diagnostics window.
//!
//! Zero external GUI crates (`egui`/`winit`/`wgpu`/Electron). Destroys its HWNDs on close so
//! background recording consumes 0 extra RAM and 0% CPU while ClipAsh lives in the System Tray.

use crate::config::{CaptureMode, Config, VideoCodecPref};
use crate::diagnostics::{run_requirements_scan, CheckStatus};
use crate::ui::tray::{open_folder, TrayCommand};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, InvalidateRect,
    RoundRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    COLOR_BTNFACE, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
    FF_DONTCARE, FW_BOLD, FW_NORMAL, HBRUSH, HFONT, OUT_DEFAULT_PRECIS, PS_SOLID, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, EM_SETSEL, ODS_SELECTED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumChildWindows, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, IsWindow, KillTimer, LoadCursorW, MessageBoxW,
    RegisterClassW, SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowTextW,
    ShowWindow, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX,
    BS_OWNERDRAW, BS_PUSHBUTTON, CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL,
    CW_USEDEFAULT, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE, ES_NUMBER, ES_READONLY,
    GWLP_USERDATA, IDC_ARROW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, SW_RESTORE, SW_SHOW,
    WM_CLOSE, WM_COMMAND, WM_COPY, WM_DESTROY, WM_DRAWITEM, WM_SETFONT, WM_TIMER, WNDCLASSW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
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
const ID_BTN_REQUIREMENTS: usize = 2106;

const ID_REQ_BTN_RESCAN: usize = 2201;
const ID_REQ_BTN_COPY: usize = 2202;
const ID_REQ_BTN_CLOSE: usize = 2203;
const ID_REQ_EDT_REPORT: usize = 2204;

const ID_TIMER_PULSE: usize = 3001;
const PULSE_INTERVAL_MS: u32 = 45;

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
    btn_req: HWND,
    req_hwnd: Option<HWND>,
    pulse_tick: u32,
}

struct RequirementsDialogState {
    output_dir: PathBuf,
    font_regular: HFONT,
    font_bold: HFONT,
    font_mono: HFONT,
    lbl_status: HWND,
    edt_report: HWND,
    scan_count: u32,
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
            504,
            496,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }) else {
        return;
    };

    let font_regular = create_ui_font("Segoe UI", 16, FW_NORMAL.0 as i32);
    let font_bold = create_ui_font("Segoe UI", 18, FW_BOLD.0 as i32);

    // Header banner
    let lbl_title = create_ctrl(
        hwnd,
        w!("STATIC"),
        "ClipAsh · Instant Replay Ultra-Ligero (NVENC / WGC)",
        0,
        20,
        16,
        450,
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
        450,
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
        456,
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
        138,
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
        456,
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
        242,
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
    let edt_hotkey = create_edit(hwnd, &cfg.hotkey, false, 215, 197, 242, 24, ID_EDT_HOTKEY);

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
        99,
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
        242,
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
        425,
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
        425,
        22,
        ID_CHK_FREEZE,
    );
    set_checked(chk_freeze, cfg.freeze_on_occlusion);

    // Bottom bar: pulsing "Requisitos" button + Save + Hide
    let btn_req = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Requisitos",
        (BS_OWNERDRAW as u32) | WS_TABSTOP.0,
        16,
        406,
        134,
        34,
        ID_BTN_REQUIREMENTS,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Guardar Ajustes",
        (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0,
        218,
        406,
        124,
        34,
        ID_BTN_APPLY,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Ocultar en Bandeja",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
        350,
        406,
        122,
        34,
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
        btn_req,
        req_hwnd: None,
        pulse_tick: 0,
    });
    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        let _ = SetTimer(Some(hwnd), ID_TIMER_PULSE, PULSE_INTERVAL_MS, None);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }

    *existing_hwnd = Some(hwnd);
}

/// Opens (or brings to front) the standalone Requirements Diagnostic window and runs a live scan.
pub fn show_requirements_window(existing_hwnd: &mut Option<HWND>, output_dir: PathBuf) {
    if let Some(hwnd) = *existing_hwnd {
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            refresh_requirements_dialog(hwnd);
            return;
        }
        *existing_hwnd = None;
    }

    let Ok(hinst) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    let class_name = w!("ClipashRequirementsWindow");
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(req_wnd_proc),
        hInstance: hinst.into(),
        hCursor: cursor,
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as *mut _),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("ClipAsh — Diagnóstico de Requisitos del PC"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            660,
            500,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }) else {
        return;
    };

    let font_regular = create_ui_font("Segoe UI", 16, FW_NORMAL.0 as i32);
    let font_bold = create_ui_font("Segoe UI", 17, FW_BOLD.0 as i32);
    let font_mono = create_ui_font("Consolas", 14, FW_NORMAL.0 as i32);

    let lbl_status = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Analizando tu PC...",
        0,
        18,
        14,
        610,
        26,
        0,
    );

    let edt_report = create_ctrl(
        hwnd,
        w!("EDIT"),
        "",
        (ES_MULTILINE as u32)
            | (ES_READONLY as u32)
            | (ES_AUTOVSCROLL as u32)
            | WS_VSCROLL.0
            | WS_BORDER.0
            | WS_TABSTOP.0,
        18,
        46,
        610,
        356,
        ID_REQ_EDT_REPORT,
    );

    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Re-Analizar",
        (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0,
        18,
        414,
        130,
        32,
        ID_REQ_BTN_RESCAN,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Copiar Reporte",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
        158,
        414,
        135,
        32,
        ID_REQ_BTN_COPY,
    );
    let _ = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "Cerrar",
        (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
        518,
        414,
        110,
        32,
        ID_REQ_BTN_CLOSE,
    );

    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(apply_font_proc),
            LPARAM(font_regular.0 as isize),
        );
        let _ = SendMessageW(
            lbl_status,
            WM_SETFONT,
            Some(WPARAM(font_bold.0 as usize)),
            Some(LPARAM(1)),
        );
        let _ = SendMessageW(
            edt_report,
            WM_SETFONT,
            Some(WPARAM(font_mono.0 as usize)),
            Some(LPARAM(1)),
        );
    }

    let state = Box::new(RequirementsDialogState {
        output_dir,
        font_regular,
        font_bold,
        font_mono,
        lbl_status,
        edt_report,
        scan_count: 0,
    });
    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }

    refresh_requirements_dialog(hwnd);
    *existing_hwnd = Some(hwnd);
}

fn refresh_requirements_dialog(hwnd: HWND) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RequirementsDialogState };
    if ptr.is_null() {
        return;
    }
    let st = unsafe { &mut *ptr };
    st.scan_count += 1;

    set_window_text(st.lbl_status, "Analizando hardware, encoders y audio...");
    let report = run_requirements_scan(&st.output_dir);

    let badge = if report.missing_count > 0 {
        format!(
            "[!] Faltan {} requisito(s) obligatorio(s) · Análisis #{}",
            report.missing_count, st.scan_count
        )
    } else if report.warning_count > 0 {
        format!(
            "[OK] Listo para grabar ({} aviso(s) opcional(es)) · Análisis #{}",
            report.warning_count, st.scan_count
        )
    } else {
        format!(
            "[OK] Todo instalado y listo al 100% · Análisis #{}",
            st.scan_count
        )
    };
    set_window_text(st.lbl_status, &badge);
    set_window_text(st.edt_report, &report.format_crlf());

    let _ = CheckStatus::Ok;
}

unsafe extern "system" fn req_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RequirementsDialogState;
            if !ptr.is_null() {
                let st = &*ptr;
                match id {
                    ID_REQ_BTN_RESCAN => refresh_requirements_dialog(hwnd),
                    ID_REQ_BTN_COPY => {
                        let _ = SendMessageW(
                            st.edt_report,
                            EM_SETSEL,
                            Some(WPARAM(0)),
                            Some(LPARAM(-1)),
                        );
                        let _ =
                            SendMessageW(st.edt_report, WM_COPY, Some(WPARAM(0)), Some(LPARAM(0)));
                        let _ = SendMessageW(
                            st.edt_report,
                            EM_SETSEL,
                            Some(WPARAM(0)),
                            Some(LPARAM(0)),
                        );
                        show_msg(
                            hwnd,
                            "ClipAsh — Requisitos",
                            "Reporte copiado al portapapeles.",
                            false,
                        );
                    }
                    ID_REQ_BTN_CLOSE => {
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
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut RequirementsDialogState;
            if !ptr.is_null() {
                let st = Box::from_raw(ptr);
                for f in [st.font_regular, st.font_bold, st.font_mono] {
                    if !f.is_invalid() {
                        let _ = DeleteObject(f.into());
                    }
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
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
        WM_TIMER if wparam.0 == ID_TIMER_PULSE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsPanelState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                st.pulse_tick = st.pulse_tick.wrapping_add(1);
                let _ = InvalidateRect(Some(st.btn_req), None, false);
            }
            LRESULT(0)
        }
        WM_DRAWITEM if wparam.0 == ID_BTN_REQUIREMENTS => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsPanelState;
            let dis_ptr = lparam.0 as *const DRAWITEMSTRUCT;
            if !ptr.is_null() && !dis_ptr.is_null() {
                let st = &*ptr;
                let dis = &*dis_ptr;
                draw_pulsing_requirements_button(dis, st.pulse_tick, st.font_bold);
                return LRESULT(1);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsPanelState;
            if !ptr.is_null() {
                let st = &mut *ptr;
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
                    ID_BTN_REQUIREMENTS => {
                        let raw_dir = read_window_text(st.edt_outdir);
                        let out_dir = resolve_panel_dir(raw_dir.trim());
                        show_requirements_window(&mut st.req_hwnd, out_dir);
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
            let _ = KillTimer(Some(hwnd), ID_TIMER_PULSE);
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut SettingsPanelState;
            if !ptr.is_null() {
                let mut st = Box::from_raw(ptr);
                if let Some(rh) = st.req_hwnd.take() {
                    if IsWindow(Some(rh)).as_bool() {
                        let _ = DestroyWindow(rh);
                    }
                }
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

/// Renders the smooth pulsing rounded "Requisitos" button using pure Win32 GDI (zero leaks).
unsafe fn draw_pulsing_requirements_button(dis: &DRAWITEMSTRUCT, tick: u32, font: HFONT) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;

    // Clear parent background behind rounded corners.
    let bg_brush = HBRUSH((COLOR_BTNFACE.0 + 1) as *mut _);
    let _ = FillRect(hdc, &rc, bg_brush);

    // Smooth sinusoidal pulse in [0.0, 1.0] (~1.8 s period).
    let phase = (f64::from(tick) * 0.16).sin() * 0.5 + 0.5;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;

    let (r, g, b) = if pressed {
        (0_u8, 86_u8, 179_u8)
    } else {
        // Pulses smoothly between deep electric blue (#0066CC) and bright cyan-blue (#19A0FF).
        let r = (0.0 + phase * 25.0) as u8;
        let g = (102.0 + phase * 62.0) as u8;
        let b = (204.0 + phase * 51.0) as u8;
        (r, g, b)
    };
    let (br, bg, bb) = (
        (120.0 + phase * 135.0) as u8,
        (200.0 + phase * 55.0) as u8,
        255_u8,
    );

    // Outer subtle pulsing glow ring (1 px inset when dim, full rect at peak).
    let inset = if phase > 0.5 && !pressed { 0 } else { 1 };
    let fill_brush = CreateSolidBrush(rgb(r, g, b));
    let border_pen = CreatePen(PS_SOLID, if phase > 0.5 { 2 } else { 1 }, rgb(br, bg, bb));

    let old_brush = SelectObject(hdc, fill_brush.into());
    let old_pen = SelectObject(hdc, border_pen.into());
    let _ = RoundRect(
        hdc,
        rc.left + inset,
        rc.top + inset,
        rc.right - inset,
        rc.bottom - inset,
        10,
        10,
    );
    let _ = SelectObject(hdc, old_brush);
    let _ = SelectObject(hdc, old_pen);
    let _ = DeleteObject(fill_brush.into());
    let _ = DeleteObject(border_pen.into());

    // Pulsing indicator dot + crisp white bold label.
    let old_font = SelectObject(hdc, font.into());
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, rgb(255, 255, 255));
    let mut text_rc = RECT {
        left: rc.left,
        top: rc.top + i32::from(pressed),
        right: rc.right,
        bottom: rc.bottom + i32::from(pressed),
    };
    let label = if phase > 0.45 {
        "● Requisitos"
    } else {
        "○ Requisitos"
    };
    let mut wide: Vec<u16> = label.encode_utf16().collect();
    let _ = DrawTextW(
        hdc,
        &mut wide,
        &mut text_rc,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    let _ = SelectObject(hdc, old_font);
}

#[inline]
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn resolve_panel_dir(raw: &str) -> PathBuf {
    let p = PathBuf::from(if raw.is_empty() { "Clips" } else { raw });
    if p.is_absolute() {
        return p;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.join(p);
        }
    }
    p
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

fn create_ui_font(face: &str, height_px: i32, weight: i32) -> HFONT {
    let wide: Vec<u16> = face.encode_utf16().chain(Some(0)).collect();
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
            PCWSTR(wide.as_ptr()),
        )
    }
}

fn set_window_text(hwnd: HWND, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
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
