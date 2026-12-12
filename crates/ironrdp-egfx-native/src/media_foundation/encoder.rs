//! H.264 encoding of Direct3D 11 textures with a Media Foundation encoder transform.
//!
//! The picture never leaves the GPU on the hardware path: the caller's BGRA texture is converted
//! to NV12 by the Direct3D 11 video processor of the same device, and the NV12 texture goes to the
//! encoder transform as a DXGI surface buffer. Only the software encoder, which runs on the CPU,
//! has the NV12 picture copied to system memory.
//!
//! Hardware encoder transforms are asynchronous: they ask for input and announce output with
//! events (`METransformNeedInput`, `METransformHaveOutput`). The encoder keeps one picture in
//! flight and waits for its output before it returns, so each call returns the access unit of the
//! picture it was given.

use core::marker::PhantomData;
use core::time::Duration;
use std::time::Instant;

use ironrdp_egfx::encode::{EncoderError, EncoderResult};
use tracing::{debug, warn};
use windows::Win32::Foundation::{E_FAIL, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VIDEO_ENCODER,
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0,
    D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorEnumerator1,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoEncodeQP, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoGradualIntraRefresh, CODECAPI_AVEncVideoMaxQP, CODECAPI_AVEncVideoMinQP,
    CODECAPI_AVEncVideoROIEnabled, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform, MEError,
    METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateSample, MFMediaType_Video, MFNominalRange_0_255,
    MFSampleExtension_VideoEncodeQP, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MFTEnum2, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface as _};

use super::{
    AdapterLuid, MediaFoundationThread, adapter_identity, flag_bits, memory_sample, output_sample, sample_bytes,
};

/// Longest time an encode waits for the transform to ask for the picture or to return its
/// access unit.
const ENCODE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to sleep between looks at an asynchronous transform's events.
const EVENT_POLL: Duration = Duration::from_micros(100);
/// NV12 pictures the video processor writes in turn, so a picture the transform still reads is
/// not overwritten by the next conversion.
const NV12_POOL: usize = 3;
/// Input views kept for the textures last converted (a capture usually hands over the same few).
const INPUT_VIEWS: usize = 4;
/// Side of an H.264 macroblock: the coded picture is a whole number of them.
const MACROBLOCK: u32 = 16;
/// Quantiser bounds of H.264.
const MAX_QP: u8 = 51;
/// A GOP longer than any session: key frames only on request. Encoders treat 0 as "choose".
const ENDLESS_GOP: u32 = 0x7FFF_FFFF;

/// Which encoder transforms [`MediaFoundationH264Encoder::new`] may use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EncoderSelection {
    /// The GPU's encoder on the device's adapter, else Microsoft's software encoder.
    #[default]
    HardwareThenSoftware,
    /// Only the GPU's encoder on the device's adapter.
    HardwareOnly,
    /// Only Microsoft's software encoder (`CLSID_MSH264EncoderMFT`), on the CPU.
    SoftwareOnly,
}

/// How [`MediaFoundationH264Encoder`] is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// The picture's size in pixels (even). The coded picture is rounded up to whole macroblocks;
    /// the padding is black.
    pub width: u32,
    pub height: u32,
    pub selection: EncoderSelection,
    /// The nominal frame rate the stream is described with.
    pub frame_rate: u32,
    /// Average bit rate for the media type, in bits per second. Most frames are coded at a fixed
    /// quantiser ([`FrameSettings::qp`]) where the encoder allows it, which ignores this.
    pub bitrate: u32,
    /// Quantiser of the first frames, until [`FrameSettings::qp`] says otherwise.
    pub initial_qp: u8,
    /// Ask for gradual intra refresh, where the encoder offers it, with this period in frames.
    pub intra_refresh: Option<u32>,
}

impl EncoderConfig {
    /// A configuration for a picture of `width` x `height` with the defaults: hardware first,
    /// 60 frames per second, 20 Mbit/s, quantiser 26, no intra refresh.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            selection: EncoderSelection::default(),
            frame_rate: 60,
            bitrate: 20_000_000,
            initial_qp: 26,
            intra_refresh: None,
        }
    }
}

/// How the encoder lets the quantiser be chosen per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QpControl {
    /// A fixed quantiser per frame (`CODECAPI_AVEncVideoEncodeQP` in quality mode).
    PerFrame,
    /// Only the quantiser's bounds (`CODECAPI_AVEncVideoMinQP` and `MaxQP`), set to the same value.
    Bounds,
    /// Neither: the encoder's own rate control decides.
    None,
}

/// What the encoder transform turned out to support, found while setting it up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderCapabilities {
    /// A GPU encoder (otherwise Microsoft's software encoder).
    pub hardware: bool,
    /// The transform's friendly name.
    pub name: String,
    /// The adapter of the device the pictures are on.
    pub adapter: String,
    /// The transform is asynchronous (all hardware encoders are).
    pub asynchronous: bool,
    /// Low-latency mode was accepted.
    pub low_latency: bool,
    /// B-frames were turned off (or the profile has none).
    pub no_b_frames: bool,
    /// An endless GOP was accepted: key frames only on request.
    pub key_frames_on_request_only: bool,
    pub qp: QpControl,
    /// `CODECAPI_AVEncVideoForceKeyFrame` is accepted.
    pub force_key_frame: bool,
    /// `CODECAPI_AVEncVideoGradualIntraRefresh` is supported, and its value once set (0 when not
    /// asked for).
    pub intra_refresh: Option<u32>,
    /// `CODECAPI_AVEncVideoROIEnabled` is supported.
    pub roi: bool,
    /// The H.264 profile (`eAVEncH264VProfile_*` value) the encoder accepted.
    pub profile: u32,
    /// The video processor converts to BT.709 full range through the colour-space API
    /// (`ID3D11VideoContext1`); otherwise through the older flags, which some drivers ignore.
    pub full_range_conversion: bool,
}

/// Per-frame choices.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameSettings {
    /// Make this frame an IDR frame.
    pub key_frame: bool,
    /// Quantiser for this frame (0 best, 51 worst), where the encoder allows choosing it.
    pub qp: Option<u8>,
}

