use super::diagnostics::{CallbackCounts, CallbackDiagnostics};
use super::*;
use crate::loudness_tap::Tap;

#[derive(Default)]
pub(super) struct SessionNotifications {
    pub(super) paths: HashMap<EntryId, SignalPath>,
    pub(super) end_reported: u64,
    /// Terminal playback instance for the published end-of-stream epoch.
    pub(super) end_entry: Option<EntryId>,
}

pub(super) struct Session {
    pub(super) notifications: Arc<Mutex<SessionNotifications>>,
    pub(super) shared: Arc<Shared>,
    pub(super) stop: Arc<AtomicU32>,
    pub(super) commands: Sender<Command>,
    pub(super) timeline: Arc<Mutex<Timeline>>,
    pub(super) thread: Option<JoinHandle<()>>,
    pub(super) stream: Option<Box<dyn OutputStream>>,
    pub(super) transport: Option<transport::NativeTransport>,
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.stream.take());
        self.stop.store(STOPPED, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) enum Command {
    Play {
        request: RequestId,
        track: TrackRef,
        decoder: Box<Decoder>,
        frame: u64,
    },
    SetNext(RequestId, Option<EntryId>, Option<TrackRef>),
    #[cfg(feature = "test-support")]
    Settle(Sender<()>),
    #[cfg(feature = "test-support")]
    FailSpawn,
    TruncateAfter {
        request: RequestId,
        track: TrackRef,
        reply: Sender<Result<bool, String>>,
    },
    Seek {
        request: RequestId,
        entry: EntryId,
        frame: u64,
        token: u64,
    },
    SetGain {
        entry: EntryId,
        gain: f32,
    },
    CheckpointLoudness,
    StopLoudness,
}

pub(super) struct Opened {
    token: u64,
    track: TrackRef,
    result: Result<Decoder, EngineError>,
}

pub(super) enum Next {
    None,
    Opening {
        token: u64,
        entry: EntryId,
    },
    Ready {
        track: TrackRef,
        decoder: Box<Decoder>,
    },
}

/// The track being decoded.
pub(super) struct Active {
    track: TrackRef,
    decoder: Box<Decoder>,
    generation: Generation,
    /// Absolute decoder frames: drop everything before `skip_until` and from `end` on.
    skip_until: u64,
    end: Option<u64>,
    /// Absolute frame of the next decoded frame, when the container gives no timestamps.
    next_frame: i64,
    track_start: bool,
    began: bool,
    tap: Option<Tap>,
}

pub(super) struct Successor {
    track: TrackRef,
    generation: Generation,
    /// Only a cleanly completed track can go back in line on a backward seek.
    replayable: bool,
}

pub(super) struct Worker {
    pub(super) commands: Receiver<Command>,
    pub(super) opened_tx: Sender<Opened>,
    pub(super) opened_rx: Receiver<Opened>,
    pub(super) prefetch_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    pub(super) resolver: Arc<dyn SourceResolver>,
    pub(super) file_access: Option<Arc<FileAccess>>,
    pub(super) stop: Arc<AtomicU32>,
    pub(super) shared: Arc<Shared>,
    pub(super) samples: Producer<f32>,
    pub(super) segments: Producer<Segment>,
    pub(super) timeline: Arc<Mutex<Timeline>>,
    pub(super) events: EventSink,
    pub(super) pipeline: Pipeline,
    pub(super) output: StreamFormat,
    pub(super) share_mode: ShareMode,
    pub(super) current: Option<Active>,
    pub(super) next: Next,
    /// Reopenable even when decoding has already moved to the next track.
    pub(super) seek_target: Option<TrackRef>,
    /// A single rewind checkpoint lives until the renderer commits or cancels it.
    /// Decoding and draining may both finish while it is still live.
    pub(super) successor: Option<Successor>,
    pub(super) generation: Generation,
    pub(super) notifications: Arc<Mutex<SessionNotifications>>,
    /// Current linear gain of each entry that may still have output to write; stamped on
    /// each segment as it is written, so `set_gain` reaches everything not yet in the
    /// ring. Pruned when a track is heard, keeping every entry the pipeline still holds
    /// output of.
    pub(super) gains: HashMap<EntryId, f32>,
    /// The queue ran out: once the pipeline's output is written, signal end of stream.
    pub(super) finishing: bool,
    /// Bumped whenever new content is coming, so a stale end-of-stream is ignored.
    pub(super) epoch: u64,
    pub(super) decoded: Vec<f32>,
    pub(super) poll: Duration,
    pub(super) diag: Diagnostics,
    #[cfg(feature = "test-support")]
    pub(super) barrier: Option<Sender<()>>,
    #[cfg(feature = "test-support")]
    pub(super) fail_spawn: bool,
}

