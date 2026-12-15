//! H.264 encoding of BGRA frames.
//!
//! Prefers the GPU's hardware encoder, reached through Media Foundation so the
//! same code works on NVIDIA, Intel and AMD. Falls back to OpenH264 on the CPU
//! when no hardware encoder is available or it fails.
//!
//! An encoder is built for one frame size, frame rate and bit rate; the
//! caller builds a new one when the window is resized or the viewer picks
//! another picture quality. (A hardware encoder could take a new bit rate
//! while running, but not a new frame rate, and every quality setting has its
//! own frame rate.)

use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder as OpenH264Encoder, EncoderConfig, FrameRate, RateControlMode,
    UsageType,
};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMinQP,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFNominalRange_16_235, MFSTARTUP_FULL, MFSampleExtension_CleanPoint, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoTransferMatrix_BT709,
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface, PWSTR};

use crate::quality;

/// How long to wait for the hardware encoder to accept or return a frame
/// before treating it as failed.
const HARDWARE_TIMEOUT: Duration = Duration::from_millis(500);

/// The finest quantiser the hardware encoder may use (lower = more bits).
const MIN_QUANTISER: u32 = 18;

/// The encoder made or switched to last, in plain words, for the link check.
static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Which encoder this host is using ("…(graphics card)" or "…(processor)").
pub fn last_used() -> String {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn note(what: String) {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = what;
}

/// Encodes frames of one fixed size, on the GPU when possible.
pub struct VideoEncoder {
    inner: Inner,
    width: usize,
    height: usize,
    fps: u32,
    bitrate_bps: u32,
}

enum Inner {
    Hardware(HardwareEncoder),
    Software(SoftwareEncoder),
}

impl VideoEncoder {
    /// Builds an encoder for `width`×`height` BGRA frames (both must be even).
    /// Set `allow_hardware` to false to go straight to the CPU encoder, which
    /// runs at no more than 30 frames a second whatever `fps` asks (see
    /// `fps()` for the rate it was built for).
    pub fn new(width: usize, height: usize, fps: u32, bitrate_bps: u32, allow_hardware: bool) -> Result<Self> {
        let software_fps = quality::encoder_fps(fps, false);
        let (inner, built_fps) = if allow_hardware {
            match HardwareEncoder::new(width, height, fps, bitrate_bps) {
                Ok(hardware) => {
                    println!("encoder: {} (GPU), {width}×{height}, {fps} fps, {} kbit/s", hardware.name, bitrate_bps / 1000);
                    note(format!("{} (graphics card)", hardware.name));
                    (Inner::Hardware(hardware), quality::encoder_fps(fps, true))
                }
                Err(e) => {
                    println!("encoder: no usable GPU encoder ({e:#}); using OpenH264 on the CPU");
                    note("OpenH264 (processor; no usable graphics card encoder)".into());
                    (Inner::Software(SoftwareEncoder::new(software_fps, bitrate_bps)?), software_fps)
                }
            }
        } else {
            println!("encoder: OpenH264 (CPU), {width}×{height}, {software_fps} fps, {} kbit/s", bitrate_bps / 1000);
            note("OpenH264 (processor)".into());
            (Inner::Software(SoftwareEncoder::new(software_fps, bitrate_bps)?), software_fps)
        };
        Ok(Self { inner, width, height, fps: built_fps, bitrate_bps })
    }

    /// The frame rate this encoder was built for.
    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn is_hardware(&self) -> bool {
        matches!(self.inner, Inner::Hardware(_))
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Encodes one frame and returns its H.264 data (Annex B). The result is
    /// empty if the encoder produced nothing for this frame.
    ///
    /// `changed` says whether `bgra` differs from the previous call; when it
    /// does not, the colour conversion is skipped.
    pub fn encode(&mut self, bgra: &[u8], changed: bool, keyframe: bool) -> Result<Vec<u8>> {
        let (width, height) = (self.width, self.height);
        match &mut self.inner {
            Inner::Software(software) => software.encode(bgra, width, height, changed, keyframe),
            Inner::Hardware(hardware) => match hardware.encode(bgra, changed, keyframe) {
                Ok(data) => Ok(data),
                Err(e) => {
                    println!("encoder: GPU encoder failed ({e:#}); switching to OpenH264 on the CPU");
                    note("OpenH264 (processor; the graphics card encoder failed)".into());
                    let fps = quality::encoder_fps(self.fps, false);
                    let mut software = SoftwareEncoder::new(fps, self.bitrate_bps)?;
                    let data = software.encode(bgra, width, height, true, true)?;
                    self.inner = Inner::Software(software);
                    self.fps = fps;
                    Ok(data)
                }
            },
        }
    }
}

// ---- CPU: OpenH264 ---------------------------------------------------------

struct SoftwareEncoder {
    encoder: OpenH264Encoder,
    yuv: Option<YUVBuffer>,
}

impl SoftwareEncoder {
    fn new(fps: u32, bitrate_bps: u32) -> Result<Self> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::CameraVideoRealTime)
            .complexity(Complexity::Low)
            .skip_frames(false);
        let encoder = OpenH264Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| anyhow!("could not create OpenH264 encoder: {e}"))?;
        Ok(Self { encoder, yuv: None })
    }

    fn encode(&mut self, bgra: &[u8], width: usize, height: usize, changed: bool, keyframe: bool) -> Result<Vec<u8>> {
        if changed || self.yuv.is_none() {
            let source = BgraSliceU8::new(&bgra[..width * height * 4], (width, height));
            match &mut self.yuv {
                Some(buffer) => buffer.read_bgra8(source),
                None => self.yuv = Some(YUVBuffer::from_bgra8_source(source)),
            }
        }
        if keyframe {
            self.encoder.force_intra_frame();
        }
        let bitstream = self
            .encoder
            .encode(self.yuv.as_ref().unwrap())
            .map_err(|e| anyhow!("OpenH264 encode failed: {e}"))?;
        Ok(bitstream.to_vec())
    }
}

