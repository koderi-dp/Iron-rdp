//! External composition: the handler composes, and the pipeline hands it every command with the
//! data it needs instead of composing on the CPU.

use std::sync::{Arc, Mutex};

use ironrdp_core::{Decode as _, ReadCursor, encode_vec};
use ironrdp_dvc::{DvcMessage, DvcProcessor as _};
use ironrdp_egfx::avc444::Avc444Layout;
use ironrdp_egfx::cache::{CachedBitmap, PersistentCacheEntry, PersistentCacheError, PersistentCacheStore};
use ironrdp_egfx::client::{
    AlphaUpdate, Avc420Update, Avc444Update, BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, H264View,
};
use ironrdp_egfx::decode::{
    DecodeStatus, DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder, OpaquePicture, Yuv420Frame,
};
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheEntryMetadata, CacheImportReplyPdu, CacheToSurfacePdu,
    CapabilitiesConfirmPdu, CapabilitiesV8Flags, CapabilitiesV107Flags, CapabilitySet, Codec1Type, Color,
    CreateSurfacePdu, EndFramePdu, EvictCacheEntryPdu, GfxPdu, MapSurfaceToOutputPdu, PixelFormat, Point, QuantQuality,
    ResetGraphicsPdu, SolidFillPdu, StartFramePdu, SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp,
    WireToSurface1Pdu, encode_avc420_bitmap_stream,
};
use ironrdp_graphics::zgfx::wrap_uncompressed;
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_pdu::geometry::ExclusiveRectangle;

const SURFACE: u16 = 1;
const WIDTH: u16 = 32;
const HEIGHT: u16 = 32;

const TIMESTAMP: Timestamp = Timestamp {
    milliseconds: 1,
    seconds: 2,
    minutes: 3,
    hours: 4,
};

// ============================================================================
// Recording handler
// ============================================================================

/// What a decoded picture was, as far as a test can tell from outside.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Picture {
    /// YUV 4:2:0 planes: size and the first luma sample.
    Yuv {
        width: u16,
        height: u16,
        first_luma: u8,
    },
    /// An opaque picture: size and the tag inside its handle.
    Opaque {
        width: u32,
        height: u32,
        tag: u32,
    },
    Rgba {
        width: u32,
        height: u32,
    },
}

