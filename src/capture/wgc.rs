//! Windows Graphics Capture (WGC) backend for Windows 11 22H2+ (build >= 22621) and Optimus
//! fallback (Spec v3.1: Section 2, I1, V1, V3).
//!
//! Guards implemented:
//! - `IsBorderRequired = false` gated by `ApiInformation::IsPropertyPresent` (no yellow border).
//! - `MinUpdateInterval = 0.85 * target_period` as a compositor hint (I1).
//! - Initial stall guard discarding `SystemRelativeTime <= session_start_hns` or `0x0` frames.
//! - Zero-copy GPU surface extraction via `IDirect3DDxgiInterfaceAccess`.

use super::dxgi::{find_output_with_monitor, AdapterInfo};
use super::{is_hdr_format, CaptureError, CapturedFrame};
use crate::clock::{HnsTimestamp, MasterClock, HNS_PER_SEC};
use windows::core::{factory, Interface, HSTRING};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Zero-copy WGC display capture session pinned to one monitor.
pub struct WgcCapture {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_info: AdapterInfo,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    last_frame: ID3D11Texture2D,
    has_frame: bool,
    pub width: u32,
    pub height: u32,
    session_start_hns: HnsTimestamp,
    pub border_disabled: bool,
    pub min_update_interval_hns: i64,
    pub valid_frames_seen: u64,
    pub v1_first_delta_ms: Option<f64>,
}

impl WgcCapture {
    /// Starts a WGC monitor capture session on `monitor_index` (or primary `0` if `None`).
    pub fn new(
        monitor_index: Option<u32>,
        fps: u32,
        clock: &MasterClock,
    ) -> std::result::Result<Self, CaptureError> {
        let target_idx = monitor_index.unwrap_or(0);
        let (adapter, _output1, adapter_info, hmonitor, mode_width, mode_height, mode_fmt) =
            find_output_with_monitor(target_idx)?;

        if is_hdr_format(mode_fmt) {
            return Err(CaptureError::HdrNotSupported(mode_fmt));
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

        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let dxgi_device: IDXGIDevice = device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmonitor)? };
        let item_size = item.Size()?;
        let width = if item_size.Width > 0 {
            item_size.Width as u32
        } else {
            mode_width
        };
        let height = if item_size.Height > 0 {
            item_size.Height as u32
        } else {
            mode_height
        };

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            SizeInt32 {
                Width: width as i32,
                Height: height as i32,
            },
        )?;
        let session = frame_pool.CreateCaptureSession(&item)?;

        // Disable yellow capture border on Win11 22H2+ (build >= 22621).
        let border_disabled = ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IsBorderRequired"),
        )
        .unwrap_or(false)
            && session.SetIsBorderRequired(false).is_ok();

        // Hint DWM compositor to deliver slightly faster than the 60 Hz CFR pacer (I1).
        let target_period_hns = HNS_PER_SEC / i64::from(fps.max(1));
        let min_update_interval_hns = (target_period_hns as f64 * 0.85) as i64;
        if ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("MinUpdateInterval"),
        )
        .unwrap_or(false)
        {
            let _ = session.SetMinUpdateInterval(TimeSpan {
                Duration: min_update_interval_hns,
            });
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

        // Record `session_start_hns` right before StartCapture for the stall guard (I1).
        let session_start_hns = clock.now_hns()?;
        session.StartCapture()?;

        Ok(Self {
            device,
            context,
            adapter_info,
            _item: item,
            frame_pool,
            session,
            last_frame,
            has_frame: false,
            width,
            height,
            session_start_hns,
            border_disabled,
            min_update_interval_hns,
            valid_frames_seen: 0,
            v1_first_delta_ms: None,
        })
    }

    /// Drains pending WGC frames and copies the freshest valid texture into VRAM.
    ///
    /// Returns `Ok(None)` when no newer valid frame is queued so the CFR pacer reuses the last
    /// GPU texture cleanly.
    pub fn acquire_frame(
        &mut self,
        clock: &MasterClock,
    ) -> std::result::Result<Option<CapturedFrame>, CaptureError> {
        let mut latest_valid = None;

        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            let content_size = frame.ContentSize()?;
            if content_size.Width <= 0 || content_size.Height <= 0 {
                let _ = frame.Close();
                continue;
            }
            if content_size.Width as u32 != self.width || content_size.Height as u32 != self.height
            {
                let _ = frame.Close();
                return Err(CaptureError::AccessLost);
            }

            // Per Microsoft Learn (B4), `SystemRelativeTime` is ALREADY in 100 ns units (HNS).
            let sys_rel = HnsTimestamp(frame.SystemRelativeTime()?.Duration);
            if sys_rel <= self.session_start_hns {
                let _ = frame.Close();
                continue;
            }

            if let Some(prev) = latest_valid.replace((frame, sys_rel)) {
                let _ = prev.0.Close();
            }
        }

        let Some((frame, sys_rel)) = latest_valid else {
            return Ok(None);
        };

        let surface = frame.Surface()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            tex.GetDesc(&mut desc);
        }
        if is_hdr_format(desc.Format) {
            let _ = frame.Close();
            return Err(CaptureError::HdrNotSupported(desc.Format));
        }

        unsafe {
            self.context.CopyResource(&self.last_frame, &tex);
        }
        let _ = frame.Close();
        self.has_frame = true;
        self.valid_frames_seen += 1;

        if self.v1_first_delta_ms.is_none() {
            let now = clock.now_hns()?;
            self.v1_first_delta_ms = Some(now.delta_hns(sys_rel) as f64 / 10_000.0);
        }

        Ok(Some(CapturedFrame {
            texture: self.last_frame.clone(),
            qpc_hns: sys_rel,
            width: self.width,
            height: self.height,
        }))
    }

    /// Returns the most recently captured `BGRA8` texture (if any valid frame was received).
    pub fn last_texture(&self) -> Option<ID3D11Texture2D> {
        if self.has_frame {
            Some(self.last_frame.clone())
        } else {
            None
        }
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}
