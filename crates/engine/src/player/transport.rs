use super::*;
use crate::output::OutputError;

/// Longer than a device callback period or normal scheduling jitter. Decoder
/// buffering does not stop callbacks, including during seek and gapless changes.
const CALLBACK_TIMEOUT_MS: u64 = 1000;

pub enum OutputTransportIssue {
    ClosePaused(OutputError),
    Rebuild,
}

pub(super) struct NativeTransport {
    running: bool,
    pub(super) pause_deadline: Option<u64>,
    watch: Option<CallbackWatch>,
}

struct CallbackWatch {
    callbacks: u64,
    deadline: u64,
    restarted: bool,
}

impl NativeTransport {
    pub(super) fn new(running: bool) -> Self {
        Self {
            running,
            pause_deadline: None,
            watch: None,
        }
    }
}

impl Engine {
    pub fn reset_callback_watch(&mut self) {
        if let Some(transport) = self.session.as_mut().and_then(|s| s.transport.as_mut()) {
            transport.watch = None;
        }
    }

    /// Run on the control thread, after the owner has reduced route and playback
    /// changes. Nothing in native transport control runs in the data callback.
    pub fn poll_output_transport(
        &mut self,
        now_ms: u64,
        watch_callbacks: bool,
    ) -> Option<OutputTransportIssue> {
        let session = self.session.as_mut()?;
        let transport = session.transport.as_mut()?;
        let stream = session.stream.as_mut()?;
        let generation = self.output_generation;
        let shared = &session.shared;
        if self.paused {
            if !transport.running {
                return None;
            }
            let deadline = *transport
                .pause_deadline
                .get_or_insert(now_ms + CALLBACK_TIMEOUT_MS);
            if !shared.silent.load(Ordering::Acquire) {
                if now_ms >= deadline {
                    tracing::warn!(generation, "output callback stalled during pause fade");
                    return Some(OutputTransportIssue::ClosePaused(OutputError::Backend(
                        "output callback stalled during pause fade".into(),
                    )));
                }
                return None;
            }
            let last = shared.clock.read();
            let tail = last.playback_at_ns
                + last.content_frames * 1_000_000_000 / u64::from(shared.sample_rate);
            if shared.now_ns() < tail.max(shared.tail_at_ns.load(Ordering::Acquire)) {
                return None;
            }
            if let Err(error) = stream.set_running(false) {
                tracing::warn!(generation, %error, "output stream pause failed");
                return Some(OutputTransportIssue::ClosePaused(error));
            }
            transport.running = false;
            tracing::info!(generation, "output stream paused");
            return None;
        }

        if !transport.running {
            // The backend can call the renderer before set_running returns.
            shared
                .callback_timing_generation
                .fetch_add(1, Ordering::Release);
            if let Err(error) = stream.set_running(true) {
                tracing::warn!(generation, %error, "output stream start failed");
                return Some(OutputTransportIssue::Rebuild);
            }
            transport.running = true;
            tracing::info!(generation, "output stream started");
            // Arm on the next poll so native start time is outside the grace period.
            return None;
        }
        if !watch_callbacks {
            transport.watch = None;
            return None;
        }
        let callbacks = shared.callbacks.load(Ordering::Acquire);
        let watch = transport.watch.get_or_insert(CallbackWatch {
            callbacks,
            deadline: now_ms + CALLBACK_TIMEOUT_MS,
            restarted: false,
        });
        if watch.callbacks != callbacks {
            if watch.restarted {
                tracing::info!(generation, "output callbacks resumed after restart");
            }
            watch.callbacks = callbacks;
            watch.deadline = now_ms + CALLBACK_TIMEOUT_MS;
            watch.restarted = false;
        }
        if now_ms < watch.deadline {
            return None;
        }
        if watch.restarted {
            tracing::warn!(generation, "output callback did not return after restart");
            return Some(OutputTransportIssue::Rebuild);
        }
        tracing::warn!(generation, "output callback stalled; restarting stream");
        let started = Instant::now();
        if let Err(error) = stream.set_running(false) {
            // A stream already paused by the system may reject a second pause.
            tracing::warn!(generation, %error, "output pause before restart failed");
        }
        watch.callbacks = shared.callbacks.load(Ordering::Acquire);
        shared
            .callback_timing_generation
            .fetch_add(1, Ordering::Release);
        if let Err(error) = stream.set_running(true) {
            tracing::warn!(generation, %error, "output stream restart failed");
            return Some(OutputTransportIssue::Rebuild);
        }
        watch.restarted = true;
        watch.deadline = now_ms + started.elapsed().as_millis() as u64 + CALLBACK_TIMEOUT_MS;
        tracing::info!(generation, "output stream restart requested");
        None
    }
}