impl Picture {
    fn of(picture: &DecodedPicture) -> Self {
        match picture {
            DecodedPicture::Yuv420(yuv) => Self::Yuv {
                width: yuv.width(),
                height: yuv.height(),
                first_luma: yuv.luma_row(0).expect("a luma row")[0],
            },
            DecodedPicture::Opaque(opaque) => Self::Opaque {
                width: opaque.width(),
                height: opaque.height(),
                tag: opaque.downcast_ref::<GpuTag>().expect("the decoder's own handle").0,
            },
            DecodedPicture::Rgba(rgba) => Self::Rgba {
                width: rgba.width(),
                height: rgba.height(),
            },
            other => panic!("unexpected picture {other:?}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct View {
    regions: Vec<ExclusiveRectangle>,
    quant_quality: Vec<QuantQuality>,
    picture: Picture,
}

impl View {
    fn of(view: &H264View<'_>) -> Self {
        Self {
            regions: view.region_rectangles.to_vec(),
            quant_quality: view.quant_quality.to_vec(),
            picture: Picture::of(view.picture),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    ResetLayout {
        width: u32,
        height: u32,
        monitors: usize,
    },
    StartFrame(u32, Timestamp),
    Bitmap {
        codec: Codec1Type,
        rect: ExclusiveRectangle,
        rgba: Vec<u8>,
    },
    Alpha {
        rect: ExclusiveRectangle,
        alpha: Vec<u8>,
    },
    SolidFill(u16),
    SurfaceToSurface(u16, u16),
    SurfaceToCache(u16),
    CacheToSurface(u16),
    Evict(u16),
    CacheImported {
        slot: u16,
        key: u64,
        rgba: Vec<u8>,
    },
    Avc420 {
        surface: u16,
        rect: ExclusiveRectangle,
        view: View,
    },
    Avc444 {
        surface: u16,
        layout: Avc444Layout,
        main: Option<View>,
        auxiliary: Option<View>,
    },
    EndFrame(u32),
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<Event>>>);

impl Log {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }

    fn take(&self) -> Vec<Event> {
        core::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct Recorder(Log);

impl GraphicsPipelineHandler for Recorder {
    fn on_reset_graphics_layout(&mut self, pdu: &ResetGraphicsPdu) {
        self.0.push(Event::ResetLayout {
            width: pdu.width,
            height: pdu.height,
            monitors: pdu.monitors.len(),
        });
    }

    fn on_start_frame(&mut self, frame_id: u32, timestamp: Timestamp) {
        self.0.push(Event::StartFrame(frame_id, timestamp));
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.0.push(Event::Bitmap {
            codec: update.codec_id,
            rect: update.destination_rectangle.clone(),
            rgba: update.data.clone(),
        });
    }

    fn on_alpha_updated(&mut self, update: &AlphaUpdate) {
        assert_eq!(
            update.data.len(),
            usize::from(update.width) * usize::from(update.height)
        );
        self.0.push(Event::Alpha {
            rect: update.destination_rectangle.clone(),
            alpha: update.data.clone(),
        });
    }

    fn on_solid_fill(&mut self, pdu: &SolidFillPdu) {
        self.0.push(Event::SolidFill(pdu.surface_id));
    }

    fn on_surface_to_surface(&mut self, pdu: &SurfaceToSurfacePdu) {
        self.0.push(Event::SurfaceToSurface(
            pdu.source_surface_id,
            pdu.destination_surface_id,
        ));
    }

    fn on_surface_to_cache(&mut self, pdu: &SurfaceToCachePdu) {
        self.0.push(Event::SurfaceToCache(pdu.cache_slot));
    }

    fn on_cache_to_surface(&mut self, pdu: &CacheToSurfacePdu) {
        self.0.push(Event::CacheToSurface(pdu.cache_slot));
    }

    fn on_evict_cache_entry(&mut self, pdu: &EvictCacheEntryPdu) {
        self.0.push(Event::Evict(pdu.cache_slot));
    }

    fn on_cache_entry_imported(&mut self, cache_slot: u16, bitmap: &CachedBitmap<'_>) {
        self.0.push(Event::CacheImported {
            slot: cache_slot,
            key: bitmap.cache_key,
            rgba: bitmap.data.to_vec(),
        });
    }

    fn on_avc420_picture(&mut self, update: &Avc420Update<'_>) {
        self.0.push(Event::Avc420 {
            surface: update.surface_id,
            rect: update.destination_rectangle.clone(),
            view: View::of(&update.view),
        });
    }

    fn on_avc444_picture(&mut self, update: &Avc444Update<'_>) {
        self.0.push(Event::Avc444 {
            surface: update.surface_id,
            layout: update.layout,
            main: update.main.as_ref().map(View::of),
            auxiliary: update.auxiliary.as_ref().map(View::of),
        });
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.0.push(Event::EndFrame(frame_id));
    }
}

// ============================================================================
// Decoders
// ============================================================================

#[derive(Default)]
struct Calls {
    rgba: usize,
    yuv: usize,
    picture: usize,
}

/// Returns a `WIDTH` x `HEIGHT` YUV picture whose luma is the first byte of the H.264 data, and
/// counts the calls of each decode method.
struct YuvDecoder(Arc<Mutex<Calls>>);

fn tagged_yuv(data: &[u8]) -> DecoderResult<Yuv420Frame> {
    let tag = *data.first().ok_or_else(|| DecoderError::msg("no data"))?;
    let (width, height) = (usize::from(WIDTH), usize::from(HEIGHT));
    Yuv420Frame::new(
        WIDTH,
        HEIGHT,
        vec![tag; width * height],
        width,
        vec![128; width * height / 4],
        vec![128; width * height / 4],
        width / 2,
    )
}

impl H264Decoder for YuvDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.0.lock().unwrap().rgba += 1;
        Ok(DecodedFrame::new(
            vec![0; usize::from(WIDTH) * usize::from(HEIGHT) * 4],
            u32::from(WIDTH),
            u32::from(HEIGHT),
        ))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.0.lock().unwrap().yuv += 1;
        tagged_yuv(data)
    }

    fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<DecodedPicture> {
        self.0.lock().unwrap().picture += 1;
        tagged_yuv(data).map(DecodedPicture::Yuv420)
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

/// What a GPU decoder would put in an opaque picture.
#[derive(Debug)]
struct GpuTag(u32);

/// A decoder that keeps its pictures "on the GPU": each is an opaque handle tagged with the first
/// byte of the H.264 data.
struct GpuDecoder;

impl H264Decoder for GpuDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("this decoder returns only GPU pictures"))
    }

    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        self.decode_picture(data).map(DecodeStatus::Ready)
    }

    fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<DecodedPicture> {
        let tag = *data.first().ok_or_else(|| DecoderError::msg("no data"))?;
        Ok(OpaquePicture::new(Box::new(GpuTag(u32::from(tag))), u32::from(WIDTH), u32::from(HEIGHT)).into())
    }

    fn supports_opaque_pictures(&self) -> bool {
        true
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn decode_message(message: &DvcMessage) -> GfxPdu {
    let encoded = encode_vec(message.as_ref()).unwrap();
    GfxPdu::decode(&mut ReadCursor::new(&encoded)).unwrap()
}

/// Sends `pdus` in one channel message and returns the client's responses.
fn send(client: &mut GraphicsPipelineClient, pdus: &[GfxPdu]) -> Vec<GfxPdu> {
    let mut payload = Vec::new();
    for pdu in pdus {
        payload.extend(encode_vec(pdu).unwrap());
    }
    client
        .process(0, &wrap_uncompressed(&payload))
        .expect("the client processes the PDUs")
        .iter()
        .map(decode_message)
        .collect()
}

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

fn start_frame(frame_id: u32) -> GfxPdu {
    GfxPdu::StartFrame(StartFramePdu {
        timestamp: TIMESTAMP,
        frame_id,
    })
}

fn end_frame(frame_id: u32) -> GfxPdu {
    GfxPdu::EndFrame(EndFramePdu { frame_id })
}

fn create_surface(surface_id: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width: WIDTH,
        height: HEIGHT,
        pixel_format: PixelFormat::ARgb,
    })
}

fn wire(codec_id: Codec1Type, destination_rectangle: ExclusiveRectangle, bitmap_data: Vec<u8>) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: SURFACE,
        codec_id,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle,
        bitmap_data,
    })
}

