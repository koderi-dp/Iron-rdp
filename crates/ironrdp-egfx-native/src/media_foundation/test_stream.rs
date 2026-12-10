//! H.264 test streams made with the encoder transform shipped with Windows.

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
pub(super) fn encode(width: u32, height: u32, frames: usize) -> Vec<Vec<u8>> {
    // SAFETY: COM is initialized on the calling thread.
    let encoder: IMFTransform =
        unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }.expect("H.264 encoder");
    let size = (u64::from(width) << 32) | u64::from(height);
    let rate = (30u64 << 32) | 1;
    let profile = u32::try_from(eAVEncH264VProfile_Base.0).expect("profile");
    let progressive = u32::try_from(MFVideoInterlace_Progressive.0).expect("interlace mode");

    // SAFETY: creates an empty media type.
    let output = unsafe { MFCreateMediaType() }.expect("media type");
    // SAFETY: valid media type and static keys, in this block and the next.
    unsafe {
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .expect("major type");
    }
    // SAFETY: as above.
    unsafe { output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }.expect("subtype");
    // SAFETY: as above.
    unsafe { output.SetUINT32(&MF_MT_AVG_BITRATE, 40_000_000) }.expect("bit rate");
    // SAFETY: as above.
    unsafe { output.SetUINT64(&MF_MT_FRAME_SIZE, size) }.expect("frame size");
    // SAFETY: as above.
    unsafe { output.SetUINT64(&MF_MT_FRAME_RATE, rate) }.expect("frame rate");
    // SAFETY: as above.
    unsafe { output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1) }.expect("aspect ratio");
    // SAFETY: as above.
    unsafe { output.SetUINT32(&MF_MT_INTERLACE_MODE, progressive) }.expect("interlace mode");
    // SAFETY: as above.
    unsafe { output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile) }.expect("profile");
    // SAFETY: valid transform and media type.
    unsafe { encoder.SetOutputType(0, &output, 0) }.expect("encoder output type");

    // SAFETY: creates an empty media type.
    let input = unsafe { MFCreateMediaType() }.expect("media type");
    // SAFETY: valid media type and static keys.
    unsafe { input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }.expect("major type");
    // SAFETY: as above.
    unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }.expect("subtype");
    // SAFETY: as above.
    unsafe { input.SetUINT64(&MF_MT_FRAME_SIZE, size) }.expect("frame size");
    // SAFETY: as above.
    unsafe { input.SetUINT64(&MF_MT_FRAME_RATE, rate) }.expect("frame rate");
    // SAFETY: as above.
    unsafe { input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1) }.expect("aspect ratio");
    // SAFETY: as above.
    unsafe { input.SetUINT32(&MF_MT_INTERLACE_MODE, progressive) }.expect("interlace mode");
    // SAFETY: valid transform and media type.
    unsafe { encoder.SetInputType(0, &input, 0) }.expect("encoder input type");

    // SAFETY: valid, configured transform.
    unsafe { encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }.expect("begin streaming");
    // SAFETY: as above.
    unsafe { encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }.expect("start of stream");

    let mut units = Vec::new();
    for index in 0..frames {
        let picture = nv12_pattern(width, height, index);
        let sample = super::memory_sample(&picture).expect("input sample");
        let time = i64::try_from(index).expect("index") * SAMPLE_DURATION;
        // SAFETY: valid sample.
        unsafe { sample.SetSampleTime(time) }.expect("sample time");
        // SAFETY: valid sample.
        unsafe { sample.SetSampleDuration(SAMPLE_DURATION) }.expect("sample duration");
        // SAFETY: valid transform and sample.
        unsafe { encoder.ProcessInput(0, &sample, 0) }.expect("encoder input");
        drain(&encoder, &mut units);
    }
    // SAFETY: valid transform.
    unsafe { encoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.expect("drain");
    drain(&encoder, &mut units);
    assert_eq!(units.len(), frames, "the encoder returns one access unit per picture");
    units
}

fn drain(encoder: &IMFTransform, units: &mut Vec<Vec<u8>>) {
    loop {
        // SAFETY: valid transform.
        let info = unsafe { encoder.GetOutputStreamInfo(0) }.expect("output stream info");
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: core::mem::ManuallyDrop::new(Some(output_sample(info.cbSize).expect("output sample"))),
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
            Ok(()) => units.push(sample_bytes(&sample.expect("encoded sample")).expect("encoded bytes")),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return,
            Err(error) => panic!("the H.264 encoder failed: {error}"),
        }
    }
}

/// A tightly packed NV12 picture: even pictures a diagonal ramp, odd pictures a checkerboard of
/// blocks, both moving with `index`, and a bright bar at a position that depends on `index`.
pub(super) fn nv12_pattern(width: u32, height: u32, index: usize) -> Vec<u8> {
    let (width, height) = (usize::try_from(width).unwrap(), usize::try_from(height).unwrap());
    let shift = index * 7;
    let byte = |value: usize| u8::try_from(value).unwrap();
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
