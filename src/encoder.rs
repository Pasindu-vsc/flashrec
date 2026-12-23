//! Hardware video encode + (optional) AAC audio + fragmented-MP4 mux,
//! all through one Media Foundation sink writer.
//!
//! Video frames arrive as NV12 *GPU textures*; the pixels never touch system
//! memory. The vendor hardware MFT (NVENC / AMF / Quick Sync) is picked by
//! Media Foundation automatically.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use std::mem::ManuallyDrop;

use windows::core::{Interface, GUID, HSTRING};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};

use crate::util::Res;

#[derive(Clone)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub hevc: bool,
}

#[derive(Clone, Copy)]
pub struct AudioParams {
    pub sample_rate: u32,
    /// Always stereo on the encoder side.
    pub channels: u32,
}

pub struct Encoder {
    writer: Mutex<IMFSinkWriter>,
    video_stream: u32,
    audio_stream: Option<u32>,
    /// Timestamp (100 ns) of the last video frame / end of the last audio chunk written; for the log.
    last_video_hns: AtomicI64,
    last_audio_hns: AtomicI64,
    // Keep the device manager alive for as long as the writer lives.
    _mgr: IMFDXGIDeviceManager,
}

// The writer is only touched behind the mutex.
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

fn set_u32(a: &IMFAttributes, k: &GUID, v: u32) -> Res<()> {
    unsafe { a.SetUINT32(k, v)? };
    Ok(())
}

impl Encoder {
    pub fn new(device: &ID3D11Device, path: &str, v: &VideoParams, audio: Option<AudioParams>) -> Res<Self> {
        unsafe {
            // Let MF use our D3D11 device so textures go straight to the encoder.
            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.ok_or("no DXGI device manager")?;
            mgr.ResetDevice(device, token)?;

            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 8)?;
            let attrs = attrs.ok_or("no attributes")?;
            set_u32(&attrs, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            set_u32(&attrs, &MF_LOW_LATENCY, 1)?;
            // Do not let the writer stall the caller; we do our own back-pressure.
            set_u32(&attrs, &MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &mgr)?;
            // Fragmented MP4: the file stays playable even if the game/PC crashes.
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_FMPEG4)?;

            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

            // ---------- video ----------
            let out_t = video_type(v, false)?;
            let video_stream = writer.AddStream(&out_t)?;
            let in_t = video_type(v, true)?;

            // ---------- audio ----------
            let mut audio_stream = None;
            if let Some(a) = audio {
                let out_a = MFCreateMediaType()?;
                out_a.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                out_a.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                out_a.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                out_a.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, a.sample_rate)?;
                out_a.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, a.channels)?;
                out_a.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?; // 192 kbps
                out_a.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                let idx = writer.AddStream(&out_a)?;

