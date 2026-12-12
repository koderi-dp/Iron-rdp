#![expect(clippy::print_stderr, reason = "tests report skips, capabilities and measurements")]

use ironrdp_egfx::decode::H264Decoder as _;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;

use super::super::{MediaFoundationH264Decoder, YuvMatrix, video_device};
use super::*;

/// A hardware device that can process video, or `None` (with the reason printed) where there is
/// none.
fn gpu() -> Option<ID3D11Device> {
    match video_device(None, D3D_DRIVER_TYPE_HARDWARE) {
        Ok(device) => Some(device),
        Err(error) => {
            eprintln!("SKIPPED: no hardware Direct3D 11 device with video support: {error}");
            None
        }
    }
}

/// An encoder of the kind asked for, or `None` (with the reason printed) where this machine has
/// none, such as a GPU without an H.264 encoder.
fn encoder(device: &ID3D11Device, config: EncoderConfig) -> Option<MediaFoundationH264Encoder> {
    match MediaFoundationH264Encoder::new(device, config) {
        Ok(encoder) => Some(encoder),
        Err(error) if config.selection == EncoderSelection::HardwareOnly => {
            eprintln!("SKIPPED: no hardware H.264 encoder here: {error}");
            None
        }
        Err(error) => panic!("the encoder could not be set up: {error}"),
    }
}

fn config(width: u32, height: u32, selection: EncoderSelection) -> EncoderConfig {
    EncoderConfig {
        selection,
        ..EncoderConfig::new(width, height)
    }
}

/// Flat 16 x 16 blocks of known colours (so chroma subsampling loses nothing inside them), the
/// rest small dark-on-light text. Tight BGRA rows.
const COLOURS: [[u8; 3]; 9] = [
    [0, 0, 0],
    [255, 255, 255],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [0x20, 0x40, 0x80],
    [0xF0, 0xD0, 0x30],
    [0x90, 0x60, 0x30],
    [128, 128, 128],
];

fn pattern(width: u32, height: u32, shift: u32) -> Vec<u8> {
    let text = text_like_bgra(width, height);
    let mut pixels = Vec::with_capacity(text.len());
    for y in 0..height {
        for x in 0..width {
            let block = usize::try_from(x / 32).unwrap_or(usize::MAX);
            if y < 32 && block < COLOURS.len() {
                let [r, g, b] = COLOURS[block];
                pixels.extend_from_slice(&[b, g, r, 0xFF]);
            } else {
                let source = (y * width + (x + shift) % width) * 4;
                let at = usize::try_from(source).unwrap_or(0);
                pixels.extend_from_slice(&text[at..at + 4]);
            }
        }
    }
    pixels
}

/// The client's view: decoded with Windows' decoder on the CPU and converted with BT.709 full
/// range, as MS-RDPEGFX clients do. Tight RGBA rows of the coded size.
fn decode(decoder: &mut MediaFoundationH264Decoder, data: &[u8]) -> (Vec<u8>, u32) {
    let frame = decoder.decode(data).expect("decode");
    (frame.data().to_vec(), frame.width())
}

/// Largest channel difference of each colour block's centre 8 x 8 pixels from its colour.
fn block_errors(rgba: &[u8], stride: u32) -> Vec<u8> {
    COLOURS
        .iter()
        .enumerate()
        .map(|(index, colour)| {
            let mut worst = 0;
            for y in 12..20u32 {
                for x in 0..8u32 {
                    let x = u32::try_from(index).unwrap_or(0) * 32 + 12 + x;
                    let at = usize::try_from((y * stride + x) * 4).unwrap_or(0);
                    for channel in 0..3 {
                        worst = worst.max(rgba[at + channel].abs_diff(colour[channel]));
                    }
                }
            }
            worst
        })
        .collect()
}

/// Mean absolute difference of the green channel of `rgba` from `bgra` over the visible picture.
fn mean_error(rgba: &[u8], stride: u32, bgra: &[u8], (width, height): (u32, u32)) -> f64 {
    let mut sum = 0u64;
    for y in 0..height {
        for x in 0..width {
            let decoded = usize::try_from((y * stride + x) * 4 + 1).unwrap_or(0);
            let source = usize::try_from((y * width + x) * 4 + 1).unwrap_or(0);
            sum += u64::from(rgba[decoded].abs_diff(bgra[source]));
        }
    }
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a mean for a report")]
    let mean = sum as f64 / (f64::from(width) * f64::from(height));
    mean
}

/// What a sequence parameter set's VUI says about colour, if it has any.
#[derive(Debug, Default, PartialEq, Eq)]
struct Vui {
    present: bool,
    full_range: Option<bool>,
    primaries: Option<u8>,
    transfer: Option<u8>,
    matrix: Option<u8>,
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> u32 {
        let byte = self.data.get(self.at / 8).copied().unwrap_or(0);
        let bit = (byte >> (7 - self.at % 8)) & 1;
        self.at += 1;
        u32::from(bit)
    }

