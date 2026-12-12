//! H.264 decoding with the Media Foundation decoder transform.

mod encoder;
mod shared;

use core::time::Duration;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use ironrdp_egfx::decode::{
    DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder, OpaquePicture, Yuv420Frame,
};
use ironrdp_egfx::pdu::{avc_to_annex_b_into, is_avc_format};
use tracing::{debug, warn};
use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_H264_VLD_NOFGT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer2, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_VERSION,
    MF2DBuffer_LockFlags_Read, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::Interface as _;

/// Longest time a decode waits for the worker thread. Pictures normally decode in milliseconds,
/// and the caller is blocked meanwhile.
const DECODE_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest time creating the decoder waits for Media Foundation to start.
///
/// Starting COM, Media Foundation and the transform cold can take seconds on a loaded machine.
/// The graphics pipeline creates its decoder once per connection and loses H.264 for the whole
/// session when this expires, so it allows for that rather than for the usual start.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// Spacing of the synthetic sample times, in 100-ns units (30 frames per second).
const SAMPLE_DURATION: i64 = 333_333;

pub use ironrdp_egfx::decode::YuvMatrix;

/// Luma scale and offset, then V-to-R, U-to-G, V-to-G and U-to-B factors, in 16.16 fixed point.
fn coefficients(matrix: YuvMatrix) -> (i32, i32, [i32; 4]) {
    match matrix {
        // 255/219, 1.596, 0.392, 0.813, 2.017
        YuvMatrix::Bt601Limited => (76_309, 16, [104_597, 25_675, 53_279, 132_201]),
        // 1, 1.5748, 0.1873, 0.4681, 1.8556
        YuvMatrix::Bt709Full => (65_536, 0, [103_206, 12_276, 30_679, 121_609]),
    }
}

pub use encoder::{
    EncodedFrame, EncoderCapabilities, EncoderConfig, EncoderSelection, FrameSettings, MediaFoundationH264Encoder,
    QpControl, RefinementProbe,
};
pub use shared::{AdapterLuid, SharedNv12Picture};

enum Command {
    Decode(Vec<u8>, Want, mpsc::SyncSender<DecoderResult<Decoded>>),
    Reset,
}

/// Where the caller wants the decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// In system memory.
    Memory,
    /// In a shared texture when the decoder makes them, otherwise in system memory.
    Shared,
}

/// A picture the worker decoded.
enum Decoded {
    Memory(Picture),
    Shared(SharedNv12Picture),
}

/// A decoded NV12 picture.
struct Picture {
    pixels: Vec<u8>,
    format: OutputFormat,
    /// The transform returned the picture in GPU memory.
    from_gpu: bool,
}

/// Whether the decoder may decode on the GPU.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HardwareDecode {
    /// Decode on the CPU.
    #[default]
    Off,
    /// Decode through DirectX Video Acceleration on a hardware Direct3D 11 device, and on the CPU
    /// when the GPU, its driver or the transform cannot.
    ///
    /// Where the pictures go is [`MediaFoundationOptions::output`].
    Auto,
}

/// Where a decoder decoding on the GPU puts the pictures [`H264Decoder::decode_picture`] returns.
///
/// [`H264Decoder::decode`] and [`H264Decoder::decode_yuv420`] always copy them to system memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PictureOutput {
    /// Copied to system memory: [`DecodedPicture::Yuv420`].
    #[default]
    Memory,
    /// Copied on the GPU into a texture other devices can open: a [`DecodedPicture::Opaque`]
    /// picture whose handle is a [`SharedNv12Picture`]. Nothing is copied to system memory, except
    /// while the decoder's textures are all held by pictures: then the picture comes as
    /// [`DecodedPicture::Yuv420`] planes, so a consumer must take both.
    ///
    /// Only a graphics pipeline in external composition uses such pictures. When the device
    /// cannot share textures and fences, the decoder decodes on the CPU instead, and
    /// [`H264Decoder::supports_opaque_pictures`] is `false`.
    SharedTexture,
}

/// How [`MediaFoundationH264Decoder`] decodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaFoundationOptions {
    pub hardware: HardwareDecode,
    /// Where pictures decoded on the GPU go. Ignored with [`HardwareDecode::Off`].
    pub output: PictureOutput,
    /// The adapter the decoder's device must be on, such as the one whose device consumes
    /// [`SharedNv12Picture`]s; the default adapter when `None`. When that adapter is not there or
    /// cannot decode, the decoder decodes on the CPU. Ignored with [`HardwareDecode::Off`].
    pub adapter: Option<AdapterLuid>,
}

/// Creates the Direct3D 11 device the transform decodes on.
type CreateDevice = Box<dyn FnOnce() -> windows::core::Result<ID3D11Device> + Send>;

/// What the worker needs to decode on the GPU.
struct GpuSetup {
    create_device: CreateDevice,
    /// Share pictures through a pool of at most this many textures, and count their handles there.
    share: Option<(usize, shared::HandleCount)>,
}

/// How the worker set the transform up.
#[derive(Debug, Clone, Copy)]
struct Started {
    hardware: bool,
    shared: bool,
}

/// H.264 decoder backed by the Microsoft H.264 decoder transform shipped with Windows.
///
/// [`H264Decoder::decode`] converts pictures with the matrix given at creation, and
/// [`H264Decoder::decode_yuv420`] returns their planes. With [`PictureOutput::SharedTexture`],
/// [`H264Decoder::decode_picture`] returns pictures that stay on the GPU.
pub struct MediaFoundationH264Decoder {
    commands: Option<mpsc::Sender<Command>>,
    thread: Option<JoinHandle<()>>,
    matrix: YuvMatrix,
    started: Started,
}

impl MediaFoundationH264Decoder {
    /// Creates a decoder converting pictures with `matrix`, decoding on the CPU.
    ///
    /// Fails when Media Foundation or its H.264 decoder is unavailable.
    pub fn new(matrix: YuvMatrix) -> DecoderResult<Self> {
        Self::with_options(matrix, MediaFoundationOptions::default())
    }

    /// Creates a decoder converting pictures with `matrix`, decoding as `options` ask.
    ///
    /// With [`HardwareDecode::Auto`], a failure to set up decoding on the GPU (for
    /// [`PictureOutput::SharedTexture`], sharing included) is logged and the decoder decodes on
    /// the CPU; [`MediaFoundationH264Decoder::uses_hardware`] tells which.
    /// Fails when Media Foundation or its H.264 decoder is unavailable.
    pub fn with_options(matrix: YuvMatrix, options: MediaFoundationOptions) -> DecoderResult<Self> {
        let share = (shared::SHARED_TEXTURE_LIMIT, shared::HandleCount::default());
        Self::with_share(matrix, options, share)
    }

    /// Like [`MediaFoundationH264Decoder::with_options`], sharing through at most `limit` textures
    /// whose handles `handles` counts.
    fn with_share(
        matrix: YuvMatrix,
        options: MediaFoundationOptions,
        (limit, handles): (usize, shared::HandleCount),
    ) -> DecoderResult<Self> {
        let gpu = match options.hardware {
            HardwareDecode::Off => None,
            HardwareDecode::Auto => Some(GpuSetup {
                create_device: device_creator(options.adapter),
                share: (options.output == PictureOutput::SharedTexture).then_some((limit, handles)),
            }),
        };
        Self::start(matrix, gpu)
    }

    /// Whether the transform decodes on a Direct3D 11 device.
    pub fn uses_hardware(&self) -> bool {
        self.started.hardware
    }