/// One encoded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// Annex B, with SPS and PPS before each IDR frame.
    pub data: Vec<u8>,
    /// An IDR frame.
    pub key: bool,
    /// The quantiser the encoder reports for the frame, if it does.
    pub qp: Option<u8>,
    /// Time to convert the picture to NV12 (queued on the GPU; includes the copy to memory for
    /// the software encoder).
    pub convert: Duration,
    /// Time from handing the picture to the transform to getting its access unit.
    pub encode: Duration,
}

/// An H.264 encoder for Direct3D 11 textures, backed by a Media Foundation encoder transform.
///
/// Use it on the thread that created it: it starts COM (multithreaded apartment) and Media
/// Foundation there, and the device's immediate context is used for the colour conversion.
pub struct MediaFoundationH264Encoder {
    converter: Converter,
    transform: Transform,
    capabilities: EncoderCapabilities,
    config: EncoderConfig,
    coded: (u32, u32),
    sample_time: i64,
    sample_duration: i64,
    /// The quantiser last set on the transform.
    qp: Option<u8>,
    /// The next frame must be an IDR frame.
    key_pending: bool,
    /// Last: Media Foundation and COM are shut down after everything above is released.
    _media_foundation: MediaFoundationThread,
    /// Tied to the creating thread (see the type's documentation).
    _thread: PhantomData<*const ()>,
}

impl core::fmt::Debug for MediaFoundationH264Encoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MediaFoundationH264Encoder")
            .field("capabilities", &self.capabilities)
            .field("coded", &self.coded)
            .finish_non_exhaustive()
    }
}

fn error(context: &'static str) -> impl FnOnce(windows::core::Error) -> EncoderError {
    move |error| EncoderError::new(context, error)
}

