//! What one graphics frame cost, for the `Frame done` debug line.
//!
//! The record is filled while a frame's commands are applied and reported when its `EndFrame`
//! is processed. Timing uses [`std::time::Instant`], except on `wasm32-unknown-unknown`, where
//! `Instant::now` panics: there every duration reads zero and the counts are still kept.

use core::fmt;
use core::time::Duration;

/// A surface command kind a frame used: a codec, or a command that paints without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandKind {
    Uncompressed,
    RemoteFx,
    ClearCodec,
    Planar,
    Avc420,
    Alpha,
    Avc444,
    Avc444v2,
    Progressive,
    SolidFill,
    SurfaceToSurface,
    SurfaceToCache,
    CacheToSurface,
}

impl CommandKind {
    const ALL: [Self; 13] = [
        Self::Uncompressed,
        Self::RemoteFx,
        Self::ClearCodec,
        Self::Planar,
        Self::Avc420,
        Self::Alpha,
        Self::Avc444,
        Self::Avc444v2,
        Self::Progressive,
        Self::SolidFill,
        Self::SurfaceToSurface,
        Self::SurfaceToCache,
        Self::CacheToSurface,
    ];

    fn bit(self) -> u16 {
        let index = match self {
            Self::Uncompressed => 0,
            Self::RemoteFx => 1,
            Self::ClearCodec => 2,
            Self::Planar => 3,
            Self::Avc420 => 4,
            Self::Alpha => 5,
            Self::Avc444 => 6,
            Self::Avc444v2 => 7,
            Self::Progressive => 8,
            Self::SolidFill => 9,
            Self::SurfaceToSurface => 10,
            Self::SurfaceToCache => 11,
            Self::CacheToSurface => 12,
        };
        1 << index
    }

    fn name(self) -> &'static str {
        match self {
            Self::Uncompressed => "uncompressed",
            Self::RemoteFx => "remotefx",
            Self::ClearCodec => "clearcodec",
            Self::Planar => "planar",
            Self::Avc420 => "avc420",
            Self::Alpha => "alpha",
            Self::Avc444 => "avc444",
            Self::Avc444v2 => "avc444v2",
            Self::Progressive => "progressive",
            Self::SolidFill => "solidfill",
            Self::SurfaceToSurface => "surf2surf",
            Self::SurfaceToCache => "surf2cache",
            Self::CacheToSurface => "cache2surf",
        }
    }
}

impl From<crate::pdu::Codec1Type> for CommandKind {
    fn from(codec: crate::pdu::Codec1Type) -> Self {
        use crate::pdu::Codec1Type;
        match codec {
            Codec1Type::Uncompressed => Self::Uncompressed,
            Codec1Type::RemoteFx => Self::RemoteFx,
            Codec1Type::ClearCodec => Self::ClearCodec,
            Codec1Type::Planar => Self::Planar,
            Codec1Type::Avc420 => Self::Avc420,
            Codec1Type::Alpha => Self::Alpha,
            Codec1Type::Avc444 => Self::Avc444,
            Codec1Type::Avc444v2 => Self::Avc444v2,
        }
    }
}

/// The set of command kinds a frame used. Displays as sorted short names joined by `+`,
/// or `none`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandSet(u16);

impl CommandSet {
    pub(crate) fn insert(&mut self, kind: CommandKind) {
        self.0 |= kind.bit();
    }

    pub(crate) fn contains(self, kind: CommandKind) -> bool {
        self.0 & kind.bit() != 0
    }
}

impl fmt::Display for CommandSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for kind in CommandKind::ALL.into_iter().filter(|kind| self.contains(*kind)) {
            if !first {
                f.write_str("+")?;
            }
            f.write_str(kind.name())?;
            first = false;
        }
        if first {
            f.write_str("none")?;
        }
        Ok(())
    }
}

/// A point in time to measure from; reads zero elapsed time where there is no clock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stopwatch {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    start: std::time::Instant,
}

impl Stopwatch {
    pub(crate) fn start() -> Self {
        Self {
            #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
            start: std::time::Instant::now(),
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        {
            self.start.elapsed()
        }
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        {
            let _ = self;
            Duration::ZERO
        }
    }
}

/// What one graphics frame cost so far.
#[derive(Debug, Default, Clone)]
pub(crate) struct FrameStats {
    /// Set when the frame's `StartFrame` was processed; `None` for commands outside a frame.
    pub(crate) started: Option<Stopwatch>,
    /// The command kinds the frame used.
    pub(crate) commands: CommandSet,
    /// H.264 payload bytes passed to the decoder.
    pub(crate) h264_bytes: u64,
    /// Time inside H.264 decoder calls, waiting included.
    pub(crate) decode: Duration,
    /// Time converting decoded pictures to RGBA.
    pub(crate) convert: Duration,
    /// Bitmap updates painted.
    pub(crate) regions: u32,
}

impl FrameStats {
    /// A record for a frame whose `StartFrame` is being processed now.
    pub(crate) fn started_now() -> Self {
        Self {
            started: Some(Stopwatch::start()),
            ..Self::default()
        }
    }

    pub(crate) fn add_h264_bytes(&mut self, bytes: usize) {
        self.h264_bytes = self.h264_bytes.saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    pub(crate) fn add_decode(&mut self, spent: Duration) {
        self.decode = self.decode.saturating_add(spent);
    }

    pub(crate) fn add_convert(&mut self, spent: Duration) {
        self.convert = self.convert.saturating_add(spent);
    }

    pub(crate) fn add_region(&mut self) {
        self.regions = self.regions.saturating_add(1);
    }

    /// Time since `StartFrame`, zero without one.
    pub(crate) fn total(&self) -> Duration {
        self.started.as_ref().map_or(Duration::ZERO, Stopwatch::elapsed)
    }
}

/// Whole microseconds, saturating.
pub(crate) fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_set_lists_sorted_short_names() {
        let mut set = CommandSet::default();
        assert_eq!(set.to_string(), "none");
        set.insert(CommandKind::SolidFill);
        set.insert(CommandKind::Avc420);
        set.insert(CommandKind::Avc420);
        assert_eq!(set.to_string(), "avc420+solidfill");
        assert!(set.contains(CommandKind::Avc420));
        assert!(!set.contains(CommandKind::Planar));
    }
}