    fn start(matrix: YuvMatrix, gpu: Option<GpuSetup>) -> DecoderResult<Self> {
        let (commands, command_receiver) = mpsc::channel();
        let (ready, ready_receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("h264-decoder".to_owned())
            .spawn(move || worker_main(&command_receiver, &ready, gpu))
            .map_err(|error| DecoderError::new("failed to spawn the H.264 decoder thread", error))?;
        match ready_receiver.recv_timeout(START_TIMEOUT) {
            Ok(Ok(started)) => Ok(Self {
                commands: Some(commands),
                thread: Some(thread),
                matrix,
                started,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(DecoderError::new(
                    "failed to create the Media Foundation H.264 decoder",
                    error,
                ))
            }
            Err(_) => Err(DecoderError::msg(
                "the Media Foundation H.264 decoder did not start in time",
            )),
        }
    }

    /// Decodes `data` into a picture in system memory.
    fn decode_to_memory(&mut self, data: &[u8]) -> DecoderResult<Picture> {
        match self.request(data, Want::Memory)? {
            Decoded::Memory(picture) => Ok(picture),
            Decoded::Shared(_) => Err(DecoderError::msg(
                "the H.264 decoder shared a picture asked for in memory",
            )),
        }
    }

    fn request(&mut self, data: &[u8], want: Want) -> DecoderResult<Decoded> {
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| DecoderError::msg("the H.264 decoder thread has stopped"))?;
        let (reply, response) = mpsc::sync_channel(1);
        commands
            .send(Command::Decode(data.to_vec(), want, reply))
            .map_err(|_| DecoderError::msg("the H.264 decoder thread has stopped"))?;
        match response.recv_timeout(DECODE_TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                // A hung transform would stall every later sample, and joining it would block the
                // session: later decodes fail at once and the thread is left to end on its own.
                self.commands = None;
                drop(self.thread.take());
                Err(DecoderError::msg("the H.264 decoder did not answer and was abandoned"))
            }
        }
    }
}

impl H264Decoder for MediaFoundationH264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        let Picture { pixels, format, .. } = self.decode_to_memory(data)?;
        let (Ok(width), Ok(height)) = (usize::try_from(format.width), usize::try_from(format.height)) else {
            return Err(DecoderError::msg("H.264 picture dimensions overflow"));
        };
        let rgba = nv12_to_rgba(&pixels, width, height, format.stride, self.matrix)
            .ok_or_else(|| DecoderError::msg("the H.264 picture is smaller than its format"))?;
        Ok(DecodedFrame::new(rgba, format.width, format.height))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let Picture { pixels, format, .. } = self.decode_to_memory(data)?;
        nv12_to_yuv420(&pixels, format)
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    /// With [`PictureOutput::SharedTexture`] and a device that shares, a [`SharedNv12Picture`] in
    /// a [`DecodedPicture::Opaque`] picture, or YUV planes while every shared texture is held;
    /// otherwise YUV planes.
    fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<DecodedPicture> {
        if !self.started.shared {
            return self.decode_yuv420(data).map(DecodedPicture::Yuv420);
        }
        match self.request(data, Want::Shared)? {
            Decoded::Shared(picture) => {
                let (width, height) = (picture.width(), picture.height());
                Ok(OpaquePicture::new(Box::new(picture), width, height).into())
            }
            Decoded::Memory(Picture { pixels, format, .. }) => nv12_to_yuv420(&pixels, format).map(Into::into),
        }
    }

    fn supports_opaque_pictures(&self) -> bool {
        self.started.shared
    }

    fn reset(&mut self) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(Command::Reset);
        }
    }
}

impl Drop for MediaFoundationH264Decoder {
    fn drop(&mut self) {
        // Closing the command channel ends the worker after its current picture.
        self.commands = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worker_main(
    commands: &mpsc::Receiver<Command>,
    ready: &mpsc::SyncSender<Result<Started, windows::core::Error>>,
    gpu: Option<GpuSetup>,
) {
    let _media_foundation = match MediaFoundationThread::initialize() {
        Ok(media_foundation) => media_foundation,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut transform = match Transform::create(gpu) {
        Ok(transform) => transform,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let started = Started {
        hardware: transform.gpu.is_some(),
        shared: transform.shared.is_some(),
    };
    if ready.send(Ok(started)).is_err() {
        return;
    }
    while let Ok(command) = commands.recv() {
        match command {
            Command::Decode(data, want, reply) => {
                let _ = reply.send(transform.decode(&data, want));
            }
            Command::Reset => transform.flush(),
        }
    }
}

/// Initializes COM for the multithreaded apartment and starts Media Foundation on this thread.
struct MediaFoundationThread;

impl MediaFoundationThread {
    fn initialize() -> windows::core::Result<Self> {
        // SAFETY: balanced by `CoUninitialize` in `Drop` or below.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        // SAFETY: COM is initialized on this thread.
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            // SAFETY: balances the successful `CoInitializeEx` above.
            unsafe { CoUninitialize() };
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundationThread {
    fn drop(&mut self) {
        // SAFETY: balances the successful `MFStartup` in `initialize`.
        let _ = unsafe { MFShutdown() };
        // SAFETY: balances the successful `CoInitializeEx` in `initialize`.
        unsafe { CoUninitialize() };
    }
}

/// Layout of the NV12 pictures the transform produces.
#[derive(Debug, Clone, Copy)]
struct OutputFormat {
    width: u32,
    height: u32,
    stride: usize,
}

/// The decoder transform. Lives on the worker thread only.
struct Transform {
    transform: IMFTransform,
    /// The device the transform decodes on, if any.
    gpu: Option<Gpu>,
    /// The shared textures pictures are copied into, when the device shares them.
    shared: Option<shared::SharedOutput>,
    /// A picture came back in system memory although the transform decodes on a device.
    noticed_cpu_output: bool,
    /// A picture was copied to memory because every shared texture was held.
    noticed_full_pool: bool,
    output: OutputFormat,
    sample_time: i64,
    annex_b: Vec<u8>,
}

/// Why decoding on the GPU could not be set up.
#[derive(Debug)]
struct SetupError {
    step: &'static str,
    error: Option<windows::core::Error>,
}

impl SetupError {
    fn at(step: &'static str) -> impl FnOnce(windows::core::Error) -> Self {
        move |error| Self {
            step,
            error: Some(error),
        }
    }
}

impl core::fmt::Display for SetupError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match &self.error {
            Some(error) => write!(f, "{}: {error}", self.step),
            None => f.write_str(self.step),
        }
    }
}

/// The Direct3D 11 device the transform decodes on.
struct Gpu {
    device: ID3D11Device,
    /// Held for as long as the transform uses the device.
    _manager: IMFDXGIDeviceManager,
    adapter: String,
    luid: AdapterLuid,
}

impl Gpu {
    /// Creates a device and hands it to `transform`, which must not have media types yet.
    fn attach(transform: &IMFTransform, create_device: CreateDevice) -> Result<Self, SetupError> {
        // SAFETY: valid transform.
        let attributes =
            unsafe { transform.GetAttributes() }.map_err(SetupError::at("reading the transform attributes"))?;
        // SAFETY: valid attribute store and static key.
        if unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 0 {
            return Err(SetupError {
                step: "the transform does not take a Direct3D 11 device",
                error: None,
            });
        }
        let device = create_device().map_err(SetupError::at("creating the Direct3D 11 device"))?;
        if !decodes_h264(&device) {
            return Err(SetupError {
                step: "the GPU has no H.264 decoder for NV12",
                error: None,
            });
        }
        // The transform and Media Foundation's buffers use the device from several threads.
        let multithread: ID3D11Multithread = device.cast().map_err(SetupError::at("protecting the device"))?;
        // SAFETY: valid interface; returns the previous setting.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };

        let mut token = 0u32;
        let mut manager = None;
        // SAFETY: out pointers are valid locals.
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
            .map_err(SetupError::at("creating the DXGI device manager"))?;
        let manager = manager.ok_or(SetupError {
            step: "creating the DXGI device manager returned nothing",
            error: None,
        })?;
        // SAFETY: valid manager and device; `token` came with the manager.
        unsafe { manager.ResetDevice(&device, token) }.map_err(SetupError::at("handing the device to the manager"))?;
        // SAFETY: valid transform; the message takes the manager's interface pointer, which the
        // transform references for as long as it keeps it.
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw().addr()) }
            .map_err(SetupError::at("handing the device to the transform"))?;
        let (adapter, luid) = adapter_identity(&device).map_err(SetupError::at("identifying the adapter"))?;
        Ok(Self {
            device,
            _manager: manager,
            adapter,
            luid,
        })
    }
}

/// Whether `device` has a DXVA H.264 decoder writing NV12.
fn decodes_h264(device: &ID3D11Device) -> bool {
    let Ok(video) = device.cast::<ID3D11VideoDevice>() else {
        return false;
    };
    // SAFETY: valid video device.
    let count = unsafe { video.GetVideoDecoderProfileCount() };
    let has_profile = (0..count).any(|index| {
        // SAFETY: valid video device; the index is below the count.
        unsafe { video.GetVideoDecoderProfile(index) }
            .is_ok_and(|profile| profile == D3D11_DECODER_PROFILE_H264_VLD_NOFGT)
    });
    // SAFETY: valid video device; the profile is a static GUID.
    has_profile
        && unsafe { video.CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12) }
            .is_ok_and(|supported| supported.as_bool())
}

/// The name and LUID of the adapter `device` is on.
fn adapter_identity(device: &ID3D11Device) -> windows::core::Result<(String, AdapterLuid)> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: valid DXGI device.
    let adapter = unsafe { dxgi.GetAdapter() }?;
    // SAFETY: valid adapter.
    let description = unsafe { adapter.GetDesc() }?;
    let name = description.Description;
    let length = name.iter().position(|unit| *unit == 0).unwrap_or(name.len());
    Ok((
        String::from_utf16_lossy(&name[..length]),
        description.AdapterLuid.into(),
    ))
}