impl MediaFoundationH264Encoder {
    /// Creates an encoder for BGRA textures on `device`, choosing the transform as `config` says.
    ///
    /// `device` must be able to process video (created with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`).
    /// It is made multithread-protected, because Media Foundation uses it from its own threads.
    /// Fails when no transform of the kind asked for can be set up.
    pub fn new(device: &ID3D11Device, config: EncoderConfig) -> EncoderResult<Self> {
        if config.width == 0
            || config.height == 0
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(EncoderError::msg("the picture size must be non-zero and even"));
        }
        let media_foundation =
            MediaFoundationThread::initialize().map_err(error("failed to start Media Foundation"))?;
        let multithread: ID3D11Multithread = device
            .cast()
            .map_err(error("the device has no multithread protection"))?;
        // SAFETY: valid interface; returns the previous setting.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let coded = (
            config.width.next_multiple_of(MACROBLOCK),
            config.height.next_multiple_of(MACROBLOCK),
        );
        let (adapter, luid) = adapter_identity(device).map_err(error("failed to identify the adapter"))?;

        let hardware = matches!(
            config.selection,
            EncoderSelection::HardwareThenSoftware | EncoderSelection::HardwareOnly
        );
        let software = matches!(
            config.selection,
            EncoderSelection::HardwareThenSoftware | EncoderSelection::SoftwareOnly
        );
        let mut failures = Vec::new();
        let mut chosen = None;
        if hardware {
            match hardware_encoders(luid) {
                Ok(candidates) if candidates.is_empty() => {
                    failures.push("no hardware H.264 encoder on the adapter".to_owned())
                }
                Ok(candidates) => {
                    for (name, activate) in candidates {
                        // SAFETY: valid activation object.
                        let transform = match unsafe { activate.ActivateObject::<IMFTransform>() } {
                            Ok(transform) => transform,
                            Err(error) => {
                                failures.push(format!("{name}: {error}"));
                                continue;
                            }
                        };
                        match Transform::configure(transform, Some(device), coded, &config) {
                            Ok((mut transform, settings)) => {
                                transform.activate = Some(activate);
                                chosen = Some((transform, settings, name, true));
                                break;
                            }
                            Err(error) => failures.push(format!("{name}: {error}")),
                        }
                    }
                }
                Err(error) => failures.push(format!("enumerating hardware encoders: {error}")),
            }
        }
        if chosen.is_none() && software {
            // SAFETY: COM is initialized on this thread.
            let created: windows::core::Result<IMFTransform> =
                unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) };
            match created {
                Ok(transform) => match Transform::configure(transform, None, coded, &config) {
                    Ok((transform, settings)) => {
                        chosen = Some((
                            transform,
                            settings,
                            "Microsoft H.264 Video Encoder MFT".to_owned(),
                            false,
                        ));
                    }
                    Err(error) => failures.push(format!("software encoder: {error}")),
                },
                Err(error) => failures.push(format!("creating the software encoder: {error}")),
            }
        }
        let Some((transform, settings, name, is_hardware)) = chosen else {
            return Err(EncoderError::msg(format!(
                "no Media Foundation H.264 encoder could be set up: {}",
                failures.join("; ")
            )));
        };
        if !failures.is_empty() {
            debug!(?failures, "Media Foundation H.264 encoders passed over");
        }
        let converter = Converter::new(device, (config.width, config.height), coded, !is_hardware)
            .map_err(error("failed to set up the colour conversion to NV12"))?;
        let capabilities = EncoderCapabilities {
            hardware: is_hardware,
            name,
            adapter,
            asynchronous: transform.events.is_some(),
            low_latency: settings.low_latency,
            no_b_frames: settings.no_b_frames,
            key_frames_on_request_only: settings.endless_gop,
            qp: settings.qp,
            force_key_frame: settings.force_key_frame,
            intra_refresh: settings.intra_refresh,
            roi: settings.roi,
            profile: settings.profile,
            full_range_conversion: converter.full_range,
        };
        debug!(
            ?capabilities,
            width = coded.0,
            height = coded.1,
            "Media Foundation H.264 encoder created"
        );
        let frame_rate = i64::from(config.frame_rate.max(1));
        Ok(Self {
            converter,
            transform,
            capabilities,
            config,
            coded,
            sample_time: 0,
            sample_duration: 10_000_000 / frame_rate,
            qp: Some(config.initial_qp).filter(|_| settings.qp != QpControl::None),
            key_pending: true,
            _media_foundation: media_foundation,
            _thread: PhantomData,
        })
    }

    /// What the transform supports.
    pub fn capabilities(&self) -> &EncoderCapabilities {
        &self.capabilities
    }

    /// The coded picture's size: the picture rounded up to whole macroblocks.
    pub fn coded_size(&self) -> (u32, u32) {
        self.coded
    }

    /// The picture's size.
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// The next frame is an IDR frame.
    pub fn request_key_frame(&mut self) {
        self.key_pending = true;
    }

    /// Encodes `texture`, a `DXGI_FORMAT_B8G8R8A8_UNORM` texture of at least the picture's size on
    /// the encoder's device, of which the top-left picture-sized area is used.
    ///
    /// The colour conversion is queued on the device's immediate context, so work queued there
    /// before (a copy into `texture`) is seen, and `texture` may be written again as soon as this
    /// returns.
    pub fn encode(&mut self, texture: &ID3D11Texture2D, settings: FrameSettings) -> EncoderResult<EncodedFrame> {
        let started = Instant::now();
        let nv12 = self
            .converter
            .convert(texture)
            .map_err(error("failed to convert the picture to NV12"))?;
        let sample = match self.transform.events {
            // Hardware: the NV12 texture itself.
            Some(_) => gpu_sample(&nv12),
            // Software: the transform reads system memory.
            None => self.converter.read_back(&nv12).and_then(|bytes| memory_sample(&bytes)),
        }
        .map_err(error("failed to prepare the H.264 input sample"))?;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleTime(self.sample_time) }.map_err(error("failed to time the input sample"))?;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleDuration(self.sample_duration) }.map_err(error("failed to time the input sample"))?;
        self.sample_time = self.sample_time.saturating_add(self.sample_duration);
        let convert = started.elapsed();

        self.apply(settings);
        let started = Instant::now();
        let result = self.transform.encode(&sample);
        let result = match result {
            Err(failure) => Err(self.explain(failure)),
            Ok(output) => Ok(output),
        }?;
        let encode = started.elapsed();
        let data = sample_bytes(&result).map_err(error("failed to read the H.264 access unit"))?;
        let key = contains_idr(&data);
        // SAFETY: valid sample and static key.
        let qp = unsafe { result.GetUINT64(&MFSampleExtension_VideoEncodeQP) }
            .ok()
            .and_then(|qp| u8::try_from(qp & 0xFFFF).ok())
            .filter(|qp| *qp <= MAX_QP);
        if key {
            self.key_pending = false;
        }
        Ok(EncodedFrame {
            data,
            key,
            qp,
            convert,
            encode,
        })
    }

    /// Sets the frame's quantiser and key frame request on the transform.
    fn apply(&mut self, settings: FrameSettings) {
        if let Some(qp) = settings.qp.map(|qp| qp.min(MAX_QP))
            && self.qp != Some(qp)
            && self.transform.set_qp(self.capabilities.qp, qp)
        {
            self.qp = Some(qp);
        }
        if settings.key_frame || self.key_pending {
            self.key_pending = true;
            if let Err(error) = self
                .transform
                .codec_set(&CODECAPI_AVEncVideoForceKeyFrame, VARIANT::from(1u32))
            {
                debug!(%error, "the H.264 encoder refused a key frame request");
            }
        }
    }

    /// The error for a failed encode: a removed device says so, since nothing but a new encoder
    /// on a new device helps then.
    fn explain(&self, failure: EncoderError) -> EncoderError {
        // SAFETY: valid device.
        match unsafe { self.converter.device.GetDeviceRemovedReason() } {
            Err(reason) => EncoderError::new("the GPU encoding H.264 was removed or reset", reason),
            Ok(()) => failure,
        }
    }

    /// Whether an unchanged picture sent again at a lower quantiser comes out sharper, as an
    /// ordinary frame: encodes a test picture coarse as a key frame, then the same picture fine.
    /// The next frame after this is a key frame. Some encoders only skip unchanged blocks, so
    /// sharpening a still picture then needs a key frame.
    ///
    /// Returns `false` without encoding when the quantiser cannot be chosen per frame.
    pub fn probe_refinement(&mut self) -> EncoderResult<RefinementProbe> {
        if self.capabilities.qp == QpControl::None {
            return Ok(RefinementProbe::default());
        }
        let (width, height) = (self.config.width, self.config.height);
        let pixels = text_like_bgra(width, height);
        let texture = bgra_texture(&self.converter.device, width, height, &pixels)
            .map_err(error("failed to make the test picture"))?;
        let coarse = self.encode(
            &texture,
            FrameSettings {
                key_frame: true,
                qp: Some(40),
            },
        )?;
        let fine = self.encode(
            &texture,
            FrameSettings {
                key_frame: false,
                qp: Some(18),
            },
        )?;
        self.key_pending = true;
        Ok(RefinementProbe {
            refines: !fine.key && fine.data.len() * 8 >= coarse.data.len(),
            coarse_bytes: coarse.data.len(),
            fine_bytes: fine.data.len(),
            fine_was_key: fine.key,
        })
    }
}

/// What [`MediaFoundationH264Encoder::probe_refinement`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefinementProbe {
    /// The fine frame was an ordinary frame with real content (an eighth of the coarse key frame
    /// or more), not only skipped blocks.
    pub refines: bool,
    pub coarse_bytes: usize,
    pub fine_bytes: usize,
    pub fine_was_key: bool,
}

/// A picture like small dark text on a light background, for probing.
fn text_like_bgra(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(usize::try_from(u64::from(width) * u64::from(height) * 4).unwrap_or(0));
    for y in 0..height {
        for x in 0..width {
            let cell = (x / 8).wrapping_mul(7919) ^ (y / 12).wrapping_mul(104_729);
            let bit = (cell.wrapping_mul(2_654_435_761) >> ((x % 8) + 8 * (y % 3))) & 1;
            let ink = bit == 1 && x % 8 != 7 && y % 12 < 9;
            let value = if ink { 0x20 } else { 0xF0 };
            pixels.extend_from_slice(&[value, value, value, 0xFF]);
        }
    }
    pixels
}

