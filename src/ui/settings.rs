//! Pure Win32 native Dark Wine / Burgundy Settings & Control Panel (`CreateWindowExW` + DWM
//! dark titlebar + full Per-Monitor DPI scaling + owner-drawn rounded wine-red controls).
//!
//! Zero external GUI crates (`egui`/`winit`/`wgpu`/Electron). Destroys its HWNDs on close so
//! background recording consumes 0 extra RAM and 0% CPU while ClipAsh lives in the System Tray.

use crate::config::{parse_hotkey, CaptureMode, Config, QualityPreset, VideoCodecPref};
use crate::diagnostics::run_requirements_scan;
use crate::ui::load_app_icon;
use crate::ui::tray::{open_folder, TrayCommand};
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse,
    EndPaint, FillRect, GetDC, GetDeviceCaps, InvalidateRect, ReleaseDC, RoundRect, SelectObject,
    SetBkColor, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_BOLD, FW_NORMAL,
    FW_SEMIBOLD, HBRUSH, HDC, HFONT, LOGPIXELSX, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    TRANSPARENT,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_SELECTED};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumChildWindows, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, IsWindow, KillTimer, LoadCursorW, MessageBoxW,
    RegisterClassW, SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowTextW,
    ShowWindow, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_OWNERDRAW, CBS_DROPDOWNLIST,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CW_USEDEFAULT, ES_AUTOHSCROLL, ES_AUTOVSCROLL,
    ES_MULTILINE, ES_NUMBER, ES_READONLY, GWLP_USERDATA, ICON_BIG, ICON_SMALL, IDC_ARROW,
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MSG, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_DRAWITEM, WM_KEYDOWN, WM_PAINT, WM_SETFONT, WM_SETICON, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
};

// --- Dark Wine / Burgundy Palette ---
const BG_WINDOW: COLORREF = rgb(22, 10, 15); // #160A0F
const BG_CARD: COLORREF = rgb(36, 15, 23); // #240F17
const BG_INPUT: COLORREF = rgb(48, 20, 31); // #30141F
const BORDER_CARD: COLORREF = rgb(98, 32, 52); // #622034
const WINE_PRIMARY: COLORREF = rgb(142, 22, 56); // #8E1638
const WINE_PRIMARY_PRESSED: COLORREF = rgb(104, 14, 40); // #680E28
const WINE_PRIMARY_BORDER: COLORREF = rgb(214, 62, 102); // #D63E66
const WINE_SECONDARY: COLORREF = rgb(54, 22, 34); // #361622
const WINE_SECONDARY_PRESSED: COLORREF = rgb(78, 30, 48); // #4E1E30
const WINE_SECONDARY_BORDER: COLORREF = rgb(134, 48, 74); // #86304A
const CAPTION_WINE: COLORREF = rgb(30, 12, 19); // #1E0C13
const TEXT_PRIMARY: COLORREF = rgb(248, 238, 241); // #F8EEF1
const TEXT_SUBTLE: COLORREF = rgb(216, 178, 190); // #D8B2BE

// Control IDs
const ID_CMB_MODE: usize = 2001;
const ID_BTN_PICK_HOTKEY: usize = 2002;
const ID_EDT_DURATION: usize = 2003;
const ID_CMB_FPS: usize = 2004;
const ID_CMB_QUALITY: usize = 2005;
const ID_CMB_CODEC: usize = 2006;
const ID_EDT_VBITRATE: usize = 2007;
const ID_CHK_MIC: usize = 2008;
const ID_CHK_FREEZE: usize = 2009;
const ID_LBL_MIC: usize = 2015;
const ID_LBL_FREEZE: usize = 2016;
const SS_NOTIFY_STYLE: u32 = 0x0100;
const ID_EDT_OUTDIR: usize = 2010;
const ID_BTN_BROWSE_DIR: usize = 2011;
const ID_BTN_DUR_15: usize = 2012;
const ID_BTN_DUR_30: usize = 2013;
const ID_BTN_DUR_60: usize = 2014;

const ID_BTN_SAVE_CLIP: usize = 2101;
const ID_BTN_DISCORD: usize = 2102;
const ID_BTN_OPEN_DIR: usize = 2103;
const ID_BTN_APPLY: usize = 2104;
const ID_BTN_HIDE: usize = 2105;
const ID_BTN_REQUIREMENTS: usize = 2106;

const ID_REQ_BTN_RESCAN: usize = 2201;
const ID_REQ_BTN_CLOSE: usize = 2202;
const ID_REQ_EDT_REPORT: usize = 2203;

const ID_TIMER_PULSE: usize = 3001;
const PULSE_INTERVAL_MS: u32 = 45;

const BST_CHECKED_VAL: usize = 1;
const BST_UNCHECKED_VAL: usize = 0;

struct SettingsPanelState {
    tx: Sender<TrayCommand>,
    config_path: PathBuf,
    dpi: i32,
    brush_bg: HBRUSH,
    brush_card: HBRUSH,
    brush_input: HBRUSH,
    font_regular: HFONT,
    font_semibold: HFONT,
    font_bold: HFONT,
    font_small: HFONT,
    cmb_mode: HWND,
    btn_hotkey: HWND,
    current_hotkey: String,
    capturing_hotkey: bool,
    edt_duration: HWND,
    cmb_fps: HWND,
    cmb_quality: HWND,
    cmb_codec: HWND,
    edt_vbitrate: HWND,
    chk_mic: HWND,
    chk_freeze: HWND,
    edt_outdir: HWND,
    btn_req: HWND,
    req_hwnd: Option<HWND>,
    pulse_tick: u32,
    card1_rect: RECT,
    card2_rect: RECT,
}

