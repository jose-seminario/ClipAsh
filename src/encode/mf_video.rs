//! Media Foundation Hardware Video Encoder MFT (NVIDIA NVENC / AMD VCN / Intel QSV).
//!
//! Single API covering H.264 and HEVC zero-copy from D3D11 `NV12` GPU textures with 0 B-frames
//! (`PTS == DTS`), 1-second GOP, and Annex-B -> AVCC/HVCC length-prefixed output.

use super::pack_u64;
use crate::buffer::{EncodedPacket, VideoCodec, VideoTrackConfig};
use crate::clock::{HnsTimestamp, HNS_PER_SEC};
use crate::muxer::split_annex_b_nalus;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH264VProfile_High, CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateSample, MFMediaType_Video, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoPrimaries_BT709, MFVideoTransFunc_709, MFVideoTransferMatrix_BT709,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_PRIMARIES,
    MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

/// Hardware MFT video encoder operating zero-copy on D3D11 `NV12` textures.
pub struct MfVideoEncoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_mgr: IMFDXGIDeviceManager,
    mft_provides_samples: bool,
    output_buf_size: u32,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    frame_duration_hns: i64,
    sps_list: Vec<Vec<u8>>,
    pps_list: Vec<Vec<u8>>,
    vps_list: Vec<Vec<u8>>,
    pending_inputs: VecDeque<(IMFSample, HnsTimestamp)>,
    pending_timestamps: VecDeque<HnsTimestamp>,
    need_input_credits: usize,
}