/// A BGRA texture of `width` x `height` on `device` holding `pixels` (tight rows).
pub(super) fn bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> windows::core::Result<ID3D11Texture2D> {
    let expected = u64::from(width) * u64::from(height) * 4;
    if u64::try_from(pixels.len()).ok() != Some(expected) {
        return Err(E_FAIL.into());
    }
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: flag_bits(D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    // SAFETY: valid device; the description and the initial data, which holds `height` rows of
    // `width * 4` bytes as checked above, outlive the call; the out pointer is a valid local.
    unsafe { device.CreateTexture2D(&description, Some(&data), Some(&mut texture)) }?;
    texture.ok_or_else(windows::core::Error::empty)
}

/// A sample whose buffer is `texture`'s first subresource.
fn gpu_sample(texture: &ID3D11Texture2D) -> windows::core::Result<IMFSample> {
    // SAFETY: valid texture; the interface id names the interface passed.
    let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }?;
    let length = buffer.cast::<IMF2DBuffer>().and_then(|two_d| {
        // SAFETY: valid buffer.
        unsafe { two_d.GetContiguousLength() }
    })?;
    // SAFETY: valid buffer; the length is the picture's.
    unsafe { buffer.SetCurrentLength(length) }?;
    // SAFETY: creates an empty sample.
    let sample = unsafe { MFCreateSample() }?;
    // SAFETY: valid sample and buffer.
    unsafe { sample.AddBuffer(&buffer) }?;
    Ok(sample)
}

/// Whether the Annex B stream `data` holds an IDR slice (NAL unit type 5).
fn contains_idr(data: &[u8]) -> bool {
    nal_types(data).any(|kind| kind == 5)
}

/// The types of the NAL units of an Annex B stream.
pub(super) fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    data.windows(4).enumerate().filter_map(move |(at, window)| {
        let three = window[..3] == [0, 0, 1];
        // A four-byte start code is also found as a three-byte one, one later.
        three.then(|| data.get(at + 3).map(|header| header & 0x1F)).flatten()
    })
}

/// The hardware H.264 encoders on the adapter with `luid`, best first, with their names.
fn hardware_encoders(luid: AdapterLuid) -> windows::core::Result<Vec<(String, IMFActivate)>> {
    let mut attributes = None;
    // SAFETY: the out pointer is a valid local.
    unsafe { MFCreateAttributes(&mut attributes, 1) }?;
    let attributes = attributes.ok_or_else(windows::core::Error::empty)?;
    let mut blob = [0u8; 8];
    blob[..4].copy_from_slice(&luid.low_part.to_le_bytes());
    blob[4..].copy_from_slice(&luid.high_part.to_le_bytes());
    // SAFETY: valid attribute store and static key; a LUID is 8 bytes, low part first.
    unsafe { attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &blob) }?;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut activates = core::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: the type descriptions and the attribute store are valid; the out pointers are valid
    // locals; the array returned is freed below.
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attributes,
            &mut activates,
            &mut count,
        )
    }?;
    let mut found = Vec::new();
    if !activates.is_null() {
        for index in 0..usize::try_from(count).unwrap_or(0) {
            // SAFETY: the array holds `count` initialized entries, so `index` is inside it.
            let entry = unsafe { activates.add(index) };
            // SAFETY: `entry` points to an initialized entry, taken out once and left `None`, so
            // freeing the array below releases nothing twice.
            let activate = unsafe { core::mem::take(&mut *entry) };
            if let Some(activate) = activate {
                found.push((friendly_name(&activate), activate));
            }
        }
        // SAFETY: the array was allocated by MFTEnum2 with the COM allocator; its entries were
        // moved out above.
        unsafe { CoTaskMemFree(Some(activates.cast_const().cast())) };
    }
    Ok(found)
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut text = windows::core::PWSTR::null();
    let mut length = 0u32;
    // SAFETY: valid activation object and static key; the out pointers are valid locals.
    if unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length) }.is_err()
        || text.is_null()
    {
        return "unnamed hardware encoder".to_owned();
    }
    // SAFETY: on success `text` is a NUL-terminated string allocated by Media Foundation.
    let name = unsafe { text.to_string() }.unwrap_or_default();
    // SAFETY: allocated with the COM allocator by `GetAllocatedString`, freed once.
    unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
    name
}

/// What configuring the transform found.
#[derive(Debug, Clone, Copy)]
struct Settings {
    low_latency: bool,
    no_b_frames: bool,
    endless_gop: bool,
    qp: QpControl,
    force_key_frame: bool,
    intra_refresh: Option<u32>,
    roi: bool,
    profile: u32,
}

/// The encoder transform and what is needed to drive it.
struct Transform {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    /// The event generator of an asynchronous transform.
    events: Option<IMFMediaEventGenerator>,
    /// `METransformNeedInput` events not yet answered with input.
    need_input: u32,
    /// Held for as long as the transform uses the device.
    _manager: Option<IMFDXGIDeviceManager>,
    /// The activation object a hardware transform came from, shut down with it.
    activate: Option<IMFActivate>,
}

