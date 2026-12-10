//! H.264 decoding with the Media Foundation decoder transform.

use core::time::Duration;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{avc_to_annex_b_into, is_avc_format};
use tracing::{debug, warn};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_H264_VLD_NOFGT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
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

enum Command {
    Decode(Vec<u8>, mpsc::SyncSender<DecoderResult<Picture>>),
    Reset,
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
    /// Pictures are still copied back to system memory.
    Auto,
}

/// How [`MediaFoundationH264Decoder`] decodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaFoundationOptions {
    pub hardware: HardwareDecode,
}

/// Creates the Direct3D 11 device the transform decodes on.
type CreateDevice = fn() -> windows::core::Result<ID3D11Device>;

/// H.264 decoder backed by the Microsoft H.264 decoder transform shipped with Windows.
///
/// [`H264Decoder::decode`] converts pictures with the matrix given at creation, and
/// [`H264Decoder::decode_yuv420`] returns their planes.
pub struct MediaFoundationH264Decoder {
    commands: Option<mpsc::Sender<Command>>,
    thread: Option<JoinHandle<()>>,
    matrix: YuvMatrix,
    hardware: bool,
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
    /// With [`HardwareDecode::Auto`], a failure to set up decoding on the GPU is logged and the
    /// decoder decodes on the CPU; [`MediaFoundationH264Decoder::uses_hardware`] tells which.
    /// Fails when Media Foundation or its H.264 decoder is unavailable.
    pub fn with_options(matrix: YuvMatrix, options: MediaFoundationOptions) -> DecoderResult<Self> {
        let create_device: Option<CreateDevice> = match options.hardware {
            HardwareDecode::Off => None,
            HardwareDecode::Auto => Some(create_hardware_device),
        };
        Self::start(matrix, create_device)
    }

    /// Whether the transform decodes on a Direct3D 11 device.
    pub fn uses_hardware(&self) -> bool {
        self.hardware
    }

