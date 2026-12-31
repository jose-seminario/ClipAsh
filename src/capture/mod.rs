//! Video capture abstractions, OS build detection, and DXGI Desktop Duplication backend
//! (Spec v3.1: Section 2, V2 option (b), M4).

pub mod colorspace;
pub mod dxgi;

use crate::clock::HnsTimestamp;
use std::fmt;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};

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
