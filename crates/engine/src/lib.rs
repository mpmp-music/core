//! Playback engine: decoding, processing and output.
//!
//! Knows nothing about libraries, playlists or platforms; platform capabilities come in
//! through [`output::OutputBackend`] and [`mpmp_media_io::SourceResolver`].

mod decode;
mod delay_guard;
mod dsp;
mod loudness;
mod loudness_tap;
pub mod null_output;
pub mod output;
pub mod output_task;
mod pipeline;
mod player;
mod render;
mod segment;
mod signal;
mod suspend_clock;
pub use suspend_clock::{
    MonotonicPlaybackClock, PlaybackDeadline, SuspendClock, SystemSuspendClock,
};
mod timeline;
mod waveform;

pub use decode::SourceFormat;
pub use loudness::{
    Channel, Loudness, Meter, MeterState, REPLAYGAIN_REFERENCE_LUFS, album_loudness,
};
pub use loudness_tap::{LoudnessTapInput, LoudnessTapRequest, LoudnessTapStop};
pub use null_output::{NullOutput, NullOutputHandle};
pub use player::{
    BufferStatus, Engine, EngineConfig, EngineEvent, FileAccess, FrameRange, FrozenOutput,
    OutputTransportIssue, PreparedPlayback, QueueEvent, RequestId, TrackRef, wait_until,
};
pub use segment::EntryId;
pub use signal::{BitPerfect, SignalPath, StageKind, StageReport};
pub use timeline::{Heard, Position};
pub use waveform::{
    AudioAnalysis, LoudnessAnalysis, LoudnessCheckpoint, LoudnessCheckpointCallback,
    LoudnessPacket, LoudnessWork, analyze_audio, analyze_loudness_observed,
    analyze_loudness_resumable, sufficient_loudness_coverage,
};
pub use waveform::{WAVEFORM_BUCKETS, Waveform, WaveformChannel, compute_waveform};

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Source(#[from] mpmp_media_io::Error),
    #[error("unsupported media: {0}")]
    Unsupported(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error(transparent)]
    Output(#[from] output::OutputError),
}

/// Preserve the source error category when a decoder failure crosses the worker channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Missing,
    Open,
    Unsupported,
    Decode,
    Output,
}

impl EngineError {
    pub fn kind(&self) -> FailureKind {
        use mpmp_media_io::Error;
        match self {
            Self::Source(Error::Open { source, .. } | Error::Io(source))
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                FailureKind::Missing
            }
            Self::Source(_) => FailureKind::Open,
            Self::Unsupported(_) => FailureKind::Unsupported,
            Self::Decode(_) => FailureKind::Decode,
            Self::Output(_) => FailureKind::Output,
        }
    }
}

/// Probe a staged file with playback's format registry and options, without opening
/// an output device or requiring a decoder for an already unsupported codec (e.g. Opus).
pub fn probe_audio(
    source: std::sync::Arc<dyn mpmp_media_io::ByteSource>,
    extension: Option<&str>,
) -> Result<(), EngineError> {
    let reader = decode::probe_reader_strict(source, extension)?;
    if reader
        .default_track(symphonia::core::formats::TrackType::Audio)
        .is_none()
    {
        return Err(EngineError::Unsupported("no audio track".into()));
    }
    Ok(())
}