impl Transform {
    /// Creates the transform, on the device `gpu` makes when given and possible (sharing pictures
    /// when it asks to), else decoding on the CPU.
    fn create(gpu: Option<GpuSetup>) -> windows::core::Result<Self> {
        if let Some(gpu) = gpu {
            match Self::create_with(Some(gpu)) {
                Ok(transform) => return Ok(transform),
                Err(error) => warn!(%error, "Unable to decode H.264 on the GPU, decoding on the CPU"),
            }
        }
        Self::create_with(None).map_err(|error| error.error.unwrap_or_else(windows::core::Error::empty))
    }

    fn create_with(gpu: Option<GpuSetup>) -> Result<Self, SetupError> {
        // SAFETY: COM is initialized on the worker thread.
        let transform: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
            .map_err(SetupError::at("creating the transform"))?;
        // SAFETY: valid transform.
        if let Ok(attributes) = unsafe { transform.GetAttributes() } {
            // SAFETY: valid attribute store; low-latency mode returns each picture with its sample.
            if let Err(error) = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) } {
                debug!(%error, "H.264 decoder rejected low-latency mode");
            }
        }

        // The device goes to the transform before the media types, so it negotiates them for DXVA.
        let (gpu, shared) = match gpu {
            Some(GpuSetup { create_device, share }) => {
                let gpu = Gpu::attach(&transform, create_device)?;
                let shared = share
                    .map(|(limit, handles)| shared::SharedOutput::new(&gpu.device, gpu.luid, limit, handles))
                    .transpose()
                    .map_err(SetupError::at("preparing textures to share pictures in"))?;
                (Some(gpu), shared)
            }
            None => (None, None),
        };

        let configure = || -> windows::core::Result<OutputFormat> {
            // SAFETY: creates an empty media type.
            let input = unsafe { MFCreateMediaType() }?;
            // SAFETY: valid media type and static keys.
            unsafe { input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }?;
            // SAFETY: as above.
            unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }?;
            // SAFETY: valid transform and media type.
            unsafe { transform.SetInputType(0, &input, 0) }?;

            let output = select_output(&transform)?;
            // SAFETY: valid, configured transform.
            unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }?;
            // SAFETY: as above.
            unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }?;
            Ok(output)
        };
        let output = configure().map_err(SetupError::at("setting the media types"))?;
        debug!(
            hardware = gpu.is_some(),
            shared = shared.is_some(),
            adapter = gpu.as_ref().map_or("", |gpu| gpu.adapter.as_str()),
            width = output.width,
            height = output.height,
            "Media Foundation H.264 decoder created"
        );
        Ok(Self {
            transform,
            gpu,
            shared,
            noticed_cpu_output: false,
            noticed_full_pool: false,
            output,
            sample_time: 0,
            annex_b: Vec::new(),
        })
    }

    fn decode(&mut self, data: &[u8], want: Want) -> DecoderResult<Decoded> {
        let result = self.decode_on_transform(data, want);
        if result.is_err()
            && let Some(gpu) = &self.gpu
            // SAFETY: valid device.
            && let Err(reason) = unsafe { gpu.device.GetDeviceRemovedReason() }
        {
            // The transform cannot decode on a removed device again; the decoder must be recreated.
            return Err(DecoderError::new("the GPU decoding H.264 was removed or reset", reason));
        }
        result
    }

    fn decode_on_transform(&mut self, data: &[u8], want: Want) -> DecoderResult<Decoded> {
        let data = if is_avc_format(data) {
            avc_to_annex_b_into(data, &mut self.annex_b);
            core::mem::take(&mut self.annex_b)
        } else {
            data.to_vec()
        };
        let sample = self
            .input_sample(&data)
            .map_err(|error| DecoderError::new("failed to prepare the H.264 sample", error))?;
        self.annex_b = data;

        let mut frames = Vec::new();
        // SAFETY: valid transform and sample.
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                // Collect the pending pictures, then retry.
                frames.extend(self.drain()?);
                // SAFETY: as above.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .map_err(|error| DecoderError::new("the H.264 decoder rejected the sample", error))?;
            }
            Err(error) => return Err(DecoderError::new("the H.264 decoder rejected the sample", error)),
        }
        frames.extend(self.drain()?);
        // The last picture is the one this access unit carries; earlier ones are dropped unread.
        let sample = frames
            .pop()
            .ok_or_else(|| DecoderError::msg("the H.264 decoder returned no picture"))?;
        self.deliver(&sample, want)
    }

    /// The picture in `sample`, copied into a shared texture when `want` asks for one and the
    /// pool has room, otherwise into system memory.
    fn deliver(&mut self, sample: &IMFSample, want: Want) -> DecoderResult<Decoded> {
        if want == Want::Shared
            && let Some(shared) = &mut self.shared
        {
            let surface = gpu_surface(sample)
                .and_then(|surface| surface.map(|(_, surface)| sample_texture(&surface)).transpose())
                .map_err(|error| DecoderError::new("failed to find the H.264 picture's texture", error))?;
            if let Some((texture, subresource)) = surface {
                let copied = shared
                    .copy(&texture, subresource, self.output.width, self.output.height)
                    .map_err(|error| {
                        DecoderError::new("failed to copy the H.264 picture to a shared texture", error)
                    })?;
                if let Some(picture) = copied {
                    return Ok(Decoded::Shared(picture));
                }
                if !self.noticed_full_pool {
                    self.noticed_full_pool = true;
                    warn!(
                        "Every shared H.264 texture is still in use; pictures are copied to memory until one is free"
                    );
                }
                debug!("Shared H.264 textures all in use; picture copied to memory");
            }
        }
        let picture = self
            .read_picture(sample)
            .map_err(|error| DecoderError::new("failed to read an H.264 picture", error))?;
        if self.gpu.is_some() && !picture.from_gpu && !self.noticed_cpu_output {
            self.noticed_cpu_output = true;
            warn!("The H.264 decoder given a GPU returned a picture in system memory");
        }
        Ok(Decoded::Memory(picture))
    }

    fn flush(&mut self) {
        // SAFETY: valid transform.
        if let Err(error) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) } {
            warn!(%error, "Failed to flush the H.264 decoder");
        }
    }

    fn input_sample(&mut self, data: &[u8]) -> windows::core::Result<IMFSample> {
        let sample = memory_sample(data)?;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleTime(self.sample_time) }?;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleDuration(SAMPLE_DURATION) }?;
        self.sample_time = self.sample_time.saturating_add(SAMPLE_DURATION);
        Ok(sample)
    }

    /// Returns the samples of the pictures the transform has ready.
    fn drain(&mut self) -> DecoderResult<Vec<IMFSample>> {
        let mut frames = Vec::new();
        loop {
            // SAFETY: valid transform.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                .map_err(|error| DecoderError::new("failed to query the H.264 decoder output", error))?;
            let provides_samples = info.dwFlags & flag_bits(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0) != 0;
            let output_sample = if provides_samples {
                None
            } else {
                Some(
                    output_sample(info.cbSize)
                        .map_err(|error| DecoderError::new("failed to allocate an H.264 picture", error))?,
                )
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: core::mem::ManuallyDrop::new(output_sample),
                dwStatus: 0,
                pEvents: core::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: valid transform; the array holds one initialized buffer description.
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            let [output] = output;
            let picture = core::mem::ManuallyDrop::into_inner(output.pSample);
            drop(core::mem::ManuallyDrop::into_inner(output.pEvents));
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(frames),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output = select_output(&self.transform)
                        .map_err(|error| DecoderError::new("failed to follow an H.264 format change", error))?;
                    debug!(output = ?self.output, "H.264 decoder output format changed");
                    continue;
                }
                Err(error) => return Err(DecoderError::new("the H.264 decoder failed", error)),
            }
            if let Some(picture) = picture {
                frames.push(picture);
            }
        }
    }

    /// Copies the picture in `sample` to system memory.
    fn read_picture(&self, sample: &IMFSample) -> windows::core::Result<Picture> {
        if let Some((buffer, surface)) = gpu_surface(sample)? {
            return read_gpu_picture(&buffer, &surface, self.output);
        }
        Ok(Picture {
            pixels: sample_bytes(sample)?,
            format: self.output,
            from_gpu: false,
        })
    }
}