/// Decode-thread diagnostics for flushes and playback dropouts.
pub(super) struct Diagnostics {
    flushed_at: Option<Instant>,
    first_write_logged: bool,
    callbacks: CallbackDiagnostics,
}

impl Diagnostics {
    pub(super) fn new() -> Self {
        Self {
            flushed_at: None,
            first_write_logged: true,
            callbacks: CallbackDiagnostics::default(),
        }
    }
}

impl Worker {
    pub(super) fn run(mut self) {
        while self.stop.load(Ordering::Acquire) == RUNNING {
            let mut progressed = false;
            while let Ok(command) = self.commands.try_recv() {
                self.handle(command);
                progressed = true;
            }
            while let Ok(opened) = self.opened_rx.try_recv() {
                self.handle_opened(opened);
                progressed = true;
            }
            let index = self.observe_at(None);
            self.log_callback_timing(index, false);
            self.drain_if_idle();
            progressed |= self.write_output();
            if !self.pipeline.has_output() {
                progressed |= self.produce();
            }
            if !progressed {
                #[cfg(feature = "test-support")]
                if !matches!(self.next, Next::Opening { .. })
                    && let Some(reply) = self.barrier.take()
                {
                    if !self.shared.paused.load(Ordering::Acquire)
                        && self.shared.test_now_ns.load(Ordering::Acquire) == u64::MAX
                    {
                        // Drive the same monotonic cursor used by position() and
                        // pause() before pruning the previous callback's reports.
                        let end =
                            lock(&self.timeline).audible_index(self.shared.clock.read(), u64::MAX);
                        self.observe_at(Some(end));
                    }
                    let _ = reply.send(());
                }
                let waiting = Instant::now();
                select! {
                    recv(self.commands) -> command => {
                        if let Ok(command) = command {
                            self.handle(command);
                        }
                    }
                    recv(self.opened_rx) -> opened => {
                        if let Ok(opened) = opened {
                            self.handle_opened(opened);
                        }
                    }
                    default(self.poll) => {}
                }
                let waited = waiting.elapsed();
                if waited > self.poll * 2 {
                    tracing::debug!(?waited, "decode thread overslept");
                }
            }
        }
        self.log_callback_timing(self.shared.frames_played.load(Ordering::Acquire), true);
    }

    fn buffered(&self) -> u64 {
        self.shared
            .frames_written
            .load(Ordering::Acquire)
            .saturating_sub(self.shared.frames_consumed.load(Ordering::Acquire))
    }

    fn log_callback_timing(&mut self, index: u64, closed: bool) {
        let counts = CallbackCounts {
            underruns: self.shared.underruns.load(Ordering::Relaxed),
            late_callbacks: self.shared.late_callbacks.load(Ordering::Relaxed),
        };
        let Some(report) = self.diag.callbacks.poll(Instant::now(), counts, closed) else {
            return;
        };
        let position = lock(&self.timeline).position_at(index);
        tracing::info!(
            status = ?report.status,
            underruns = report.delta.underruns,
            late_callbacks = report.delta.late_callbacks,
            episode_underruns = report.total.underruns,
            episode_late_callbacks = report.total.late_callbacks,
            stream_max_callback_gap_us = self.shared.max_callback_gap_us.load(Ordering::Relaxed),
            buffered_frames = self.buffered(),
            pending_output = self.pipeline.has_output(),
            paused = self.shared.paused.load(Ordering::Relaxed),
            entry = position.map(|p| p.entry.0),
            position_ms = position.map(|p| p.as_duration().as_millis() as u64),
            "playback callback timing"
        );
    }