impl MfVideoEncoder {
    /// Checks whether a hardware encoder MFT exists for `codec` (lazy probe helper).
    pub fn probe_hardware_codec(codec: VideoCodec) -> bool {
        let subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let flags = MFT_ENUM_FLAG_HARDWARE.0
            | MFT_ENUM_FLAG_SYNCMFT.0
            | MFT_ENUM_FLAG_ASYNCMFT.0
            | MFT_ENUM_FLAG_SORTANDFILTER.0;

        let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        let ok = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG(flags),
                None,
                Some(&output_info),
                &mut raw_ptr,
                &mut count,
            )
            .is_ok()
        };
        if !raw_ptr.is_null() {
            unsafe {
                let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
                for item in slice {
                    let _ = item.take();
                }
                CoTaskMemFree(Some(raw_ptr as *const _));
            }
        }
        ok && count > 0
    }

    /// Creates and configures a hardware MFT encoder bound to `d3d11_device`.
    pub fn new(
        d3d11_device: &ID3D11Device,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        let subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };
        let mft = activate_hardware_encoder(subtype)?;

        // Unlock async hardware MFT if needed.
        let mut is_async = false;
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                is_async = true;
                let _ = unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
            }
        }

        // Bind D3D11 device manager for zero-copy VRAM encoding.
        let mut reset_token: u32 = 0;
        let mut dxgi_mgr_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr_opt)?;
        }
        let dxgi_mgr = dxgi_mgr_opt.expect("MFCreateDXGIDeviceManager returned None");
        unsafe {
            dxgi_mgr.ResetDevice(d3d11_device, reset_token)?;
            let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize);
        }

        // Configure static ICodecAPI properties before locking media types.
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let vbr_mode = eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32;
            let cbr_mode = eAVEncCommonRateControlMode_CBR.0 as u32;
            unsafe {
                if codec_api
                    .SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(vbr_mode),
                    )
                    .is_err()
                {
                    let _ = codec_api.SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(cbr_mode),
                    );
                }
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(bitrate_bps),
                );
                let max_bps = bitrate_bps.saturating_mul(3) / 2;
                let _ =
                    codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
                let _ = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps.max(1)));
                let _ = codec_api.SetValue(
                    &CODECAPI_AVEncMPVDefaultBPictureCount,
                    &VARIANT::from(0_u32),
                );
                // Balance quality vs real-time throughput so HEVC and high-FPS (120/144/240)
                // never fall behind on mid-range GPUs (at 45–250 Mbps, 45–90 is visually peak).
                let qvs: u32 = match (codec, fps) {
                    (VideoCodec::H264, 0..=60) => 90,
                    (VideoCodec::H264, _) => 70,
                    (VideoCodec::Hevc, 0..=60) => 70,
                    (VideoCodec::Hevc, _) => 45,
                };
                let _ =
                    codec_api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(qvs));
                let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
        }

        // Mandatory order for H.264/HEVC MFTs: OutputType FIRST, then InputType.
        let out_type = unsafe { MFCreateMediaType()? };
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            if codec == VideoCodec::H264 {
                // High Profile (8x8 DCT + CABAC) for maximum detail retention & DaVinci Resolve.
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32);
            }
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            let _ = out_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = out_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = out_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            mft.SetOutputType(0, &out_type, 0)?;
        }

        let in_type = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            let _ = in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            mft.SetInputType(0, &in_type, 0)?;
        }

        let out_info = unsafe { mft.GetOutputStreamInfo(0)? };
        let prov_flags =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let mft_provides_samples = (out_info.dwFlags & prov_flags) != 0;
        let output_buf_size = out_info.cbSize.max(1024 * 1024);

        let mut sps_list = Vec::new();
        let mut pps_list = Vec::new();
        let mut vps_list = Vec::new();
        if let Ok(cur_out) = unsafe { mft.GetOutputCurrentType(0) } {
            if let Ok(blob_len) = unsafe { cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
                if blob_len > 0 {
                    let mut blob = vec![0_u8; blob_len as usize];
                    if unsafe { cur_out.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None) }
                        .is_ok()
                    {
                        extract_param_sets(
                            codec,
                            &blob,
                            &mut vps_list,
                            &mut sps_list,
                            &mut pps_list,
                        );
                    }
                }
            }
        }

        let event_gen = if is_async {
            mft.cast::<IMFMediaEventGenerator>().ok()
        } else {
            None
        };

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let frame_duration_hns = HNS_PER_SEC / i64::from(fps.max(1));
        Ok(Self {
            mft,
            event_gen,
            _dxgi_mgr: dxgi_mgr,
            mft_provides_samples,
            output_buf_size,
            codec,
            width,
            height,
            fps,
            frame_duration_hns,
            sps_list,
            pps_list,
            vps_list,
            pending_inputs: VecDeque::new(),
            pending_timestamps: VecDeque::new(),
            need_input_credits: 0,
        })
    }

    /// Returns `true` once SPS/PPS (and VPS for HEVC) have been captured for MP4 muxing.
    pub fn has_codec_headers(&self) -> bool {
        match self.codec {
            VideoCodec::H264 => !self.sps_list.is_empty() && !self.pps_list.is_empty(),
            VideoCodec::Hevc => {
                !self.vps_list.is_empty() && !self.sps_list.is_empty() && !self.pps_list.is_empty()
            }
        }
    }

    /// Builds the [`VideoTrackConfig`] needed by `RingManager` and the ISO-BMFF muxer.
    pub fn track_config(&self) -> VideoTrackConfig {
        VideoTrackConfig {
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps: self.fps,
            sps_list: self.sps_list.clone(),
            pps_list: self.pps_list.clone(),
            vps_list: self.vps_list.clone(),
        }
    }

    /// Encodes a GPU `NV12` texture zero-copy and returns any completed video packets.
    pub fn encode_frame(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        qpc_hns: HnsTimestamp,
    ) -> Result<Vec<EncodedPacket>> {
        let buffer =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_texture, 0, false)? };
        let sample = unsafe { MFCreateSample()? };
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(qpc_hns.as_hns())?;
            sample.SetSampleDuration(self.frame_duration_hns)?;
        }

        let mut packets = Vec::new();
        if let Some(ev_gen) = self.event_gen.clone() {
            // Keep bounded queue to avoid unbounded VRAM growth if encoder falls behind.
            if self.pending_inputs.len() >= 4 {
                self.pending_inputs.pop_front();
            }
            self.pending_inputs.push_back((sample, qpc_hns));

            // Non-blocking event drain before feeding new input.
            self.drain_async_events(&ev_gen, &mut packets)?;

            while self.need_input_credits > 0 {
                let Some((next_sample, ts)) = self.pending_inputs.pop_front() else {
                    break;
                };
                self.need_input_credits -= 1;
                if unsafe { self.mft.ProcessInput(0, &next_sample, 0) }.is_ok() {
                    self.pending_timestamps.push_back(ts);
                }
            }

            // Second non-blocking drain pulls any output produced immediately by `ProcessInput`.
            self.drain_async_events(&ev_gen, &mut packets)?;
        } else {
            unsafe {
                self.mft.ProcessInput(0, &sample, 0)?;
            }
            self.pending_timestamps.push_back(qpc_hns);
            while let Some(pkt) = self.pull_one_output()? {
                packets.push(pkt);
            }
        }

        Ok(packets)
    }

    fn drain_async_events(
        &mut self,
        ev_gen: &IMFMediaEventGenerator,
        packets: &mut Vec<EncodedPacket>,
    ) -> Result<()> {
        loop {
            match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let ev_type = unsafe { event.GetType()? };
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_credits += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) = self.pull_one_output()? {
                            packets.push(pkt);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn pull_one_output(&mut self) -> Result<Option<EncodedPacket>> {
        let mut status: u32 = 0;
        let provided_sample = if self.mft_provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample()? };
            let b = unsafe {
                windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer(self.output_buf_size)?
            };
            unsafe { s.AddBuffer(&b)? };
            Some(s)
        };
        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(provided_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];

        let hr = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };
        if let Err(err) = hr {
            // Release any caller-provided sample cleanly.
            let _ = unsafe { ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _ = unsafe { ManuallyDrop::take(&mut out_buf[0].pEvents) };
            if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(None);
            }
            return Err(err);
        }

        let _ = unsafe { ManuallyDrop::take(&mut out_buf[0].pEvents) };
        let Some(sample) = (unsafe { ManuallyDrop::take(&mut out_buf[0].pSample) }) else {
            return Ok(None);
        };

        let sample_time = unsafe { sample.GetSampleTime() }.ok().map(HnsTimestamp);
        let qpc_hns = self
            .pending_timestamps
            .pop_front()
            .or(sample_time)
            .unwrap_or(HnsTimestamp(0));

        let buf = unsafe { sample.ConvertToContiguousBuffer()? };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe {
            buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
        }
        let raw = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec();
        unsafe {
            let _ = buf.Unlock();
        }

        let (payload, is_keyframe) = self.process_annex_b_sample(&raw);
        if payload.is_empty() {
            return Ok(None);
        }

        Ok(Some(EncodedPacket {
            qpc_hns,
            duration_hns: self.frame_duration_hns,
            is_keyframe,
            data: Arc::from(payload),
        }))
    }

    fn process_annex_b_sample(&mut self, raw: &[u8]) -> (Vec<u8>, bool) {
        let mut out = Vec::with_capacity(raw.len());
        let mut is_keyframe = false;

        for nalu in split_annex_b_nalus(raw) {
            match self.codec {
                VideoCodec::H264 => {
                    let nal_type = nalu[0] & 0x1F;
                    match nal_type {
                        7 => {
                            if self.sps_list.is_empty() {
                                self.sps_list.push(nalu.to_vec());
                            }
                            continue;
                        }
                        8 => {
                            if self.pps_list.is_empty() {
                                self.pps_list.push(nalu.to_vec());
                            }
                            continue;
                        }
                        9 => continue, // AUD
                        5 => is_keyframe = true,
                        _ => {}
                    }
                }
                VideoCodec::Hevc => {
                    if nalu.len() < 2 {
                        continue;
                    }
                    let nal_type = (nalu[0] >> 1) & 0x3F;
                    match nal_type {
                        32 => {
                            if self.vps_list.is_empty() {
                                self.vps_list.push(nalu.to_vec());
                            }
                            continue;
                        }
                        33 => {
                            if self.sps_list.is_empty() {
                                self.sps_list.push(nalu.to_vec());
                            }
                            continue;
                        }
                        34 => {
                            if self.pps_list.is_empty() {
                                self.pps_list.push(nalu.to_vec());
                            }
                            continue;
                        }
                        35 => continue, // AUD
                        19..=21 => is_keyframe = true,
                        _ => {}
                    }
                }
            }
            out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            out.extend_from_slice(nalu);
        }

        (out, is_keyframe)
    }
}