impl Transform {
    /// Sets `transform` up for `coded`-sized NV12 input on `device` (hardware) or in memory.
    fn configure(
        transform: IMFTransform,
        device: Option<&ID3D11Device>,
        coded: (u32, u32),
        config: &EncoderConfig,
    ) -> Result<(Self, Settings), String> {
        let step = |what: &'static str| move |error: windows::core::Error| format!("{what}: {error}");
        // SAFETY: valid transform.
        let attributes = unsafe { transform.GetAttributes() }.map_err(step("reading the attributes"))?;
        // SAFETY: valid attribute store and static key.
        let asynchronous = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if asynchronous {
            // SAFETY: as above.
            unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }.map_err(step("unlocking"))?;
        }
        // SAFETY: as above; a transform that does not know the attribute ignores it.
        let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };

        let manager = if let Some(device) = device {
            // SAFETY: valid attribute store and static key.
            if unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 0 {
                return Err("the transform does not take a Direct3D 11 device".to_owned());
            }
            let mut token = 0u32;
            let mut created = None;
            // SAFETY: out pointers are valid locals.
            unsafe { MFCreateDXGIDeviceManager(&mut token, &mut created) }
                .map_err(step("creating the device manager"))?;
            let created = created.ok_or("creating the device manager returned nothing")?;
            // SAFETY: valid manager and device; `token` came with the manager.
            unsafe { created.ResetDevice(device, token) }.map_err(step("handing the device to the manager"))?;
            // SAFETY: valid transform; the message takes the manager's interface pointer, which
            // the transform references for as long as it keeps it.
            unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, created.as_raw().addr()) }
                .map_err(step("handing the device to the transform"))?;
            Some(created)
        } else {
            None
        };

        let mut this = Self {
            codec: transform.cast::<ICodecAPI>().ok(),
            transform,
            events: None,
            need_input: 0,
            _manager: manager,
            activate: None,
        };
        // Before the media types: some encoders read these only then.
        let low_latency = this.codec_set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true)).is_ok()
            || this.codec_set(&CODECAPI_AVLowLatencyMode, VARIANT::from(1u32)).is_ok();
        let b_frames_off = this
            .codec_set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32))
            .is_ok();
        let endless_gop = this
            .codec_set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(ENDLESS_GOP))
            .is_ok();
        let quality_mode = this
            .codec_set(
                &CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(flag_bits(eAVEncCommonRateControlMode_Quality.0)),
            )
            .is_ok();
        let qp = u64::from(config.initial_qp.min(MAX_QP));
        let mut qp_control = if quality_mode && this.codec_set(&CODECAPI_AVEncVideoEncodeQP, VARIANT::from(qp)).is_ok()
        {
            QpControl::PerFrame
        } else {
            QpControl::None
        };
        let intra_refresh = this.codec_supported(&CODECAPI_AVEncVideoGradualIntraRefresh).then(|| {
            let period = config.intra_refresh.unwrap_or(0);
            if period > 0
                && this
                    .codec_set(&CODECAPI_AVEncVideoGradualIntraRefresh, VARIANT::from(period))
                    .is_err()
            {
                warn!(period, "the H.264 encoder refused gradual intra refresh");
            }
            this.codec_get_u32(&CODECAPI_AVEncVideoGradualIntraRefresh).unwrap_or(0)
        });
        let roi = this.codec_supported(&CODECAPI_AVEncVideoROIEnabled);
        let force_key_frame = this.codec_supported(&CODECAPI_AVEncVideoForceKeyFrame);

        let mut profile = 0;
        let mut last_error = None;
        let mut intra_refresh = intra_refresh;
        // Some encoders report intra refresh but then refuse every output type with it (the
        // Qualcomm encoder, 2026-12-12): try again without it.
        for refresh in [true, false] {
            if !refresh {
                if intra_refresh.is_none() || config.intra_refresh.is_none() {
                    break;
                }
                warn!("the H.264 encoder takes no output type with intra refresh; it stays off");
                let _ = this.codec_set(&CODECAPI_AVEncVideoGradualIntraRefresh, VARIANT::from(0u32));
                intra_refresh = Some(0);
            }
            for candidate in [
                eAVEncH264VProfile_High,
                eAVEncH264VProfile_Main,
                eAVEncH264VProfile_Base,
            ] {
                let candidate = flag_bits(candidate.0);
                match this.set_output_type(coded, config, candidate) {
                    Ok(()) => {
                        profile = candidate;
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            if profile != 0 {
                break;
            }
        }
        if profile == 0 {
            return Err(format!(
                "no H.264 profile accepted: {}",
                last_error.map(|e| e.to_string()).unwrap_or_default()
            ));
        }
        this.set_input_type(coded, config)
            .map_err(step("setting the NV12 input type"))?;
        // The bounds route, where a fixed quantiser per frame is not available.
        if qp_control == QpControl::None
            && this
                .codec_set(&CODECAPI_AVEncVideoMinQP, VARIANT::from(u32::from(config.initial_qp)))
                .is_ok()
            && this
                .codec_set(&CODECAPI_AVEncVideoMaxQP, VARIANT::from(u32::from(config.initial_qp)))
                .is_ok()
        {
            qp_control = QpControl::Bounds;
        }
        // The B-frame count is reported 0 when the encoder (or the profile) uses none.
        let no_b_frames = b_frames_off || this.codec_get_u32(&CODECAPI_AVEncMPVDefaultBPictureCount) == Some(0);

        if asynchronous {
            this.events = Some(
                this.transform
                    .cast::<IMFMediaEventGenerator>()
                    .map_err(step("the asynchronous transform has no events"))?,
            );
        }
        // SAFETY: valid, configured transform.
        unsafe { this.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
            .map_err(step("beginning to stream"))?;
        // SAFETY: as above.
        unsafe { this.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }
            .map_err(step("starting the stream"))?;
        Ok((
            this,
            Settings {
                low_latency,
                no_b_frames,
                endless_gop,
                qp: qp_control,
                force_key_frame,
                intra_refresh,
                roi,
                profile,
            },
        ))
    }

    fn set_output_type(
        &self,
        (width, height): (u32, u32),
        config: &EncoderConfig,
        profile: u32,
    ) -> windows::core::Result<()> {
        // SAFETY: creates an empty media type.
        let output = unsafe { MFCreateMediaType() }?;
        set_video_attributes(&output, (width, height), config.frame_rate)?;
        // SAFETY: valid media type and static keys, here and below.
        unsafe { output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }?;
        // SAFETY: as above.
        unsafe { output.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate.max(1)) }?;
        // SAFETY: as above.
        unsafe { output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile) }?;
        // SAFETY: valid transform and media type.
        unsafe { self.transform.SetOutputType(0, &output, 0) }
    }

    fn set_input_type(&self, (width, height): (u32, u32), config: &EncoderConfig) -> windows::core::Result<()> {
        // SAFETY: creates an empty media type.
        let input = unsafe { MFCreateMediaType() }?;
        set_video_attributes(&input, (width, height), config.frame_rate)?;
        // SAFETY: valid media type and static key.
        unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }?;
        // SAFETY: valid transform and media type.
        if unsafe { self.transform.SetInputType(0, &input, 0) }.is_ok() {
            return Ok(());
        }
        // Some encoders want one of their own NV12 types, completed.
        for index in 0u32.. {
            // SAFETY: valid transform; enumeration ends with an error.
            let candidate: IMFMediaType = unsafe { self.transform.GetInputAvailableType(0, index) }?;
            // SAFETY: valid media type and static key.
            if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }? != MFVideoFormat_NV12 {
                continue;
            }
            set_video_attributes(&candidate, (width, height), config.frame_rate)?;
            // SAFETY: valid transform and media type.
            return unsafe { self.transform.SetInputType(0, &candidate, 0) };
        }
        Err(E_FAIL.into())
    }

    fn codec_set(&self, api: &GUID, value: VARIANT) -> windows::core::Result<()> {
        let codec = self.codec.as_ref().ok_or_else(windows::core::Error::empty)?;
        // SAFETY: valid interface; the property id and the value outlive the call.
        unsafe { codec.SetValue(api, &value) }
    }

    fn codec_get_u32(&self, api: &GUID) -> Option<u32> {
        let codec = self.codec.as_ref()?;
        // SAFETY: valid interface; the property id outlives the call.
        let value = unsafe { codec.GetValue(api) }.ok()?;
        u32::try_from(&value).ok()
    }

    /// Whether the encoder supports the property (`S_OK` exactly; `S_FALSE` means no).
    fn codec_supported(&self, api: &GUID) -> bool {
        self.codec.as_ref().is_some_and(|codec| {
            // SAFETY: valid interface pointer and property id; `IsSupported` only reads them.
            let result = unsafe { (windows::core::Interface::vtable(codec).IsSupported)(codec.as_raw(), api) };
            result.0 == 0
        })
    }

    /// Sets the quantiser of the next frames; `false` when the encoder refused it.
    fn set_qp(&self, control: QpControl, qp: u8) -> bool {
        let result = match control {
            QpControl::PerFrame => self.codec_set(&CODECAPI_AVEncVideoEncodeQP, VARIANT::from(u64::from(qp))),
            QpControl::Bounds => self
                .codec_set(&CODECAPI_AVEncVideoMinQP, VARIANT::from(u32::from(qp)))
                .and_then(|()| self.codec_set(&CODECAPI_AVEncVideoMaxQP, VARIANT::from(u32::from(qp)))),
            QpControl::None => return false,
        };
        if let Err(error) = &result {
            debug!(%error, qp, "the H.264 encoder refused a quantiser");
        }
        result.is_ok()
    }

    /// Hands `sample` to the transform and returns the sample of its access unit.
    fn encode(&mut self, sample: &IMFSample) -> EncoderResult<IMFSample> {
        match self.events.clone() {
            Some(events) => self.encode_async(&events, sample),
            None => {
                // SAFETY: valid transform and sample.
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(error("the H.264 encoder rejected the picture"))?;
                self.output()?
                    .ok_or_else(|| EncoderError::msg("the H.264 encoder returned no access unit"))
            }
        }
    }

    fn encode_async(&mut self, events: &IMFMediaEventGenerator, sample: &IMFSample) -> EncoderResult<IMFSample> {
        let deadline = Instant::now() + ENCODE_TIMEOUT;
        let mut early = None;
        while self.need_input == 0 {
            match wait_event(events, deadline)? {
                kind if kind == flag_bits(METransformNeedInput.0) => self.need_input += 1,
                kind if kind == flag_bits(METransformHaveOutput.0) => early = self.output()?.or(early),
                _ => {}
            }
        }
        if early.is_some() {
            warn!("the H.264 encoder returned an access unit before it was given a picture");
        }
        // SAFETY: valid transform and sample; the transform asked for input.
        unsafe { self.transform.ProcessInput(0, sample, 0) }
            .map_err(error("the H.264 encoder rejected the picture"))?;
        self.need_input -= 1;
        loop {
            match wait_event(events, deadline)? {
                kind if kind == flag_bits(METransformNeedInput.0) => self.need_input += 1,
                kind if kind == flag_bits(METransformHaveOutput.0) => {
                    if let Some(output) = self.output()? {
                        return Ok(output);
                    }
                }
                _ => {}
            }
        }
    }

    /// One `ProcessOutput`: the access unit, or `None` when the transform needs more input.
    fn output(&mut self) -> EncoderResult<Option<IMFSample>> {
        for _ in 0..4 {
            // SAFETY: valid transform.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                .map_err(error("failed to query the H.264 encoder output"))?;
            let provides = info.dwFlags & flag_bits(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0) != 0;
            let sample = if provides {
                None
            } else {
                Some(output_sample(info.cbSize.max(1 << 20)).map_err(error("failed to allocate an output sample"))?)
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: core::mem::ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: core::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: valid transform; the array holds one initialized buffer description.
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            let [output] = output;
            let sample = core::mem::ManuallyDrop::into_inner(output.pSample);
            drop(core::mem::ManuallyDrop::into_inner(output.pEvents));
            match result {
                Ok(()) => return Ok(sample),
                Err(failure) if failure.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(failure) if failure.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The encoder changed its output type (new sequence header): take it as is.
                    // SAFETY: valid transform.
                    let changed = unsafe { self.transform.GetOutputAvailableType(0, 0) }
                        .map_err(error("failed to follow an H.264 encoder format change"))?;
                    // SAFETY: valid transform and media type.
                    unsafe { self.transform.SetOutputType(0, &changed, 0) }
                        .map_err(error("failed to follow an H.264 encoder format change"))?;
                    // An asynchronous transform announces the output again with its own event;
                    // calling `ProcessOutput` before that fails with `E_UNEXPECTED` (the Intel
                    // encoder, 2026-12-12).
                    if self.events.is_some() {
                        return Ok(None);
                    }
                }
                Err(failure) => return Err(EncoderError::new("the H.264 encoder failed", failure)),
            }
        }
        Err(EncoderError::msg("the H.264 encoder kept changing its format"))
    }
}