    fn next_generation(&mut self) -> Generation {
        // 21-bit generations: about two million tracks and seeks per output
        // stream; stop() + play() starts a new stream. Saturate rather than corrupt the
        // flush word; past this point flushes stop separating old from new content.
        if self.generation + 1 >= MAX_GENERATION {
            tracing::error!("generation space exhausted; restart the output stream");
            return self.generation;
        }
        self.generation += 1;
        self.generation
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Play {
                request,
                track,
                decoder,
                frame,
            } => {
                self.accept(request);
                self.flush_all();
                self.next = Next::None;
                self.seek_target = Some(track.clone());
                self.gains.clear();
                self.gains.insert(track.entry, sanitize_gain(track.gain));
                self.start_track(track, decoder, frame, true);
            }
            #[cfg(feature = "test-support")]
            Command::Settle(reply) => self.barrier = Some(reply),
            #[cfg(feature = "test-support")]
            Command::FailSpawn => self.fail_spawn = true,
            Command::SetNext(request, after, track) => {
                self.accept(request);
                // Stop-limit settlement can deliver a rendered start on the
                // control thread before observe() sees it. A plan for that
                // play acknowledges the very same boundary.
                if self
                    .successor
                    .as_ref()
                    .is_some_and(|s| Some(s.track.entry) == after)
                {
                    self.commit_successor();
                }
                if let (Some(after), Some(current)) = (after, &self.seek_target)
                    && after != current.entry
                {
                    self.events.refused(request, current.entry);
                } else {
                    self.set_next(track);
                }
            }
            Command::TruncateAfter {
                request,
                track,
                reply,
            } => {
                self.accept(request);
                let result = self.truncate_after(track);
                let _ = reply.send(result);
            }
            Command::Seek {
                request,
                entry,
                frame,
                token,
            } => {
                self.accept(request);
                let before = self.generation;
                self.seek(entry, frame);
                if self.generation != before {
                    lock(&self.timeline).apply_seek(token, self.generation);
                }
            }
            Command::SetGain { entry, gain } => self.set_gain(entry, gain),
            Command::CheckpointLoudness => {
                if let Some(tap) = self.current.as_ref().and_then(|active| active.tap.as_ref()) {
                    tap.checkpoint();
                }
            }
            Command::StopLoudness => {
                if let Some(active) = &mut self.current {
                    active.tap = None;
                }
            }
        }
    }

    /// Applies to output not yet written to the ring, and to any later restart of the
    /// track (a seek reopens it from its `TrackRef`).
    fn set_gain(&mut self, entry: EntryId, gain: f32) {
        let Some(current) = self.gains.get_mut(&entry) else {
            tracing::debug!("set_gain: {entry:?} is not open");
            return;
        };
        *current = gain;
        let tracks = [
            self.current.as_mut().map(|a| &mut a.track),
            match &mut self.next {
                Next::Ready { track, .. } => Some(track),
                _ => None,
            },
            self.seek_target.as_mut(),
            self.successor.as_mut().map(|s| &mut s.track),
        ];
        for track in tracks.into_iter().flatten() {
            if track.entry == entry {
                track.gain = gain;
            }
        }
    }

    /// Even a clear or a refusal supersedes an earlier drain.
    fn accept(&mut self, request: RequestId) {
        self.epoch = request.0;
        self.finishing = false;
        self.shared.end_of_stream.store(0, Ordering::Release);
    }

    /// Drops everything queued for playback; content written from now on plays.
    fn flush_all(&mut self) {
        tracing::debug!(buffered = self.buffered(), "flush");
        self.diag.flushed_at = Some(Instant::now());
        self.diag.first_write_logged = false;
        let generation = self.next_generation();
        self.shared.flush.flush_all(generation);
        self.pipeline.reset();
        self.successor = None;
        self.current = None;
    }

    /// Recheck commands before draining. An open is a real outstanding operation,
    /// but a rewindable boundary cannot promise a start until its tail is flushed.
    fn drain_if_idle(&mut self) {
        if self.epoch == 0
            || self.current.is_some()
            || !matches!(self.next, Next::None)
            || self.finishing
            || self.shared.end_of_stream.load(Ordering::Acquire) != 0
        {
            return;
        }
        let tail = self.next_generation();
        if let Err(err) = self.pipeline.drain(tail) {
            tracing::error!("finishing the stream: {err}");
        }
        self.finishing = true;
    }

    fn start_track(
        &mut self,
        track: TrackRef,
        decoder: Box<Decoder>,
        frame: u64,
        track_start: bool,
    ) {
        self.start_track_reusing(track, decoder, frame, track_start, false);
    }

    /// `reused`: the decoder has already been read from, so it must seek even to the
    /// very start (a fresh one is already there).
    fn start_track_reusing(
        &mut self,
        mut track: TrackRef,
        mut decoder: Box<Decoder>,
        frame: u64,
        track_start: bool,
        reused: bool,
    ) {
        let tap_request = track.loudness_tap.take();
        if (!track_start || frame != 0)
            && let Some(request) = &tap_request
        {
            request.discard();
        }
        let skip_until = track.range_start() + frame;
        let mut next_frame = 0;
        let mut past_end = track
            .range
            .and_then(|r| r.end)
            .is_some_and(|end| skip_until >= end);
        if !past_end && (skip_until > 0 || reused) {
            let started = Instant::now();
            let seeked = decoder.seek(skip_until);
            tracing::debug!(frame = skip_until, took = ?started.elapsed(), "decoder seek");
            match seeked {
                Ok(Seek::Landed(landed)) => next_frame = landed as i64,
                Ok(Seek::PastEnd) => past_end = true,
                Err(err) => {
                    self.failed(track.entry, err, false);
                    return;
                }
            }
        }
        if past_end {
            if track_start && frame == 0 {
                self.silent(track.entry);
            } else {
                // A user seek to the end remains an ordinary completion.
                self.seek_target = Some(track);
            }
            return;
        }
        // A path is consumed exactly once, when the first start is delivered.
        // Seeking must not re-arm an already announced play.
        if track_start {
            lock(&self.notifications).paths.insert(
                track.entry,
                SignalPath::new(decoder.format(), self.output, self.share_mode),
            );
        }
        self.gains
            .entry(track.entry)
            .or_insert_with(|| sanitize_gain(track.gain));
        let generation = self.next_generation();
        let tap = tap_request
            .filter(|_| track_start && frame == 0)
            .and_then(|request| {
                let format = decoder.format();
                let total = track
                    .range
                    .and_then(|r| r.end)
                    .or(format.frames)
                    .map(|end| end.saturating_sub(track.range_start()))
                    .filter(|&frames| frames > 0);
                request.start(format.sample_rate, decoder.loudness_channels()?, total)
            });
        self.current = Some(Active {
            end: track.range.and_then(|r| r.end),
            track,
            decoder,
            generation,
            skip_until,
            next_frame,
            track_start,
            began: false,
            tap,
        });
    }

    fn truncate_after(&mut self, track: TrackRef) -> Result<bool, String> {
        let target = track.entry;
        let index = self.shared.frames_played.load(Ordering::Acquire);
        let actual = {
            let mut timeline = lock(&self.timeline);
            timeline.sync();
            timeline.position_at(index).map(|p| p.entry)
        };
        // A manual Play/seek may still be finishing the flushed predecessor's declick.
        // It must not prevent guarding the newly accepted, not-yet-rendered instance.
        let selected = self.seek_target.as_ref().is_some_and(|t| t.entry == target);
        if !selected && actual != Some(target) {
            return Ok(false);
        }
        if self
            .successor
            .as_ref()
            .is_some_and(|s| s.track.entry == target)
        {
            self.commit_successor();
        } else if !self.cancel_successor()? {
            return Ok(false);
        }
        self.next = Next::None;
        Ok(true)
    }

    /// The flush CAS is the only decision about whether queued audio can be
    /// replaced. Never discard the checkpoint before that decision.
    fn cancel_successor(&mut self) -> Result<bool, String> {
        let Some(s) = &self.successor else {
            return Ok(true);
        };
        let (entry, generation) = (s.track.entry, s.generation);
        if self.current.as_ref().is_none_or(|a| a.began) {
            let replacement = self.next_generation();
            if self
                .shared
                .flush
                .flush_from(generation, replacement)
                .is_err()
            {
                return Ok(false);
            }
            if !self
                .pipeline
                .rewind(generation)
                .map_err(|e| e.to_string())?
            {
                return Err("successor boundary no longer rewindable".into());
            }
        }
        self.current = None;
        self.successor = None;
        self.release(entry);
        Ok(true)
    }

    fn release(&mut self, entry: EntryId) {
        lock(&self.notifications).paths.remove(&entry);
        self.gains.remove(&entry);
    }

    fn commit_successor(&mut self) {
        if let Some(s) = self.successor.take() {
            self.seek_target = Some(s.track);
        }
    }

    fn set_next(&mut self, track: Option<TrackRef>) {
        if let Some(s) = &self.successor {
            let entry = s.track.entry;
            match self.cancel_successor() {
                Ok(true) => {}
                result => {
                    if let Err(err) = result {
                        tracing::error!("partial flush: {err}");
                    }
                    self.commit_successor();
                    self.events.refused(RequestId(self.epoch), entry);
                    return;
                }
            }
        }
        match track {
            Some(track) => {
                self.gains.insert(track.entry, sanitize_gain(track.gain));

                let token = self.epoch;
                let resolver = Arc::clone(&self.resolver);
                let access = self.file_access.clone();
                let opened = self.opened_tx.clone();
                let uri = track.uri.clone();
                let entry = track.entry;
                self.next = Next::Opening {
                    token,
                    entry: track.entry,
                };
                // Opening can block on slow storage (prefetch thread).
                let spawn = || {
                    thread::Builder::new()
                        .name("prefetch".into())
                        .spawn(move || {
                            let result = open_decoder(resolver.as_ref(), access.as_deref(), &uri);
                            let _ = opened.send(Opened {
                                token,
                                track,
                                result,
                            });
                        })
                };
                #[cfg(feature = "test-support")]
                let spawned = if std::mem::take(&mut self.fail_spawn) {
                    Err(std::io::Error::other("injected spawn failure"))
                } else {
                    spawn()
                };
                #[cfg(not(feature = "test-support"))]
                let spawned = spawn();
                match spawned {
                    Ok(thread) => {
                        let mut threads = lock(&self.prefetch_threads);
                        for finished in threads.extract_if(.., |thread| thread.is_finished()) {
                            let _ = finished.join();
                        }
                        threads.push(thread);
                    }
                    Err(err) => {
                        self.failed(
                            entry,
                            EngineError::Decode(format!("cannot spawn prefetch thread: {err}")),
                            false,
                        );
                        self.next = Next::None;
                    }
                }
            }
            None => self.next = Next::None,
        }
    }

    fn handle_opened(&mut self, opened: Opened) {
        let Next::Opening { token, .. } = &self.next else {
            return;
        };
        if *token != opened.token {
            return;
        }
        let mut track = opened.track;
        // A set_gain may have come while it was opening.
        if let Some(&gain) = self.gains.get(&track.entry) {
            track.gain = gain;
        }
        match opened.result {
            Ok(decoder) => {
                self.next = Next::Ready {
                    track,
                    decoder: Box::new(decoder),
                }
            }
            Err(err) => {
                self.next = Next::None;
                self.failed(track.entry, err, false);
            }
        }
    }

    fn seek(&mut self, entry: EntryId, frame: u64) {
        let seeking_current = self
            .current
            .as_ref()
            .is_some_and(|a| a.track.entry == entry);
        if seeking_current {
            let mut active = self.current.take().expect("checked above");
            active.tap = None;
            self.flush_all();
            self.start_track_reusing(active.track, active.decoder, frame, false, true);

            return;
        }
        // The track still heard while its successor decodes: reopen it first, and only
        // then change any state.
        let Some(previous) = self.seek_target.clone().filter(|t| t.entry == entry) else {
            tracing::warn!("seek: {entry:?} is not playing");
            return;
        };
        let decoder = match open_decoder(
            self.resolver.as_ref(),
            self.file_access.as_deref(),
            &previous.uri,
        ) {
            Ok(decoder) => Box::new(decoder),
            Err(err) => {
                // This reopen produced no PCM to drain. Keep the notification
                // path for audio already rendered by the original decoder.
                self.events.failed(previous.entry, Some(err), false);
                return;
            }
        };
        // Its successor goes back in line, from its start. A next set after it is
        // dropped; core sets it again after the successor's TrackStarted.
        let mut reopen = None;
        if let Some(active) = self.current.take() {
            drop(active.tap);
            let mut successor = active.decoder;
            match successor.seek(active.track.range_start()) {
                Ok(_) => {
                    self.next = Next::Ready {
                        track: active.track,
                        decoder: successor,
                    }
                }
                Err(_) => reopen = Some(active.track),
            }
        }
        if let Some(s) = self.successor.take()
            && s.replayable
            && matches!(self.next, Next::None)
            && reopen.is_none()
        {
            reopen = Some(s.track);
        }
        self.flush_all();
        self.start_track(previous, decoder, frame, false);
        if let Some(track) = reopen {
            self.set_next(Some(track));
        }
    }

    fn failed(&mut self, entry: EntryId, reason: EngineError, has_audio: bool) {
        if !has_audio {
            self.release(entry);
        }
        self.events.failed(entry, Some(reason), has_audio);
    }

    fn silent(&mut self, entry: EntryId) {
        self.release(entry);
        self.events.failed(entry, None, false);
    }

    /// Decodes one packet of the current track, or moves on to the next track.
    fn produce(&mut self) -> bool {
        let Some(active) = self.current.as_mut() else {
            return self.start_next_if_ready();
        };
        let chunk = match active.decoder.next_chunk(&mut self.decoded) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                let complete = active.end.is_none();
                self.track_ended(complete);
                return true;
            }
            Err(err) => {
                self.fail_active(err);
                return true;
            }
        };

        // Frame trimmer: seek target and range end, in absolute decoder frames.
        // `first` can be negative for codec delay that was not trimmed already.
        let channels = usize::from(active.decoder.format().channels);
        let frames = (self.decoded.len() / channels) as i64;
        let first = chunk.start_frame.unwrap_or(active.next_frame);
        active.next_frame = first + frames;
        let from = (active.skip_until as i64 - first).clamp(0, frames);
        let to = active
            .end
            .map_or(frames, |end| (end as i64 - first).clamp(0, frames));
        let reached_end = active.end.is_some_and(|end| first + frames >= end as i64);
        if active.decoder.analysis_incomplete || self.stop.load(Ordering::Acquire) != RUNNING {
            active.tap = None;
        }
        if from < to {
            let source_start = (first + from) as u64 - active.track.range_start();
            let samples = &self.decoded[from as usize * channels..to as usize * channels];
            // Use the same trimmed source PCM that enters the playback DSP.
            if let Some(tap) = &mut active.tap
                && ((!active.began && source_start != 0) || !tap.push(samples))
            {
                active.tap = None;
            }
            if !active.began {
                let format = active.decoder.format();
                let needs_dither = needs_dither(format, self.output);
                let start = TrackStart {
                    generation: active.generation,
                    entry: active.track.entry,
                    source_rate: format.sample_rate,
                    source_channels: channels,
                    source_start,
                    // An early seek invalidates the old segment. Carry its
                    // pending start on the first frame of the new generation.
                    track_start: active.track_start
                        || lock(&self.notifications)
                            .paths
                            .contains_key(&active.track.entry),
                    needs_dither,
                };
                if let Err(err) = self.pipeline.begin_after_drain(start, |tail| {
                    self.shared.flush.flush_from(tail, start.generation).is_ok()
                }) {
                    self.fail_active(err);
                    return true;
                }
                #[cfg(feature = "test-support")]
                lock(&self.timeline)
                    .input_offsets
                    .insert(active.track.entry, self.pipeline.input_offset());
                active.began = true;
            }
            if let Err(err) = self.pipeline.push(samples) {
                self.fail_active(err);
                return true;
            }
        }
        if reached_end {
            self.track_ended(true);
        }
        true
    }

    fn fail_active(&mut self, err: EngineError) {
        let active = self.current.take().expect("failed while decoding");
        let has_audio = active.began && self.pipeline.track_has_frames();
        self.failed(active.track.entry, err, has_audio);
        if !has_audio {
            self.successor = None;
        }
    }

    fn track_ended(&mut self, complete: bool) {
        let mut active = self.current.take().expect("end while decoding");
        if let Some(s) = &mut self.successor {
            s.replayable = true;
        }
        if active.track_start
            && active.skip_until == active.track.range_start()
            && (!active.began || !self.pipeline.track_has_frames())
        {
            self.successor = None;
            self.silent(active.track.entry);
        } else if complete
            && !active.decoder.analysis_incomplete
            && self.stop.load(Ordering::Acquire) == RUNNING
            && let Some(tap) = active.tap.take()
        {
            tap.complete();
        }
    }

    /// Starts the next track if it is open and nothing is decoding; gapless when the
    /// pipeline still runs the previous track's stream.
    fn start_next_if_ready(&mut self) -> bool {
        if self.current.is_some() || !matches!(self.next, Next::Ready { .. }) {
            return false;
        }
        let Next::Ready { track, decoder } = std::mem::replace(&mut self.next, Next::None) else {
            unreachable!()
        };
        self.start_track(track, decoder, 0, true);
        self.successor = self.current.as_ref().map(|a| Successor {
            track: a.track.clone(),
            generation: a.generation,
            replayable: false,
        });

        true
    }

    /// Moves pipeline output into the rings, as far as they have room.
    fn write_output(&mut self) -> bool {
        let channels = usize::from(self.output.channels);
        let mut progressed = false;
        loop {
            let room = self.samples.slots() / channels;
            if room == 0 || self.segments.is_full() {
                break;
            }
            let Some((samples, mut segment)) = self.pipeline.peek(room) else {
                break;
            };
            segment.gain = self.gains.get(&segment.entry).copied().unwrap_or(1.0);
            self.samples
                .push_entire_slice(samples)
                .expect("room was checked");
            // Samples first, then their descriptor, then the count: only frames
            // with a descriptor are playable, so `buffered` must not count them before.
            let _ = self.segments.push(segment);
            self.shared
                .frames_written
                .fetch_add(u64::from(segment.frames), Ordering::AcqRel);
            self.pipeline.advance(segment.frames as usize);
            progressed = true;
            if !self.diag.first_write_logged {
                self.diag.first_write_logged = true;
                tracing::debug!(
                    frames = segment.frames,
                    buffered = self.buffered(),
                    since_flush = ?self.diag.flushed_at.map(|t| t.elapsed()),
                    "first write after flush"
                );
            }
        }
        if self.finishing && !self.pipeline.has_output() {
            self.finishing = false;
            // Publish identity and epoch together under the notification lock. Closing
            // and observation must never associate an old drain with a new instance.
            let mut notifications = lock(&self.notifications);
            notifications.end_entry = self
                .successor
                .as_ref()
                .map(|s| &s.track)
                .or(self.seek_target.as_ref())
                .map(|t| t.entry);
            self.shared
                .end_of_stream
                .store(self.epoch, Ordering::Release);
        }
        progressed
    }

    /// Turns renderer reports and the clock into events.
    fn observe_at(&mut self, final_index: Option<u64>) -> u64 {
        let notifications = Arc::clone(&self.notifications);
        let mut notifications = lock(&notifications);
        let now = self.shared.now_ns();
        let (index, started) = {
            let mut timeline = lock(&self.timeline);
            timeline.sync();
            let paused = self.shared.paused.load(Ordering::Acquire);
            let index = final_index.unwrap_or_else(|| {
                if paused {
                    self.shared.pause_index.load(Ordering::Acquire)
                } else {
                    timeline.audible_index(self.shared.clock.read(), now)
                }
            });
            let started: Vec<EntryId> = if paused && final_index.is_none() {
                Vec::new()
            } else {
                timeline
                    .take_due_starts(index)
                    .map(|r| r.segment.entry)
                    .collect()
            };
            timeline.prune(index);
            (index, started)
        };
        for entry in started {
            // Forget the gains of entries no more audio of can be produced. Not simply
            // everything before this track: a track shorter than the ring can have
            // finished decoding while its tail is still in the pipeline (queued, or
            // inside the resampler), and that tail must keep the track's gain.
            let next = match &self.next {
                Next::Ready { track, .. } => Some(track.entry),
                Next::Opening { entry, .. } => Some(*entry),
                Next::None => None,
            };
            let current = self.current.as_ref().map(|a| a.track.entry);
            let previous = self.seek_target.as_ref().map(|t| t.entry);
            let pipeline = &self.pipeline;
            self.gains.retain(|e, _| {
                *e == entry
                    || Some(*e) == current
                    || Some(*e) == next
                    || Some(*e) == previous
                    || pipeline.holds(*e)
            });
            if self
                .successor
                .as_ref()
                .is_some_and(|s| s.track.entry == entry)
            {
                self.commit_successor();
            }
            if let Some(signal_path) = notifications.paths.remove(&entry) {
                self.events.started(entry, signal_path);
            }
        }
        // The end is reported once the last frame is heard, not merely rendered.
        let drained = self.shared.drained.load(Ordering::Acquire) == self.epoch;
        if notifications.end_reported != self.epoch
            && drained
            && (!self.shared.paused.load(Ordering::Acquire) || final_index.is_some())
            && index >= self.shared.drained_at.load(Ordering::Acquire)
            && (final_index.is_some() || now >= self.shared.tail_at_ns.load(Ordering::Acquire))
        {
            notifications.end_reported = self.epoch;
            self.events
                .ended(RequestId(self.epoch), notifications.end_entry);
        }
        #[cfg(test)]
        self.shared.test_observed_ns.store(now, Ordering::Release);
        index
    }
}