fn avc420_region(left: u16, top: u16, right: u16, bottom: u16, qp: u8, quality: u8) -> Avc420Region {
    Avc420Region {
        left,
        top,
        right,
        bottom,
        quantization_parameter: qp,
        quality,
    }
}

fn quant(region: &Avc420Region) -> QuantQuality {
    QuantQuality {
        quantization_parameter: region.quantization_parameter,
        progressive: false,
        quality: region.quality,
    }
}

fn avc444(codec: Codec1Type, encoding: ironrdp_egfx::pdu::Encoding, tags: (u8, Option<u8>)) -> GfxPdu {
    let regions = [rect(0, 0, WIDTH, HEIGHT)];
    let quality = [QuantQuality {
        quantization_parameter: 22,
        progressive: false,
        quality: 100,
    }];
    let data1 = [tags.0];
    let data2 = tags.1.map(|tag| [tag]);
    let stream = Avc444BitmapStream {
        encoding,
        stream1: Avc420BitmapStream {
            rectangles: regions.to_vec(),
            quant_qual_vals: quality.to_vec(),
            data: &data1,
        },
        stream2: data2.as_ref().map(|data| Avc420BitmapStream {
            rectangles: regions.to_vec(),
            quant_qual_vals: quality.to_vec(),
            data,
        }),
    };
    wire(codec, rect(0, 0, WIDTH, HEIGHT), encode_vec(&stream).unwrap())
}

fn advertised(client: &mut GraphicsPipelineClient) -> Vec<CapabilitySet> {
    let messages = client.start(0).expect("start");
    match decode_message(&messages[0]) {
        GfxPdu::CapabilitiesAdvertise(pdu) => pdu.0.iter().map(|raw| raw.parsed().unwrap().unwrap()).collect(),
        other => panic!("expected CapabilitiesAdvertise, got {other:?}"),
    }
}

/// A client composing externally, confirmed at version 10.7, with the output reset and
/// `SURFACE` created and mapped. The setup's events are discarded.
fn external_client(decoder: Option<Box<dyn H264Decoder>>) -> (GraphicsPipelineClient, Log) {
    let log = Log::default();
    let client = GraphicsPipelineClient::new(Box::new(Recorder(log.clone())), decoder).with_external_composition();
    (set_up(client, &log), log)
}