/// The buffer of `sample` and its texture, when the picture is in GPU memory.
fn gpu_surface(sample: &IMFSample) -> windows::core::Result<Option<(IMFMediaBuffer, IMFDXGIBuffer)>> {
    // SAFETY: valid sample.
    if unsafe { sample.GetBufferCount() }? != 1 {
        return Ok(None);
    }
    // SAFETY: valid sample with one buffer.
    let buffer = unsafe { sample.GetBufferByIndex(0) }?;
    Ok(buffer.cast::<IMFDXGIBuffer>().ok().map(|surface| (buffer, surface)))
}

/// The texture behind `surface` and the subresource holding the picture.
fn sample_texture(surface: &IMFDXGIBuffer) -> windows::core::Result<(ID3D11Texture2D, u32)> {
    let mut texture = core::ptr::null_mut();
    // SAFETY: valid buffer; on success `texture` holds a referenced `ID3D11Texture2D`.
    unsafe { surface.GetResource(&ID3D11Texture2D::IID, &mut texture) }?;
    // SAFETY: `texture` is an owned reference to the interface asked for above.
    let texture = unsafe { ID3D11Texture2D::from_raw(texture) };
    // SAFETY: valid buffer.
    let subresource = unsafe { surface.GetSubresourceIndex() }?;
    Ok((texture, subresource))
}

/// Copies an NV12 picture in a texture to system memory, keeping the rows' pitch.
///
/// Media Foundation copies the texture to a staging texture and maps it: the luma rows start at
/// the first scan line, `pitch` bytes apart, and the chroma rows follow the texture's full
/// height of luma rows, which can exceed the picture's.
fn read_gpu_picture(
    buffer: &IMFMediaBuffer,
    surface: &IMFDXGIBuffer,
    format: OutputFormat,
) -> windows::core::Result<Picture> {
    let (texture, _) = sample_texture(surface)?;
    let mut description = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid texture; the out pointer is a valid local.
    unsafe { texture.GetDesc(&mut description) };

    let buffer: IMF2DBuffer2 = buffer.cast()?;
    let (mut scan_line, mut pitch, mut start, mut length) = (core::ptr::null_mut(), 0i32, core::ptr::null_mut(), 0u32);
    // SAFETY: valid buffer; the out pointers are valid locals.
    unsafe {
        buffer.Lock2DSize(
            MF2DBuffer_LockFlags_Read,
            &mut scan_line,
            &mut pitch,
            &mut start,
            &mut length,
        )
    }?;
    let pixels = (|| {
        if start.is_null() || scan_line < start {
            return None;
        }
        let pitch = usize::try_from(pitch).ok().filter(|pitch| *pitch > 0)?;
        let length = usize::try_from(length).ok()?;
        // SAFETY: the locked buffer holds `length` readable bytes from `start` until `Unlock2D`.
        let locked = unsafe { core::slice::from_raw_parts(start, length) };
        let first = scan_line.addr() - start.addr();
        let rows = usize::try_from(format.height).ok()?;
        let texture_rows = usize::try_from(description.Height).ok()?.max(rows);
        let luma = locked.get(first..first.checked_add(pitch.checked_mul(rows)?)?)?;
        let chroma_start = first.checked_add(pitch.checked_mul(texture_rows)?)?;
        let chroma = locked.get(chroma_start..chroma_start.checked_add(pitch.checked_mul(rows.div_ceil(2))?)?)?;
        let mut pixels = Vec::with_capacity(luma.len() + chroma.len());
        pixels.extend_from_slice(luma);
        pixels.extend_from_slice(chroma);
        Some((pixels, pitch))
    })();
    // SAFETY: balances the successful `Lock2DSize`.
    unsafe { buffer.Unlock2D() }?;
    let (pixels, stride) = pixels.ok_or_else(windows::core::Error::empty)?;
    Ok(Picture {
        pixels,
        format: OutputFormat { stride, ..format },
        from_gpu: true,
    })
}

/// Selects the NV12 output type and returns its layout.
fn select_output(transform: &IMFTransform) -> windows::core::Result<OutputFormat> {
    for index in 0u32.. {
        // SAFETY: valid transform; enumeration ends with an error.
        let candidate: IMFMediaType = unsafe { transform.GetOutputAvailableType(0, index) }?;
        // SAFETY: valid media type and static key.
        if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }? != MFVideoFormat_NV12 {
            continue;
        }
        // SAFETY: valid transform and media type.
        unsafe { transform.SetOutputType(0, &candidate, 0) }?;
        // SAFETY: valid media type and static key.
        let frame_size = unsafe { candidate.GetUINT64(&MF_MT_FRAME_SIZE) }?;
        let width = u32::try_from(frame_size >> 32).map_err(|_| windows::core::Error::empty())?;
        let height = u32::try_from(frame_size & 0xFFFF_FFFF).map_err(|_| windows::core::Error::empty())?;
        // SAFETY: valid media type and static key.
        let stride = unsafe { candidate.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .ok()
            .and_then(|stride| usize::try_from(stride).ok())
            .filter(|stride| *stride != 0 && *stride < 1 << 16)
            .unwrap_or_else(|| usize::try_from(width).unwrap_or(0));
        return Ok(OutputFormat { width, height, stride });
    }
    Err(windows::core::Error::empty())
}

/// A sample holding a copy of `data` in system memory.
fn memory_sample(data: &[u8]) -> windows::core::Result<IMFSample> {
    let length = u32::try_from(data.len()).map_err(|_| windows::core::Error::empty())?;
    // SAFETY: creates a buffer of the sample's size.
    let buffer = unsafe { MFCreateMemoryBuffer(length.max(1)) }?;
    let mut pointer = core::ptr::null_mut();
    // SAFETY: valid buffer; the out pointer is a valid local.
    unsafe { buffer.Lock(&mut pointer, None, None) }?;
    if !pointer.is_null() {
        // SAFETY: the locked buffer holds at least `length` writable bytes until `Unlock`.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len()) };
    }
    // SAFETY: balances the successful `Lock`.
    unsafe { buffer.Unlock() }?;
    // SAFETY: the buffer now holds `length` bytes.
    unsafe { buffer.SetCurrentLength(length) }?;
    // SAFETY: creates an empty sample.
    let sample = unsafe { MFCreateSample() }?;
    // SAFETY: valid sample and buffer.
    unsafe { sample.AddBuffer(&buffer) }?;
    Ok(sample)
}

/// Creates the device on the adapter with `luid`, or the default hardware adapter when `None`.
fn device_creator(luid: Option<AdapterLuid>) -> CreateDevice {
    Box::new(move || match luid {
        None => video_device(None, D3D_DRIVER_TYPE_HARDWARE),
        Some(luid) => video_device(Some(&adapter_with(luid)?), D3D_DRIVER_TYPE_UNKNOWN),
    })
}

/// The adapter with `luid`.
fn adapter_with(luid: AdapterLuid) -> windows::core::Result<IDXGIAdapter> {
    // SAFETY: creates a factory; no preconditions.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
    for index in 0u32.. {
        // SAFETY: valid factory; enumeration ends with `DXGI_ERROR_NOT_FOUND`, returned as is.
        let adapter = unsafe { factory.EnumAdapters1(index) }?;
        // SAFETY: valid adapter.
        if AdapterLuid::from(unsafe { adapter.GetDesc1() }?.AdapterLuid) == luid {
            return adapter.cast();
        }
    }
    Err(E_FAIL.into())
}

/// Creates a Direct3D 11 device able to decode video, on `adapter` (with driver type
/// `D3D_DRIVER_TYPE_UNKNOWN`) or on the default adapter of `driver`.
fn video_device(adapter: Option<&IDXGIAdapter>, driver: D3D_DRIVER_TYPE) -> windows::core::Result<ID3D11Device> {
    let mut device = None;
    // SAFETY: the adapter, if any, is valid; the out pointer is a valid local.
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }?;
    device.ok_or_else(windows::core::Error::empty)
}

