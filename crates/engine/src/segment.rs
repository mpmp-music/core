//! Lock-free structures shared between the decode thread and the renderer.

use std::sync::atomic::{AtomicU64, Ordering};

/// Identifies one entry of the play queue, so the same file queued twice stays distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(pub u64);

/// Monotonic id of a run of contiguous content (a track start, a seek, a re-render after a
/// partial flush). Limited to 21 bits so that three fit in one atomic word.
pub(crate) type Generation = u32;

pub(crate) const MAX_GENERATION: Generation = (1 << 21) - 1;

pub(crate) mod flags {
    /// First segment of a track (or of a track restarted by a seek).
    pub const TRACK_START: u8 = 1;
    /// The samples may not be exact 16-bit values (a source deeper than 16 bits, a lossy
    /// or float source, resampling, a mixing channel map): integer 16-bit output must
    /// dither them even at unity gain. Without it the segment is "clean" for 16
    /// bits and unity gain leaves it bit-exact.
    pub const NEEDS_DITHER: u8 = 2;
}

/// Describes samples already pushed to the sample ring. Written after its samples, so the
/// renderer never reads samples no descriptor covers.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Segment {
    pub generation: Generation,
    pub entry: EntryId,
    /// Frames in the sample ring, at the device rate.
    pub frames: u32,
    /// Track frame (source rate) of the first frame.
    pub source_start: u64,
    /// Source frames this segment spans; with `frames` it maps device frames to source
    /// frames exactly per segment rather than by one global ratio.
    pub source_frames: u32,
    pub source_rate: u32,
    pub flags: u8,
    /// Linear gain of the segment's track (ReplayGain), fixed when the decode thread
    /// writes the segment, so a change follows the audio exactly.
    pub gain: f32,
}

/// The renderer tells the decode thread exactly where each segment it accepted begins in
/// the content index. Pushed from the realtime thread through an SPSC ring.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SegmentReport {
    pub content_index: u64,
    pub segment: Segment,
}

/// The worker and renderer race on one word. From low to high it holds
/// the first uncommitted generation, the full-flush floor, and a version.
/// During a partial flush the top bit is set and the version is temporarily
/// the first generation being cancelled. The renderer never waits for it.
pub(crate) struct FlushWord {
    state: AtomicU64,
    // Generations are never reused in one stream. One bit per generation
    // costs 256 KiB and bounds the callback lookup even after many edits.
    cancelled: Box<[AtomicU64]>,
}

const MASK: u64 = MAX_GENERATION as u64;
const FLUSHING: u64 = 1 << 63;

#[derive(Clone, Copy)]
pub(crate) struct FlushState<'a> {
    pub lo: Generation,
    word: u64,
    cancelled: &'a [AtomicU64],
}

impl FlushState<'_> {
    fn committed_before(self) -> Generation {
        (self.word & MASK) as Generation
    }

    pub fn allows(self, g: Generation) -> bool {
        g >= self.lo
            && (self.word & FLUSHING == 0 || u64::from(g) < ((self.word >> 42) & MASK))
            && self.cancelled[g as usize / 64].load(Ordering::Relaxed) & (1 << (g % 64)) == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AlreadyStarted;

impl FlushWord {
    pub fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            cancelled: (0..=MAX_GENERATION / 64)
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }

    pub fn load(&self) -> FlushState<'_> {
        let word = self.state.load(Ordering::Acquire);
        FlushState {
            lo: ((word >> 21) & MASK) as Generation,
            word,
            cancelled: &self.cancelled,
        }
    }

    pub fn flush_all(&self, first: Generation) {
        let first = u64::from(first);
        self.state
            .store((first << 42) | (first << 21) | first, Ordering::Release);
    }

    /// The sole producer has not yet published any replacement segments.
    /// Close the suffix atomically, mark exactly the cancelled generations,
    /// then reopen it with a new version so an old commit CAS cannot succeed.
    // The new name, `try_update`, is not in the oldest Rust we support.
    #[allow(deprecated)]
    pub fn flush_from(
        &self,
        drop_from: Generation,
        replacement: Generation,
    ) -> Result<(), AlreadyStarted> {
        let replace_version = |word, version| (word & ((1 << 42) - 1)) | (u64::from(version) << 42);
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                ((word & MASK) <= u64::from(drop_from))
                    .then(|| replace_version(word, drop_from) | FLUSHING)
            })
            .map_err(|_| AlreadyStarted)?;
        for g in drop_from..replacement {
            self.cancelled[g as usize / 64].fetch_or(1 << (g % 64), Ordering::Relaxed);
        }
        // Preserve any older generation committed during the update.
        let _ = self
            .state
            .fetch_update(Ordering::Release, Ordering::Relaxed, |word| {
                Some(replace_version(word, replacement))
            });
        Ok(())
    }

    pub fn commit(&self, g: Generation) -> bool {
        loop {
            let state = self.load();
            if !state.allows(g) {
                return false;
            }
            if g < state.committed_before() {
                return true;
            }
            let next = (state.word & !MASK) | u64::from((g + 1).min(MAX_GENERATION));
            if self
                .state
                .compare_exchange_weak(state.word, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }
}

/// What the renderer last published about the audible clock, via a seqlock so the
/// realtime side never waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ClockSample {
    /// Content index at the start of the last rendered buffer.
    pub content_start: u64,
    /// Content frames in that buffer (excludes silence).
    pub content_frames: u64,
    /// When that buffer's first frame is heard, in ns since the engine's clock epoch.
    pub playback_at_ns: u64,
}

