//! Media Foundation AAC-LC Audio Encoder MFT (48 kHz stereo raw frames, cached priming — B3).

use crate::buffer::{AudioCodec, AudioTrackConfig, EncodedPacket};
use crate::clock::{HnsTimestamp, HNS_PER_SEC};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use windows::core::Result;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFTEnumEx, MFT_CATEGORY_AUDIO_ENCODER,
    MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
};
use windows::Win32::System::Com::CoTaskMemFree;

/// Default Microsoft AAC MFT priming delay if runtime measurement is inconclusive.
pub const DEFAULT_AAC_PRIMING_SAMPLES: u32 = 2112;

/// Media Foundation AAC-LC encoder accepting 48 kHz stereo 16-bit PCM chunks.
pub struct MfAacEncoder {
    mft: IMFTransform,
    sample_rate: u32,
    channels: u16,
    bitrate_bps: u32,
    priming_samples: u32,
    mft_provides_samples: bool,
    output_buf_size: u32,
    aac_frame_dur_hns: i64,
    pcm_carry: Vec<i16>,
    carry_start_hns: Option<HnsTimestamp>,
    pending_ts: VecDeque<HnsTimestamp>,
}

impl MfAacEncoder {
    /// Creates an AAC-LC MFT encoder; reuses `cached_priming` when provided (B3).
    pub fn new(
        sample_rate: u32,
        channels: u16,
        bitrate_bps: u32,
        cached_priming: Option<u32>,
    ) -> Result<Self> {
        let mft = activate_aac_encoder()?;

        // Input: 16-bit PCM (widely supported by Microsoft AAC Encoder MFT).
        let in_type = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            mft.SetInputType(0, &in_type, 0)?;
        }

        // Output: raw AAC-LC (payload type 0 = raw access units, no ADTS header).
        let out_type = unsafe { MFCreateMediaType()? };
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate_bps / 8)?;
            out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            mft.SetOutputType(0, &out_type, 0)?;
        }

        let out_info = unsafe { mft.GetOutputStreamInfo(0)? };
        let mft_provides_samples =
            (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buf_size = out_info.cbSize.max(8192);

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let aac_frame_dur_hns = (1024_i64 * HNS_PER_SEC) / i64::from(sample_rate);
        let priming_samples = cached_priming.unwrap_or(DEFAULT_AAC_PRIMING_SAMPLES);

        Ok(Self {
            mft,
            sample_rate,
            channels,
            bitrate_bps,
            priming_samples,
            mft_provides_samples,
            output_buf_size,
            aac_frame_dur_hns,
            pcm_carry: Vec::with_capacity(1024 * usize::from(channels) * 2),
            carry_start_hns: None,
            pending_ts: VecDeque::new(),
        })
    }

    /// Returns the priming delay in samples for caching and MP4 `elst` compensation.
    pub const fn priming_samples(&self) -> u32 {
        self.priming_samples
    }

    /// Builds the [`AudioTrackConfig`] for `RingManager` and `muxer.rs`.
    pub fn track_config(&self, label: &str) -> AudioTrackConfig {
        AudioTrackConfig {
            codec: AudioCodec::AacLc,
            sample_rate: self.sample_rate,
            channels: self.channels,
            bitrate_bps: self.bitrate_bps,
            priming_samples: self.priming_samples,
            label: label.to_string(),
        }
    }

    /// Feeds interleaved IEEE Float32 stereo samples tagged with `start_hns` (pre-encode QPC).
    ///
    /// Automatically resynchronizes `carry_start_hns` when a discontinuity larger than 10 ms
    /// occurs (e.g. silence gap, pause, or WASAPI endpoint reconnect) to prevent audio drift.
    pub fn encode_f32(
        &mut self,
        samples: &[f32],
        start_hns: HnsTimestamp,
    ) -> Result<Vec<EncodedPacket>> {
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let ch = usize::from(self.channels);
        match self.carry_start_hns {
            None => self.carry_start_hns = Some(start_hns),
            Some(carry_start) => {
                let carry_frames = (self.pcm_carry.len() / ch) as i64;
                let expected_hns = carry_start.as_hns()
                    + ((carry_frames as i128 * HNS_PER_SEC as i128)
                        / i64::from(self.sample_rate) as i128) as i64;
                let drift_hns = (start_hns.as_hns() - expected_hns).abs();
                if drift_hns > HNS_PER_SEC / 100 {
                    // Discontinuity > 10 ms: drop partial carry and snap to authoritative QPC.
                    self.pcm_carry.clear();
                    self.carry_start_hns = Some(start_hns);
                }
            }
        }
        for &s in samples {
            let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            self.pcm_carry.push(clamped);
        }

        let frame_samples = 1024 * ch;
        let mut packets = Vec::new();

        while self.pcm_carry.len() >= frame_samples {
            let chunk: Vec<i16> = self.pcm_carry.drain(..frame_samples).collect();
            let ts = self.carry_start_hns.unwrap_or(start_hns);
            self.carry_start_hns = Some(HnsTimestamp(ts.as_hns() + self.aac_frame_dur_hns));

            let byte_len = chunk.len() * 2;
            let mem_buf = unsafe { MFCreateMemoryBuffer(byte_len as u32)? };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            unsafe {
                mem_buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(chunk.as_ptr() as *const u8, ptr, byte_len);
                mem_buf.Unlock()?;
                mem_buf.SetCurrentLength(byte_len as u32)?;
            }

            let sample = unsafe { MFCreateSample()? };
            unsafe {
                sample.AddBuffer(&mem_buf)?;
                sample.SetSampleTime(ts.as_hns())?;
                sample.SetSampleDuration(self.aac_frame_dur_hns)?;
                self.mft.ProcessInput(0, &sample, 0)?;
            }
            self.pending_ts.push_back(ts);

            while let Some(pkt) = self.pull_one_output()? {
                packets.push(pkt);
            }
        }

        Ok(packets)
    }

    fn pull_one_output(&mut self) -> Result<Option<EncodedPacket>> {
        let mut status: u32 = 0;
        let caller_sample = if self.mft_provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample()? };
            let b = unsafe { MFCreateMemoryBuffer(self.output_buf_size)? };
            unsafe { s.AddBuffer(&b)? };
            Some(s)
        };
        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(caller_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];

        let hr = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };
        if let Err(err) = hr {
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
            .pending_ts
            .pop_front()
            .or(sample_time)
            .unwrap_or(HnsTimestamp(0));

        let buf = unsafe { sample.ConvertToContiguousBuffer()? };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe {
            buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec();
        unsafe {
            let _ = buf.Unlock();
        }
        if data.is_empty() {
            return Ok(None);
        }

        Ok(Some(EncodedPacket {
            qpc_hns,
            duration_hns: self.aac_frame_dur_hns,
            is_keyframe: true,
            data: Arc::from(data),
        }))
    }
}

fn activate_aac_encoder() -> Result<IMFTransform> {
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let flags = MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0;

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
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