impl Drop for Transform {
    fn drop(&mut self) {
        // SAFETY: valid transform; ending a stream that may not have started is harmless.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
        // SAFETY: as above.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
        if self.events.is_some()
            && let Ok(shutdown) = self.transform.cast::<IMFShutdown>()
        {
            // SAFETY: valid interface; the transform is not used after this.
            let _ = unsafe { shutdown.Shutdown() };
        }
        if let Some(activate) = &self.activate {
            // SAFETY: valid activation object whose transform is no longer used.
            let _ = unsafe { activate.ShutdownObject() };
        }
    }
}

/// Sets what input and output types share: video, size, rate, progressive, square pixels, and
/// BT.709 full range (which is what the video processor writes and what MS-RDPEGFX clients apply).
fn set_video_attributes(
    media_type: &IMFMediaType,
    (width, height): (u32, u32),
    rate: u32,
) -> windows::core::Result<()> {
    // SAFETY: valid media type and static key.
    unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }?;
    let sizes = [
        (MF_MT_FRAME_SIZE, (u64::from(width) << 32) | u64::from(height)),
        (MF_MT_FRAME_RATE, (u64::from(rate.max(1)) << 32) | 1),
        (MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1),
    ];
    for (key, value) in sizes {
        // SAFETY: valid media type; the key outlives the call.
        unsafe { media_type.SetUINT64(&key, value) }?;
    }
    let values = [
        (MF_MT_INTERLACE_MODE, flag_bits(MFVideoInterlace_Progressive.0)),
        (MF_MT_VIDEO_NOMINAL_RANGE, flag_bits(MFNominalRange_0_255.0)),
        (MF_MT_YUV_MATRIX, flag_bits(MFVideoTransferMatrix_BT709.0)),
        (MF_MT_VIDEO_PRIMARIES, flag_bits(MFVideoPrimaries_BT709.0)),
        (MF_MT_TRANSFER_FUNCTION, flag_bits(MFVideoTransFunc_709.0)),
    ];
    for (key, value) in values {
        // SAFETY: valid media type; the key outlives the call.
        unsafe { media_type.SetUINT32(&key, value) }?;
    }
    Ok(())
}