fn set_up(mut client: GraphicsPipelineClient, log: &Log) -> GraphicsPipelineClient {
    let _ = advertised(&mut client);
    send(
        &mut client,
        &[
            GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::empty(),
            })),
            GfxPdu::ResetGraphics(ResetGraphicsPdu {
                width: u32::from(WIDTH),
                height: u32::from(HEIGHT),
                monitors: vec![],
            }),
            create_surface(SURFACE),
            GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id: SURFACE,
                output_origin_x: 0,
                output_origin_y: 0,
            }),
        ],
    );
    let _ = log.take();
    client
}

fn acknowledged(responses: &[GfxPdu]) -> Vec<u32> {
    responses
        .iter()
        .filter_map(|pdu| match pdu {
            GfxPdu::FrameAcknowledge(ack) => Some(ack.frame_id),
            _ => None,
        })
        .collect()
}

/// One frame with every command that does not need a decoder.
fn frame_of_commands() -> Vec<GfxPdu> {
    // Uncompressed pixels are 32-bit 0xAARRGGBB, little-endian.
    let bgrx = [10, 20, 30, 0, 40, 50, 60, 0];
    vec![
        start_frame(7),
        wire(Codec1Type::Uncompressed, rect(1, 1, 3, 2), bgrx.to_vec()),
        GfxPdu::SolidFill(SolidFillPdu {
            surface_id: SURFACE,
            fill_pixel: Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            rectangles: vec![rect(4, 4, 8, 8)],
        }),
        GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
            source_surface_id: SURFACE,
            destination_surface_id: SURFACE,
            source_rectangle: rect(0, 0, 4, 4),
            destination_points: vec![Point { x: 8, y: 8 }],
        }),
        GfxPdu::SurfaceToCache(SurfaceToCachePdu {
            surface_id: SURFACE,
            cache_key: 0xABCD,
            cache_slot: 3,
            source_rectangle: rect(0, 0, 4, 4),
        }),
        GfxPdu::CacheToSurface(CacheToSurfacePdu {
            cache_slot: 3,
            surface_id: SURFACE,
            destination_points: vec![Point { x: 16, y: 16 }],
        }),
        GfxPdu::EvictCacheEntry(EvictCacheEntryPdu { cache_slot: 3 }),
        end_frame(7),
    ]
}

// ============================================================================
// Commands
// ============================================================================

#[test]
fn every_command_reaches_the_handler_in_order_and_nothing_is_composed() {
    let (mut client, log) = external_client(None);

    let responses = send(&mut client, &frame_of_commands());

    assert_eq!(
        log.take(),
        vec![
            Event::StartFrame(7, TIMESTAMP),
            Event::Bitmap {
                codec: Codec1Type::Uncompressed,
                rect: rect(1, 1, 3, 2),
                rgba: vec![30, 20, 10, 255, 60, 50, 40, 255],
            },
            Event::SolidFill(SURFACE),
            Event::SurfaceToSurface(SURFACE, SURFACE),
            Event::SurfaceToCache(3),
            Event::CacheToSurface(3),
            Event::Evict(3),
            Event::EndFrame(7),
        ]
    );
    assert_eq!(acknowledged(&responses), vec![7]);
    assert!(client.drain_output().is_empty(), "the pipeline composes nothing");
    assert!(client.drain_window_updates().is_empty());
    assert!(client.composes_externally());
}

#[test]
fn the_same_frame_is_composed_without_external_composition() {
    // The contrast for the test above: the built-in compositor has output to drain.
    let log = Log::default();
    let mut client = set_up(GraphicsPipelineClient::new(Box::new(Recorder(log.clone())), None), &log);
    let _ = client.drain_output();

    let responses = send(&mut client, &frame_of_commands());

    assert_eq!(acknowledged(&responses), vec![7]);
    assert!(!client.drain_output().is_empty());
    assert!(!client.composes_externally());
}

#[test]
fn reset_graphics_passes_the_monitor_layout() {
    let (mut client, log) = external_client(None);
    let monitor = Monitor {
        left: 0,
        top: 0,
        right: i32::from(WIDTH) - 1,
        bottom: i32::from(HEIGHT) - 1,
        flags: MonitorFlags::PRIMARY,
    };

    send(
        &mut client,
        &[GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: u32::from(WIDTH),
            height: u32::from(HEIGHT),
            monitors: vec![monitor],
        })],
    );

    assert_eq!(
        log.take(),
        vec![Event::ResetLayout {
            width: u32::from(WIDTH),
            height: u32::from(HEIGHT),
            monitors: 1,
        }]
    );
    assert_eq!(client.take_output_reset(), Some((WIDTH, HEIGHT)));
}