// ---- GPU: Media Foundation hardware encoder ---------------------------------

/// Must be called on each thread that uses the hardware encoder.
pub fn init_thread() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn media_foundation_started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok() })
}

/// Media Foundation stores sizes and ratios as two 32-bit values in one 64.
fn pack(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

unsafe fn variant_u32(value: u32) -> VARIANT {
    let mut variant = VARIANT::default();
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    variant
}

unsafe fn variant_true() -> VARIANT {
    let mut variant = VARIANT::default();
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_TRUE;
    }
    variant
}

struct HardwareEncoder {
    name: String,
    activate: IMFActivate,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec_api: Option<ICodecAPI>,
    input_id: u32,
    output_id: u32,
    width: usize,
    height: usize,
    /// Frame duration in Media Foundation's 100-nanosecond units.
    frame_duration: i64,
    frame_index: i64,
    nv12: Vec<u8>,
    /// How many frames the encoder has asked for and not yet been given.
    input_requests: u32,
    /// True when the encoder allocates its own output samples.
    provides_samples: bool,
    output_buffer_size: u32,
    /// SPS/PPS, kept so they can be added to a keyframe that lacks them.
    sequence_header: Vec<u8>,
}

impl HardwareEncoder {
    fn new(width: usize, height: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        if !media_foundation_started() {
            bail!("Media Foundation is not available");
        }
        let mut last_error = anyhow!("no hardware H.264 encoder is installed");
        for activate in unsafe { hardware_encoders()? } {
            match unsafe { Self::open(activate, width, height, fps, bitrate_bps) } {
                Ok(encoder) => return Ok(encoder),
                Err(e) => last_error = e,
            }
        }
        Err(last_error)
    }