fn extract_param_sets(
    codec: VideoCodec,
    blob: &[u8],
    vps_list: &mut Vec<Vec<u8>>,
    sps_list: &mut Vec<Vec<u8>>,
    pps_list: &mut Vec<Vec<u8>>,
) {
    for nalu in split_annex_b_nalus(blob) {
        match codec {
            VideoCodec::H264 => match nalu[0] & 0x1F {
                7 if sps_list.is_empty() => sps_list.push(nalu.to_vec()),
                8 if pps_list.is_empty() => pps_list.push(nalu.to_vec()),
                _ => {}
            },
            VideoCodec::Hevc if nalu.len() >= 2 => match (nalu[0] >> 1) & 0x3F {
                32 if vps_list.is_empty() => vps_list.push(nalu.to_vec()),
                33 if sps_list.is_empty() => sps_list.push(nalu.to_vec()),
                34 if pps_list.is_empty() => pps_list.push(nalu.to_vec()),
                _ => {}
            },
            _ => {}
        }
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        self.pending_inputs.clear();
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

fn activate_hardware_encoder(subtype: windows::core::GUID) -> Result<IMFTransform> {
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let flags = MFT_ENUM_FLAG_HARDWARE.0
        | MFT_ENUM_FLAG_SYNCMFT.0
        | MFT_ENUM_FLAG_ASYNCMFT.0
        | MFT_ENUM_FLAG_SORTANDFILTER.0;

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG(flags),
            None,
            Some(&output_info),
            &mut raw_ptr,
            &mut count,
        )?;
    }

    let mut activates = Vec::new();
    if !raw_ptr.is_null() {
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
            for item in slice {
                if let Some(a) = item.take() {
                    activates.push(a);
                }
            }
            CoTaskMemFree(Some(raw_ptr as *const _));
        }
    }

    for activate in activates {
        if let Ok(mft) = unsafe { activate.ActivateObject::<IMFTransform>() } {
            return Ok(mft);
        }
    }

    Err(windows::core::Error::from_hresult(
        windows::Win32::Foundation::E_FAIL,
    ))
}