/// Waits for the next event of an asynchronous transform until `deadline`; its type.
fn wait_event(events: &IMFMediaEventGenerator, deadline: Instant) -> EncoderResult<u32> {
    loop {
        // SAFETY: valid event generator; the call does not block.
        match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => {
                // SAFETY: valid event.
                let kind = unsafe { event.GetType() }.map_err(error("failed to read an H.264 encoder event"))?;
                // SAFETY: valid event.
                let status = unsafe { event.GetStatus() }.map_err(error("failed to read an H.264 encoder event"))?;
                if kind == flag_bits(MEError.0) || status.is_err() {
                    return Err(EncoderError::new(
                        "the H.264 encoder reported an error",
                        windows::core::Error::from(status),
                    ));
                }
                return Ok(kind);
            }
            Err(failure) if failure.code() == MF_E_NO_EVENTS_AVAILABLE => {
                if Instant::now() >= deadline {
                    return Err(EncoderError::msg("the H.264 encoder did not answer in time"));
                }
                std::thread::sleep(EVENT_POLL);
            }
            Err(failure) => return Err(EncoderError::new("the H.264 encoder's events failed", failure)),
        }
    }
}

/// The video processor converting BGRA pictures to NV12, and the NV12 textures it writes.
struct Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext,
    video_device: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    /// Input views of the textures last converted, newest last. The texture is kept, so its
    /// address is not reused by another while the view is cached.
    inputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    /// Where the software encoder's pictures are read back from.
    staging: Option<ID3D11Texture2D>,
    picture: (u32, u32),
    coded: (u32, u32),
    full_range: bool,
}