                let in_a = MFCreateMediaType()?;
                in_a.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                in_a.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                in_a.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                in_a.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, a.sample_rate)?;
                in_a.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, a.channels)?;
                in_a.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, a.channels * 2)?;
                in_a.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, a.sample_rate * a.channels * 2)?;
                writer.SetInputMediaType(idx, &in_a, None)?;
                audio_stream = Some(idx);
            }

            writer.SetInputMediaType(video_stream, &in_t, None).map_err(|e| {
                format!(
                    "the hardware encoder rejected NV12 GPU input ({e}). \
                     Is a hardware H.264/HEVC encoder available (NVIDIA/AMD/Intel)?"
                )
            })?;

            crate::log::log(&format!("video encoder: {}", describe_encoder(&writer, video_stream)));
            crate::log::log(&format!("video pipeline: {}", describe_chain(&writer, video_stream)));
            tune_codec(&writer, video_stream, v);

            writer.BeginWriting()?;
            Ok(Self {
                writer: Mutex::new(writer),
                video_stream,
                audio_stream,
                last_video_hns: AtomicI64::new(0),
                last_audio_hns: AtomicI64::new(0),
                _mgr: mgr,
            })
        }
    }

    /// Queue one NV12 GPU frame.
    pub fn write_video(&self, sample: &IMFSample) -> Res<()> {
        let w = self.writer.lock().unwrap();
        unsafe {
            w.WriteSample(self.video_stream, sample)?;
            if let Ok(t) = sample.GetSampleTime() {
                self.last_video_hns.store(t, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Queue interleaved stereo i16 PCM at `ts_hns`.
    pub fn write_audio(&self, pcm: &[i16], ts_hns: i64, rate: u32) -> Res<()> {
        let Some(stream) = self.audio_stream else { return Ok(()) };
        if pcm.is_empty() {
            return Ok(());
        }
        let bytes = pcm.len() * 2;
        unsafe {
            let buf = MFCreateMemoryBuffer(bytes as u32)?;
            let mut p: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, p, bytes);
            buf.Unlock()?;
            buf.SetCurrentLength(bytes as u32)?;

            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(ts_hns)?;
            let frames = (pcm.len() / 2) as i64;
            s.SetSampleDuration(frames * 10_000_000 / rate as i64)?;

            let w = self.writer.lock().unwrap();
            w.WriteSample(stream, &s)?;
            self.last_audio_hns
                .store(ts_hns + frames * 10_000_000 / rate as i64, Ordering::Relaxed);
        }
        Ok(())
    }

    /// (samples received by the writer, samples the encoder has finished) for the video stream.
    pub fn video_counts(&self) -> Option<(u64, u64)> {
        let w = self.writer.lock().unwrap();
        let mut st = MF_SINK_WRITER_STATISTICS {
            cb: std::mem::size_of::<MF_SINK_WRITER_STATISTICS>() as u32,
            ..Default::default()
        };
        unsafe { w.GetStatistics(self.video_stream, &mut st).ok()? };
        Some((st.qwNumSamplesReceived, st.qwNumSamplesEncoded))
    }

    /// All sink-writer counters for the video stream, for the log.
    pub fn video_stats_text(&self) -> String {
        let w = self.writer.lock().unwrap();
        let mut st = MF_SINK_WRITER_STATISTICS {
            cb: std::mem::size_of::<MF_SINK_WRITER_STATISTICS>() as u32,
            ..Default::default()
        };
        if unsafe { w.GetStatistics(self.video_stream, &mut st) }.is_err() {
            return "statistics unavailable".into();
        }
        format!(
            "received {} encoded {} processed {} | sink requests {} | bytes queued {} processed {}",
            st.qwNumSamplesReceived,
            st.qwNumSamplesEncoded,
            st.qwNumSamplesProcessed,
            st.dwNumOutstandingSinkSampleRequests,
            st.dwByteCountQueued,
            st.qwByteCountProcessed
        )
    }

    /// How many video frames are inside the encoder pipeline right now (best effort, for display).
    pub fn video_in_flight(&self) -> Option<u32> {
        let (received, encoded) = self.video_counts()?;
        Some(received.saturating_sub(encoded) as u32)
    }

    /// (last video frame time, end of audio) in seconds, for the log.
    pub fn last_times_secs(&self) -> (f64, f64) {
        (
            self.last_video_hns.load(Ordering::Relaxed) as f64 / 1e7,
            self.last_audio_hns.load(Ordering::Relaxed) as f64 / 1e7,
        )
    }

    pub fn finalize(&self) -> Res<()> {
        let w = self.writer.lock().unwrap();
        unsafe { w.Finalize()? };
        Ok(())
    }
}

/// Wrap a GPU texture in a Media Foundation buffer (created once per ring slot). Every frame gets its OWN
/// sample object around this buffer, so a frame's timestamp can never be changed after it was queued.
pub fn buffer_from_texture(tex: &ID3D11Texture2D) -> Res<IMFMediaBuffer> {
    unsafe {
        let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
        // Some encoders require a valid length on surface buffers (NV12 = 12 bits/pixel).
        let mut d = Default::default();
        tex.GetDesc(&mut d);
        buf.SetCurrentLength(d.Width * d.Height * 3 / 2)?;
        Ok(buf)
    }
}

/// Every transform Media Foundation put between our frames and the file (a converter in front of the
/// encoder would explain slow, blocking writes).
unsafe fn describe_chain(writer: &IMFSinkWriter, stream: u32) -> String {
    let Ok(ex) = writer.cast::<IMFSinkWriterEx>() else {
        return "unavailable".into();
    };
    let mut parts = Vec::new();
    for i in 0..8u32 {
        let mut cat = GUID::zeroed();
        let mut t: Option<IMFTransform> = None;
        if ex.GetTransformForStream(stream, i, Some(&mut cat), &mut t).is_err() {
            break;
        }
        let kind = if cat == MFT_CATEGORY_VIDEO_ENCODER {
            "encoder"
        } else if cat == MFT_CATEGORY_VIDEO_PROCESSOR {
            "video processor"
        } else {
            "other"
        };
        let mut name = String::from("(unnamed)");
        if let Some(t) = t {
            if let Ok(a) = t.GetAttributes() {
                let mut pw = windows::core::PWSTR::null();
                let mut len = 0u32;
                if a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
                    .is_ok()
                    && !pw.is_null()
                {
                    name = pw.to_string().unwrap_or(name);
                    windows::Win32::System::Com::CoTaskMemFree(Some(pw.0 as *const _));
                }
            }
        }
        parts.push(format!("{name} [{kind}]"));
    }
    if parts.is_empty() {
        "none reported".into()
    } else {
        parts.join(" -> ")
    }
}

/// Which encoder did Media Foundation pick? (hardware / software, D3D-aware) - for the log.
unsafe fn describe_encoder(writer: &IMFSinkWriter, stream: u32) -> String {
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    if writer
        .GetServiceForStream(stream, &GUID::zeroed(), &IMFTransform::IID, &mut raw)
        .is_err()
        || raw.is_null()
    {
        return "unknown (could not query the encoder)".into();
    }
    let mft = IMFTransform::from_raw(raw);
    let Ok(attrs) = mft.GetAttributes() else {
        return "unknown (no attributes)".into();
    };
    let mut name = String::from("(unnamed)");
    let mut pw = windows::core::PWSTR::null();
    let mut len = 0u32;
    if attrs
        .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
        .is_ok()
        && !pw.is_null()
    {
        name = pw.to_string().unwrap_or(name);
        windows::Win32::System::Com::CoTaskMemFree(Some(pw.0 as *const _));
    }
    let flag = |k: &GUID| attrs.GetUINT32(k).map(|v| v != 0).unwrap_or(false);
    let num = |k: &GUID| {
        attrs
            .GetUINT32(k)
            .map(|v| format!("0x{v:x}"))
            .unwrap_or_else(|_| "-".into())
    };
    format!(
        "{name} (async {}, D3D11-aware {}, wants bind flags {}, usage {}, shared {})",
        flag(&MF_TRANSFORM_ASYNC),
        flag(&MF_SA_D3D11_AWARE),
        num(&MF_SA_D3D11_BINDFLAGS),
        num(&MF_SA_D3D11_USAGE),
        num(&MF_SA_D3D11_SHARED)
    )
}

unsafe fn video_type(v: &VideoParams, input: bool) -> Res<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    let sub = if input {
        MFVideoFormat_NV12
    } else if v.hevc {
        MFVideoFormat_HEVC
    } else {
        MFVideoFormat_H264
    };
    t.SetGUID(&MF_MT_SUBTYPE, &sub)?;
    if !input {
        t.SetUINT32(&MF_MT_AVG_BITRATE, v.bitrate_bps)?;
        if !v.hevc {
            t.SetUINT32(&MF_MT_MPEG2_PROFILE, 100)?; // H.264 High
        }
    }
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    // MF packs size / ratio attributes as (hi << 32) | lo.
    let pack = |hi: u32, lo: u32| ((hi as u64) << 32) | lo as u64;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(v.width, v.height))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pack(v.fps, 1))?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    // Colour description (what the GPU converter produces: BT.709, limited range). Only on the OUTPUT type:
    // extra tags on the input type can make Media Foundation put a converter in front of the encoder.
    if !input {
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(t)
}

