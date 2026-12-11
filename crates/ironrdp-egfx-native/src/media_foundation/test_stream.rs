//! H.264 test streams made with the encoder transform shipped with Windows.

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MFCreateMediaType, MFMediaType_Video, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncH264VProfile_Base,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

use super::{SAMPLE_DURATION, output_sample, sample_bytes};

/// Encodes `frames` pictures of `width` x `height` into one Annex B access unit each.
///
/// Even and odd pictures show two different moving patterns, like the two views of AVC444 in one
/// stream, so a decoder that returns a neighbouring picture is caught. Needs COM and Media
/// Foundation started on the calling thread.
pub(super) fn encode(width: u32, height: u32, frames: usize) -> windows::core::Result<Vec<Vec<u8>>> {
    // SAFETY: COM is initialized on the calling thread.
    let encoder: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }?;
    let size = (u64::from(width) << 32) | u64::from(height);
    let rate = (30u64 << 32) | 1;
    let profile = u32::try_from(eAVEncH264VProfile_Base.0).map_err(|_| E_FAIL)?;
    let progressive = u32::try_from(MFVideoInterlace_Progressive.0).map_err(|_| E_FAIL)?;

    // SAFETY: creates an empty media type.
    let output = unsafe { MFCreateMediaType() }?;
    // SAFETY: valid media type and static keys, in this block and the next.
    unsafe { output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }?;
    // SAFETY: as above.
    unsafe { output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }?;
    // SAFETY: as above.
    unsafe { output.SetUINT32(&MF_MT_AVG_BITRATE, 40_000_000) }?;
    // SAFETY: as above.
    unsafe { output.SetUINT64(&MF_MT_FRAME_SIZE, size) }?;
    // SAFETY: as above.
    unsafe { output.SetUINT64(&MF_MT_FRAME_RATE, rate) }?;
    // SAFETY: as above.
    unsafe { output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1) }?;
    // SAFETY: as above.
    unsafe { output.SetUINT32(&MF_MT_INTERLACE_MODE, progressive) }?;
    // SAFETY: as above.
    unsafe { output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile) }?;
    // SAFETY: valid transform and media type.
    unsafe { encoder.SetOutputType(0, &output, 0) }?;

    // SAFETY: creates an empty media type.
    let input = unsafe { MFCreateMediaType() }?;
    // SAFETY: valid media type and static keys.
    unsafe { input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }?;
    // SAFETY: as above.
    unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }?;
    // SAFETY: as above.
    unsafe { input.SetUINT64(&MF_MT_FRAME_SIZE, size) }?;
    // SAFETY: as above.
    unsafe { input.SetUINT64(&MF_MT_FRAME_RATE, rate) }?;
    // SAFETY: as above.
    unsafe { input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1) }?;
    // SAFETY: as above.
    unsafe { input.SetUINT32(&MF_MT_INTERLACE_MODE, progressive) }?;
    // SAFETY: valid transform and media type.
    unsafe { encoder.SetInputType(0, &input, 0) }?;

    // SAFETY: valid, configured transform.
    unsafe { encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }?;
    // SAFETY: as above.
    unsafe { encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }?;

    let mut units = Vec::new();
    let mut time = 0i64;
    for index in 0..frames {
        let picture = nv12_pattern(width, height, index);
        let sample = super::memory_sample(&picture)?;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleTime(time) }?;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleDuration(SAMPLE_DURATION) }?;
        time = time.saturating_add(SAMPLE_DURATION);
        // SAFETY: valid transform and sample.
        unsafe { encoder.ProcessInput(0, &sample, 0) }?;
        drain(&encoder, &mut units)?;
    }
    // SAFETY: valid transform.
    unsafe { encoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }?;
    drain(&encoder, &mut units)?;
    // The encoder returns one access unit per picture.
    if units.len() != frames {
        return Err(E_FAIL.into());
    }
    Ok(units)
}

fn drain(encoder: &IMFTransform, units: &mut Vec<Vec<u8>>) -> windows::core::Result<()> {
    loop {
        // SAFETY: valid transform.
        let info = unsafe { encoder.GetOutputStreamInfo(0) }?;
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: core::mem::ManuallyDrop::new(Some(output_sample(info.cbSize)?)),
            dwStatus: 0,
            pEvents: core::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: valid transform; the array holds one initialized buffer description.
        let result = unsafe { encoder.ProcessOutput(0, &mut output, &mut status) };
        let [output] = output;
        let sample = core::mem::ManuallyDrop::into_inner(output.pSample);
        drop(core::mem::ManuallyDrop::into_inner(output.pEvents));
        match result {
            Ok(()) => units.push(sample_bytes(&sample.ok_or_else(windows::core::Error::empty)?)?),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

/// A tightly packed NV12 picture: even pictures a diagonal ramp, odd pictures a checkerboard of
/// blocks, both moving with `index`, and a bright bar at a position that depends on `index`.
pub(super) fn nv12_pattern(width: u32, height: u32, index: usize) -> Vec<u8> {
    let (width, height) = (
        usize::try_from(width).unwrap_or(0),
        usize::try_from(height).unwrap_or(0),
    );
    let shift = index * 7;
    // Every value below is under 256.
    let byte = |value: usize| u8::try_from(value).unwrap_or(u8::MAX);
    let mut picture = Vec::with_capacity(width * height * 3 / 2);
    for y in 0..height {
        for x in 0..width {
            let value = if index.is_multiple_of(2) {
                (x + y + shift) / 4 % 200 + 16
            } else if ((x + shift) / 32 + y / 32).is_multiple_of(2) {
                40
            } else {
                200
            };
            let bar = (x + width - (index * 61) % width) % width < 48;
            picture.push(if bar { 235 } else { byte(value) });
        }
    }
    for y in 0..height / 2 {
        for x in 0..width / 2 {
            let u = if index.is_multiple_of(2) {
                (x + shift) % 128 + 64
            } else {
                96
            };
            let v = if index.is_multiple_of(2) {
                (y + shift) % 128 + 64
            } else {
                160
            };
            picture.push(byte(u));
            picture.push(byte(v));
        }
    }
    picture
}