#[test]
fn alpha_reaches_the_handler_as_opacity_clipped_to_the_surface() {
    let (mut client, log) = external_client(None);
    let inside: Vec<u8> = (0..12).collect();
    // A 4 x 4 destination of which the top-left 2 x 2 pixels lie on the surface.
    let straddling: Vec<u8> = (100..116).collect();

    send(
        &mut client,
        &[
            start_frame(1),
            wire(
                Codec1Type::Alpha,
                rect(2, 2, 6, 5),
                ironrdp_graphics::alpha::encode(&inside),
            ),
            wire(
                Codec1Type::Alpha,
                rect(WIDTH - 2, HEIGHT - 2, WIDTH + 2, HEIGHT + 2),
                ironrdp_graphics::alpha::encode(&straddling),
            ),
            end_frame(1),
        ],
    );

    assert_eq!(
        log.take(),
        vec![
            Event::StartFrame(1, TIMESTAMP),
            Event::Alpha {
                rect: rect(2, 2, 6, 5),
                alpha: inside,
            },
            Event::Alpha {
                rect: rect(WIDTH - 2, HEIGHT - 2, WIDTH, HEIGHT),
                alpha: vec![100, 101, 104, 105],
            },
            Event::EndFrame(1),
        ]
    );
    assert!(client.drain_output().is_empty());
}

// ============================================================================
// H.264
// ============================================================================

#[test]
fn avc420_hands_over_the_planes_regions_and_quantization_unconverted() {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let (mut client, log) = external_client(Some(Box::new(YuvDecoder(Arc::clone(&calls)))));
    let regions = [
        avc420_region(0, 0, 16, 8, 22, 100),
        avc420_region(8, 16, 24, 32, 30, 55),
    ];

    let responses = send(
        &mut client,
        &[
            start_frame(2),
            wire(
                Codec1Type::Avc420,
                rect(0, 0, 24, 32),
                encode_avc420_bitmap_stream(&regions, &[77]),
            ),
            end_frame(2),
        ],
    );

    assert_eq!(
        log.take(),
        vec![
            Event::StartFrame(2, TIMESTAMP),
            Event::Avc420 {
                surface: SURFACE,
                rect: rect(0, 0, 24, 32),
                view: View {
                    regions: regions.iter().map(Avc420Region::to_rectangle).collect(),
                    quant_quality: regions.iter().map(quant).collect(),
                    picture: Picture::Yuv {
                        width: WIDTH,
                        height: HEIGHT,
                        first_luma: 77,
                    },
                },
            },
            Event::EndFrame(2),
        ]
    );
    assert_eq!(acknowledged(&responses), vec![2]);
    assert!(client.drain_output().is_empty());
    let calls = calls.lock().unwrap();
    // The planes were decoded once, and nothing asked for RGBA.
    assert_eq!((calls.rgba, calls.yuv, calls.picture), (0, 1, 0));
}

#[test]
fn avc420_smaller_than_its_destination_is_dropped() {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let (mut client, log) = external_client(Some(Box::new(YuvDecoder(calls))));

    let responses = send(
        &mut client,
        &[
            start_frame(3),
            wire(
                Codec1Type::Avc420,
                rect(0, 0, WIDTH, HEIGHT),
                encode_avc420_bitmap_stream(&[avc420_region(0, 0, WIDTH, HEIGHT, 22, 100)], &[1]),
            ),
            end_frame(3),
        ],
    );
    // The picture is exactly as large as the surface, so it is delivered; now one past it.
    assert!(matches!(log.take()[1], Event::Avc420 { .. }));
    assert_eq!(acknowledged(&responses), vec![3]);

    send(
        &mut client,
        &[GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: SURFACE,
            width: WIDTH + 16,
            height: HEIGHT,
            pixel_format: PixelFormat::XRgb,
        })],
    );
    send(
        &mut client,
        &[wire(
            Codec1Type::Avc420,
            rect(0, 0, WIDTH + 16, HEIGHT),
            encode_avc420_bitmap_stream(&[avc420_region(0, 0, WIDTH + 16, HEIGHT, 22, 100)], &[1]),
        )],
    );
    assert!(log.take().is_empty());
    assert_eq!(client.dropped_updates(), 1);
}