    fn start(matrix: YuvMatrix, create_device: Option<CreateDevice>) -> DecoderResult<Self> {
        let (commands, command_receiver) = mpsc::channel();
        let (ready, ready_receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("h264-decoder".to_owned())
            .spawn(move || worker_main(&command_receiver, &ready, create_device))
            .map_err(|error| DecoderError::new("failed to spawn the H.264 decoder thread", error))?;
        match ready_receiver.recv_timeout(START_TIMEOUT) {
            Ok(Ok(hardware)) => Ok(Self {
                commands: Some(commands),
                thread: Some(thread),
                matrix,
                hardware,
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

    fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<Picture> {
        let commands = self
            .commands
            .as_ref()
            .ok_or_else(|| DecoderError::msg("the H.264 decoder thread has stopped"))?;
        let (reply, response) = mpsc::sync_channel(1);
        commands
            .send(Command::Decode(data.to_vec(), reply))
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
        let Picture { pixels, format, .. } = self.decode_picture(data)?;
        let (Ok(width), Ok(height)) = (usize::try_from(format.width), usize::try_from(format.height)) else {
            return Err(DecoderError::msg("H.264 picture dimensions overflow"));
        };
        let rgba = nv12_to_rgba(&pixels, width, height, format.stride, self.matrix)
            .ok_or_else(|| DecoderError::msg("the H.264 picture is smaller than its format"))?;
        Ok(DecodedFrame::new(rgba, format.width, format.height))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let Picture { pixels, format, .. } = self.decode_picture(data)?;
        nv12_to_yuv420(&pixels, format)
    }

    fn supports_yuv420(&self) -> bool {
        true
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
    ready: &mpsc::SyncSender<Result<bool, windows::core::Error>>,
    create_device: Option<CreateDevice>,
) {
    let _media_foundation = match MediaFoundationThread::initialize() {
        Ok(media_foundation) => media_foundation,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut transform = match Transform::create(create_device) {
        Ok(transform) => transform,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(transform.gpu.is_some())).is_err() {
        return;
    }
    while let Ok(command) = commands.recv() {
        match command {
            Command::Decode(data, reply) => {
                let _ = reply.send(transform.decode(&data));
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
    /// A picture came back in system memory although the transform decodes on a device.
    noticed_cpu_output: bool,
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
        let adapter = adapter_description(&device).unwrap_or_default();
        Ok(Self {
            device,
            _manager: manager,
            adapter,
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

fn adapter_description(device: &ID3D11Device) -> windows::core::Result<String> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: valid DXGI device.
    let adapter = unsafe { dxgi.GetAdapter() }?;
    // SAFETY: valid adapter.
    let description = unsafe { adapter.GetDesc() }?.Description;
    let length = description
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(description.len());
    Ok(String::from_utf16_lossy(&description[..length]))
}

impl Transform {
    /// Creates the transform, on the device `create_device` makes when given and possible, else
    /// decoding on the CPU.
    fn create(create_device: Option<CreateDevice>) -> windows::core::Result<Self> {
        if let Some(create_device) = create_device {
            match Self::create_with(Some(create_device)) {
                Ok(transform) => return Ok(transform),
                Err(error) => warn!(%error, "Unable to decode H.264 on the GPU, decoding on the CPU"),
            }
        }
        Self::create_with(None).map_err(|error| error.error.unwrap_or_else(windows::core::Error::empty))
    }

    fn create_with(create_device: Option<CreateDevice>) -> Result<Self, SetupError> {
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
        let gpu = create_device
            .map(|create_device| Gpu::attach(&transform, create_device))
            .transpose()?;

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
            adapter = gpu.as_ref().map_or("", |gpu| gpu.adapter.as_str()),
            width = output.width,
            height = output.height,
            "Media Foundation H.264 decoder created"
        );
        Ok(Self {
            transform,
            gpu,
            noticed_cpu_output: false,
            output,
            sample_time: 0,
            annex_b: Vec::new(),
        })
    }

    fn decode(&mut self, data: &[u8]) -> DecoderResult<Picture> {
        let result = self.decode_on_transform(data);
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

    fn decode_on_transform(&mut self, data: &[u8]) -> DecoderResult<Picture> {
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
        frames
            .pop()
            .ok_or_else(|| DecoderError::msg("the H.264 decoder returned no picture"))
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

    /// Returns the pictures the transform has ready.
    fn drain(&mut self) -> DecoderResult<Vec<Picture>> {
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
            let Some(picture) = picture else {
                continue;
            };
            let picture = self
                .read_picture(&picture)
                .map_err(|error| DecoderError::new("failed to read an H.264 picture", error))?;
            if self.gpu.is_some() && !picture.from_gpu && !self.noticed_cpu_output {
                self.noticed_cpu_output = true;
                warn!("The H.264 decoder given a GPU returned a picture in system memory");
            }
            frames.push(picture);
        }
    }

    /// Copies the picture in `sample` to system memory.
    fn read_picture(&self, sample: &IMFSample) -> windows::core::Result<Picture> {
        // SAFETY: valid sample.
        if unsafe { sample.GetBufferCount() }? == 1 {
            // SAFETY: valid sample with one buffer.
            let buffer = unsafe { sample.GetBufferByIndex(0) }?;
            if let Ok(surface) = buffer.cast::<IMFDXGIBuffer>() {
                return read_gpu_picture(&buffer, &surface, self.output);
            }
        }
        Ok(Picture {
            pixels: sample_bytes(sample)?,
            format: self.output,
            from_gpu: false,
        })
    }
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
    let mut texture = core::ptr::null_mut();
    // SAFETY: valid buffer; on success `texture` holds a referenced `ID3D11Texture2D`.
    unsafe { surface.GetResource(&ID3D11Texture2D::IID, &mut texture) }?;
    // SAFETY: `texture` is an owned reference to the interface asked for above.
    let texture = unsafe { ID3D11Texture2D::from_raw(texture) };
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

/// Creates a Direct3D 11 device on the default hardware adapter, able to decode video.
fn create_hardware_device() -> windows::core::Result<ID3D11Device> {
    let mut device = None;
    // SAFETY: the out pointer is a valid local.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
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

#[cfg(test)]
mod test_stream;

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_WARP};

    use super::*;

    /// Largest difference allowed between a visible sample decoded on the GPU and on the CPU.
    ///
    /// H.264 defines its decoded pictures exactly, so a conforming decoder should match bit for
    /// bit; the margin only allows for a driver rounding differently.
    const TOLERANCE: u8 = 2;

    fn stream(width: u32, height: u32, frames: usize) -> Vec<Vec<u8>> {
        let _media_foundation = MediaFoundationThread::initialize().expect("Media Foundation");
        test_stream::encode(width, height, frames)
    }

    fn device(driver: D3D_DRIVER_TYPE) -> windows::core::Result<ID3D11Device> {
        let mut device = None;
        // SAFETY: the out pointer is a valid local.
        unsafe {
            D3D11CreateDevice(
                None,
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
        };
        MediaFoundationH264Decoder::with_options(YuvMatrix::Bt709Full, options).expect("hardware decoder")
    }

    fn planes(picture: &Picture) -> Yuv420Frame {
        nv12_to_yuv420(&picture.pixels, picture.format).expect("YUV planes")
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
            let mut cpu = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).expect("software decoder");
            assert!(!cpu.uses_hardware());

            let mut max = 0;
            for (index, unit) in units.iter().enumerate() {
                let gpu_picture = gpu.decode_picture(unit).expect("GPU decode");
                assert!(gpu_picture.from_gpu, "picture {index} did not come from GPU memory");
                let cpu_picture = cpu.decode_picture(unit).expect("CPU decode");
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
        let planes = planes(&decoder.decode_picture(unit).expect("decode"));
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

    #[test]
    fn hardware_off_decodes_on_the_cpu() {
        let units = stream(320, 240, 3);
        let options = MediaFoundationOptions {
            hardware: HardwareDecode::Off,
        };
        let mut decoder = MediaFoundationH264Decoder::with_options(YuvMatrix::Bt709Full, options).expect("decoder");
        assert!(!decoder.uses_hardware());
        for unit in &units {
            assert!(!decoder.decode_picture(unit).expect("decode").from_gpu);
        }
    }

    #[test]
    fn failed_device_creation_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let mut decoder =
            MediaFoundationH264Decoder::start(YuvMatrix::Bt709Full, Some(|| Err(E_FAIL.into()))).expect("decoder");
        assert!(!decoder.uses_hardware());
        for unit in &units {
            assert!(!decoder.decode_picture(unit).expect("decode").from_gpu);
        }
    }

    /// A device without an H.264 decoder, here the software rasterizer, is noticed while setting
    /// up, not at the first picture.
    #[test]
    fn device_without_h264_decoder_falls_back_to_the_cpu() {
        let units = stream(320, 240, 3);
        let mut decoder =
            MediaFoundationH264Decoder::start(YuvMatrix::Bt709Full, Some(|| device(D3D_DRIVER_TYPE_WARP)))
                .expect("decoder");
        assert!(!decoder.uses_hardware());
        for unit in &units {
            assert!(!decoder.decode_picture(unit).expect("decode").from_gpu);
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
                    decoder.decode_picture(unit).expect("decode");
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
        let mut cpu = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).expect("software decoder");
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
