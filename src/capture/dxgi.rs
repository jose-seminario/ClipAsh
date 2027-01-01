//! DXGI Desktop Duplication backend (pull-based at target FPS, zero yellow border — Spec v3.1).

use super::{is_hdr_format, CaptureError, CapturedFrame};
use crate::clock::{MasterClock, QpcTicks};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput6,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::HMONITOR;

/// Metadata describing the GPU adapter used for capture (for `encoder_profile.json` keying).
#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub luid_low: u32,
    pub luid_high: i32,
    pub description: String,
}

/// Zero-copy DXGI Desktop Duplication session pinned to one monitor.
pub struct DxgiCapture {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_info: AdapterInfo,
    duplication: IDXGIOutputDuplication,
    last_frame: ID3D11Texture2D,
    has_frame: bool,
    pub width: u32,
    pub height: u32,
}

impl DxgiCapture {
    /// Opens DXGI Desktop Duplication on `monitor_index` (or primary output `0` if `None`).
    pub fn new(monitor_index: Option<u32>) -> std::result::Result<Self, CaptureError> {
        let target_idx = monitor_index.unwrap_or(0);
        let (adapter, output1, adapter_info, _, _, _, out_fmt) =
            find_output_with_monitor(target_idx)?;
        if is_hdr_format(out_fmt) {
            return Err(CaptureError::HdrNotSupported(out_fmt));
        }

        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )?;
        }
        let device = device_opt.expect("D3D11CreateDevice returned None device");
        let context = context_opt.expect("D3D11CreateDevice returned None context");

        // Enable multithread protection for sharing the D3D11 device with Media Foundation.
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let duplication = unsafe { output1.DuplicateOutput(&device)? };
        let dupl_desc = unsafe { duplication.GetDesc() };
        let width = dupl_desc.ModeDesc.Width;
        let height = dupl_desc.ModeDesc.Height;

        if is_hdr_format(dupl_desc.ModeDesc.Format) {
            return Err(CaptureError::HdrNotSupported(dupl_desc.ModeDesc.Format));
        }

        let frame_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut last_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            device.CreateTexture2D(&frame_desc, None, Some(&mut last_opt))?;
        }
        let last_frame = last_opt.expect("CreateTexture2D(BGRA8) returned None");

        Ok(Self {
            device,
            context,
            adapter_info,
            duplication,
            last_frame,
            has_frame: false,
            width,
            height,
        })
    }

    /// Acquires the next desktop frame if updated within `timeout_ms`.
    ///
    /// Returns `Ok(None)` on timeout or cursor-only updates so the CFR pacer can reuse
    /// [`Self::last_texture`].
    pub fn acquire_frame(
        &mut self,
        clock: &MasterClock,
        timeout_ms: u32,
    ) -> std::result::Result<Option<CapturedFrame>, CaptureError> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource_opt: Option<IDXGIResource> = None;

        let res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource_opt)
        };
        if let Err(err) = res {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            if code == DXGI_ERROR_ACCESS_LOST {
                return Err(CaptureError::AccessLost);
            }
            if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
                return Err(CaptureError::DeviceRemoved(err.to_string()));
            }
            return Err(CaptureError::Win32(err));
        }

        let Some(resource) = resource_opt else {
            let _ = unsafe { self.duplication.ReleaseFrame() };
            return Ok(None);
        };

        // Cursor-only update has `LastPresentTime == 0`.
        if info.LastPresentTime == 0 {
            let _ = unsafe { self.duplication.ReleaseFrame() };
            return Ok(None);
        }

        let tex_res = resource.cast::<ID3D11Texture2D>();
        let tex = match tex_res {
            Ok(t) => t,
            Err(e) => {
                let _ = unsafe { self.duplication.ReleaseFrame() };
                return Err(CaptureError::Win32(e));
            }
        };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            tex.GetDesc(&mut desc);
        }
        if is_hdr_format(desc.Format) {
            let _ = unsafe { self.duplication.ReleaseFrame() };
            return Err(CaptureError::HdrNotSupported(desc.Format));
        }
        if desc.Width != self.width || desc.Height != self.height {
            let _ = unsafe { self.duplication.ReleaseFrame() };
            return Err(CaptureError::AccessLost);
        }

        // GPU-to-GPU copy into persistent texture, then immediately release DXGI frame.
        unsafe {
            self.context.CopyResource(&self.last_frame, &tex);
            let _ = self.duplication.ReleaseFrame();
        }
        self.has_frame = true;

        let qpc_hns = clock.qpc_to_hns(QpcTicks(info.LastPresentTime));
        Ok(Some(CapturedFrame {
            texture: self.last_frame.clone(),
            qpc_hns,
            width: self.width,
            height: self.height,
        }))
    }

    /// Returns the most recently captured `BGRA8` texture (if any frame was acquired).
    pub fn last_texture(&self) -> Option<ID3D11Texture2D> {
        if self.has_frame {
            Some(self.last_frame.clone())
        } else {
            None
        }
    }
}

