//! Video capture abstractions, OS build detection, and DXGI Desktop Duplication backend
//! (Spec v3.1: Section 2, V2 option (b), M4).

pub mod colorspace;
pub mod dxgi;
pub mod wgc;

use crate::clock::{HnsTimestamp, MasterClock};
use dxgi::{AdapterInfo, DxgiCapture};
use std::fmt;
use wgc::WgcCapture;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};

/// Minimum Windows 11 22H2 build supporting borderless WGC (`IsBorderRequired = false`).
pub const WIN11_22H2_BUILD: u32 = 22621;

/// Preferred capture backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendPreference {
    Auto,
    Dxgi,
    Wgc,
}

/// Active OS-gated zero-copy capture backend (WGC on Win11 22H2+, DXGI otherwise).
pub enum CaptureBackend {
    Dxgi(DxgiCapture),
    Wgc(WgcCapture),
}

impl CaptureBackend {
    /// Opens the preferred backend, falling back from WGC to DXGI if WGC fails in `Auto` mode.
    pub fn open(
        pref: BackendPreference,
        os_build: u32,
        monitor_index: Option<u32>,
        fps: u32,
        clock: &MasterClock,
    ) -> std::result::Result<Self, CaptureError> {
        let want_wgc = match pref {
            BackendPreference::Wgc => true,
            BackendPreference::Dxgi => false,
            BackendPreference::Auto => os_build >= WIN11_22H2_BUILD,
        };
        if want_wgc {
            match WgcCapture::new(monitor_index, fps, clock) {
                Ok(w) => return Ok(Self::Wgc(w)),
                Err(CaptureError::HdrNotSupported(f)) => {
                    return Err(CaptureError::HdrNotSupported(f));
                }
                Err(e) if pref == BackendPreference::Wgc => return Err(e),
                Err(_) => {
                    // Graceful fallback to DXGI on Auto mode.
                }
            }
        }
        DxgiCapture::new(monitor_index).map(Self::Dxgi)
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Dxgi(_) => "DXGI",
            Self::Wgc(_) => "WGC",
        }
    }

    pub fn device(&self) -> &ID3D11Device {
        match self {
            Self::Dxgi(c) => &c.device,
            Self::Wgc(c) => &c.device,
        }
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        match self {
            Self::Dxgi(c) => &c.context,
            Self::Wgc(c) => &c.context,
        }
    }

    pub fn adapter_info(&self) -> &AdapterInfo {
        match self {
            Self::Dxgi(c) => &c.adapter_info,
            Self::Wgc(c) => &c.adapter_info,
        }
    }

    pub fn width(&self) -> u32 {
        match self {
            Self::Dxgi(c) => c.width,
            Self::Wgc(c) => c.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            Self::Dxgi(c) => c.height,
            Self::Wgc(c) => c.height,
        }
    }

    pub fn acquire_frame(
        &mut self,
        clock: &MasterClock,
        timeout_ms: u32,
    ) -> std::result::Result<Option<CapturedFrame>, CaptureError> {
        match self {
            Self::Dxgi(c) => c.acquire_frame(clock, timeout_ms),
            Self::Wgc(c) => c.acquire_frame(clock),
        }
    }

    pub fn last_texture(&self) -> Option<ID3D11Texture2D> {
        match self {
            Self::Dxgi(c) => c.last_texture(),
            Self::Wgc(c) => c.last_texture(),
        }
    }

    pub fn wgc_metrics(&self) -> Option<(bool, i64, u64, Option<f64>)> {
        match self {
            Self::Wgc(c) => Some((
                c.border_disabled,
                c.min_update_interval_hns,
                c.valid_frames_seen,
                c.v1_first_delta_ms,
            )),
            Self::Dxgi(_) => None,
        }
    }
}

/// Errors produced by the GPU capture layer.
#[derive(Debug)]
pub enum CaptureError {
    /// Monitor is running in HDR format (V2 option (b): pause with tray warning in V1).
    HdrNotSupported(DXGI_FORMAT),
    /// Desktop duplication session invalidated (resolution change, UAC, mode switch — M4).
    AccessLost,
    /// GPU device was removed/reset (driver update or TDR — M4).
    DeviceRemoved(String),
    /// Other Win32 / DXGI error.
    Win32(windows::core::Error),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HdrNotSupported(fmt) => write!(
                f,
                "HDR monitor detected ({fmt:?}): disable HDR in Windows Settings to capture"
            ),
            Self::AccessLost => f.write_str("DXGI desktop duplication access lost"),
            Self::DeviceRemoved(msg) => write!(f, "GPU device removed/reset: {msg}"),
            Self::Win32(err) => write!(f, "capture error: {err}"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<windows::core::Error> for CaptureError {
    fn from(err: windows::core::Error) -> Self {
        Self::Win32(err)
    }
}

/// Captured GPU frame (zero-copy `ID3D11Texture2D` in VRAM).
#[allow(dead_code)]
pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub qpc_hns: HnsTimestamp,
    pub width: u32,
    pub height: u32,
}

/// Returns `true` for scRGB FP16 or HDR10 10-bit surface formats.
pub fn is_hdr_format(format: DXGI_FORMAT) -> bool {
    format == DXGI_FORMAT_R16G16B16A16_FLOAT || format == DXGI_FORMAT_R10G10B10A2_UNORM
}

/// Queries the real Windows build number via `ntdll!RtlGetVersion` (unaffected by manifests).
pub fn windows_build_number() -> u32 {
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    #[repr(C)]
    struct OsVersionInfoW {
        os_version_info_size: u32,
        major_version: u32,
        minor_version: u32,
        build_number: u32,
        platform_id: u32,
        csd_version: [u16; 128],
    }

    type RtlGetVersionFn = unsafe extern "system" fn(*mut OsVersionInfoW) -> i32;

    // SAFETY: `RtlGetVersion` is always exported by `ntdll.dll` on Windows Vista+.
    unsafe {
        let Ok(ntdll) = GetModuleHandleW(w!("ntdll.dll")) else {
            return 0;
        };
        let Some(proc_addr) = GetProcAddress(ntdll, s!("RtlGetVersion")) else {
            return 0;
        };
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc_addr);
        let mut info = OsVersionInfoW {
            os_version_info_size: std::mem::size_of::<OsVersionInfoW>() as u32,
            major_version: 0,
            minor_version: 0,
            build_number: 0,
            platform_id: 0,
            csd_version: [0; 128],
        };
        if rtl_get_version(&mut info) == 0 {
            info.build_number
        } else {
            0
        }
    }
}