    unsafe fn open(activate: IMFActivate, width: usize, height: usize, fps: u32, bitrate_bps: u32) -> Result<Self> {
        unsafe {
            let name = friendly_name(&activate);
            let fail = |what: &str| format!("{name}: {what}");

            let transform: IMFTransform = activate.ActivateObject().with_context(|| fail("could not be started"))?;
            let attributes = transform.GetAttributes().with_context(|| fail("has no attributes"))?;
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                bail!("{name}: is not an asynchronous hardware encoder");
            }
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).with_context(|| fail("could not be unlocked"))?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);

            let (mut input_ids, mut output_ids) = ([0u32; 1], [0u32; 1]);
            let (input_id, output_id) = match transform.GetStreamIDs(&mut input_ids, &mut output_ids) {
                Ok(()) => (input_ids[0], output_ids[0]),
                Err(_) => (0, 0), // E_NOTIMPL means the streams are numbered from 0
            };

            // Encoder settings. Each is best-effort: drivers differ in what they accept.
            let codec_api: Option<ICodecAPI> = transform.cast().ok();
            if let Some(api) = &codec_api {
                // Prefer a variable-bitrate mode: constant bitrate keeps
                // spending the full budget on a window where nothing moves.
                for mode in [
                    eAVEncCommonRateControlMode_LowDelayVBR,
                    eAVEncCommonRateControlMode_PeakConstrainedVBR,
                    eAVEncCommonRateControlMode_CBR,
                ] {
                    if api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &variant_u32(mode.0 as u32)).is_ok() {
                        break;
                    }
                }
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bitrate_bps));
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &variant_u32(bitrate_bps + bitrate_bps / 2));
                // Below this quantiser the picture is already visually exact,
                // so don't let the encoder burn bits refining a still image.
                let _ = api.SetValue(&CODECAPI_AVEncVideoMinQP, &variant_u32(MIN_QUANTISER));
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &variant_true());
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
                // Keyframes are sent on request, so make the automatic ones rare.
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &variant_u32(fps * 120));
            }

            let common = |media_type: &IMFMediaType, subtype: &GUID| -> windows::core::Result<()> {
                media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(width as u32, height as u32))?;
                media_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
                media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                Ok(())
            };

            // The output type has to be set before the input type.
            let mut output_set = false;
            for profile in [eAVEncH264VProfile_Base, eAVEncH264VProfile_Main] {
                let output_type = MFCreateMediaType()?;
                common(&output_type, &MFVideoFormat_H264)?;
                output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
                output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
                if transform.SetOutputType(output_id, &output_type, 0).is_ok() {
                    output_set = true;
                    break;
                }
            }
            if !output_set {
                bail!("{name}: does not accept H.264 at {width}×{height}");
            }

            let input_type = MFCreateMediaType()?;
            common(&input_type, &MFVideoFormat_NV12)?;
            transform
                .SetInputType(input_id, &input_type, 0)
                .with_context(|| fail("does not accept NV12 frames from memory"))?;

            let info = transform.GetOutputStreamInfo(output_id).with_context(|| fail("has no output stream"))?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let events: IMFMediaEventGenerator = transform.cast().with_context(|| fail("has no event queue"))?;

            let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .with_context(|| fail("refused to start streaming"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .with_context(|| fail("refused to start the stream"))?;

            Ok(Self {
                name,
                activate,
                transform,
                events,
                codec_api,
                input_id,
                output_id,
                width,
                height,
                frame_duration: 10_000_000 / fps.max(1) as i64,
                frame_index: 0,
                nv12: Vec::new(),
                input_requests: 0,
                provides_samples: info.dwFlags & provides != 0,
                output_buffer_size: info.cbSize.max((width * height * 2) as u32),
                sequence_header: Vec::new(),
            })
        }
    }

    fn encode(&mut self, bgra: &[u8], changed: bool, keyframe: bool) -> Result<Vec<u8>> {
        if changed || self.nv12.is_empty() {
            bgra_to_nv12(bgra, self.width, self.height, &mut self.nv12);
        }
        let mut output = Vec::new();
        unsafe {
            // Hardware encoders are asynchronous: they raise an event when
            // they want a frame and another when one is ready.
            let deadline = Instant::now() + HARDWARE_TIMEOUT;
            self.pump(&mut output)?;
            while self.input_requests == 0 {
                if Instant::now() > deadline {
                    bail!("{} stopped accepting frames", self.name);
                }
                std::thread::sleep(Duration::from_micros(500));
                self.pump(&mut output)?;
            }

            if keyframe {
                if let Some(api) = &self.codec_api {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
                }
            }
            let sample = self.input_sample()?;
            self.transform.ProcessInput(self.input_id, &sample, 0).context("the GPU encoder rejected a frame")?;
            self.input_requests -= 1;

            let deadline = Instant::now() + HARDWARE_TIMEOUT;
            loop {
                self.pump(&mut output)?;
                if !output.is_empty() {
                    break;
                }
                if Instant::now() > deadline {
                    bail!("{} stopped returning frames", self.name);
                }
                std::thread::sleep(Duration::from_micros(300));
            }
        }
        Ok(output)
    }

    /// Wraps the current NV12 frame in a Media Foundation sample.
    unsafe fn input_sample(&mut self) -> Result<IMFSample> {
        unsafe {
            let length = self.nv12.len() as u32;
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), data, self.nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.frame_index * self.frame_duration)?;
            sample.SetSampleDuration(self.frame_duration)?;
            self.frame_index += 1;
            Ok(sample)
        }
    }

    /// Handles every encoder event that is waiting, appending finished frames
    /// to `output`.
    unsafe fn pump(&mut self, output: &mut Vec<u8>) -> Result<()> {
        unsafe {
            loop {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => event,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(e).context("the GPU encoder's event queue failed"),
                };
                let kind = event.GetType()?;
                if kind == METransformNeedInput.0 as u32 {
                    self.input_requests += 1;
                } else if kind == METransformHaveOutput.0 as u32 {
                    self.read_output(output)?;
                }
            }
        }
    }

    unsafe fn read_output(&mut self, output: &mut Vec<u8>) -> Result<()> {
        unsafe {
            let own_sample = if self.provides_samples {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_buffer_size)?)?;
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(own_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::take(&mut buffers[0].pSample);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));

            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The encoder wants its output type confirmed again.
                    let media_type = self.transform.GetOutputAvailableType(self.output_id, 0)?;
                    self.transform.SetOutputType(self.output_id, &media_type, 0)?;
                    return Ok(());
                }
                Err(e) => return Err(e).context("the GPU encoder failed to return a frame"),
            }
            let Some(sample) = sample else { return Ok(()) };

            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut length = 0u32;
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let frame = std::slice::from_raw_parts(data, length as usize);

            // A decoder can only start at a keyframe that carries SPS and PPS.
            // Most drivers include them; add them when one does not.
            let is_keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            if is_keyframe && !contains_sps(frame) {
                if self.sequence_header.is_empty() {
                    self.sequence_header = self.read_sequence_header();
                }
                output.extend_from_slice(&self.sequence_header);
            }
            output.extend_from_slice(frame);
            buffer.Unlock()?;
            Ok(())
        }
    }

    unsafe fn read_sequence_header(&self) -> Vec<u8> {
        unsafe {
            let Ok(media_type) = self.transform.GetOutputCurrentType(self.output_id) else {
                return Vec::new();
            };
            let Ok(size) = media_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
                return Vec::new();
            };
            let mut header = vec![0u8; size as usize];
            match media_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None) {
                Ok(()) => header,
                Err(_) => Vec::new(),
            }
        }
    }
}