fn variant_u32(v: u32) -> VARIANT {
    let mut var = VARIANT::default();
    var.Anonymous.Anonymous = ManuallyDrop::new(VARIANT_0_0 {
        vt: VT_UI4,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 { ulVal: v },
    });
    var
}

/// Best-effort encoder tuning: no B-frames, low latency, VBR with headroom for explosions/particles.
unsafe fn tune_codec(writer: &IMFSinkWriter, stream: u32, v: &VideoParams) {
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    if writer
        .GetServiceForStream(stream, &GUID::zeroed(), &ICodecAPI::IID, &mut raw)
        .is_err()
        || raw.is_null()
    {
        return;
    }
    let api = ICodecAPI::from_raw(raw);
    let set = |name: &str, key: &GUID, val: u32| {
        if let Err(err) = api.SetValue(key, &variant_u32(val)) {
            crate::log::log(&format!("encoder setting {name} = {val} was refused: {err}"));
        }
    };
    set("AVLowLatencyMode", &CODECAPI_AVLowLatencyMode, 1);
    // Favour speed over quality: less GPU time per frame (matters on integrated graphics).
    set("AVEncCommonQualityVsSpeed", &CODECAPI_AVEncCommonQualityVsSpeed, 20);
    set("AVEncCommonLowLatency", &CODECAPI_AVEncCommonLowLatency, 1);
    set(
        "AVEncMPVDefaultBPictureCount",
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        0,
    );
    set("AVEncMPVGOPSize", &CODECAPI_AVEncMPVGOPSize, v.fps * 2);
    // 0 = constant bitrate.
    set("AVEncCommonRateControlMode", &CODECAPI_AVEncCommonRateControlMode, 0);
    set(
        "AVEncCommonMeanBitRate",
        &CODECAPI_AVEncCommonMeanBitRate,
        v.bitrate_bps,
    );
}

/// Is any hardware HEVC encoder registered on this PC? (Cheap probe; Media Foundation must be started.)
/// A `true` is not a guarantee - the encoder may still refuse - so `session::start` also falls back.
pub fn hevc_hw_available() -> bool {
    unsafe {
        let out = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_HEVC,
        };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        let r = MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out),
            &mut list,
            &mut n,
        );
        if r.is_err() {
            return false;
        }
        if !list.is_null() {
            for i in 0..n as usize {
                drop(std::ptr::read(list.add(i))); // release each IMFActivate
            }
            CoTaskMemFree(Some(list as *const _));
        }
        n > 0
    }
}