struct RequirementsDialogState {
    output_dir: PathBuf,
    brush_bg: HBRUSH,
    brush_input: HBRUSH,
    font_regular: HFONT,
    font_bold: HFONT,
    font_mono: HFONT,
    lbl_status: HWND,
    edt_report: HWND,
    scan_count: u32,
}

/// Intercepts key presses from the tray thread's message loop while the user is choosing a new
/// hotkey ("PRESIONA LA TECLA A ELEGIR..."). Returns `true` if the message was consumed.
pub fn try_consume_hotkey_capture(settings_hwnd: Option<HWND>, msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    let Some(hwnd) = settings_hwnd else {
        return false;
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsPanelState };
    if ptr.is_null() {
        return false;
    }
    let st = unsafe { &mut *ptr };
    if !st.capturing_hotkey {
        return false;
    }

    let vk = (msg.wParam.0 & 0xFFFF) as u16;
    if is_modifier_vk(vk) {
        return true;
    }

    if vk == VK_ESCAPE.0 {
        st.capturing_hotkey = false;
        set_window_text(
            st.btn_hotkey,
            &format_hotkey_button_label(&st.current_hotkey),
        );
        unsafe {
            let _ = InvalidateRect(Some(st.btn_hotkey), None, false);
        }
        return true;
    }

    let down = |k: u16| (unsafe { GetKeyState(i32::from(k)) } as u16 & 0x8000) != 0;
    let ctrl = down(VK_CONTROL.0);
    let alt = down(VK_MENU.0);
    let shift = down(VK_SHIFT.0);
    let win = down(VK_LWIN.0) || down(VK_RWIN.0);

    let Some(candidate) = format_captured_hotkey(vk, ctrl, alt, shift, win) else {
        show_msg(
            hwnd,
            "ClipAsh — Tecla no soportada",
            "Usa F1–F24, Numpad0–9, Insert, Home, End, PageUp, PageDown, Pause, PrintScreen, o una letra/número con Ctrl, Alt o Shift.",
            true,
        );
        return true;
    };

    if let Err(err) = parse_hotkey(&candidate) {
        show_msg(
            hwnd,
            "ClipAsh — Atajo requiere modificador",
            &format!(
                "\"{candidate}\" no se puede usar sola ({err}).\nCombínala con Ctrl, Alt o Shift, o presiona F1–F24 / Numpad."
            ),
            true,
        );
        return true;
    }

    st.capturing_hotkey = false;
    st.current_hotkey = candidate.clone();
    set_window_text(st.btn_hotkey, &format!("{candidate}  (Guardado ✓)"));
    unsafe {
        let _ = InvalidateRect(Some(st.btn_hotkey), None, false);
    }

    if !save_form_to_config(hwnd, st, true) {
        persist_single_config_update(&st.config_path, |cfg| {
            cfg.hotkey = candidate.clone();
        });
    }
    true
}