fn yuv_view(first_luma: u8) -> View {
    View {
        regions: vec![rect(0, 0, WIDTH, HEIGHT)],
        quant_quality: vec![QuantQuality {
            quantization_parameter: 22,
            progressive: false,
            quality: 100,
        }],
        picture: Picture::Yuv {
            width: WIDTH,
            height: HEIGHT,
            first_luma,
        },
    }
}

#[test]
fn avc444v2_hands_over_the_views_each_lc_value_carries() {
    use ironrdp_egfx::pdu::Encoding;

    let calls = Arc::new(Mutex::new(Calls::default()));
    let (mut client, log) = external_client(Some(Box::new(YuvDecoder(Arc::clone(&calls)))));
    let update = |main: Option<u8>, auxiliary: Option<u8>| Event::Avc444 {
        surface: SURFACE,
        layout: Avc444Layout::V2,
        main: main.map(yuv_view),
        auxiliary: auxiliary.map(yuv_view),
    };

    // LC 2 (chroma only) before any main view: nothing to refine, so it is dropped, but only after
    // decoding, so the decoder sees the whole stream.
    send(
        &mut client,
        &[avc444(Codec1Type::Avc444v2, Encoding::CHROMA, (1, None))],
    );
    assert!(log.take().is_empty());
    assert_eq!(client.dropped_updates(), 1);
    assert_eq!(calls.lock().unwrap().yuv, 1, "the rejected view was decoded");

    // LC 0: both views, main first.
    send(
        &mut client,
        &[avc444(Codec1Type::Avc444v2, Encoding::LUMA_AND_CHROMA, (2, Some(3)))],
    );
    assert_eq!(log.take(), vec![update(Some(2), Some(3))]);

    // LC 1: the main view alone.
    send(&mut client, &[avc444(Codec1Type::Avc444v2, Encoding::LUMA, (4, None))]);
    assert_eq!(log.take(), vec![update(Some(4), None)]);

    // LC 2: the auxiliary view alone, now that the surface has a main view.
    send(
        &mut client,
        &[avc444(Codec1Type::Avc444v2, Encoding::CHROMA, (5, None))],
    );
    assert_eq!(log.take(), vec![update(None, Some(5))]);

    // A surface created again has no main view any more.
    send(&mut client, &[create_surface(SURFACE)]);
    send(
        &mut client,
        &[avc444(Codec1Type::Avc444v2, Encoding::CHROMA, (6, None))],
    );
    assert!(log.take().is_empty());
    assert_eq!(client.dropped_updates(), 2);

    assert!(client.drain_output().is_empty());
    assert_eq!(calls.lock().unwrap().rgba, 0, "nothing asked for RGBA");
}

#[test]
fn avc444_v1_is_reported_as_such() {
    use ironrdp_egfx::pdu::Encoding;

    let (mut client, log) = external_client(Some(Box::new(YuvDecoder(Arc::default()))));

    send(
        &mut client,
        &[avc444(Codec1Type::Avc444, Encoding::LUMA_AND_CHROMA, (8, Some(9)))],
    );

    assert_eq!(
        log.take(),
        vec![Event::Avc444 {
            surface: SURFACE,
            layout: Avc444Layout::V1,
            main: Some(yuv_view(8)),
            auxiliary: Some(yuv_view(9)),
        }]
    );
}

// ============================================================================
// Opaque pictures
// ============================================================================

fn opaque(tag: u32) -> Picture {
    Picture::Opaque {
        width: u32::from(WIDTH),
        height: u32::from(HEIGHT),
        tag,
    }
}

#[test]
fn opaque_pictures_pass_through_untouched() {
    use ironrdp_egfx::pdu::Encoding;

    let (mut client, log) = external_client(Some(Box::new(GpuDecoder)));
    let region = avc420_region(0, 0, WIDTH, HEIGHT, 25, 90);

    let responses = send(
        &mut client,
        &[
            start_frame(4),
            wire(
                Codec1Type::Avc420,
                rect(0, 0, WIDTH, HEIGHT),
                encode_avc420_bitmap_stream(core::slice::from_ref(&region), &[42]),
            ),
            avc444(Codec1Type::Avc444v2, Encoding::LUMA_AND_CHROMA, (43, Some(44))),
            end_frame(4),
        ],
    );

    let quality = |picture| View {
        regions: vec![rect(0, 0, WIDTH, HEIGHT)],
        quant_quality: vec![QuantQuality {
            quantization_parameter: 22,
            progressive: false,
            quality: 100,
        }],
        picture,
    };
    assert_eq!(
        log.take(),
        vec![
            Event::StartFrame(4, TIMESTAMP),
            Event::Avc420 {
                surface: SURFACE,
                rect: rect(0, 0, WIDTH, HEIGHT),
                view: View {
                    regions: vec![region.to_rectangle()],
                    quant_quality: vec![quant(&region)],
                    picture: opaque(42),
                },
            },
            Event::Avc444 {
                surface: SURFACE,
                layout: Avc444Layout::V2,
                main: Some(quality(opaque(43))),
                auxiliary: Some(quality(opaque(44))),
            },
            Event::EndFrame(4),
        ]
    );
    assert_eq!(acknowledged(&responses), vec![4]);
}