impl Converter {
    fn new(
        device: &ID3D11Device,
        picture: (u32, u32),
        coded: (u32, u32),
        read_back: bool,
    ) -> windows::core::Result<Self> {
        let video_device: ID3D11VideoDevice = device.cast()?;
        // SAFETY: valid device.
        let context = unsafe { device.GetImmediateContext() }?;
        let video_context: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let description = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: picture.0,
            InputHeight: picture.1,
            OutputFrameRate: rate,
            OutputWidth: coded.0,
            OutputHeight: coded.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        // SAFETY: valid video device; the description outlives the call.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&description) }?;
        // SAFETY: valid video device and enumerator.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }?;

        let source = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(picture.0).map_err(|_| E_FAIL)?,
            bottom: i32::try_from(picture.1).map_err(|_| E_FAIL)?,
        };
        let target = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(coded.0).map_err(|_| E_FAIL)?,
            bottom: i32::try_from(coded.1).map_err(|_| E_FAIL)?,
        };
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        // SAFETY: valid video context and processor, here and in the calls below; the
        // rectangles and the colour outlive each call.
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE)
        };
        // SAFETY: as above.
        unsafe { video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false) };
        // SAFETY: as above.
        unsafe { video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source)) };
        // SAFETY: as above.
        unsafe { video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&source)) };
        // SAFETY: as above.
        unsafe { video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target)) };
        // SAFETY: as above.
        unsafe { video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black) };
        // BT.709 full range out of full-range RGB: through the colour-space API where the driver
        // has it and accepts the conversion, otherwise the older flags.
        let supported = enumerator
            .cast::<ID3D11VideoProcessorEnumerator1>()
            .is_ok_and(|enumerator| {
                // SAFETY: valid enumerator; plain values in and out.
                unsafe {
                    enumerator.CheckVideoProcessorFormatConversion(
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                        DXGI_FORMAT_NV12,
                        DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                    )
                }
                .is_ok_and(|supported| supported.as_bool())
            });
        let full_range = match video_context.cast::<ID3D11VideoContext1>() {
            Ok(context1) if supported => {
                // SAFETY: valid video context and processor.
                unsafe {
                    context1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)
                };
                // SAFETY: as above.
                unsafe {
                    context1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709)
                };
                true
            }
            _ => {
                // Bits: usage 0, RGB range 0 (full), matrix 1 (BT.709), xvYCC 0, nominal range 2
                // (0-255).
                let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0b00_0100 };
                let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0b10_0100 };
                // SAFETY: valid video context and processor; the description outlives the call.
                unsafe { video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input) };
                // SAFETY: as above.
                unsafe { video_context.VideoProcessorSetOutputColorSpace(&processor, &output) };
                false
            }
        };

        let mut outputs = Vec::with_capacity(NV12_POOL);
        for _ in 0..NV12_POOL {
            let texture = nv12_texture(device, coded)?;
            let description = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut view = None;
            // SAFETY: valid video device, texture and enumerator; the description and the out
            // pointer are valid locals.
            unsafe {
                video_device.CreateVideoProcessorOutputView(&texture, &enumerator, &description, Some(&mut view))
            }?;
            outputs.push((texture, view.ok_or_else(windows::core::Error::empty)?));
        }
        let staging = if read_back {
            let mut description = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid texture; the out pointer is a valid local.
            unsafe { outputs[0].0.GetDesc(&mut description) };
            let description = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: flag_bits(D3D11_CPU_ACCESS_READ.0),
                MiscFlags: 0,
                ..description
            };
            let mut staging = None;
            // SAFETY: valid device; the description and the out pointer are valid locals.
            unsafe { device.CreateTexture2D(&description, None, Some(&mut staging)) }?;
            staging
        } else {
            None
        };
        Ok(Self {
            device: device.clone(),
            context,
            video_context,
            video_device,
            enumerator,
            processor,
            outputs,
            next: 0,
            inputs: Vec::new(),
            staging,
            picture,
            coded,
            full_range,
        })
    }

    /// Queues the conversion of `texture` into the next NV12 texture and returns that.
    fn convert(&mut self, texture: &ID3D11Texture2D) -> windows::core::Result<ID3D11Texture2D> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture; the out pointer is a valid local.
        unsafe { texture.GetDesc(&mut description) };
        if description.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || description.Width < self.picture.0
            || description.Height < self.picture.1
        {
            return Err(windows::core::Error::new(
                E_FAIL,
                "the picture is not a BGRA texture of the picture's size",
            ));
        }
        let input = self.input_view(texture)?;
        let (output, view) = self.outputs[self.next].clone();
        self.next = (self.next + 1) % self.outputs.len();
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: core::mem::ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: valid video context, processor and output view; the stream refers to a valid
        // input view, which the call does not keep.
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &view, 0, &streams)
        };
        let [stream] = streams;
        drop(core::mem::ManuallyDrop::into_inner(stream.pInputSurface));
        result?;
        Ok(output)
    }

    fn input_view(&mut self, texture: &ID3D11Texture2D) -> windows::core::Result<ID3D11VideoProcessorInputView> {
        if let Some((_, view)) = self.inputs.iter().find(|(known, _)| known == texture) {
            return Ok(view.clone());
        }
        let description = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        // SAFETY: valid video device, texture and enumerator; the description and the out pointer
        // are valid locals.
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(texture, &self.enumerator, &description, Some(&mut view))
        }?;
        let view = view.ok_or_else(windows::core::Error::empty)?;
        if self.inputs.len() >= INPUT_VIEWS {
            self.inputs.remove(0);
        }
        self.inputs.push((texture.clone(), view.clone()));
        Ok(view)
    }

    /// Copies an NV12 texture to memory as a tight NV12 picture of the coded size.
    fn read_back(&self, nv12: &ID3D11Texture2D) -> windows::core::Result<Vec<u8>> {
        let staging = self.staging.as_ref().ok_or_else(windows::core::Error::empty)?;
        // SAFETY: valid textures of the same description, but for usage, on this device.
        unsafe { self.context.CopyResource(staging, nv12) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture with CPU read access; the out pointer is a valid local.
        unsafe { self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }?;
        let (width, height) = (
            usize::try_from(self.coded.0).unwrap_or(0),
            usize::try_from(self.coded.1).unwrap_or(0),
        );
        let pitch = usize::try_from(mapped.RowPitch).unwrap_or(0);
        let mut picture = Vec::with_capacity(width * height * 3 / 2);
        if pitch >= width && !mapped.pData.is_null() {
            // NV12 maps as `height` luma rows, then `height / 2` rows of interleaved chroma.
            for row in 0..height + height / 2 {
                // SAFETY: the mapped texture holds `height * 3 / 2` rows of `pitch` bytes until
                // `Unmap`, so row `row` starts inside it.
                let start = unsafe { mapped.pData.cast::<u8>().add(row * pitch) };
                // SAFETY: `width <= pitch` bytes of that row are readable until `Unmap`.
                let line = unsafe { core::slice::from_raw_parts(start, width) };
                picture.extend_from_slice(line);
            }
        }
        // SAFETY: balances the successful `Map`.
        unsafe { self.context.Unmap(staging, 0) };
        if picture.is_empty() {
            return Err(E_FAIL.into());
        }
        Ok(picture)
    }
}

/// An NV12 texture the video processor can write and an encoder can read.
fn nv12_texture(device: &ID3D11Device, (width, height): (u32, u32)) -> windows::core::Result<ID3D11Texture2D> {
    let mut last = None;
    // Encoders may want their input bound for video encoding; not every driver allows it.
    for bind in [
        D3D11_BIND_FLAG(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0),
        D3D11_BIND_RENDER_TARGET,
    ] {
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: flag_bits(bind.0),
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: valid device; the description and the out pointer are valid locals.
        match unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) } {
            Ok(()) => return texture.ok_or_else(windows::core::Error::empty),
            Err(failure) => last = Some(failure),
        }
    }
    Err(last.unwrap_or_else(windows::core::Error::empty))
}

#[cfg(test)]
#[path = "encoder_tests.rs"]
mod tests;