/// Returns `(adapter, output1, adapter_info, hmonitor, width, height, format)` for `target_idx`.
#[allow(clippy::type_complexity)]
pub fn find_output_with_monitor(
    target_idx: u32,
) -> std::result::Result<
    (
        IDXGIAdapter1,
        IDXGIOutput1,
        AdapterInfo,
        HMONITOR,
        u32,
        u32,
        DXGI_FORMAT,
    ),
    CaptureError,
> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut seen = 0_u32;
    let mut adapter_idx = 0_u32;

    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        let mut output_idx = 0_u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            output_idx += 1;
            if seen == target_idx {
                let output1: IDXGIOutput1 = output.cast()?;
                let out_desc = unsafe { output.GetDesc()? };
                let width = (out_desc.DesktopCoordinates.right - out_desc.DesktopCoordinates.left)
                    .max(0) as u32;
                let height = (out_desc.DesktopCoordinates.bottom - out_desc.DesktopCoordinates.top)
                    .max(0) as u32;
                let mode_fmt = detect_output_hdr_format(&output1);
                let desc = unsafe { adapter.GetDesc1()? };
                let end = desc
                    .Description
                    .iter()
                    .position(|&u| u == 0)
                    .unwrap_or(desc.Description.len());
                let info = AdapterInfo {
                    luid_low: desc.AdapterLuid.LowPart,
                    luid_high: desc.AdapterLuid.HighPart,
                    description: String::from_utf16_lossy(&desc.Description[..end]),
                };
                return Ok((
                    adapter,
                    output1,
                    info,
                    out_desc.Monitor,
                    width,
                    height,
                    mode_fmt,
                ));
            }
            seen += 1;
        }
    }

    // Fallback: return error if monitor index does not exist.
    Err(CaptureError::Win32(windows::core::Error::from_hresult(
        windows::Win32::Foundation::E_INVALIDARG,
    )))
}

/// Checks `IDXGIOutput6::GetDesc1()` for active HDR color spaces (PQ G2084 / scRGB linear G10)
/// so both WGC and DXGI enforce Spec v3.1 V2 option (b) reliably before creating surfaces.
fn detect_output_hdr_format(output1: &IDXGIOutput1) -> DXGI_FORMAT {
    if let Ok(output6) = output1.cast::<IDXGIOutput6>() {
        if let Ok(desc1) = unsafe { output6.GetDesc1() } {
            if desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                return DXGI_FORMAT_R10G10B10A2_UNORM;
            }
            if desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709 {
                return DXGI_FORMAT_R16G16B16A16_FLOAT;
            }
        }
    }
    DXGI_FORMAT_B8G8R8A8_UNORM
}

/// Resolves a Win32 `HMONITOR` handle (`isize`) to its zero-based global DXGI output index.
pub fn monitor_index_from_hmonitor(target_hmon: isize) -> Option<u32> {
    if target_hmon == 0 {
        return None;
    }
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    let mut seen = 0_u32;
    let mut adapter_idx = 0_u32;

    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        let mut output_idx = 0_u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            output_idx += 1;
            if let Ok(desc) = unsafe { output.GetDesc() } {
                if desc.Monitor.0 as isize == target_hmon {
                    return Some(seen);
                }
            }
            seen += 1;
        }
    }
    None
}
