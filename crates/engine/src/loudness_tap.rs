//! A bounded handoff from the playback decoder to an off-thread meter.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, Thread};

use rtrb::{Consumer, Producer, RingBuffer};

use crate::{Channel, EngineError, Loudness, LoudnessPacket, Meter};

const BLOCKS: usize = 32;
const BLOCK_SAMPLES: usize = 16_384;
const OPEN: u8 = 0;
const INTERRUPTED: u8 = 1;
const COMPLETE: u8 = 2;
const OVERFLOW: u8 = 3;

struct Request {
    used: AtomicBool,
    start: Box<dyn Fn(LoudnessTapInput) -> bool + Send + Sync>,
}

/// One offer per playback instance, even when its TrackRef is cloned for recovery.
#[derive(Clone)]
pub struct LoudnessTapRequest(Arc<Request>);

impl LoudnessTapRequest {
    /// The callback runs on the decoder. It must hand off the input without blocking.
    /// Return true if a consumer accepted the input.
    pub fn new(start: impl Fn(LoudnessTapInput) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(Request {
            used: AtomicBool::new(false),
            start: Box::new(start),
        }))
    }

    pub(crate) fn start(
        &self,
        sample_rate: u32,
        channels: &[Channel],
        total_frames: Option<u64>,
    ) -> Option<Tap> {
        if self.0.used.swap(true, Ordering::Relaxed) {
            return None;
        }
        let (tap, input) = Tap::new(sample_rate, channels, total_frames, BLOCKS);
        (self.0.start)(input).then_some(tap)
    }

    pub(crate) fn discard(&self) {
        self.0.used.store(true, Ordering::Relaxed);
    }
}

impl fmt::Debug for LoudnessTapRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoudnessTapRequest").finish_non_exhaustive()
    }
}

impl PartialEq for LoudnessTapRequest {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Default)]
struct State {
    end: AtomicU8,
    checkpoint: AtomicU64,
    waiting: AtomicBool,
    meter_thread: OnceLock<Thread>,
}

impl State {
    fn finish(&self, end: u8) {
        let _ = self
            .end
            .compare_exchange(OPEN, end, Ordering::AcqRel, Ordering::Acquire);
        self.wake();
    }

    fn wake(&self) {
        if self.waiting.swap(false, Ordering::AcqRel)
            && let Some(thread) = self.meter_thread.get()
        {
            thread.unpark();
        }
    }
}

/// Interrupts one playback tap and wakes its meter even if decoding is paused.
pub struct LoudnessTapStop(Arc<State>);

impl LoudnessTapStop {
    pub fn stop(&self) {
        self.0.finish(INTERRUPTED);
    }
}

pub(crate) struct Tap {
    pcm: Producer<Vec<f32>>,
    free: Consumer<Vec<f32>>,
    state: Arc<State>,
    frames: u64,
    channels: usize,
}

/// Consumed once on a background thread. Dropping it disconnects the playback tap.
pub struct LoudnessTapInput {
    pcm: Consumer<Vec<f32>>,
    free: Producer<Vec<f32>>,
    state: Arc<State>,
    sample_rate: u32,
    channels: Box<[Channel]>,
    total_frames: Option<u64>,
}

impl Tap {
    fn new(
        sample_rate: u32,
        channels: &[Channel],
        total_frames: Option<u64>,
        blocks: usize,
    ) -> (Self, LoudnessTapInput) {
        let (pcm, ready) = RingBuffer::new(blocks);
        let (mut recycle, free) = RingBuffer::new(blocks);
        for _ in 0..blocks {
            recycle.push(Vec::new()).expect("one token per block");
        }
        let state = Arc::new(State::default());
        (
            Self {
                pcm,
                free,
                state: Arc::clone(&state),
                frames: 0,
                channels: channels.len(),
            },
            LoudnessTapInput {
                pcm: ready,
                free: recycle,
                state,
                sample_rate,
                channels: channels.into(),
                total_frames,
            },
        )
    }

    /// Uses only try operations, with at most one allocation for each reusable block.
    /// False retires this tap immediately.
    pub(crate) fn push(&mut self, pcm: &[f32]) -> bool {
        let block_size = BLOCK_SAMPLES - BLOCK_SAMPLES % self.channels;
        for samples in pcm.chunks(block_size) {
            if self.state.end.load(Ordering::Acquire) != OPEN || self.pcm.is_abandoned() {
                return false;
            }
            let Ok(mut block) = self.free.pop() else {
                self.state.finish(OVERFLOW);
                return false;
            };
            if block.capacity() == 0 {
                block.reserve_exact(BLOCK_SAMPLES);
            }
            block.extend_from_slice(samples);
            if self.pcm.push(block).is_err() {
                self.state.finish(OVERFLOW);
                return false;
            }
            self.frames += (samples.len() / self.channels) as u64;
        }
        self.state.wake();
        true
    }

    pub(crate) fn checkpoint(&self) {
        self.state.checkpoint.store(self.frames, Ordering::Release);
        self.state.wake();
    }

    pub(crate) fn complete(self) {
        self.state.finish(COMPLETE);
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.state.finish(INTERRUPTED);
    }
}

impl LoudnessTapInput {
    pub fn stop_handle(&self) -> LoudnessTapStop {
        LoudnessTapStop(Arc::clone(&self.state))
    }

