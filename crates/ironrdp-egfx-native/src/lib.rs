#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

#[cfg(windows)]
mod media_foundation;

#[cfg(all(windows, feature = "test-support"))]
pub use media_foundation::test_support;
#[cfg(windows)]
pub use media_foundation::{
    AdapterLuid, EncodedFrame, EncoderCapabilities, EncoderConfig, EncoderSelection, FrameSettings, HardwareDecode,
    MediaFoundationH264Decoder, MediaFoundationH264Encoder, MediaFoundationOptions, PictureOutput, QpControl,
    RefinementProbe, SharedNv12Picture, YuvMatrix,
};