#[test]
fn avc444_is_advertised_for_a_decoder_returning_only_opaque_pictures() {
    let mut external = GraphicsPipelineClient::new(Box::new(Recorder(Log::default())), Some(Box::new(GpuDecoder)))
        .with_external_composition();
    let caps = advertised(&mut external);
    assert_eq!(caps, ironrdp_egfx::client::default_capabilities());

    // The built-in compositor cannot paint such pictures, so it keeps to AVC420.
    let mut builtin = GraphicsPipelineClient::new(Box::new(Recorder(Log::default())), Some(Box::new(GpuDecoder)));
    let caps = advertised(&mut builtin);
    assert!(caps.iter().all(|cap| !matches!(cap, CapabilitySet::V10_7 { .. })));
    assert!(caps.iter().any(|cap| matches!(cap, CapabilitySet::V8_1 { .. })));
}

#[test]
fn the_builtin_compositor_drops_an_opaque_picture() {
    let log = Log::default();
    let mut client = GraphicsPipelineClient::new(Box::new(Recorder(log.clone())), Some(Box::new(GpuDecoder)));
    let _ = advertised(&mut client);
    send(
        &mut client,
        &[
            GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8_1 {
                flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED,
            })),
            GfxPdu::ResetGraphics(ResetGraphicsPdu {
                width: u32::from(WIDTH),
                height: u32::from(HEIGHT),
                monitors: vec![],
            }),
            create_surface(SURFACE),
        ],
    );
    let _ = log.take();

    let responses = send(
        &mut client,
        &[
            start_frame(5),
            wire(
                Codec1Type::Avc420,
                rect(0, 0, WIDTH, HEIGHT),
                encode_avc420_bitmap_stream(&[avc420_region(0, 0, WIDTH, HEIGHT, 22, 100)], &[1]),
            ),
            end_frame(5),
        ],
    );

    assert_eq!(
        log.take(),
        vec![Event::StartFrame(5, TIMESTAMP), Event::EndFrame(5)],
        "no pixels and no picture reach the handler"
    );
    assert_eq!(client.dropped_updates(), 1);
    assert_eq!(acknowledged(&responses), vec![5]);
}

// ============================================================================
// Asynchronous decoding
// ============================================================================

/// Tags of the pictures submitted, and whether the test lets the decoder return them.
#[derive(Default)]
struct LateState {
    pending: Vec<u8>,
    released: bool,
}

/// An asynchronous decoder whose opaque pictures stay pending until the test releases them.
#[derive(Clone, Default)]
struct LateDecoder(Arc<Mutex<LateState>>);

impl H264Decoder for LateDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("asynchronous only"))
    }

    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        self.0.lock().unwrap().pending.push(data[0]);
        Ok(DecodeStatus::Pending)
    }

    fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
        let mut state = self.0.lock().unwrap();
        if !state.released || state.pending.is_empty() {
            return None;
        }
        let tag = state.pending.remove(0);
        Some(Ok(OpaquePicture::new(
            Box::new(GpuTag(u32::from(tag))),
            u32::from(WIDTH),
            u32::from(HEIGHT),
        )
        .into()))
    }
}