fn output_sample(size: u32) -> windows::core::Result<IMFSample> {
    // SAFETY: creates an empty sample.
    let sample = unsafe { MFCreateSample() }?;
    // SAFETY: creates a buffer of the size the transform asks for.
    let buffer = unsafe { MFCreateMemoryBuffer(size.max(1)) }?;
    // SAFETY: valid sample and buffer.
    unsafe { sample.AddBuffer(&buffer) }?;
    Ok(sample)
}

fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    // SAFETY: valid sample.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
    let mut pointer = core::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: valid buffer; out pointers are valid locals.
    unsafe { buffer.Lock(&mut pointer, None, Some(&mut length)) }?;
    let data = usize::try_from(length)
        .ok()
        .filter(|_| !pointer.is_null())
        .map(|length| {
            // SAFETY: the locked buffer holds `length` readable bytes until `Unlock`.
            unsafe { core::slice::from_raw_parts(pointer, length) }.to_vec()
        });
    // SAFETY: balances the successful `Lock`.
    unsafe { buffer.Unlock() }?;
    data.ok_or_else(windows::core::Error::empty)
}

/// Splits an NV12 picture into the planes of a YUV 4:2:0 picture.
fn nv12_to_yuv420(nv12: &[u8], format: OutputFormat) -> DecoderResult<Yuv420Frame> {
    let OutputFormat { width, height, stride } = format;
    let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(DecoderError::msg("H.264 picture dimensions exceed 65535"));
    };
    let chroma_width = usize::from(width.div_ceil(2));
    let chroma_rows = usize::from(height.div_ceil(2));
    let luma_size = stride * usize::from(height);
    let Some(interleaved) = nv12.get(luma_size..luma_size + stride * chroma_rows) else {
        return Err(DecoderError::msg("the H.264 picture is smaller than its format"));
    };
    let mut u = Vec::with_capacity(chroma_width * chroma_rows);
    let mut v = Vec::with_capacity(chroma_width * chroma_rows);
    for row in interleaved.chunks_exact(stride) {
        for pair in row.chunks_exact(2).take(chroma_width) {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }
    Yuv420Frame::new(width, height, nv12[..luma_size].to_vec(), stride, u, v, chroma_width)
}

/// Converts an NV12 picture with `stride`-byte rows to tightly packed RGBA.
///
/// Returns `None` when `nv12` is too small for the picture.
fn nv12_to_rgba(nv12: &[u8], width: usize, height: usize, stride: usize, matrix: YuvMatrix) -> Option<Vec<u8>> {
    let luma_size = stride.checked_mul(height)?;
    let chroma_size = stride.checked_mul(height.div_ceil(2))?;
    if stride < width || nv12.len() < luma_size.checked_add(chroma_size)? {
        return None;
    }
    let (luma, chroma) = nv12.split_at(luma_size);
    let (scale, black, [v_to_r, u_to_g, v_to_g, u_to_b]) = coefficients(matrix);
    let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
    for y in 0..height {
        let luma_row = &luma[y * stride..][..width];
        let chroma_row = &chroma[(y / 2) * stride..][..width.next_multiple_of(2).min(stride)];
        for (x, luma) in luma_row.iter().enumerate() {
            let pair = (x / 2) * 2;
            let (Some(u), Some(v)) = (chroma_row.get(pair), chroma_row.get(pair + 1)) else {
                return None;
            };
            let luma = (i32::from(*luma) - black) * scale + (1 << 15);
            let u = i32::from(*u) - 128;
            let v = i32::from(*v) - 128;
            rgba.push(clamp_channel((luma + v_to_r * v) >> 16));
            rgba.push(clamp_channel((luma - u_to_g * u - v_to_g * v) >> 16));
            rgba.push(clamp_channel((luma + u_to_b * u) >> 16));
            rgba.push(0xFF);
        }
    }
    Some(rgba)
}

fn clamp_channel(value: i32) -> u8 {
    // The clamped value is its own low byte.
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}

fn flag_bits(flag: i32) -> u32 {
    u32::from_ne_bytes(flag.to_ne_bytes())
}

#[cfg(any(test, feature = "test-support"))]
mod test_stream;

/// H.264 test streams, for tests of code that consumes this crate's pictures.
#[cfg(feature = "test-support")]
pub mod test_support {
    use ironrdp_egfx::decode::{DecoderError, DecoderResult};

    use super::MediaFoundationThread;

    /// Encodes `frames` pictures of `width` x `height` pixels (even sizes) with the H.264 encoder
    /// transform shipped with Windows, baseline profile, one Annex B access unit each.
    ///
    /// Even and odd pictures show two different moving patterns, like the two views of AVC444 in
    /// one stream; [`test_picture`] returns them. Starts COM for the multithreaded apartment and
    /// Media Foundation on the calling thread while it runs.
    pub fn encode_test_stream(width: u32, height: u32, frames: usize) -> DecoderResult<Vec<Vec<u8>>> {
        let _media_foundation = MediaFoundationThread::initialize()
            .map_err(|error| DecoderError::new("failed to start Media Foundation", error))?;
        super::test_stream::encode(width, height, frames)
            .map_err(|error| DecoderError::new("failed to encode the H.264 test stream", error))
    }

    /// Picture `index` of [`encode_test_stream`]'s stream, before encoding: tightly packed NV12.
    pub fn test_picture(width: u32, height: u32, index: usize) -> Vec<u8> {
        super::test_stream::nv12_pattern(width, height, index)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::windows::io::AsRawHandle as _;
    use std::time::Instant;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING, ID3D11Device1,
        ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence,
    };

    use super::*;

    /// Largest difference allowed between a visible sample decoded on the GPU and on the CPU.
    ///
    /// H.264 defines its decoded pictures exactly, so a conforming decoder should match bit for
    /// bit; the margin only allows for a driver rounding differently.
    const TOLERANCE: u8 = 2;

    fn stream(width: u32, height: u32, frames: usize) -> Vec<Vec<u8>> {
        let _media_foundation = MediaFoundationThread::initialize().expect("Media Foundation");
        test_stream::encode(width, height, frames).expect("test stream")
    }

    fn device(driver: D3D_DRIVER_TYPE) -> windows::core::Result<ID3D11Device> {
        video_device(None, driver)
    }

    /// Whether this machine's GPU decodes H.264, found without the code under test.
    fn gpu_decodes_h264() -> bool {
        let Ok(video) = device(D3D_DRIVER_TYPE_HARDWARE).and_then(|device| device.cast::<ID3D11VideoDevice>()) else {
            return false;
        };
        // SAFETY: valid video device.
        let count = unsafe { video.GetVideoDecoderProfileCount() };
        (0..count).any(|index| {
            // SAFETY: valid video device and index below the count.
            unsafe { video.GetVideoDecoderProfile(index) }
                .is_ok_and(|profile| profile == D3D11_DECODER_PROFILE_H264_VLD_NOFGT)
        })
    }

    fn hardware_decoder() -> MediaFoundationH264Decoder {
        let options = MediaFoundationOptions {
            hardware: HardwareDecode::Auto,
            ..Default::default()
        };
        MediaFoundationH264Decoder::with_options(YuvMatrix::Bt709Full, options).expect("hardware decoder")
    }

    fn sharing_options(adapter: Option<AdapterLuid>) -> MediaFoundationOptions {
        MediaFoundationOptions {
            hardware: HardwareDecode::Auto,
            output: PictureOutput::SharedTexture,
            adapter,
        }
    }

    /// A decoder sharing pictures through at most `limit` textures, and the count of its handles.
    fn sharing_decoder(
        adapter: Option<AdapterLuid>,
        limit: usize,
    ) -> (MediaFoundationH264Decoder, shared::HandleCount) {
        let handles = shared::HandleCount::default();
        let decoder = MediaFoundationH264Decoder::with_share(
            YuvMatrix::Bt709Full,
            sharing_options(adapter),
            (limit, handles.clone()),
        )
        .expect("sharing decoder");
        (decoder, handles)
    }

