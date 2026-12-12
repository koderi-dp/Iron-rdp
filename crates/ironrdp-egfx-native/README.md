# IronRDP EGFX native decoders

Native implementations of the `ironrdp_egfx::decode::H264Decoder` trait.

On Windows, `MediaFoundationH264Decoder` decodes with the Microsoft H.264 decoder transform shipped
with Windows (`CLSID_MSH264DecoderMFT`), so no codec has to be bundled:

- Input is an Annex B byte stream or AVC (length-prefixed) NAL units.
- The transform runs in low-latency mode, so each picture is returned for the sample that carries it.
- Output is NV12, converted to RGBA with the BT.601 limited-range matrix used by MS-RDPEVOR or the
  BT.709 full-range matrix, and padded to whole macroblocks like other `H264Decoder`s.
- `decode_yuv420` returns the planes instead, which the graphics pipeline converts itself and
  recombines for AVC444.
- Format changes mid-stream (new resolution) are followed.
- With `MediaFoundationOptions`, the embedder can have it decode on the GPU (`HardwareDecode::Auto`),
  on a given adapter, and keep the pictures there (`PictureOutput::SharedTexture`): each picture is
  copied into a texture of a small pool that other Direct3D 11 and 12 devices open by NT handle,
  with a shared fence telling when the copy is done (`SharedNv12Picture`). Whatever cannot be set up
  falls back to decoding on the CPU.

The transform lives on a worker thread initialized for the multithreaded apartment, so the decoder
is `Send` and can be used from any thread. Windows editions without the Media Feature Pack have no
decoder; creating one then fails.

`MediaFoundationH264Encoder` encodes Direct3D 11 BGRA textures to Annex B H.264 for a graphics
pipeline server, without reading the picture back on the hardware path:

- The GPU's encoder transform on the texture's adapter (found with `MFTEnum2` and the adapter's
  LUID), else Microsoft's software encoder (`CLSID_MSH264EncoderMFT`), as `EncoderSelection` says.
- The Direct3D 11 video processor converts BGRA to NV12 with BT.709 full range, which MS-RDPEGFX
  clients apply; the media types say so too.
- Low-latency mode, no B-frames, an endless GOP (key frames at the start and on request), SPS and
  PPS in band, and a quantiser chosen per frame where the encoder allows it (`QpControl`).
- Asynchronous (hardware) transforms are driven through their events; each call returns the access
  unit of the picture it was given. `EncoderCapabilities` reports what the transform accepted.

The encoder starts Media Foundation on the thread that creates it and must be used there.

Other platforms currently have no native decoder or encoder.