#[test]
fn an_asynchronous_picture_is_delivered_in_order_once_returned() {
    let decoder = LateDecoder::default();
    let (mut client, log) = external_client(Some(Box::new(decoder.clone())));
    let region = avc420_region(0, 0, WIDTH, HEIGHT, 22, 100);

    let responses = send(
        &mut client,
        &[
            start_frame(6),
            wire(
                Codec1Type::Avc420,
                rect(0, 0, WIDTH, HEIGHT),
                encode_avc420_bitmap_stream(core::slice::from_ref(&region), &[9]),
            ),
            GfxPdu::SolidFill(SolidFillPdu {
                surface_id: SURFACE,
                fill_pixel: Color {
                    b: 0,
                    g: 0,
                    r: 0,
                    xa: 0,
                },
                rectangles: vec![rect(0, 0, 1, 1)],
            }),
            end_frame(6),
        ],
    );
    // Everything after the pending picture waits, the acknowledgement too.
    assert_eq!(log.take(), vec![Event::StartFrame(6, TIMESTAMP)]);
    assert!(acknowledged(&responses).is_empty());
    assert!(client.has_pending_decodes());

    decoder.0.lock().unwrap().released = true;
    let responses: Vec<GfxPdu> = client
        .poll_decoded(ironrdp_core::MonotonicInstant::from_millis(0))
        .expect("poll")
        .iter()
        .map(decode_message)
        .collect();

    assert_eq!(
        log.take(),
        vec![
            Event::Avc420 {
                surface: SURFACE,
                rect: rect(0, 0, WIDTH, HEIGHT),
                view: View {
                    regions: vec![region.to_rectangle()],
                    quant_quality: vec![quant(&region)],
                    picture: opaque(9),
                },
            },
            Event::SolidFill(SURFACE),
            Event::EndFrame(6),
        ]
    );
    assert_eq!(acknowledged(&responses), vec![6]);
}

// ============================================================================
// Persistent cache
// ============================================================================

#[derive(Default)]
struct StoreState {
    listed: usize,
    saved: usize,
}

#[derive(Clone, Default)]
struct Store(Arc<Mutex<StoreState>>);

const IMPORTED_KEY: u64 = 0x1234;

fn imported_entry() -> PersistentCacheEntry {
    PersistentCacheEntry {
        cache_key: IMPORTED_KEY,
        width: 2,
        height: 1,
        data: vec![1, 2, 3, 255, 4, 5, 6, 255],
    }
}

impl PersistentCacheStore for Store {
    fn entries(&mut self) -> Result<Vec<CacheEntryMetadata>, PersistentCacheError> {
        self.0.lock().unwrap().listed += 1;
        Ok(vec![CacheEntryMetadata {
            cache_key: IMPORTED_KEY,
            bitmap_len: 8,
        }])
    }

    fn load(&mut self, cache_key: u64) -> Result<Option<PersistentCacheEntry>, PersistentCacheError> {
        Ok((cache_key == IMPORTED_KEY).then(imported_entry))
    }

    fn save(&mut self, _entries: &[CachedBitmap<'_>]) -> Result<(), PersistentCacheError> {
        self.0.lock().unwrap().saved += 1;
        Ok(())
    }
}

fn v8_confirm() -> GfxPdu {
    GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    }))
}

#[test]
fn imported_cache_entries_reach_the_handler() {
    let log = Log::default();
    let mut client = GraphicsPipelineClient::new(Box::new(Recorder(log.clone())), None)
        .with_persistent_cache(Box::new(Store::default()));

    let offer = send(&mut client, &[v8_confirm()]);
    assert!(matches!(offer.as_slice(), [GfxPdu::CacheImportOffer(_)]));
    send(
        &mut client,
        &[GfxPdu::CacheImportReply(CacheImportReplyPdu { cache_slots: vec![5] })],
    );

    assert_eq!(
        log.take(),
        vec![Event::CacheImported {
            slot: 5,
            key: IMPORTED_KEY,
            rgba: imported_entry().data,
        }]
    );
}

#[test]
fn external_composition_does_not_use_the_persistent_cache() {
    let store = Store::default();
    let mut client = GraphicsPipelineClient::new(Box::new(Recorder(Log::default())), None)
        .with_persistent_cache(Box::new(store.clone()))
        .with_external_composition();

    let _ = advertised(&mut client);
    assert!(send(&mut client, &[v8_confirm()]).is_empty(), "no CacheImportOffer");
    send(
        &mut client,
        &[
            create_surface(SURFACE),
            GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                surface_id: SURFACE,
                cache_key: 1,
                cache_slot: 1,
                source_rectangle: rect(0, 0, 4, 4),
            }),
        ],
    );
    client.close(0);

    let state = store.0.lock().unwrap();
    assert_eq!((state.listed, state.saved), (0, 0));
}