pub(crate) struct ClockSeqlock {
    seq: AtomicU64,
    content_start: AtomicU64,
    content_frames: AtomicU64,
    playback_at_ns: AtomicU64,
}

impl ClockSeqlock {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            content_start: AtomicU64::new(0),
            content_frames: AtomicU64::new(0),
            playback_at_ns: AtomicU64::new(0),
        }
    }

    /// Single writer: the renderer.
    pub fn publish(&self, sample: ClockSample) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.content_start
            .store(sample.content_start, Ordering::Relaxed);
        self.content_frames
            .store(sample.content_frames, Ordering::Relaxed);
        self.playback_at_ns
            .store(sample.playback_at_ns, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    pub fn read(&self) -> ClockSample {
        loop {
            let before = self.seq.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let sample = ClockSample {
                content_start: self.content_start.load(Ordering::Relaxed),
                content_frames: self.content_frames.load(Ordering::Relaxed),
                playback_at_ns: self.playback_at_ns.load(Ordering::Relaxed),
            };
            std::sync::atomic::fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == before {
                return sample;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_flush_drops_older_generations() {
        let word = FlushWord::new();
        assert!(word.commit(0));
        word.flush_all(3);
        assert!(!word.commit(1));
        assert!(!word.commit(2));
        assert!(word.commit(3));
        assert!(word.commit(4));
    }

    #[test]
    fn partial_flush_keeps_current_and_replacement() {
        // Current track is generation 5, prefetched next is 6, replacement is 7.
        let word = FlushWord::new();
        word.flush_all(5);
        assert!(word.commit(5));
        word.flush_from(6, 7).unwrap();
        assert!(word.load().allows(5));
        assert!(!word.commit(6));
        assert!(word.commit(7));
    }

    #[test]
    fn increasing_generations_do_not_revive_cancelled_audio() {
        let word = FlushWord::new();
        word.flush_all(2);
        word.flush_from(3, 4).unwrap();
        word.flush_from(5, 6).unwrap();
        assert!(word.commit(2));
        assert!(!word.commit(3));
        assert!(!word.commit(5));
        assert!(word.commit(7));
    }

    #[test]
    fn handover_preserves_valid_tail_between_cancellations() {
        let word = FlushWord::new();
        word.flush_all(2);
        assert!(word.commit(2));
        word.flush_from(3, 4).unwrap();
        word.flush_from(6, 7).unwrap();
        assert!(!word.commit(3));
        assert!(word.commit(5), "the regenerated tail of A was lost");
        assert!(!word.commit(6));
        assert!(word.commit(7));
    }

    #[test]
    fn two_partial_flushes_in_a_row_drop_both_old_nexts() {
        let word = FlushWord::new();
        word.flush_all(5);
        assert!(word.commit(5));
        word.flush_from(6, 7).unwrap();
        word.flush_from(6, 8).unwrap();
        let state = word.load();
        assert!(state.allows(5));
        assert!(!state.allows(6));
        assert!(!state.allows(7));
        assert!(state.allows(8));
    }

    #[test]
    fn partial_flush_after_seek_does_not_revive_pre_seek_data() {
        // Generation 2 was playing, a seek started generation 3, and the renderer has not
        // reached 3 yet when the next track (4) is replaced by 5.
        let word = FlushWord::new();
        assert!(word.commit(2));
        word.flush_all(3);
        word.flush_from(4, 5).unwrap();
        let state = word.load();
        assert!(!state.allows(2));
        assert!(state.allows(3));
        assert!(!state.allows(4));
        assert!(state.allows(5));
    }

    #[test]
    fn partial_flush_fails_once_next_has_started() {
        let word = FlushWord::new();
        word.flush_all(5);
        assert!(word.commit(5));
        assert!(word.commit(6));
        assert_eq!(word.flush_from(6, 7), Err(AlreadyStarted));
    }

    #[test]
    fn seek_after_partial_flush_discards_the_re_rendered_next() {
        let word = FlushWord::new();
        word.flush_all(5);
        assert!(word.commit(5));
        word.flush_from(6, 7).unwrap();
        word.flush_all(8);
        assert!(!word.commit(5));
        assert!(!word.commit(7));
        assert!(word.commit(8));
    }

    #[test]
    fn invariant_holds_after_commits() {
        let word = FlushWord::new();
        word.flush_all(3);
        word.flush_from(5, 9).unwrap();
        for g in [3, 4, 9, 10] {
            assert!(word.commit(g));
            let s = word.load();
            assert_eq!(s.lo, 3);
            assert_eq!(s.committed_before(), g + 1);
            assert!((5..9).all(|cancelled| !s.allows(cancelled)));
        }
    }

    #[test]
    fn seqlock_round_trip() {
        let lock = ClockSeqlock::new();
        let sample = ClockSample {
            content_start: 10,
            content_frames: 512,
            playback_at_ns: 99,
        };
        lock.publish(sample);
        assert_eq!(lock.read(), sample);
    }
}