    /// Meter the accepted PCM in order. A disconnect drains the contiguous prefix.
    /// Overflow discards unread blocks so only already measured progress is saved.
    pub fn measure(
        mut self,
        mut save: impl FnMut(LoudnessPacket<'_>),
    ) -> Result<Option<Loudness>, EngineError> {
        let mut meter = Meter::new(self.sample_rate, &self.channels)?;
        let _ = self.state.meter_thread.set(thread::current());
        let mut last_saved = 0;
        let result = loop {
            let frames = meter.state().measured_frames();
            let target = self.state.checkpoint.load(Ordering::Acquire);
            if frames - last_saved >= u64::from(self.sample_rate) * 60
                || (target > last_saved && frames >= target)
            {
                save(LoudnessPacket {
                    state: meter.state(),
                    total_frames: self.total_frames,
                });
                last_saved = frames;
            }
            // Read the terminal state before popping so observing EOF also observes
            // the PCM published before it.
            let end = self.state.end.load(Ordering::Acquire);
            if end == OVERFLOW {
                break Ok(false);
            }
            let mut block = match self.pcm.pop() {
                Ok(block) => block,
                Err(_) if end != OPEN => break Ok(end == COMPLETE),
                Err(_) => {
                    // Declare the wait, then recheck for work. The producer's swap
                    // either publishes before this recheck or gives us an unpark token.
                    self.state.waiting.swap(true, Ordering::AcqRel);
                    if self.pcm.is_empty()
                        && self.state.end.load(Ordering::Acquire) == OPEN
                        && self.state.checkpoint.load(Ordering::Acquire) == target
                    {
                        thread::park();
                    }
                    self.state.waiting.store(false, Ordering::Relaxed);
                    continue;
                }
            };
            if self.state.end.load(Ordering::Acquire) == OVERFLOW {
                break Ok(false);
            }
            if let Err(error) = meter.push(&block) {
                break Err(error);
            }
            block.clear();
            self.free.push(block).expect("one slot per buffer");
        };
        if matches!(result, Ok(true)) && meter.state().measured_frames() > 0 {
            return meter.finish().map(Some);
        }
        if meter.state().measured_frames() > last_saved {
            save(LoudnessPacket {
                state: meter.state(),
                total_frames: self.total_frames,
            });
        }
        result.map(|_| None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;
    use std::time::Duration;

    #[test]
    fn full_channel_retires_without_waiting_and_keeps_only_measured_frames() {
        let (mut tap, input) = Tap::new(44_100, &[Channel::Left], None, 1);
        let pcm = vec![0.125; 1_024];
        let (saved, progress) = bounded(1);
        let (release, proceed) = bounded(1);
        assert!(tap.push(&pcm));
        tap.checkpoint();
        let worker = std::thread::spawn(move || {
            input.measure(|packet| {
                saved.send(packet.state.to_bytes()).unwrap();
                proceed.recv().unwrap();
            })
        });
        let first = progress.recv_timeout(Duration::from_secs(5)).unwrap();
        let (finished, result) = bounded(1);
        let producer = std::thread::spawn(move || {
            let accepted = tap.push(&pcm);
            let overflowed = !tap.push(&pcm);
            drop(tap);
            finished.send((accepted, overflowed)).unwrap();
        });
        let outcome = result.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        assert_eq!(outcome.unwrap(), (true, true));
        assert!(worker.join().unwrap().unwrap().is_none());
        producer.join().unwrap();
        assert!(progress.try_recv().is_err());
        let mut reference = Meter::new(44_100, &[Channel::Left]).unwrap();
        reference.push(&vec![0.125; 1_024]).unwrap();
        assert_eq!(first, reference.state().to_bytes());
    }

    #[test]
    fn stopping_a_tap_saves_its_prefix_and_retires_the_offer() {
        let (send, received) = bounded(1);
        let request = LoudnessTapRequest::new(move |input| send.try_send(input).is_ok());
        let channels = &[Channel::Left];
        let mut tap = request.start(44_100, channels, Some(44_100)).unwrap();
        let pcm = vec![0.125; 1_024];
        assert!(tap.push(&pcm));
        let input = received.recv().unwrap();
        let stop = input.stop_handle();
        let worker = thread::spawn(move || {
            let mut checkpoint = None;
            let result = input
                .measure(|packet| checkpoint = Some(packet.state.to_bytes()))
                .unwrap();
            assert!(result.is_none());
            checkpoint.unwrap()
        });
        stop.stop();
        assert!(!tap.push(&pcm));
        tap.complete();
        let mut reference = Meter::new(44_100, channels).unwrap();
        reference.push(&pcm).unwrap();
        assert_eq!(worker.join().unwrap(), reference.state().to_bytes());
        assert!(
            request
                .clone()
                .start(44_100, channels, Some(44_100))
                .is_none()
        );
    }

    #[test]
    fn long_tap_checkpoints_at_sixty_seconds_and_completes_after_pause() {
        let (mut tap, input) = Tap::new(1_000, &[Channel::Left], Some(61_000), 8);
        let (saved, progress) = bounded(2);
        let worker = std::thread::spawn(move || {
            input.measure(|packet| {
                saved.send(packet.state.measured_frames()).unwrap();
            })
        });
        assert!(tap.push(&vec![0.125; 60_000]));
        assert_eq!(
            progress.recv_timeout(Duration::from_secs(5)).unwrap(),
            60_000
        );
        assert!(tap.push(&vec![0.125; 500]));
        tap.checkpoint();
        assert_eq!(
            progress.recv_timeout(Duration::from_secs(5)).unwrap(),
            60_500
        );
        assert!(tap.push(&vec![0.125; 500]));
        tap.complete();
        let loudness = worker.join().unwrap().unwrap().unwrap();
        let mut reference = Meter::new(1_000, &[Channel::Left]).unwrap();
        reference.push(&vec![0.125; 61_000]).unwrap();
        assert_eq!(
            loudness.statistics(),
            reference.finish().unwrap().statistics()
        );
    }
}