impl Drop for HardwareEncoder {
    fn drop(&mut self) {
        // Release the GPU encoding session promptly: cards allow only a few.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// The hardware H.264 encoders on this PC, best first.
unsafe fn hardware_encoders() -> Result<Vec<IMFActivate>> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(list as *const std::ffi::c_void));
        Ok(found)
    }
}

unsafe fn friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut text = PWSTR::null();
        let mut length = 0u32;
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length).is_err() || text.is_null() {
            return "hardware encoder".to_string();
        }
        let name = text.to_string().unwrap_or_else(|_| "hardware encoder".to_string());
        CoTaskMemFree(Some(text.0 as *const std::ffi::c_void));
        name
    }
}

/// True if the start of an Annex B frame contains a sequence parameter set.
fn contains_sps(frame: &[u8]) -> bool {
    let head = &frame[..frame.len().min(512)];
    head.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1F == 7)
}

/// Converts BGRA to NV12 (BT.709, limited range). `width` and `height` must be even.
fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, nv12: &mut Vec<u8>) {
    nv12.resize(width * height * 3 / 2, 0);
    let (luma, chroma) = nv12.split_at_mut(width * height);
    let stride = width * 4;

    for (row_pair, (luma_rows, chroma_row)) in luma.chunks_exact_mut(width * 2).zip(chroma.chunks_exact_mut(width)).enumerate() {
        let top = &bgra[row_pair * 2 * stride..][..stride];
        let bottom = &bgra[(row_pair * 2 + 1) * stride..][..stride];
        let (luma_top, luma_bottom) = luma_rows.split_at_mut(width);

        for x in (0..width).step_by(2) {
            let mut sum = [0i32; 3];
            for (source, target) in [(top, &mut *luma_top), (bottom, &mut *luma_bottom)] {
                for column in [x, x + 1] {
                    let pixel = &source[column * 4..column * 4 + 4];
                    let (b, g, r) = (pixel[0] as i32, pixel[1] as i32, pixel[2] as i32);
                    target[column] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
                    sum[0] += b;
                    sum[1] += g;
                    sum[2] += r;
                }
            }
            // One chroma sample covers this 2×2 block: use its average colour.
            let (b, g, r) = (sum[0] >> 2, sum[1] >> 2, sum[2] >> 2);
            chroma_row[x] = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128) as u8;
            chroma_row[x + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
        }
    }
}