/// Opens (or brings to front if already open) the DPI-scaled Dark Wine ClipAsh control panel.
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
        hIcon: load_app_icon(false),
        hCursor: cursor,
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

    let dpi = query_system_dpi();
    let s = |px: i32| scale_px(px, dpi);

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("ClipAsh — Panel de Control"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            s(596),
            s(614),
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }) else {
        return;
    };
    apply_dark_wine_titlebar(hwnd);
    apply_window_icons(hwnd);

    let brush_bg = unsafe { CreateSolidBrush(BG_WINDOW) };
    let brush_card = unsafe { CreateSolidBrush(BG_CARD) };
    let brush_input = unsafe { CreateSolidBrush(BG_INPUT) };

    let font_regular = create_ui_font("Segoe UI", s(15), FW_NORMAL.0 as i32);
    let font_semibold = create_ui_font("Segoe UI", s(15), FW_SEMIBOLD.0 as i32);
    let font_bold = create_ui_font("Segoe UI", s(20), FW_BOLD.0 as i32);
    let font_small = create_ui_font("Segoe UI", s(13), FW_NORMAL.0 as i32);

    // Header
    let lbl_title = create_ctrl(
        hwnd,
        w!("STATIC"),
        "ClipAsh · Instant Replay Pro",
        0,
        s(22),
        s(14),
        s(536),
        s(28),
        0,
    );
    let lbl_sub = create_ctrl(
        hwnd,
        w!("STATIC"),
        "NVENC 1:1 · Cero bloat · Cerrar esta ventana deja ClipAsh en la bandeja.",
        0,
        s(22),
        s(42),
        s(536),
        s(20),
        0,
    );

    // Card 1: Quick actions
    let card1_rect = RECT {
        left: s(18),
        top: s(70),
        right: s(562),
        bottom: s(140),
    };
    let lbl_sec1 = create_ctrl(
        hwnd,
        w!("STATIC"),
        "ACCIONES RÁPIDAS",
        0,
        s(32),
        s(78),
        s(260),
        s(18),
        0,
    );
    let _ = create_owner_btn(
        hwnd,
        "Guardar Clip Ahora",
        s(32),
        s(98),
        s(170),
        s(32),
        ID_BTN_SAVE_CLIP,
    );
    let _ = create_owner_btn(
        hwnd,
        "Discord (<10 MB)",
        s(210),
        s(98),
        s(164),
        s(32),
        ID_BTN_DISCORD,
    );
    let _ = create_owner_btn(
        hwnd,
        "Abrir Carpeta Clips",
        s(382),
        s(98),
        s(166),
        s(32),
        ID_BTN_OPEN_DIR,
    );

    // Card 2: Settings
    let card2_rect = RECT {
        left: s(18),
        top: s(152),
        right: s(562),
        bottom: s(506),
    };
    let lbl_sec2 = create_ctrl(
        hwnd,
        w!("STATIC"),
        "CONFIGURACIÓN DE GRABACIÓN",
        0,
        s(32),
        s(162),
        s(320),
        s(18),
        0,
    );

    // Row 1: Mode
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Modo de captura:",
        0,
        s(32),
        s(192),
        s(170),
        s(22),
        0,
    );
    let cmb_mode = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        s(208),
        s(188),
        s(340),
        s(140),
        ID_CMB_MODE,
    );
    combo_add(cmb_mode, "Automático (solo juegos)");
    combo_add(cmb_mode, "Siempre activo (escritorio + juegos)");
    combo_add(cmb_mode, "En pausa");
    combo_set_sel(
        cmb_mode,
        match cfg.mode {
            CaptureMode::Auto => 0,
            CaptureMode::AlwaysOn => 1,
            CaptureMode::Paused => 2,
        },
    );

    // Row 2: Hotkey capture button
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Tecla para guardar:",
        0,
        s(32),
        s(230),
        s(170),
        s(22),
        0,
    );
    let btn_hotkey = create_owner_btn(
        hwnd,
        &format_hotkey_button_label(&cfg.hotkey),
        s(208),
        s(225),
        s(340),
        s(30),
        ID_BTN_PICK_HOTKEY,
    );

    // Row 3: "Los últimos ___ segundos" + presets
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Grabar los últimos:",
        0,
        s(32),
        s(268),
        s(170),
        s(22),
        0,
    );
    let edt_duration = create_edit(
        hwnd,
        &cfg.clip_duration_secs.to_string(),
        true,
        s(208),
        s(265),
        s(62),
        s(26),
        ID_EDT_DURATION,
    );
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "segundos (5–120)",
        0,
        s(278),
        s(268),
        s(132),
        s(22),
        0,
    );
    let _ = create_owner_btn(hwnd, "15s", s(418), s(264), s(40), s(28), ID_BTN_DUR_15);
    let _ = create_owner_btn(hwnd, "30s", s(463), s(264), s(40), s(28), ID_BTN_DUR_30);
    let _ = create_owner_btn(hwnd, "60s", s(508), s(264), s(40), s(28), ID_BTN_DUR_60);

    // Row 4: Quality preset (including DaVinci Resolve Color Grading!)
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Perfil de calidad:",
        0,
        s(32),
        s(306),
        s(170),
        s(22),
        0,
    );
    let cmb_quality = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        s(208),
        s(302),
        s(340),
        s(180),
        ID_CMB_QUALITY,
    );
    combo_add(cmb_quality, "DaVinci Resolve (Color Grading · Máx)");
    combo_add(cmb_quality, "TikTok HD (Subida Directa · Nitidez)");
    combo_add(cmb_quality, "Ultra (Máxima Calidad · 50–120 Mbps)");
    combo_add(cmb_quality, "Equilibrado (25–75 Mbps)");
    combo_set_sel(
        cmb_quality,
        match cfg.quality_preset {
            QualityPreset::DavinciGrading => 0,
            QualityPreset::TiktokHd => 1,
            QualityPreset::Ultra => 2,
            QualityPreset::Balanced => 3,
        },
    );

    // Row 5: FPS + Codec + Optional Manual Bitrate
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "FPS / Códec / Mbps:",
        0,
        s(32),
        s(344),
        s(170),
        s(22),
        0,
    );
    let cmb_fps = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        s(208),
        s(340),
        s(94),
        s(180),
        ID_CMB_FPS,
    );
    combo_add(cmb_fps, "30 FPS");
    combo_add(cmb_fps, "60 FPS");
    combo_add(cmb_fps, "120 FPS");
    combo_add(cmb_fps, "144 FPS");
    combo_add(cmb_fps, "240 FPS");
    combo_set_sel(
        cmb_fps,
        match cfg.fps {
            30 => 0,
            120 => 2,
            144 => 3,
            240 => 4,
            _ => 1,
        },
    );

    let cmb_codec = create_ctrl(
        hwnd,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0,
        s(308),
        s(340),
        s(140),
        s(120),
        ID_CMB_CODEC,
    );
    combo_add(cmb_codec, "Auto (Óptimo)");
    combo_add(cmb_codec, "H.264 High (AVC)");
    combo_add(cmb_codec, "HEVC (H.265)");
    combo_set_sel(
        cmb_codec,
        match cfg.video_codec {
            VideoCodecPref::Auto => 0,
            VideoCodecPref::H264 => 1,
            VideoCodecPref::Hevc => 2,
        },
    );

    let vbit_str = cfg
        .video_bitrate_mbps
        .map(|v| v.to_string())
        .unwrap_or_default();
    let edt_vbitrate = create_edit(
        hwnd,
        &vbit_str,
        true,
        s(456),
        s(340),
        s(52),
        s(26),
        ID_EDT_VBITRATE,
    );
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Mbps",
        0,
        s(512),
        s(344),
        s(40),
        s(22),
        0,
    );

    // Row 6: Output Folder + Browse button
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Dónde guardar clips:",
        0,
        s(32),
        s(382),
        s(170),
        s(22),
        0,
    );
    let edt_outdir = create_edit(
        hwnd,
        &cfg.output_dir.to_string_lossy(),
        false,
        s(208),
        s(379),
        s(244),
        s(26),
        ID_EDT_OUTDIR,
    );
    let _ = create_owner_btn(
        hwnd,
        "Elegir...",
        s(458),
        s(378),
        s(90),
        s(28),
        ID_BTN_BROWSE_DIR,
    );

    // Row 7 & 8: Checkboxes (box-only control + clickable bright STATIC label so Windows
    // visual styles NEVER paint black text on our dark-wine card background!)
    let chk_mic = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
        s(32),
        s(420),
        s(18),
        s(20),
        ID_CHK_MIC,
    );
    set_checked(chk_mic, cfg.record_mic);
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Grabar micrófono en pista separada (48 kHz AAC-LC)",
        SS_NOTIFY_STYLE,
        s(56),
        s(420),
        s(492),
        s(22),
        ID_LBL_MIC,
    );

    let chk_freeze = create_ctrl(
        hwnd,
        w!("BUTTON"),
        "",
        (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
        s(32),
        s(448),
        s(18),
        s(20),
        ID_CHK_FREEZE,
    );
    set_checked(chk_freeze, cfg.freeze_on_occlusion);
    let _ = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Congelar búfer al hacer Alt+Tab / minimizar (0% GPU)",
        SS_NOTIFY_STYLE,
        s(56),
        s(448),
        s(492),
        s(22),
        ID_LBL_FREEZE,
    );

    let lbl_tip = create_ctrl(
        hwnd,
        w!("STATIC"),
        "TikTok: usa 60 FPS · DaVinci slow-mo/filtros: 60–240 FPS (bitrate auto escala).",
        0,
        s(32),
        s(476),
        s(516),
        s(20),
        0,
    );

    // Bottom bar
    let btn_req = create_owner_btn(
        hwnd,
        "Requisitos",
        s(18),
        s(522),
        s(154),
        s(38),
        ID_BTN_REQUIREMENTS,
    );
    let _ = create_owner_btn(
        hwnd,
        "Guardar Ajustes",
        s(242),
        s(522),
        s(152),
        s(38),
        ID_BTN_APPLY,
    );
    let _ = create_owner_btn(
        hwnd,
        "Ocultar en Bandeja",
        s(402),
        s(522),
        s(160),
        s(38),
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
        for sub in [lbl_sub, lbl_sec1, lbl_sec2, lbl_tip] {
            let _ = SendMessageW(
                sub,
                WM_SETFONT,
                Some(WPARAM(font_small.0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }

    let state = Box::new(SettingsPanelState {
        tx,
        config_path,
        dpi,
        brush_bg,
        brush_card,
        brush_input,
        font_regular,
        font_semibold,
        font_bold,
        font_small,
        cmb_mode,
        btn_hotkey,
        current_hotkey: cfg.hotkey,
        capturing_hotkey: false,
        edt_duration,
        cmb_fps,
        cmb_quality,
        cmb_codec,
        edt_vbitrate,
        chk_mic,
        chk_freeze,
        edt_outdir,
        btn_req,
        req_hwnd: None,
        pulse_tick: 0,
        card1_rect,
        card2_rect,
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

/// Opens (or brings to front) the clean, minimal Requirements window (only `OK` / `FALTA`).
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
        hIcon: load_app_icon(false),
        hCursor: cursor,
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let dpi = query_system_dpi();
    let s = |px: i32| scale_px(px, dpi);

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("ClipAsh — Requisitos"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            s(560),
            s(440),
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }) else {
        return;
    };
    apply_dark_wine_titlebar(hwnd);
    apply_window_icons(hwnd);

    let brush_bg = unsafe { CreateSolidBrush(BG_WINDOW) };
    let brush_input = unsafe { CreateSolidBrush(BG_CARD) };
    let font_regular = create_ui_font("Segoe UI", s(15), FW_SEMIBOLD.0 as i32);
    let font_bold = create_ui_font("Segoe UI", s(17), FW_BOLD.0 as i32);
    let font_mono = create_ui_font("Consolas", s(15), FW_NORMAL.0 as i32);

    let lbl_status = create_ctrl(
        hwnd,
        w!("STATIC"),
        "Analizando...",
        0,
        s(20),
        s(14),
        s(504),
        s(26),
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
        s(20),
        s(46),
        s(504),
        s(290),
        ID_REQ_EDT_REPORT,
    );

    let _ = create_owner_btn(
        hwnd,
        "Re-Analizar",
        s(20),
        s(350),
        s(146),
        s(36),
        ID_REQ_BTN_RESCAN,
    );
    let _ = create_owner_btn(
        hwnd,
        "Cerrar",
        s(404),
        s(350),
        s(120),
        s(36),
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
        brush_bg,
        brush_input,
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

    set_window_text(st.lbl_status, "Analizando...");
    let report = run_requirements_scan(&st.output_dir);
    let faltan = report.missing_count + report.warning_count;
    let badge = if faltan == 0 {
        format!("Requisitos: TODO OK  (#{})", st.scan_count)
    } else {
        format!("Requisitos: FALTA ({faltan})  (#{})", st.scan_count)
    };
    set_window_text(st.lbl_status, &badge);
    set_window_text(st.edt_report, &report.format_crlf());
}

unsafe extern "system" fn req_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RequirementsDialogState;
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !ptr.is_null() {
                let st = &*ptr;
                let _ = FillRect(hdc, &ps.rcPaint, st.brush_bg);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RequirementsDialogState;
            if !ptr.is_null() {
                let st = &*ptr;
                let hdc = HDC(wparam.0 as *mut _);
                let ctrl = HWND(lparam.0 as *mut _);
                let _ = SetTextColor(hdc, TEXT_PRIMARY);
                if ctrl == st.edt_report {
                    let _ = SetBkColor(hdc, BG_CARD);
                    return LRESULT(st.brush_input.0 as isize);
                }
                let _ = SetBkColor(hdc, BG_WINDOW);
                return LRESULT(st.brush_bg.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLOREDIT => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RequirementsDialogState;
            if !ptr.is_null() {
                let st = &*ptr;
                let hdc = HDC(wparam.0 as *mut _);
                let _ = SetTextColor(hdc, TEXT_PRIMARY);
                let _ = SetBkColor(hdc, BG_CARD);
                return LRESULT(st.brush_input.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DRAWITEM => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RequirementsDialogState;
            let dis_ptr = lparam.0 as *const DRAWITEMSTRUCT;
            if !ptr.is_null() && !dis_ptr.is_null() {
                let st = &*ptr;
                let dis = &*dis_ptr;
                let is_primary = wparam.0 == ID_REQ_BTN_RESCAN;
                draw_wine_button(dis, st.font_regular, BG_WINDOW, is_primary, false);
                return LRESULT(1);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            match id {
                ID_REQ_BTN_RESCAN => refresh_requirements_dialog(hwnd),
                ID_REQ_BTN_CLOSE => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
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
                for b in [st.brush_bg, st.brush_input] {
                    if !b.is_invalid() {
                        let _ = DeleteObject(b.into());
                    }
                }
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
        WM_PAINT => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsPanelState;
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !ptr.is_null() {
                let st = &*ptr;
                let _ = FillRect(hdc, &ps.rcPaint, st.brush_bg);
                let pen = CreatePen(PS_SOLID, 1, BORDER_CARD);
                let old_brush = SelectObject(hdc, st.brush_card.into());
                let old_pen = SelectObject(hdc, pen.into());
                let r = scale_px(10, st.dpi);
                let _ = RoundRect(
                    hdc,
                    st.card1_rect.left,
                    st.card1_rect.top,
                    st.card1_rect.right,
                    st.card1_rect.bottom,
                    r,
                    r,
                );
                let _ = RoundRect(
                    hdc,
                    st.card2_rect.left,
                    st.card2_rect.top,
                    st.card2_rect.right,
                    st.card2_rect.bottom,
                    r,
                    r,
                );
                let _ = SelectObject(hdc, old_brush);
                let _ = SelectObject(hdc, old_pen);
                let _ = DeleteObject(pen.into());
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsPanelState;
            if !ptr.is_null() {
                let st = &*ptr;
                let hdc = HDC(wparam.0 as *mut _);
                let ctrl = HWND(lparam.0 as *mut _);
                let mut rc = RECT::default();
                let in_card = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(ctrl, &mut rc)
                    .is_ok()
                    && {
                        let mut pt = windows::Win32::Foundation::POINT {
                            x: rc.left,
                            y: rc.top,
                        };
                        let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                        pt.y >= st.card1_rect.top && pt.y <= st.card2_rect.bottom
                    };
                let _ = SetTextColor(hdc, if in_card { TEXT_PRIMARY } else { TEXT_SUBTLE });
                if in_card {
                    let _ = SetBkColor(hdc, BG_CARD);
                    return LRESULT(st.brush_card.0 as isize);
                }
                let _ = SetBkColor(hdc, BG_WINDOW);
                return LRESULT(st.brush_bg.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsPanelState;
            if !ptr.is_null() {
                let st = &*ptr;
                let hdc = HDC(wparam.0 as *mut _);
                let _ = SetTextColor(hdc, TEXT_PRIMARY);
                let _ = SetBkColor(hdc, BG_INPUT);
                return LRESULT(st.brush_input.0 as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER if wparam.0 == ID_TIMER_PULSE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsPanelState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                st.pulse_tick = st.pulse_tick.wrapping_add(1);
                let _ = InvalidateRect(Some(st.btn_req), None, false);
            }
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsPanelState;
            let dis_ptr = lparam.0 as *const DRAWITEMSTRUCT;
            if !ptr.is_null() && !dis_ptr.is_null() {
                let st = &*ptr;
                let dis = &*dis_ptr;
                if wparam.0 == ID_BTN_REQUIREMENTS {
                    draw_pulsing_requirements_button(dis, st.pulse_tick, st.font_semibold);
                } else {
                    let on_window_bg = matches!(wparam.0, ID_BTN_APPLY | ID_BTN_HIDE);
                    let parent_bg = if on_window_bg { BG_WINDOW } else { BG_CARD };
                    let is_primary = matches!(wparam.0, ID_BTN_SAVE_CLIP | ID_BTN_APPLY)
                        || (wparam.0 == ID_BTN_PICK_HOTKEY && st.capturing_hotkey);
                    let highlight = wparam.0 == ID_BTN_PICK_HOTKEY && st.capturing_hotkey;
                    draw_wine_button(dis, st.font_semibold, parent_bg, is_primary, highlight);
                }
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
                    ID_BTN_PICK_HOTKEY => {
                        st.capturing_hotkey = !st.capturing_hotkey;
                        if st.capturing_hotkey {
                            set_window_text(st.btn_hotkey, "PRESIONA LA TECLA A ELEGIR... (Esc)");
                            let _ = SetFocus(Some(st.btn_hotkey));
                        } else {
                            set_window_text(
                                st.btn_hotkey,
                                &format_hotkey_button_label(&st.current_hotkey),
                            );
                        }
                        let _ = InvalidateRect(Some(st.btn_hotkey), None, false);
                    }
                    ID_BTN_DUR_15 => {
                        set_window_text(st.edt_duration, "15");
                        let _ = save_form_to_config(hwnd, st, true);
                    }
                    ID_BTN_DUR_30 => {
                        set_window_text(st.edt_duration, "30");
                        let _ = save_form_to_config(hwnd, st, true);
                    }
                    ID_BTN_DUR_60 => {
                        set_window_text(st.edt_duration, "60");
                        let _ = save_form_to_config(hwnd, st, true);
                    }
                    ID_CHK_MIC | ID_CHK_FREEZE => {
                        let _ = save_form_to_config(hwnd, st, true);
                    }
                    ID_LBL_MIC => {
                        let next = !is_checked(st.chk_mic);
                        set_checked(st.chk_mic, next);
                        let _ = save_form_to_config(hwnd, st, true);
                    }
                    ID_LBL_FREEZE => {
                        let next = !is_checked(st.chk_freeze);
                        set_checked(st.chk_freeze, next);
                        let _ = save_form_to_config(hwnd, st, true);
                    }
                    ID_CMB_MODE | ID_CMB_FPS | ID_CMB_QUALITY | ID_CMB_CODEC => {
                        if ((wparam.0 >> 16) & 0xFFFF) == 1 {
                            let _ = save_form_to_config(hwnd, st, true);
                        }
                    }
                    ID_BTN_BROWSE_DIR => {
                        if let Some(chosen) = pick_folder_dialog(hwnd) {
                            let display = chosen.to_string_lossy().to_string();
                            set_window_text(st.edt_outdir, &display);
                            let _ = save_form_to_config(hwnd, st, true);
                        }
                    }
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
                        let _ = save_form_to_config(hwnd, st, false);
                    }
                    ID_BTN_HIDE => {
                        let _ = save_form_to_config(hwnd, st, true);
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsPanelState;
            if !ptr.is_null() {
                let _ = save_form_to_config(hwnd, &*ptr, true);
            }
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
                for b in [st.brush_bg, st.brush_card, st.brush_input] {
                    if !b.is_invalid() {
                        let _ = DeleteObject(b.into());
                    }
                }
                for f in [
                    st.font_regular,
                    st.font_semibold,
                    st.font_bold,
                    st.font_small,
                ] {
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

/// Sets both large (taskbar/Alt+Tab) and small (titlebar) icons on a Win32 window.
fn apply_window_icons(hwnd: HWND) {
    let icon_big = load_app_icon(false);
    let icon_small = load_app_icon(true);
    unsafe {
        let _ = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(icon_big.0 as isize)),
        );
        let _ = SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(icon_small.0 as isize)),
        );
    }
}

/// Applies native Windows 11 dark-wine titlebar & burgundy border via `dwmapi!DwmSetWindowAttribute`.
fn apply_dark_wine_titlebar(hwnd: HWND) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    let dark_mode: i32 = 1;
    let caption = CAPTION_WINE.0;
    let border = WINE_PRIMARY.0;
    let text = TEXT_PRIMARY.0;
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, 20, &dark_mode as *const _ as *const c_void, 4);
        let _ = DwmSetWindowAttribute(hwnd, 35, &caption as *const _ as *const c_void, 4);
        let _ = DwmSetWindowAttribute(hwnd, 34, &border as *const _ as *const c_void, 4);
        let _ = DwmSetWindowAttribute(hwnd, 36, &text as *const _ as *const c_void, 4);
    }
}

fn query_system_dpi() -> i32 {
    unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return 96;
        }
        let dpi = GetDeviceCaps(Some(hdc), LOGPIXELSX);
        let _ = ReleaseDC(None, hdc);
        dpi.clamp(96, 288)
    }
}

#[inline]
const fn scale_px(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

/// Opens the native modern Windows folder chooser (`IFileOpenDialog` + `FOS_PICKFOLDERS`).
fn pick_folder_dialog(owner: HWND) -> Option<PathBuf> {
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()? };
    unsafe {
        let opts = dialog.GetOptions().unwrap_or_default();
        let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        let _ = dialog.SetTitle(w!("Elegir carpeta donde se guardarán los clips"));
        if dialog.Show(Some(owner)).is_err() {
            return None;
        }
        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let chosen = pwstr.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(pwstr.0 as *const _));
        chosen
    }
}

fn format_hotkey_button_label(hotkey: &str) -> String {
    format!("{hotkey}  —  Cambiar tecla")
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        v if v == VK_CONTROL.0
            || v == VK_LCONTROL.0
            || v == VK_RCONTROL.0
            || v == VK_SHIFT.0
            || v == VK_LSHIFT.0
            || v == VK_RSHIFT.0
            || v == VK_MENU.0
            || v == VK_LMENU.0
            || v == VK_RMENU.0
            || v == VK_LWIN.0
            || v == VK_RWIN.0
    )
}

/// Converts a captured Win32 virtual key + modifier state into a `config.toml` hotkey string.
pub fn format_captured_hotkey(
    vk: u16,
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
) -> Option<String> {
    let key_name: String = if (0x70..=0x87).contains(&vk) {
        format!("F{}", (vk - 0x70) + 1)
    } else if (0x60..=0x69).contains(&vk) {
        format!("Numpad{}", vk - 0x60)
    } else if (b'A' as u16..=b'Z' as u16).contains(&vk) || (b'0' as u16..=b'9' as u16).contains(&vk)
    {
        ((vk as u8) as char).to_string()
    } else {
        match vk {
            0x2D => "Insert".to_string(),
            0x2E => "Delete".to_string(),
            0x24 => "Home".to_string(),
            0x23 => "End".to_string(),
            0x21 => "PageUp".to_string(),
            0x22 => "PageDown".to_string(),
            0x13 => "Pause".to_string(),
            0x2C => "PrintScreen".to_string(),
            0x91 => "ScrollLock".to_string(),
            _ => return None,
        }
    };

    let mut parts = Vec::with_capacity(5);
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if win {
        parts.push("Win");
    }
    parts.push(&key_name);
    Some(parts.join("+"))
}

fn persist_single_config_update(config_path: &Path, mutate: impl FnOnce(&mut Config)) {
    let mut cfg = fs::read_to_string(config_path)
        .ok()
        .and_then(|s| Config::from_toml_str(&s).ok())
        .unwrap_or_default();
    mutate(&mut cfg);
    let _ = cfg.save_atomic(config_path);
}

/// Renders a rounded dark-wine / burgundy button with crisp high-contrast white text.
unsafe fn draw_wine_button(
    dis: &DRAWITEMSTRUCT,
    font: HFONT,
    parent_bg: COLORREF,
    is_primary: bool,
    highlight_capture: bool,
) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;

    let clear_brush = CreateSolidBrush(parent_bg);
    let _ = FillRect(hdc, &rc, clear_brush);
    let _ = DeleteObject(clear_brush.into());

    let (fill, border) = if highlight_capture {
        (rgb(186, 30, 68), rgb(255, 160, 185))
    } else if is_primary {
        if pressed {
            (WINE_PRIMARY_PRESSED, WINE_PRIMARY_BORDER)
        } else {
            (WINE_PRIMARY, WINE_PRIMARY_BORDER)
        }
    } else if pressed {
        (WINE_SECONDARY_PRESSED, WINE_PRIMARY_BORDER)
    } else {
        (WINE_SECONDARY, WINE_SECONDARY_BORDER)
    };

    let fill_brush = CreateSolidBrush(fill);
    let border_pen = CreatePen(PS_SOLID, 1, border);
    let old_brush = SelectObject(hdc, fill_brush.into());
    let old_pen = SelectObject(hdc, border_pen.into());
    let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, 8, 8);
    let _ = SelectObject(hdc, old_brush);
    let _ = SelectObject(hdc, old_pen);
    let _ = DeleteObject(fill_brush.into());
    let _ = DeleteObject(border_pen.into());

    let text = read_window_text(dis.hwndItem);
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let old_font = SelectObject(hdc, font.into());
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, TEXT_PRIMARY);
    let mut text_rc = RECT {
        left: rc.left + 6,
        top: rc.top + i32::from(pressed),
        right: rc.right - 6,
        bottom: rc.bottom + i32::from(pressed),
    };
    let _ = DrawTextW(
        hdc,
        &mut wide,
        &mut text_rc,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    let _ = SelectObject(hdc, old_font);
}

/// Renders the smooth pulsing crimson / wine-red "Requisitos" button using pure Win32 GDI.
unsafe fn draw_pulsing_requirements_button(dis: &DRAWITEMSTRUCT, tick: u32, font: HFONT) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;

    let bg_brush = CreateSolidBrush(BG_WINDOW);
    let _ = FillRect(hdc, &rc, bg_brush);
    let _ = DeleteObject(bg_brush.into());

    let phase = (f64::from(tick) * 0.16).sin() * 0.5 + 0.5;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;

    let (r, g, b) = if pressed {
        (108_u8, 12_u8, 36_u8)
    } else {
        // Pulses smoothly between deep wine (#8A1230) and radiant crimson (#DE2A57).
        let r = (138.0 + phase * 84.0) as u8;
        let g = (18.0 + phase * 24.0) as u8;
        let b = (48.0 + phase * 39.0) as u8;
        (r, g, b)
    };
    let (br, bg, bb) = (
        255_u8,
        (100.0 + phase * 90.0) as u8,
        (135.0 + phase * 80.0) as u8,
    );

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

    // Paint a crisp glowing pulsing indicator dot via GDI Ellipse (avoids Unicode O fallback).
    let h = (rc.bottom - rc.top).max(1);
    let dot_d = (h / 4).clamp(7, 12);
    let dot_x = rc.left + (h / 2).clamp(14, 24);
    let dot_y = rc.top + (h - dot_d) / 2 + i32::from(pressed);
    let dot_col = rgb(
        255,
        (170.0 + phase * 85.0) as u8,
        (190.0 + phase * 65.0) as u8,
    );
    let dot_brush = CreateSolidBrush(dot_col);
    let dot_pen = CreatePen(PS_SOLID, 1, dot_col);
    let ob = SelectObject(hdc, dot_brush.into());
    let op = SelectObject(hdc, dot_pen.into());
    let _ = Ellipse(hdc, dot_x, dot_y, dot_x + dot_d, dot_y + dot_d);
    let _ = SelectObject(hdc, ob);
    let _ = SelectObject(hdc, op);
    let _ = DeleteObject(dot_brush.into());
    let _ = DeleteObject(dot_pen.into());

    let old_font = SelectObject(hdc, font.into());
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, rgb(255, 255, 255));
    let mut text_rc = RECT {
        left: rc.left + dot_d + 8,
        top: rc.top + i32::from(pressed),
        right: rc.right,
        bottom: rc.bottom + i32::from(pressed),
    };
    let mut wide: Vec<u16> = "Requisitos".encode_utf16().collect();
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

fn save_form_to_config(hwnd: HWND, st: &SettingsPanelState, silent: bool) -> bool {
    let mut base = fs::read_to_string(&st.config_path)
        .ok()
        .and_then(|s| Config::from_toml_str(&s).ok())
        .unwrap_or_default();

    base.mode = match combo_get_sel(st.cmb_mode) {
        1 => CaptureMode::AlwaysOn,
        2 => CaptureMode::Paused,
        _ => CaptureMode::Auto,
    };
    base.hotkey = st.current_hotkey.clone();

    let dur_txt = read_window_text(st.edt_duration);
    match dur_txt.trim().parse::<u32>() {
        Ok(d) => base.clip_duration_secs = d,
        Err(_) => {
            if !silent {
                show_msg(
                    hwnd,
                    "ClipAsh — Error",
                    "La duración debe ser un número entre 5 y 120 segundos.",
                    true,
                );
            }
            return false;
        }
    }

    base.quality_preset = match combo_get_sel(st.cmb_quality) {
        0 => QualityPreset::DavinciGrading,
        1 => QualityPreset::TiktokHd,
        3 => QualityPreset::Balanced,
        _ => QualityPreset::Ultra,
    };
    base.fps = match combo_get_sel(st.cmb_fps) {
        0 => 30,
        2 => 120,
        3 => 144,
        4 => 240,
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
                if !silent {
                    show_msg(
                        hwnd,
                        "ClipAsh — Error",
                        "El bitrate manual debe estar vacío (auto) o entre 5 y 150 Mbps.",
                        true,
                    );
                }
                return false;
            }
        }
    }

    let out_txt = read_window_text(st.edt_outdir);
    base.output_dir = PathBuf::from(out_txt.trim());
    base.record_mic = is_checked(st.chk_mic);
    base.freeze_on_occlusion = is_checked(st.chk_freeze);

    if let Err(err) = base.validate() {
        if !silent {
            show_msg(
                hwnd,
                "ClipAsh — Configuración inválida",
                &format!("{err}"),
                true,
            );
        }
        return false;
    }

    match base.save_atomic(&st.config_path) {
        Ok(()) => {
            if !silent {
                show_msg(
                    hwnd,
                    "ClipAsh",
                    "Ajustes guardados permanentemente en disco y aplicados en caliente.",
                    false,
                );
            }
            true
        }
        Err(e) => {
            if !silent {
                show_msg(
                    hwnd,
                    "ClipAsh — Error al escribir config.toml",
                    &format!("{e}"),
                    true,
                );
            }
            false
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
fn create_owner_btn(parent: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, id: usize) -> HWND {
    create_ctrl(
        parent,
        w!("BUTTON"),
        text,
        (BS_OWNERDRAW as u32) | WS_TABSTOP.0,
        x,
        y,
        w,
        h,
        id,
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_hotkeys_roundtrip_with_config_parser() {
        let f9 = format_captured_hotkey(0x78, true, false, true, false).unwrap();
        assert_eq!(f9, "Ctrl+Shift+F9");
        assert!(parse_hotkey(&f9).is_ok());

        let f10 = format_captured_hotkey(0x79, false, false, false, false).unwrap();
        assert_eq!(f10, "F10");
        assert!(parse_hotkey(&f10).is_ok());

        let np5 = format_captured_hotkey(0x65, false, true, false, false).unwrap();
        assert_eq!(np5, "Alt+Numpad5");
        assert!(parse_hotkey(&np5).is_ok());

        let key_c = format_captured_hotkey(u16::from(b'C'), true, false, false, false).unwrap();
        assert_eq!(key_c, "Ctrl+C");
        assert!(parse_hotkey(&key_c).is_ok());
    }
}