    fn bits(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |value, _| (value << 1) | self.bit())
    }

    fn ue(&mut self) -> u32 {
        let mut zeros = 0;
        while self.bit() == 0 && zeros < 32 {
            zeros += 1;
        }
        (1u32 << zeros) - 1 + self.bits(zeros)
    }

    fn se(&mut self) {
        let _ = self.ue();
    }
}

/// The VUI colour fields of the first SPS in the Annex B stream `data` (ITU-T H.264 7.3.2.1.1
/// and E.1.1).
fn vui(data: &[u8]) -> Option<Vui> {
    let start = data.windows(4).position(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == 7)? + 4;
    // The SPS's payload without emulation prevention bytes, up to the next start code.
    let mut rbsp = Vec::new();
    let mut zeros = 0;
    for &byte in &data[start..] {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        if zeros >= 2 && byte <= 1 {
            break;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }
    let mut bits = Bits { data: &rbsp, at: 0 };
    let profile = bits.bits(8);
    bits.bits(16);
    bits.ue();
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        let chroma = bits.ue();
        if chroma == 3 {
            bits.bit();
        }
        bits.ue();
        bits.ue();
        bits.bit();
        if bits.bit() == 1 {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.bit() == 1 {
                    let size = if list < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            let code = i64::from(bits.ue());
                            let delta = if code % 2 == 1 { (code + 1) / 2 } else { -code / 2 };
                            next = (last + delta + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    bits.ue();
    match bits.ue() {
        0 => {
            bits.ue();
        }
        1 => {
            bits.bit();
            bits.se();
            bits.se();
            for _ in 0..bits.ue() {
                bits.se();
            }
        }
        _ => {}
    }
    bits.ue();
    bits.bit();
    bits.ue();
    bits.ue();
    if bits.bit() == 0 {
        bits.bit();
    }
    bits.bit();
    if bits.bit() == 1 {
        for _ in 0..4 {
            bits.ue();
        }
    }
    if bits.bit() == 0 {
        return Some(Vui::default());
    }
    let mut vui = Vui {
        present: true,
        ..Vui::default()
    };
    if bits.bit() == 1 && bits.bits(8) == 255 {
        bits.bits(32);
    }
    if bits.bit() == 1 {
        bits.bit();
    }
    if bits.bit() == 1 {
        bits.bits(3);
        vui.full_range = Some(bits.bit() == 1);
        if bits.bit() == 1 {
            vui.primaries = u8::try_from(bits.bits(8)).ok();
            vui.transfer = u8::try_from(bits.bits(8)).ok();
            vui.matrix = u8::try_from(bits.bits(8)).ok();
        }
    }
    Some(vui)
}

#[test]
fn nal_types_are_found_after_three_and_four_byte_start_codes() {
    let stream = [0, 0, 0, 1, 0x67, 9, 9, 0, 0, 1, 0x68, 7, 0, 0, 0, 1, 0x65, 1];
    assert_eq!(nal_types(&stream).collect::<Vec<_>>(), [7, 8, 5]);
    assert!(contains_idr(&stream));
    assert!(!contains_idr(&[0, 0, 1, 0x41, 1, 2]));
}

#[test]
fn the_vui_parser_reads_openh264_style_full_range_bt709() {
    // An SPS (baseline, 64 x 64) with video_signal_type: full range, BT.709 primaries, transfer
    // and matrix (1, 1, 1), made by hand from 7.3.2.1.1.
    let mut bits = Vec::new();
    let mut put = |value: u32, count: u32| {
        for i in (0..count).rev() {
            bits.push(u8::try_from((value >> i) & 1).unwrap_or(0));
        }
    };
    let ue = |put: &mut dyn FnMut(u32, u32), value: u32| {
        let code = value + 1;
        let length = 32 - code.leading_zeros();
        put(0, length - 1);
        put(code, length);
    };
    put(66, 8);
    put(0, 16);
    ue(&mut put, 0); // sps id
    ue(&mut put, 0); // log2_max_frame_num - 4
    ue(&mut put, 2); // pic_order_cnt_type
    ue(&mut put, 1); // max_num_ref_frames
    put(0, 1);
    ue(&mut put, 3); // width in mbs - 1
    ue(&mut put, 3); // height in map units - 1
    put(1, 1); // frame_mbs_only
    put(1, 1); // direct_8x8
    put(0, 1); // cropping
    put(1, 1); // vui present
    put(0, 1); // aspect ratio
    put(0, 1); // overscan
    put(1, 1); // video signal type
    put(5, 3);
    put(1, 1); // full range
    put(1, 1); // colour description
    put(1, 8);
    put(1, 8);
    put(1, 8);
    put(1, 1);
    while bits.len() % 8 != 0 {
        bits.push(0);
    }
    let mut stream = vec![0, 0, 0, 1, 0x67];
    stream.extend(bits.chunks(8).map(|byte| byte.iter().fold(0u8, |v, b| (v << 1) | b)));
    let found = vui(&stream).expect("an SPS");
    assert_eq!(
        found,
        Vui {
            present: true,
            full_range: Some(true),
            primaries: Some(1),
            transfer: Some(1),
            matrix: Some(1)
        }
    );
}

/// Pictures of known colours come back from the client's decoder (BT.709 full range) as they
/// went in, from the hardware encoder and from the software one; the first frame carries SPS and
/// PPS in band and is an IDR frame.
#[test]
fn colours_survive_encoding_with_bt709_full_range() {
    let Some(device) = gpu() else { return };
    for selection in [EncoderSelection::HardwareOnly, EncoderSelection::SoftwareOnly] {
        let (width, height) = (640, 360);
        let Some(mut encoder) = encoder(&device, config(width, height, selection)) else {
            continue;
        };
        let capabilities = encoder.capabilities().clone();
        eprintln!("{selection:?}: {capabilities:#?}");
        let pixels = pattern(width, height, 0);
        let texture = bgra_texture(&device, width, height, &pixels).expect("texture");
        let frame = encoder
            .encode(
                &texture,
                FrameSettings {
                    key_frame: true,
                    qp: Some(14),
                },
            )
            .expect("encode");
        let types: Vec<u8> = nal_types(&frame.data).collect();
        assert!(frame.key, "{selection:?}: the first frame is an IDR frame: {types:?}");
        assert!(
            types.contains(&7) && types.contains(&8),
            "{selection:?}: SPS and PPS in band: {types:?}"
        );
        let signalled = vui(&frame.data);
        eprintln!(
            "{selection:?}: VUI {signalled:?}, frame {} bytes, qp {:?}",
            frame.data.len(),
            frame.qp
        );

        let mut decoder = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).expect("decoder");
        let (rgba, stride) = decode(&mut decoder, &frame.data);
        assert_eq!(stride, width.next_multiple_of(16));
        let errors = block_errors(&rgba, stride);
        eprintln!("{selection:?}: largest channel error per colour block {errors:?}");
        for (colour, error) in COLOURS.iter().zip(&errors) {
            // Limited range or BT.601 would move these by 10 to 40.
            assert!(*error <= 6, "{selection:?}: {colour:?} came back {error} off");
        }
        let mean = mean_error(&rgba, stride, &pixels, (width, height));
        eprintln!("{selection:?}: text, mean error {mean:.2}");
        assert!(
            mean <= 4.0,
            "{selection:?}: the picture is the source: mean error {mean:.2}"
        );
    }
}

/// An endless GOP: after the first frame, key frames come only when asked for, each with its
/// parameter sets, and the pictures between them decode to their sources.
#[test]
fn key_frames_come_only_at_the_start_and_on_request() {
    let Some(device) = gpu() else { return };
    for selection in [EncoderSelection::HardwareOnly, EncoderSelection::SoftwareOnly] {
        let (width, height) = (1366, 768);
        let Some(mut encoder) = encoder(&device, config(width, height, selection)) else {
            continue;
        };
        assert_eq!(encoder.coded_size(), (1376, 768));
        let mut decoder = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).expect("decoder");
        let mut keys = Vec::new();
        for index in 0..40u32 {
            if index == 30 {
                encoder.request_key_frame();
            }
            let pixels = pattern(width, height, index * 3);
            let texture = bgra_texture(&device, width, height, &pixels).expect("texture");
            let frame = encoder
                .encode(
                    &texture,
                    FrameSettings {
                        key_frame: false,
                        qp: Some(22),
                    },
                )
                .expect("encode");
            if frame.key {
                keys.push(index);
                let types: Vec<u8> = nal_types(&frame.data).collect();
                assert!(
                    types.contains(&7) && types.contains(&8),
                    "{selection:?} {index}: {types:?}"
                );
            }
            let (rgba, stride) = decode(&mut decoder, &frame.data);
            let mean = mean_error(&rgba, stride, &pixels, (width, height));
            assert!(
                mean <= 6.0,
                "{selection:?} frame {index}: mean error {mean:.2}, not its own picture"
            );
        }
        eprintln!("{selection:?}: key frames at {keys:?}");
        assert_eq!(keys, [0, 30], "{selection:?}");
    }
}

/// With the quantiser chosen per frame, a lower one gives a larger, closer key frame; and the
/// refinement probe says whether a still picture is sharpened by an ordinary frame.
#[test]
fn the_quantiser_is_chosen_per_frame() {
    let Some(device) = gpu() else { return };
    for selection in [EncoderSelection::HardwareOnly, EncoderSelection::SoftwareOnly] {
        let (width, height) = (640, 360);
        let Some(mut encoder) = encoder(&device, config(width, height, selection)) else {
            continue;
        };
        if encoder.capabilities().qp == QpControl::None {
            eprintln!("SKIPPED for {selection:?}: the quantiser cannot be chosen");
            continue;
        }
        let pixels = pattern(width, height, 0);
        let texture = bgra_texture(&device, width, height, &pixels).expect("texture");
        let mut decoder = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).expect("decoder");
        // Microsoft's software encoder codes its first frame at the quantiser it was set up with
        // (measured 2026-12-12: 26 reported for 40 asked); from the second frame on it follows.
        encoder.encode(&texture, FrameSettings::default()).expect("first frame");
        let mut results = Vec::new();
        for qp in [40u8, 16] {
            let frame = encoder
                .encode(
                    &texture,
                    FrameSettings {
                        key_frame: true,
                        qp: Some(qp),
                    },
                )
                .expect("encode");
            let (rgba, stride) = decode(&mut decoder, &frame.data);
            results.push((
                qp,
                frame.data.len(),
                frame.qp,
                mean_error(&rgba, stride, &pixels, (width, height)),
            ));
        }
        eprintln!("{selection:?}: (qp, bytes, reported qp, mean error) {results:?}");
        assert!(results[1].1 > results[0].1 * 2, "{selection:?}: {results:?}");
        assert!(results[1].3 < results[0].3, "{selection:?}: {results:?}");
        let probe = encoder.probe_refinement().expect("probe");
        eprintln!("{selection:?}: {probe:?}");
        let next = encoder
            .encode(&texture, FrameSettings::default())
            .expect("encode after the probe");
        assert!(next.key, "the frame after the probe is a key frame");
    }
}

/// Encode time and frame sizes at the server's sizes, with and without intra refresh. Run with
/// `cargo test -p ironrdp-egfx-native --release --lib encode_speed -- --ignored --nocapture`.
#[test]
#[ignore = "prints timings; run with --ignored --nocapture"]
fn encode_speed() {
    let Some(device) = gpu() else { return };
    for selection in [EncoderSelection::HardwareOnly, EncoderSelection::SoftwareOnly] {
        for (width, height) in [(2560u32, 1600u32), (1920, 1080)] {
            for refresh in [None, Some(60)] {
                let config = EncoderConfig {
                    intra_refresh: refresh,
                    ..config(width, height, selection)
                };
                let Some(mut encoder) = encoder(&device, config) else {
                    continue;
                };
                if refresh.is_some() && encoder.capabilities().intra_refresh.unwrap_or(0) == 0 {
                    eprintln!("{selection:?} {width}x{height}: no intra refresh");
                    continue;
                }
                let base = pattern(width, height, 0);
                let textures: Vec<ID3D11Texture2D> = (0..8u32)
                    .map(|i| {
                        // A scroll: every frame the text moves.
                        let pixels = pattern(width, height, i * 24);
                        bgra_texture(&device, width, height, &pixels).expect("texture")
                    })
                    .collect();
                let still = bgra_texture(&device, width, height, &base).expect("texture");
                let mut times = Vec::new();
                let mut sizes = Vec::new();
                let mut keys = 0;
                for index in 0..120usize {
                    let texture = if index < 60 {
                        &textures[index % textures.len()]
                    } else {
                        &still
                    };
                    let qp = if index < 60 { 30 } else { 18 };
                    let started = Instant::now();
                    let frame = encoder
                        .encode(
                            texture,
                            FrameSettings {
                                key_frame: false,
                                qp: Some(qp),
                            },
                        )
                        .expect("encode");
                    times.push(started.elapsed());
                    sizes.push(frame.data.len());
                    keys += usize::from(frame.key);
                }
                let first = (times[0], sizes[0]);
                let mut moving = times[1..60].to_vec();
                moving.sort();
                let mut still_times = times[61..].to_vec();
                still_times.sort();
                eprintln!(
                    "{selection:?} {width}x{height} refresh {refresh:?} ({}): first {:?} {} B; moving median {:?} \
                     max {:?}, bytes median {} max {}; sharp pass {:?} {} B, still median {:?}, {} key frames",
                    encoder.capabilities().name,
                    first.0,
                    first.1,
                    moving[moving.len() / 2],
                    moving.last().copied().unwrap_or_default(),
                    {
                        let mut s = sizes[1..60].to_vec();
                        s.sort_unstable();
                        s[s.len() / 2]
                    },
                    sizes[1..60].iter().max().copied().unwrap_or(0),
                    times[60],
                    sizes[60],
                    still_times[still_times.len() / 2],
                    keys
                );
            }
        }
    }
}
