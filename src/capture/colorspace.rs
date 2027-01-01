//! GPU-side `BGRA8` (full-range RGB) -> `NV12` (BT.709 studio-range) conversion via
//! `ID3D11VideoProcessor` (zero-copy in VRAM).

use std::cell::Cell;
use std::mem::ManuallyDrop;
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};

/// Number of pooled `NV12` textures rotated round-robin so an async hardware MFT never reads a
/// surface while `VideoProcessorBlt` is overwriting it with a newer frame.
const NV12_POOL_SIZE: usize = 6;

/// Converts `BGRA8` textures to BT.709 `NV12` textures entirely on the GPU.
pub struct GpuColorConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next_slot: Cell<usize>,
    width: u32,
    height: u32,
}

impl GpuColorConverter {
    /// Creates a GPU color converter matching `width x height` at `fps`.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext = context.cast()?;

        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc)? };
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        // Input: full-range RGB (0-255).
        let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        // Output: BT.709 (bit 2 = 1) + studio nominal range 16-235 (bits 4..=5 = 1) => 0x14.
        let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x14 };
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output_cs);
        }

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SIZE);
        for _ in 0..NV12_POOL_SIZE {
            let mut nv12_tex: Option<ID3D11Texture2D> = None;
            unsafe {
                device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))?;
            }
            let nv12_texture = nv12_tex.expect("CreateTexture2D(NV12) returned None");

            let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &nv12_texture,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut out_view),
                )?;
            }
            let output_view = out_view.expect("CreateVideoProcessorOutputView returned None");
            nv12_pool.push((nv12_texture, output_view));
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            nv12_pool,
            next_slot: Cell::new(0),
            width,
            height,
        })
    }

    /// Returns the dimensions this converter was configured for.
    #[allow(dead_code)]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Converts an input `BGRA8` GPU texture into the next pooled `NV12` BT.709 GPU texture.
    pub fn convert(&self, bgra_input: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        let slot = self.next_slot.get();
        self.next_slot.set((slot + 1) % self.nv12_pool.len());
        let (nv12_texture, output_view) = &self.nv12_pool[slot];

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                bgra_input,
                &self.enumerator,
                &in_view_desc,
                Some(&mut in_view_opt),
            )?;
        }
        let in_view = in_view_opt.expect("CreateVideoProcessorInputView returned None");

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        }];

        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, output_view, 0, &streams)
        };
        // Release the single COM reference held inside `ManuallyDrop` (fixes 60/s GPU view leak).
        unsafe {
            let _ = ManuallyDrop::take(&mut streams[0].pInputSurface);
        }
        blt_res?;
        Ok(nv12_texture.clone())
    }
}