    fn cpu_decoder() -> MediaFoundationH264Decoder {
        let decoder = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).expect("software decoder");
        assert!(!decoder.uses_hardware());
        decoder
    }

    /// The LUID of the default hardware adapter, found without the code under test.
    fn default_adapter() -> AdapterLuid {
        let device = device(D3D_DRIVER_TYPE_HARDWARE).expect("hardware device");
        let dxgi: IDXGIDevice = device.cast().expect("DXGI device");
        // SAFETY: valid DXGI device.
        let adapter = unsafe { dxgi.GetAdapter() }.expect("adapter");
        // SAFETY: valid adapter.
        unsafe { adapter.GetDesc() }
            .expect("adapter description")
            .AdapterLuid
            .into()
    }

    fn planes(picture: &Picture) -> Yuv420Frame {
        nv12_to_yuv420(&picture.pixels, picture.format).expect("YUV planes")
    }

    fn shared(picture: DecodedPicture) -> SharedNv12Picture {
        match picture {
            DecodedPicture::Opaque(picture) => *picture
                .into_handle()
                .downcast::<SharedNv12Picture>()
                .expect("a shared NV12 picture"),
            other => panic!("expected a shared picture, got {other:?}"),
        }
    }

    fn yuv(picture: DecodedPicture) -> Yuv420Frame {
        match picture {
            DecodedPicture::Yuv420(planes) => planes,
            other => panic!("expected YUV planes, got {other:?}"),
        }
    }

    /// A second, independent Direct3D 11 device that opens shared pictures, waits for their fence
    /// on its GPU and copies them to memory: what a consumer does, without the code under test.
    struct Reader {
        device: ID3D11Device,
        context: ID3D11DeviceContext4,
        textures: HashMap<u64, ID3D11Texture2D>,
        fences: HashMap<u64, ID3D11Fence>,
    }

    impl Reader {
        fn on(luid: AdapterLuid) -> Self {
            let adapter = adapter_with(luid).expect("the decoder's adapter");
            let device = video_device(Some(&adapter), D3D_DRIVER_TYPE_UNKNOWN).expect("second device");
            // SAFETY: valid device.
            let context = unsafe { device.GetImmediateContext() }.expect("context");
            Self {
                context: context.cast().expect("ID3D11DeviceContext4"),
                device,
                textures: HashMap::new(),
                fences: HashMap::new(),
            }
        }

        fn read(&mut self, picture: &SharedNv12Picture) -> Yuv420Frame {
            let device1: ID3D11Device1 = self.device.cast().expect("ID3D11Device1");
            let device5: ID3D11Device5 = self.device.cast().expect("ID3D11Device5");
            let texture = self.textures.entry(picture.texture_id()).or_insert_with(|| {
                let handle = HANDLE(picture.texture_handle().as_raw_handle());
                // SAFETY: valid device; the handle is an open shared NT handle of an NV12 texture.
                unsafe { device1.OpenSharedResource1(handle) }.expect("open the shared texture")
            });
            let fence = self.fences.entry(picture.fence_id()).or_insert_with(|| {
                let handle = HANDLE(picture.fence_handle().as_raw_handle());
                let mut fence = None;
                // SAFETY: valid device; the handle is an open shared NT handle of a fence.
                unsafe { device5.OpenSharedFence(handle, &mut fence) }.expect("open the shared fence");
                fence.expect("fence")
            });
            let mut description = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid texture; the out pointer is a valid local.
            unsafe { texture.GetDesc(&mut description) };
            assert_eq!(description.Format, DXGI_FORMAT_NV12);
            assert!(description.Width >= picture.width() && description.Height >= picture.height());
            let staging_description = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: flag_bits(D3D11_CPU_ACCESS_READ.0),
                MiscFlags: 0,
                ..description
            };
            let mut staging = None;
            // SAFETY: valid device; the description and the out pointer are valid locals.
            unsafe {
                self.device
                    .CreateTexture2D(&staging_description, None, Some(&mut staging))
            }
            .expect("staging");
            let staging = staging.expect("staging texture");
            // SAFETY: valid context and fence; the GPU waits for the decoder's copy.
            unsafe { self.context.Wait(&*fence, picture.fence_value()) }.expect("wait for the fence");
            // SAFETY: valid textures of the same size and format.
            unsafe { self.context.CopyResource(&staging, &*texture) };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: valid staging texture; the out pointer is a valid local.
            unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.expect("map");
            let pitch = usize::try_from(mapped.RowPitch).unwrap();
            let rows = usize::try_from(description.Height).unwrap();
            // NV12 maps as the luma rows of the whole texture, then the chroma rows.
            let length = pitch * rows * 3 / 2;
            // SAFETY: the mapped texture holds `length` readable bytes until `Unmap`.
            let bytes = unsafe { core::slice::from_raw_parts(mapped.pData.cast::<u8>(), length) }.to_vec();
            // SAFETY: balances the `Map` above.
            unsafe { self.context.Unmap(&staging, 0) };
            let luma_rows = usize::try_from(picture.height()).unwrap();
            let mut nv12 = bytes[..pitch * luma_rows].to_vec();
            nv12.extend_from_slice(&bytes[pitch * rows..][..pitch * luma_rows.div_ceil(2)]);
            let format = OutputFormat {
                width: picture.width(),
                height: picture.height(),
                stride: pitch,
            };
            nv12_to_yuv420(&nv12, format).expect("planes of the shared picture")
        }
    }

    /// Calls `visit` with each pair of samples of the visible luma and chroma planes.
    fn each_sample(a: &Yuv420Frame, b: &Yuv420Frame, mut visit: impl FnMut(u8, u8)) {
        assert_eq!((a.width(), a.height()), (b.width(), b.height()), "picture sizes differ");
        let (width, height) = (usize::from(a.width()), usize::from(a.height()));
        for row in 0..height {
            let (a_row, b_row) = (a.luma_row(row).unwrap(), b.luma_row(row).unwrap());
            a_row[..width]
                .iter()
                .zip(&b_row[..width])
                .for_each(|(a, b)| visit(*a, *b));
        }
        for row in 0..height.div_ceil(2) {
            let chroma = width.div_ceil(2);
            for (a_row, b_row) in [(a.u_row(row), b.u_row(row)), (a.v_row(row), b.v_row(row))] {
                let (a_row, b_row) = (a_row.unwrap(), b_row.unwrap());
                a_row[..chroma]
                    .iter()
                    .zip(&b_row[..chroma])
                    .for_each(|(a, b)| visit(*a, *b));
            }
        }
    }

    fn max_difference(a: &Yuv420Frame, b: &Yuv420Frame) -> u8 {
        let mut max = 0;
        each_sample(a, b, |a, b| max = max.max(a.abs_diff(b)));
        max
    }

    fn mean_difference(a: &Yuv420Frame, b: &Yuv420Frame) -> f64 {
        let (mut sum, mut count) = (0.0, 0.0);
        each_sample(a, b, |a, b| {
            sum += f64::from(a.abs_diff(b));
            count += 1.0;
        });
        sum / count
    }

    /// The source picture `index` of a `width` x `height` test stream, cropped like `like`.
    fn source(width: u32, height: u32, index: usize, like: &Yuv420Frame) -> Yuv420Frame {
        let nv12 = test_stream::nv12_pattern(width, height, index);
        let format = OutputFormat {
            width,
            height,
            stride: usize::try_from(width).unwrap(),
        };
        let source = nv12_to_yuv420(&nv12, format).expect("source planes");
        assert!(source.width() <= like.width() && source.height() <= like.height());
        source
    }

    /// The largest difference between `picture` and `reference` in the visible `width` x `height`.
    fn visible_difference(picture: &Yuv420Frame, reference: &Yuv420Frame, (width, height): (u32, u32)) -> u8 {
        assert_eq!(
            (picture.width(), picture.height()),
            (reference.width(), reference.height())
        );
        let visible = source(width, height, 0, reference);
        max_difference(&crop(picture, &visible), &crop(reference, &visible))
    }

    #[test]
    fn nv12_converts_with_both_matrices() {
        // A 2x2 picture with a 4-byte stride: limited-range white, then one chroma pair.
        let nv12 = [235, 235, 0, 0, 235, 235, 0, 0, 128, 128, 0, 0];
        let rgba = nv12_to_rgba(&nv12, 2, 2, 4, YuvMatrix::Bt601Limited).unwrap();
        assert_eq!(rgba, [255, 255, 255, 255].repeat(4));

        let nv12 = [0, 0, 0, 0, 128, 128];
        let rgba = nv12_to_rgba(&nv12, 2, 2, 2, YuvMatrix::Bt709Full).unwrap();
        assert_eq!(rgba, [0, 0, 0, 255].repeat(4));

        assert!(nv12_to_rgba(&nv12[..5], 2, 2, 2, YuvMatrix::Bt709Full).is_none());
    }

    /// Each access unit returns its own picture on the GPU, the one the CPU decodes from it.
    ///
    /// AVC444 sends its two views as alternate pictures of one stream and pairs each returned
    /// picture with the access unit just submitted; the test stream alternates two patterns the
    /// same way, so a picture held back by one access unit fails the comparison.
    #[expect(clippy::print_stderr, reason = "reports skips and measurements")]
    #[test]
    fn gpu_returns_each_access_units_own_picture_matching_the_cpu() {
        if !gpu_decodes_h264() {
            eprintln!("SKIPPED: no Direct3D 11 device here decodes H.264");
            return;
        }
        // 1080 and 768 rows are not macroblock multiples, nor are 1366 columns.
        for (width, height) in [(1920, 1080), (1366, 768)] {
            let units = stream(width, height, 12);
            let mut gpu = hardware_decoder();
            assert!(gpu.uses_hardware(), "the decoder did not set up hardware decoding");
            let mut cpu = cpu_decoder();

            let mut max = 0;
            for (index, unit) in units.iter().enumerate() {
                let gpu_picture = gpu.decode_to_memory(unit).expect("GPU decode");
                assert!(gpu_picture.from_gpu, "picture {index} did not come from GPU memory");
                let cpu_picture = cpu.decode_to_memory(unit).expect("CPU decode");
                assert!(!cpu_picture.from_gpu);
                let (gpu_planes, cpu_planes) = (planes(&gpu_picture), planes(&cpu_picture));

                // The CPU picture is the reference: it shows its own source picture.
                let own = source(width, height, index, &cpu_planes);
                let own_error = mean_difference(&crop(&cpu_planes, &own), &own);
                assert!(
                    own_error < 3.0,
                    "picture {index} differs from its source by {own_error}"
                );

                // Same size, macroblock padding included; the padding itself is undefined and differs.
                assert_eq!(
                    (gpu_planes.width(), gpu_planes.height()),
                    (cpu_planes.width(), cpu_planes.height())
                );
                let difference = max_difference(&crop(&gpu_planes, &own), &crop(&cpu_planes, &own));
                max = max.max(difference);
                assert!(
                    difference <= TOLERANCE,
                    "{width}x{height} picture {index}: GPU and CPU differ by up to {difference}"
                );
                if index > 0 {
                    let previous = source(width, height, index - 1, &gpu_planes);
                    let lag = mean_difference(&crop(&gpu_planes, &previous), &previous);
                    assert!(lag > 10.0, "picture {index} looks like the previous source picture");
                }
            }
            eprintln!(
                "{width}x{height}: {} access units decoded on the GPU as {}x{}, largest difference from the CPU {max}",
                units.len(),
                gpu_picture_size(&mut gpu, &units[0]).0,
                gpu_picture_size(&mut gpu, &units[0]).1,
            );
        }
    }

    fn gpu_picture_size(decoder: &mut MediaFoundationH264Decoder, unit: &[u8]) -> (u16, u16) {
        decoder.reset();
        let planes = planes(&decoder.decode_to_memory(unit).expect("decode"));
        (planes.width(), planes.height())
    }

    /// `picture` cut to the size of `like`.
    fn crop(picture: &Yuv420Frame, like: &Yuv420Frame) -> Yuv420Frame {
        let (width, height) = (usize::from(like.width()), usize::from(like.height()));
        let luma = (0..height)
            .flat_map(|row| picture.luma_row(row).unwrap()[..width].to_vec())
            .collect();
        let chroma = |plane: fn(&Yuv420Frame, usize) -> Option<&[u8]>| -> Vec<u8> {
            (0..height.div_ceil(2))
                .flat_map(|row| plane(picture, row).unwrap()[..width.div_ceil(2)].to_vec())
                .collect()
        };
        Yuv420Frame::new(
            like.width(),
            like.height(),
            luma,
            width,
            chroma(Yuv420Frame::u_row),
            chroma(Yuv420Frame::v_row),
            width.div_ceil(2),
        )
        .expect("cropped planes")
    }

    /// Pictures in shared textures, opened on a second device that waits for their fence, equal
    /// the CPU decoder's for the same access unit in the visible area. Two consecutive pictures,
    /// alternately of two contents like AVC444's views, are held at once, and the older one is
    /// read again after the newer one is decoded: a texture still held is never written to.
    #[expect(clippy::print_stderr, reason = "reports skips and measurements")]
    #[test]
    fn shared_pictures_opened_on_another_device_equal_the_cpus() {
        if !gpu_decodes_h264() {
            eprintln!("SKIPPED: no Direct3D 11 device here decodes H.264");
            return;
        }
        let adapter = default_adapter();
        for (width, height) in [(1920, 1080), (1366, 768)] {
            let units = stream(width, height, 12);
            let (mut gpu, _) = sharing_decoder(Some(adapter), shared::SHARED_TEXTURE_LIMIT);
            assert!(gpu.uses_hardware() && gpu.supports_opaque_pictures());
            let mut cpu = cpu_decoder();
            let mut reader = Reader::on(adapter);
            let mut previous: Option<(SharedNv12Picture, Yuv420Frame)> = None;
            let mut max = 0;
            let mut textures = std::collections::BTreeSet::new();
            for (index, unit) in units.iter().enumerate() {
                let picture = shared(gpu.decode_picture(unit).expect("shared decode"));
                let expected = cpu.decode_yuv420(unit).expect("CPU decode");
                assert_eq!(picture.adapter_luid(), adapter);
                assert_eq!(
                    (picture.width(), picture.height()),
                    (u32::from(expected.width()), u32::from(expected.height())),
                    "a shared picture has the size of the decoder's YUV pictures"
                );
                textures.insert(picture.texture_id());
                let difference = visible_difference(&reader.read(&picture), &expected, (width, height));
                max = max.max(difference);
                assert_eq!(difference, 0, "{width}x{height} picture {index}");
                if let Some((older, older_expected)) = previous.take() {
                    assert_ne!(older.texture_id(), picture.texture_id(), "a held texture was reused");
                    assert!(older.fence_value() < picture.fence_value());
                    let again = visible_difference(&reader.read(&older), &older_expected, (width, height));
                    assert_eq!(again, 0, "{width}x{height} picture {} changed while held", index - 1);
                }
                previous = Some((picture, expected));
            }
            // Held two at a time and released in order, the pictures need two textures.
            assert_eq!(textures.len(), 2, "{textures:?}");
            eprintln!(
                "{width}x{height}: {} shared pictures equal the CPU's, largest difference {max}",
                units.len()
            );
        }
    }

    /// With every texture held, the next picture comes as planes in memory, still the right one;
    /// once a picture is dropped its texture takes the next.
    #[expect(clippy::print_stderr, reason = "reports skips")]
    #[test]
    fn a_full_pool_gives_pictures_in_memory_until_a_texture_is_free() {
        if !gpu_decodes_h264() {
            eprintln!("SKIPPED: no Direct3D 11 device here decodes H.264");
            return;
        }
        let (width, height) = (640, 480);
        let units = stream(width, height, 6);
        let (mut gpu, _) = sharing_decoder(None, 2);
        let mut cpu = cpu_decoder();
        let mut reader = Reader::on(default_adapter());
        let expected: Vec<Yuv420Frame> = units
            .iter()
            .map(|unit| cpu.decode_yuv420(unit).expect("CPU decode"))
            .collect();

        let first = shared(gpu.decode_picture(&units[0]).expect("decode"));
        let second = shared(gpu.decode_picture(&units[1]).expect("decode"));
        let in_memory = yuv(gpu.decode_picture(&units[2]).expect("decode"));
        assert_eq!(visible_difference(&in_memory, &expected[2], (width, height)), 0);
        let also_in_memory = yuv(gpu.decode_picture(&units[3]).expect("decode"));
        assert_eq!(visible_difference(&also_in_memory, &expected[3], (width, height)), 0);

        let freed = first.texture_id();
        drop(first);
        let reused = shared(gpu.decode_picture(&units[4]).expect("decode"));
        assert_eq!(reused.texture_id(), freed, "the freed texture takes the next picture");
        assert_eq!(
            visible_difference(&reader.read(&reused), &expected[4], (width, height)),
            0
        );
        assert_eq!(
            visible_difference(&reader.read(&second), &expected[1], (width, height)),
            0
        );
    }

    /// The NT handles stay open while a picture refers to them, also after the decoder is
    /// dropped, and are closed with the last picture. The texture is first opened while the
    /// decoder lives, as a consumer must (see `SharedNv12Picture`), and opened again after.
    #[expect(clippy::print_stderr, reason = "reports skips")]
    #[test]
    fn handles_close_with_the_last_picture() {
        if !gpu_decodes_h264() {
            eprintln!("SKIPPED: no Direct3D 11 device here decodes H.264");
            return;
        }
        let (width, height) = (320, 240);
        let units = stream(width, height, 3);
        let (mut gpu, handles) = sharing_decoder(None, shared::SHARED_TEXTURE_LIMIT);
        assert_eq!(handles.get(), 1, "the fence's handle; the trial texture is gone");
        let pictures: Vec<SharedNv12Picture> = units
            .iter()
            .map(|unit| shared(gpu.decode_picture(unit).expect("decode")))
            .collect();
        assert_eq!(handles.get(), 4, "the fence and three textures");
        let mut cpu = cpu_decoder();
        let expected = units
            .iter()
            .map(|unit| cpu.decode_yuv420(unit).expect("CPU decode"))
            .last()
            .expect("pictures");
        let last = pictures.last().expect("pictures");
        let before = visible_difference(&Reader::on(default_adapter()).read(last), &expected, (width, height));
        drop(gpu);
        assert_eq!(handles.get(), 4, "the pictures keep the handles");
        let after = visible_difference(&Reader::on(default_adapter()).read(last), &expected, (width, height));
        assert_eq!((before, after), (0, 0));

        let clone = last.clone();
        drop(pictures);
        assert_eq!(handles.get(), 2, "a clone keeps its texture and the fence");
        drop(clone);
        assert_eq!(handles.get(), 0);

        // A decoder dropped without pictures out closes everything too.
        let (gpu, handles) = sharing_decoder(None, shared::SHARED_TEXTURE_LIMIT);
        drop(gpu);
        assert_eq!(handles.get(), 0);
    }

    #[test]
    fn an_adapter_that_is_not_there_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let missing = AdapterLuid {
            low_part: u32::MAX,
            high_part: i32::MAX,
        };
        let (mut decoder, handles) = sharing_decoder(Some(missing), shared::SHARED_TEXTURE_LIMIT);
        assert!(!decoder.uses_hardware());
        assert!(!decoder.supports_opaque_pictures());
        for unit in &units {
            yuv(decoder.decode_picture(unit).expect("decode"));
        }
        assert_eq!(handles.get(), 0);
    }

    /// Sharing falls back like [`HardwareDecode::Auto`]: to the CPU, with planes.
    #[test]
    fn sharing_without_a_device_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let handles = shared::HandleCount::default();
        let gpu = GpuSetup {
            create_device: Box::new(|| Err(E_FAIL.into())),
            share: Some((shared::SHARED_TEXTURE_LIMIT, handles.clone())),
        };
        let mut decoder = MediaFoundationH264Decoder::start(YuvMatrix::Bt709Full, Some(gpu)).expect("decoder");
        assert!(!decoder.uses_hardware());
        assert!(!decoder.supports_opaque_pictures());
        for unit in &units {
            yuv(decoder.decode_picture(unit).expect("decode"));
        }
        assert_eq!(handles.get(), 0);
    }

    /// The software rasterizer has no H.264 decoder, so it shares nothing either.
    #[test]
    fn sharing_on_a_device_without_h264_decoder_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let gpu = GpuSetup {
            create_device: Box::new(|| device(D3D_DRIVER_TYPE_WARP)),
            share: Some((shared::SHARED_TEXTURE_LIMIT, shared::HandleCount::default())),
        };
        let mut decoder = MediaFoundationH264Decoder::start(YuvMatrix::Bt709Full, Some(gpu)).expect("decoder");
        assert!(!decoder.supports_opaque_pictures());
        for unit in &units {
            yuv(decoder.decode_picture(unit).expect("decode"));
        }
    }

    /// Without sharing, `decode_picture` returns planes, whatever the device.
    #[test]
    fn memory_output_returns_planes_from_decode_picture() {
        let units = stream(320, 240, 2);
        let mut decoder = MediaFoundationH264Decoder::with_options(
            YuvMatrix::Bt709Full,
            MediaFoundationOptions {
                hardware: HardwareDecode::Auto,
                ..Default::default()
            },
        )
        .expect("decoder");
        assert!(!decoder.supports_opaque_pictures());
        for unit in &units {
            yuv(decoder.decode_picture(unit).expect("decode"));
        }
    }

    #[test]
    fn hardware_off_decodes_on_the_cpu() {
        let units = stream(320, 240, 3);
        // Sharing asked for, but without hardware it does not apply.
        let options = MediaFoundationOptions {
            hardware: HardwareDecode::Off,
            output: PictureOutput::SharedTexture,
            adapter: None,
        };
        let mut decoder = MediaFoundationH264Decoder::with_options(YuvMatrix::Bt709Full, options).expect("decoder");
        assert!(!decoder.uses_hardware());
        assert!(!decoder.supports_opaque_pictures());
        for unit in &units {
            assert!(!decoder.decode_to_memory(unit).expect("decode").from_gpu);
        }
    }

    #[test]
    fn failed_device_creation_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let gpu = GpuSetup {
            create_device: Box::new(|| Err(E_FAIL.into())),
            share: None,
        };
        let mut decoder = MediaFoundationH264Decoder::start(YuvMatrix::Bt709Full, Some(gpu)).expect("decoder");
        assert!(!decoder.uses_hardware());
        for unit in &units {
            assert!(!decoder.decode_to_memory(unit).expect("decode").from_gpu);
        }
    }

    /// A device without an H.264 decoder, here the software rasterizer, is noticed while setting
    /// up, not at the first picture.
    #[test]
    fn device_without_h264_decoder_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let gpu = GpuSetup {
            create_device: Box::new(|| device(D3D_DRIVER_TYPE_WARP)),
            share: None,
        };
        let mut decoder = MediaFoundationH264Decoder::start(YuvMatrix::Bt709Full, Some(gpu)).expect("decoder");
        assert!(!decoder.uses_hardware());
        for unit in &units {
            assert!(!decoder.decode_to_memory(unit).expect("decode").from_gpu);
        }
    }

    /// Prints the median time to decode one access unit into YUV planes on the GPU and on the CPU.
    #[expect(clippy::print_stderr, reason = "reports skips and measurements")]
    #[test]
    #[ignore = "prints timings; run with --ignored --nocapture"]
    fn print_median_decode_times() {
        if !gpu_decodes_h264() {
            eprintln!("SKIPPED: no Direct3D 11 device here decodes H.264");
            return;
        }
        let (width, height) = (2880, 1800);
        let units = stream(width, height, 60);
        // Median time per access unit: decoded and copied to system memory, then also split into
        // the YUV planes the graphics pipeline takes.
        let median = |decoder: &mut MediaFoundationH264Decoder| {
            let mut times = [Vec::new(), Vec::new()];
            for (index, unit) in units.iter().enumerate() {
                let start = Instant::now();
                if index % 2 == 0 {
                    decoder.decode_to_memory(unit).expect("decode");
                } else {
                    decoder.decode_yuv420(unit).expect("decode");
                }
                times[index % 2].push(start.elapsed());
            }
            times.map(|mut times| {
                times.sort();
                times[times.len() / 2]
            })
        };
        let mut gpu = hardware_decoder();
        assert!(gpu.uses_hardware());
        let mut cpu = cpu_decoder();
        // A first pass warms up both decoders.
        let _ = (median(&mut gpu), median(&mut cpu));
        gpu.reset();
        cpu.reset();
        let ([gpu_picture, gpu_planes], [cpu_picture, cpu_planes]) = (median(&mut gpu), median(&mut cpu));
        eprintln!(
            "{width}x{height}, {} access units, median per access unit: \
             decoded and in system memory: GPU {gpu_picture:?}, CPU {cpu_picture:?}; \
             as YUV planes: GPU {gpu_planes:?}, CPU {cpu_planes:?}",
            units.len(),
        );
    }
}
