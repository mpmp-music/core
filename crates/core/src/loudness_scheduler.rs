//! Coordinates both lanes on a worker that can take commands while a track is decoding.
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use mpmp_library::{AlbumKey, LoudnessCandidates, LoudnessEnqueue, LoudnessOverrides};
use mpmp_media_io::{MediaUri, SourceResolver};

use crate::LoudnessRates;
use crate::actor::Msg;
use crate::catalog::Catalog;
use crate::contract::*;
use crate::loudness_scan::{
    Analysis, Claim, Decode, Eligibility, ManualBudget, Measured, Measurement, Owner, Progress,
    aggregate, has_statistics, matching_partial,
};

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const MAX_GRANT_RETRY: Duration = Duration::from_secs(15 * 60);
const AUTOMATIC_SCAN_WINDOW: Duration = Duration::from_secs(3600);
const AUTOMATIC_SCAN_LIMIT: usize = 2;
const REBUILD: Duration = Duration::from_secs(1);
const ANNOUNCE: Duration = Duration::from_millis(100);
const MAX_QUEUE: usize = 16;

#[derive(Default)]
pub(crate) struct Playback {
    pub current: Option<TrackId>,
    pub upcoming: Option<Vec<TrackId>>,
    pub playing: bool,
    pub paused: bool,
}

pub(crate) enum Control {
    Policy(LoudnessPolicy),
    Device(DevicePower, DeviceThermal),
    Enqueue { scope: LoudnessScope, user: bool },
    Pause,
    Resume,
    Clear,
}

enum Message {
    Playback(Playback),
    Library,
    Control(Control, Sender<Result<bool, ContractError>>),
    Warmed(TrackId, AlbumKey),
    Rescan,
    ScanFinished,
    DecoderAcquired,
    Finished(Measured),
    StartTap(Arc<TapJob>, mpmp_engine::LoudnessTapInput, Claim),
    TapFinished(TrackId, Option<AlbumKey>),
    Quiesce,
    Stop,
}

pub(crate) type ManualStatus = Arc<ArcSwap<LoudnessQueueStatus>>;

pub(crate) struct LoudnessWorker {
    tx: Sender<Message>,
    thread: Option<JoinHandle<()>>,
    pub status: ManualStatus,
    analysis: Arc<Analysis>,
    taps_enabled: Arc<AtomicBool>,
}

struct TapJob {
    track: TrackId,
    source: mpmp_library::LoudnessSource,
    uri: MediaUri,
    range: Option<mpmp_engine::FrameRange>,
}

struct ActiveTap {
    thread: JoinHandle<()>,
    claim: Claim,
    stop: mpmp_engine::LoudnessTapStop,
}

impl TapJob {
    fn measure(
        &self,
        catalog: &dyn Catalog,
        input: mpmp_engine::LoudnessTapInput,
    ) -> Result<Option<AlbumKey>, ErrorCode> {
        let track = self.track;
        let _lease = catalog.file_lease(track).map_err(|e| e.code)?;
        if has_statistics(catalog, track)?
            || !catalog
                .loudness_source(track)
                .map_err(|e| e.code)?
                .is_some_and(|source| source.version == self.source.version)
            || catalog.frame_range(track).map_err(|e| e.code)? != self.range
            || catalog.uri_of(track).map_err(|e| e.code)?.as_ref() != Some(&self.uri)
        {
            return Ok(None);
        }
        let measurement = Measurement::new(catalog, track, &self.source, self.range)?;
        if measurement.partial()?.is_some_and(|p| p.next_frame != 0) {
            return Ok(None);
        }
        // A checkpoint at zero has consumed no PCM. Start with a fresh meter.
        let loudness = input
            .measure(|packet| {
                measurement.save(packet.state, packet.total_frames);
            })
            .map_err(|error| {
                tracing::debug!(track = track.0, %error, "playback loudness tap ended");
                ErrorCode::DecodeError
            })?;
        loudness.map_or(Ok(None), |loudness| measurement.complete(loudness, None))
    }
}

pub(crate) struct Options {
    pub grant_retry: Duration,
    pub automatic: bool,
    pub exclude_tags: bool,
    pub rates: LoudnessRates,
    pub policy: LoudnessPolicy,
}

impl LoudnessWorker {
    pub fn new(
        resolver: Arc<dyn SourceResolver>,
        catalog: Arc<dyn Catalog>,
        actor: Sender<Msg>,
        analysis: Arc<Analysis>,
        warming: Arc<AtomicBool>,
        options: Options,
    ) -> std::io::Result<Self> {
        let mut worker =
            Scheduler::new(resolver, catalog, actor, analysis.clone(), warming, options);
        let tx = worker.tx.clone();
        let status = worker.status.clone();
        let taps_enabled = worker.taps_enabled.clone();
        // The returned handle can answer status queries before the scheduler runs.
        worker.refresh_manual();
        worker.notify();
        let thread = std::thread::Builder::new()
            .name("core-loudness-scheduler".into())
            .spawn(move || worker.run())?;
        Ok(Self {
            tx,
            thread: Some(thread),
            status,
            analysis,
            taps_enabled,
        })
    }

    pub fn tap(
        &self,
        catalog: &dyn Catalog,
        track: TrackId,
        uri: MediaUri,
        range: Option<mpmp_engine::FrameRange>,
    ) -> Option<mpmp_engine::LoudnessTapRequest> {
        if !catalog.supports_loudness_scan() || has_statistics(catalog, track).ok()? {
            return None;
        }
        let source = catalog.loudness_source(track).ok()??;
        if source.failed
            || matching_partial(catalog, track, &source.version, range)
                .ok()?
                .is_some_and(|p| p.next_frame != 0)
        {
            return None;
        }
        let job = Arc::new(TapJob {
            track,
            source,
            uri,
            range,
        });
        let tx = self.tx.clone();
        let ownership = self.analysis.ownership(track);
        let enabled = Arc::clone(&self.taps_enabled);
        Some(mpmp_engine::LoudnessTapRequest::new(move |input| {
            if !enabled.load(Ordering::Acquire) {
                return false;
            }
            let Some(claim) = ownership.claim(Owner::Tap) else {
                return false;
            };
            tx.send(Message::StartTap(Arc::clone(&job), input, claim))
                .is_ok()
        }))
    }

    pub fn playback(&self, playback: Playback) {
        let _ = self.tx.send(Message::Playback(playback));
    }

    pub fn library_changed(&self) {
        let _ = self.tx.send(Message::Library);
    }

    pub fn warmed(&self, track: TrackId, album: AlbumKey) {
        let _ = self.tx.send(Message::Warmed(track, album));
    }

    pub fn rescan(&self) {
        let _ = self.tx.send(Message::Rescan);
    }

    pub fn scan_finished(&self) {
        let _ = self.tx.send(Message::ScanFinished);
    }

    pub fn control(&self, control: Control) -> Result<bool, ContractError> {
        let (tx, rx) = bounded(1);
        let stopped =
            || ContractError::failed(ErrorCode::CoreStopped, "loudness scheduler stopped");
        self.tx
            .send(Message::Control(control, tx))
            .map_err(|_| stopped())?;
        rx.recv().map_err(|_| stopped())?
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(Message::Quiesce);
    }
}

impl Drop for LoudnessWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Device {
    power: DevicePower,
    thermal: DeviceThermal,
    pause: Option<LoudnessPauseReason>,
    overrides: LoudnessOverrides,
    reported: bool,
}

impl Device {
    fn system_pause(&self) -> Option<LoudnessPauseReason> {
        let reason = if self.thermal == DeviceThermal::Severe && !self.overrides.thermal {
            LoudnessSystemPause::Thermal
        } else if self.power == DevicePower::Saver && !self.overrides.saver {
            LoudnessSystemPause::PowerSaver
        } else {
            return None;
        };
        Some(LoudnessPauseReason::System { reason })
    }

    fn conditions(&mut self, power: DevicePower, thermal: DeviceThermal) {
        if power != DevicePower::Saver {
            self.overrides.saver = false;
        }
        if thermal != DeviceThermal::Severe {
            self.overrides.thermal = false;
        }
        self.reported = true;
        self.power = power;
        self.thermal = thermal;
    }

    fn resume_overrides(&self) -> LoudnessOverrides {
        // Until the first report after restart, a persisted system pause is
        // the condition the user is being asked to resume through.
        let saved = self.pause.filter(|_| !self.reported);
        LoudnessOverrides {
            saver: self.overrides.saver
                || self.power == DevicePower::Saver
                || matches!(
                    saved,
                    Some(LoudnessPauseReason::System {
                        reason: LoudnessSystemPause::PowerSaver | LoudnessSystemPause::LowBattery,
                    })
                ),
            thermal: self.overrides.thermal
                || self.thermal == DeviceThermal::Severe
                || saved
                    == Some(LoudnessPauseReason::System {
                        reason: LoudnessSystemPause::Thermal,
                    }),
        }
    }

    fn effective_pause(&self) -> Option<LoudnessPauseReason> {
        if self.pause == Some(LoudnessPauseReason::User) {
            self.pause
        } else {
            self.system_pause()
        }
    }

    fn rate(&self, playback: &Playback, rates: LoudnessRates) -> Option<f64> {
        if self.thermal == DeviceThermal::Severe {
            return None;
        }
        match self.power {
            DevicePower::Normal if playback.playing => Some(rates.normal),
            DevicePower::Charging if playback.playing || playback.paused => Some(rates.charging),
            _ => None,
        }
    }
}

fn saved_pause(reason: &str) -> Option<LoudnessPauseReason> {
    let reason = match reason {
        "user" => return Some(LoudnessPauseReason::User),
        "thermal" => LoudnessSystemPause::Thermal,
        "power_saver" => LoudnessSystemPause::PowerSaver,
        "low_battery" => LoudnessSystemPause::LowBattery,
        _ => return None,
    };
    Some(LoudnessPauseReason::System { reason })
}

fn pause_key(reason: LoudnessPauseReason) -> &'static str {
    match reason {
        LoudnessPauseReason::User => "user",
        LoudnessPauseReason::System {
            reason: LoudnessSystemPause::Thermal,
        } => "thermal",
        LoudnessPauseReason::System {
            reason: LoudnessSystemPause::LowBattery,
        } => "low_battery",
        _ => "power_saver",
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Lane {
    Manual,
    Smart(f64),
}

enum ManualRetry {
    Reconcile,
    Backoff(Instant),
    Exhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualIdleReason {
    Empty,
    Paused(LoudnessPauseReason),
    TapOwned,
    WaitingForTapCheckpoint,
    WaitingForRescan,
    WaitingForAccess,
    WaitingForDecoder,
    NoEligibleTracks,
    CatalogError,
}

struct Active {
    track: TrackId,
    lane: Lane,
    started: Option<Instant>,
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    _claim: Claim,
}

impl Active {
    fn interrupt(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.thread.thread().unpark();
    }

    fn progress(&self) -> Progress {
        *self.progress.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn nearly_finished(&self, now: Instant) -> bool {
        let progress = self.progress();
        let rate = match self.lane {
            Lane::Smart(rate) => rate,
            Lane::Manual => {
                let Some(started) = self.started else {
                    return false;
                };
                let elapsed = now.saturating_duration_since(started).as_secs_f64();
                if elapsed == 0.0 || progress.frames <= progress.start || progress.sample_rate == 0
                {
                    return false;
                }
                (progress.frames - progress.start) as f64
                    / f64::from(progress.sample_rate)
                    / elapsed
            }
        };
        progress.nearly_finished(rate)
    }
}

struct Scheduler {
    resolver: Arc<dyn SourceResolver>,
    catalog: Arc<dyn Catalog>,
    actor: Sender<Msg>,
    analysis: Arc<Analysis>,
    warming: Arc<AtomicBool>,
    rx: Receiver<Message>,
    tx: Sender<Message>,
    options: Options,
    status: ManualStatus,
    device: Device,
    playback: Playback,
    upcoming: Vec<TrackId>,
    active: Option<Active>,
    taps: HashMap<TrackId, ActiveTap>,
    // Takeovers belong to claims already held at enqueue time, including StartTap
    // messages in transit. TapFinished clears the request before releasing the claim.
    takeovers: HashSet<TrackId>,
    taps_enabled: Arc<AtomicBool>,
    quiescing: bool,
    smart: VecDeque<TrackId>,
    rebuild_at: Option<Instant>,
    retry_at: Option<Instant>,
    recover_at: Option<Instant>,
    rescan_at: Option<Instant>,
    rescan_wait_until: Option<Instant>,
    library_at: Option<Instant>,
    ready: bool,
    restored: bool,
    check_at: Instant,
    grant_retry: Option<(Instant, Duration)>,
    // The full snapshot establishes order. Results normally touch one row
    // and pop one head, independently of the size of the rest of the batch.
    manual_ready: VecDeque<(TrackId, String)>,
    manual_budget: ManualBudget,
    dirty: bool,
    seen_writes: u64,
    db_errors: u32,
    reset_overrides: LoudnessOverrides,
    automatic_scans: VecDeque<Instant>,
    rescanned: HashSet<(TrackId, String)>,
    #[cfg(test)]
    full_checks: usize,
    admitted: Option<TrackId>,
    manual_head: Result<TrackId, ManualIdleReason>,
    manual_idle_reason: Option<ManualIdleReason>,
    lane: mpmp_library::LoudnessLane,
    queue_at: Option<Instant>,
    finished_total: Option<u64>,
    saved_at: Option<Instant>,
    saved: BTreeSet<TrackId>,
    albums: BTreeSet<AlbumKey>,
    repair_after: Option<String>,
}

impl Scheduler {
    fn new(
        resolver: Arc<dyn SourceResolver>,
        catalog: Arc<dyn Catalog>,
        actor: Sender<Msg>,
        analysis: Arc<Analysis>,
        warming: Arc<AtomicBool>,
        options: Options,
    ) -> Self {
        let (tx, rx) = unbounded();
        let status = Arc::new(ArcSwap::from_pointee(LoudnessQueueStatus::default()));
        let taps_enabled = Arc::new(AtomicBool::new(options.policy != LoudnessPolicy::Off));
        Self {
            resolver,
            catalog,
            actor,
            analysis: Arc::clone(&analysis),
            warming,
            rx,
            tx,
            options,
            status,
            playback: Playback::default(),
            upcoming: vec![],
            device: Device::default(),
            active: None,
            taps: HashMap::new(),
            takeovers: HashSet::new(),
            taps_enabled,
            quiescing: false,
            smart: VecDeque::new(),
            rebuild_at: None,
            retry_at: None,
            recover_at: None,
            rescan_at: None,
            rescan_wait_until: None,
            library_at: None,
            ready: false,
            restored: false,
            check_at: analysis.clock.now() + CHECK_INTERVAL,
            grant_retry: None,
            manual_ready: VecDeque::new(),
            manual_budget: ManualBudget::default(),
            dirty: true,
            seen_writes: 0,
            db_errors: 0,
            reset_overrides: Default::default(),
            automatic_scans: VecDeque::new(),
            rescanned: HashSet::new(),
            #[cfg(test)]
            full_checks: 0,
            admitted: None,
            manual_head: Err(ManualIdleReason::Empty),
            manual_idle_reason: None,
            lane: Default::default(),
            queue_at: None,
            finished_total: None,
            saved_at: None,
            saved: BTreeSet::new(),
            albums: BTreeSet::new(),
            repair_after: None,
        }
    }

    // Every wait goes through this function. The periodic check survives
    // lost messages, a stale head, another library writer and failed scans.
    // Work in either lane can only bring the deadline forward.
    fn next_check(&self) -> Instant {
        [
            self.retry_at,
            // A grant retry needs the root list. A due deadline must not
            // spin the worker while catalog recovery is backing off.
            self.grant_retry
                .map(|(at, _)| self.recover_at.map_or(at, |retry| retry.max(at))),
            self.recover_at,
            self.rescan_at,
            self.rescan_wait_until,
        ]
        .into_iter()
        .flatten()
        .fold(self.check_at, Instant::min)
    }

    fn next_wake(&self, now: Instant) -> Instant {
        if self.recover_at.is_some() {
            // Suppress progress polling during an outage, while still
            // respecting any earlier retry or rescan from either lane.
            return self.next_check();
        }
        let deadline = [
            self.rebuild_at,
            self.library_at,
            self.queue_at,
            self.saved_at,
        ]
        .into_iter()
        .flatten()
        .fold(self.next_check(), Instant::min);
        if self.repair_after.is_some() || !self.albums.is_empty() {
            deadline.min(now + Duration::from_millis(25))
        } else if self.active.is_some() {
            deadline.min(now + ANNOUNCE)
        } else {
            deadline
        }
    }

    fn run(&mut self) {
        loop {
            if self.quiescing {
                match self.rx.recv() {
                    Ok(Message::Stop) | Err(_) => break,
                    Ok(message) => {
                        self.receive(message);
                    }
                }
                continue;
            }
            let now = self.analysis.clock.now();
            self.tick(now);
            let now = self.analysis.clock.now();
            let timeout = self.next_wake(now).saturating_duration_since(now);
            let received = self.rx.recv_timeout(timeout).ok();
            if let Some(message) = received
                && !self.receive(message)
            {
                break;
            }
        }
        if let Some(active) = &self.active {
            active.interrupt();
        }
        // Stop follows the joining of playback decoders. Drain their final meter results
        // before closing the library, including the last interrupted playback checkpoint.
        while self.active.is_some() || !self.taps.is_empty() {
            if let Ok(message) = self.rx.recv() {
                self.receive(message);
            } else {
                break;
            }
        }
        while !self.albums.is_empty() {
            self.aggregate_one();
        }
        self.flush_saved();
        self.refresh_manual();
        self.notify();
        self.flush_queue();
    }

    fn receive(&mut self, message: Message) -> bool {
        let now = self.analysis.clock.now();
        match message {
            Message::Playback(mut playback) => {
                let changed =
                    self.playback.current != playback.current || playback.upcoming.is_some();
                if let Some(upcoming) = playback.upcoming.take() {
                    self.upcoming = upcoming;
                }
                self.playback = playback;
                if changed {
                    self.request_rebuild(now);
                }
            }
            Message::Library => {
                self.ready = true;
                self.library_at = Some(now);
                self.request_rebuild(now);
            }
            Message::Control(control, reply) => {
                // Policy and latest device conditions are independent of
                // queue restoration. Replay the conditions on every recovery.
                if !self.restored
                    && !matches!(
                        control,
                        Control::Policy(_) | Control::Device(..) | Control::Clear
                    )
                {
                    self.refresh_manual();
                    if !self.restored {
                        let _ = reply.send(Err(ContractError::failed(
                            ErrorCode::Db,
                            "cannot restore loudness queue",
                        )));
                        return true;
                    }
                }
                let device_report = matches!(control, Control::Device(..));
                let result = self.control(control, now);
                if !device_report || result != Ok(false) || self.recover_at.is_some() {
                    self.refresh_manual();
                }
                self.schedule(now);
                self.notify();
                let _ = reply.send(result);
            }
            Message::Warmed(track, album) => {
                self.dirty = true;
                self.note_saved(track, album, now);
            }
            Message::Rescan => self.schedule_retry(now, true),
            Message::ScanFinished => {
                self.dirty = true;
                self.rescan_wait_until = None;
                self.request_rebuild(now);
            }
            Message::DecoderAcquired => {
                // The worker sends this before Finished on the same channel.
                if let Some(active) = &mut self.active {
                    active.started = Some(now);
                }
            }
            Message::Finished(result) => {
                if let Some(active) = self.active.take() {
                    let _ = active.thread.join();
                    drop(active._claim);
                    let cancelled = active.cancel.load(Ordering::Relaxed);
                    if matches!(active.lane, Lane::Smart(_)) {
                        if cancelled {
                            self.request_rebuild(now);
                        } else {
                            self.smart.retain(|track| *track != active.track);
                        }
                    }
                    // A late transient result from a cleared job cannot
                    // spend an attempt in a subsequently enqueued batch.
                    let result = if cancelled && matches!(result, Measured::ManualFailure { .. }) {
                        Measured::Skipped
                    } else {
                        result
                    };
                    self.finish(active.track, active.lane, result, now);
                }
            }
            Message::StartTap(job, input, claim) => {
                self.dirty = true;
                self.start_tap(job, input, claim);
            }
            Message::TapFinished(track, album) => {
                self.dirty = true;
                self.takeovers.remove(&track);
                if let Some(ActiveTap { thread, claim, .. }) = self.taps.remove(&track) {
                    let _ = thread.join();
                    drop(claim);
                }
                if let Some(album) = album {
                    self.analysis.clear_failure(track);
                    self.note_saved(track, album, now);
                } else {
                    self.request_rebuild(now);
                }
            }
            Message::Quiesce => {
                self.quiescing = true;
                self.taps_enabled.store(false, Ordering::Release);
                if let Some(active) = &self.active {
                    active.interrupt();
                }
            }
            Message::Stop => return false,
        }
        true
    }

    fn tick(&mut self, now: Instant) {
        // Polling the decoder or flushing an event must not walk the queue.
        // Liveness, changed inputs and recovery invalidate the full snapshot.
        self.dirty |= self.next_check() <= now;
        if now >= self.check_at {
            self.check_at = now + CHECK_INTERVAL;
        }
        self.observe_writes(self.active.as_ref().map(|job| job.track));
        if self.rescan_at.is_some_and(|at| now >= at) {
            self.automatic_rescan(now);
        }
        if self.rescan_wait_until.is_some_and(|at| now >= at) {
            self.rescan_wait_until = None;
            self.request_rebuild(now);
        }
        if self.retry_at.is_some_and(|at| now >= at) {
            self.retry_at = self.analysis.next_retry();
            if self.smart_policy() {
                self.rebuild_at = Some(now);
            }
        }
        if self.library_at.is_some_and(|at| now >= at) {
            self.library_at = None;
            self.dirty = true;
            if let Err(error) = self.library_changed() {
                self.error(error);
                self.library_at = Some(now + crate::loudness_scan::RETRY);
            }
        }
        if self.rebuild_at.is_some_and(|at| now >= at) {
            self.rebuild_at = None;
            match self.priority() {
                Ok(queue) => self.smart = queue.into(),
                Err(error) => {
                    self.error(error);
                    self.rebuild_at = Some(now + crate::loudness_scan::RETRY);
                }
            }
        }
        if self.dirty && self.recover_at.is_none_or(|at| at <= now) {
            self.refresh_manual();
        }
        self.aggregate_one();
        self.schedule(now);
        self.notify();
        if self.queue_at.is_some_and(|at| now >= at) {
            self.flush_queue();
        }
        if self.saved_at.is_some_and(|at| now >= at) {
            self.flush_saved();
        }
    }

    // Only tick consumes a wake-up. A smart rebuild that crosses a manual
    // deadline (or vice versa) cannot erase the other lane's due work.
    fn keep_retry(&mut self, deadline: Option<Instant>) {
        self.retry_at = self.retry_at.into_iter().chain(deadline).min();
    }

    fn schedule_retry(&mut self, now: Instant, rescan: bool) {
        self.keep_retry(Some(self.analysis.next_retry().unwrap_or(now)));
        if rescan {
            self.rescan_at = self.analysis.next_rescan();
        }
    }

    fn request_scan(&mut self, roots: Vec<RootId>, now: Instant) {
        if roots.is_empty() {
            return;
        }
        self.rescan_wait_until = Some(now + CHECK_INTERVAL);
        let _ = self.actor.send(Msg::LoudnessRetryScan(roots));
    }

    // Smart and waveform warming share this limit. A conflict can request
    // one scoped scan per source version and two in any rolling hour across
    // all roots. A denied request is dropped, never queued for a later burst.
    fn automatic_rescan(&mut self, now: Instant) {
        let due = self.analysis.take_due_rescans(now);
        self.rescan_at = self.analysis.next_rescan();
        self.automatic_scans
            .retain(|at| now.saturating_duration_since(*at) < AUTOMATIC_SCAN_WINDOW);
        if !self.options.automatic
            || self.options.policy == LoudnessPolicy::Off
            || self.device.thermal == DeviceThermal::Severe
            || self.device.power == DevicePower::Saver
            || self.rescan_wait_until.is_some()
            || self.automatic_scans.len() >= AUTOMATIC_SCAN_LIMIT
        {
            return;
        }
        for (track, version) in due {
            if version.is_empty() || self.rescanned.contains(&(track, version.clone())) {
                continue;
            }
            let Ok(Some(source)) = self.catalog.loudness_source(track) else {
                continue;
            };
            if source.failed
                || source.version != version
                || has_statistics(self.catalog.as_ref(), track).unwrap_or(true)
            {
                continue;
            }
            let wall = unix_ms() as i64;
            match self.catalog.reserve_loudness_rescan(
                track,
                version.clone(),
                wall,
                wall - AUTOMATIC_SCAN_WINDOW.as_millis() as i64,
                AUTOMATIC_SCAN_LIMIT as u32,
            ) {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    self.error(error);
                    return;
                }
            }
            self.rescanned.insert((track, version));
            self.automatic_scans.push_back(now);
            self.request_scan(vec![RootId(source.root.0)], now);
            break;
        }
    }

    fn observe_writes(&mut self, own: Option<TrackId>) {
        let (revision, last) = self.catalog.loudness_writes();
        if self.seen_writes != revision {
            if self.lane.remaining > 0
                && (self.seen_writes.wrapping_add(1) != revision || last.is_none() || last != own)
            {
                self.dirty = true;
            }
            self.seen_writes = revision;
        }
    }

    fn manual_retry(
        &mut self,
        track: TrackId,
        version: &str,
        code: ErrorCode,
        now: Instant,
    ) -> Result<ManualRetry, ContractError> {
        // A SAF denial can beat the host's asynchronous release_root. The
        // host may also finish draining before this result arrives.
        if code == ErrorCode::RootReleased
            || self.catalog.loudness_wait_for_access(
                track,
                version,
                code == ErrorCode::PermissionDenied,
            )?
        {
            return Ok(ManualRetry::Reconcile);
        }
        let (deadline, exhausted) = self
            .manual_budget
            .record(&self.analysis, track, version, code);
        if self.manual_budget.flush(self.catalog.as_ref(), now)? {
            Ok(ManualRetry::Reconcile)
        } else if exhausted {
            Ok(ManualRetry::Exhausted)
        } else {
            Ok(ManualRetry::Backoff(deadline))
        }
    }

    fn finish(&mut self, track: TrackId, lane: Lane, result: Measured, now: Instant) {
        self.observe_writes(Some(track));
        let mut expired = Vec::new();
        let committed = matches!(result, Measured::Saved(_) | Measured::RecordedFailure);
        match result {
            Measured::Saved(album) => self.note_saved(track, album, now),
            Measured::RecordedFailure => {
                self.saved.insert(track);
                self.saved_at.get_or_insert(now + ANNOUNCE);
                self.request_rebuild(now);
            }
            Measured::ManualFailure { version, code } => {
                match self.manual_retry(track, &version, code, now) {
                    Ok(ManualRetry::Reconcile) => {
                        self.dirty = true;
                        return;
                    }
                    Ok(ManualRetry::Exhausted) => {
                        expired.push((mpmp_library::TrackId(track.0), version))
                    }
                    Ok(ManualRetry::Backoff(deadline)) => self.keep_retry(Some(deadline)),
                    Err(error) => {
                        self.database_error(error);
                        return;
                    }
                }
            }
            Measured::Failed { rescan } => self.schedule_retry(now, rescan),
            Measured::Database(error) => {
                self.database_error(error);
                return;
            }
            Measured::Skipped => {
                self.dirty |= lane == Lane::Manual;
                return;
            }
        }
        if lane != Lane::Manual {
            self.dirty |= committed && self.lane.remaining > 0;
            return;
        }
        if committed {
            self.admitted = Some(track);
        }
        if self.device.pause.is_some() || self.recover_at.is_some() {
            self.dirty = true;
            return;
        }
        let terminal = committed || !expired.is_empty();
        if terminal {
            let previous = self.lane.remaining;
            if let Err(error) = self.settle(Some(track), expired) {
                self.database_error(error);
                return;
            }
            self.dirty |= self.lane.remaining + 1 != previous;
            self.manual_budget.clear(track);
            self.smart.retain(|id| *id != track);
        }
        self.db_errors = 0;
        if self
            .manual_ready
            .front()
            .is_some_and(|(id, _)| *id == track)
        {
            self.manual_ready.pop_front();
        } else {
            self.dirty = true;
        }
        self.manual_head = match self.manual_ready.front() {
            Some((id, _)) if !self.analysis.tapped(*id) => Ok(*id),
            _ if self.lane.remaining == 0 => Err(ManualIdleReason::Empty),
            _ => {
                self.dirty = true;
                Err(ManualIdleReason::NoEligibleTracks)
            }
        };
    }

    fn request_rebuild(&mut self, now: Instant) {
        if self.smart_policy() {
            self.rebuild_at = Some(now + REBUILD);
        }
    }

    fn smart_policy(&self) -> bool {
        self.ready && self.options.automatic && self.options.policy == LoudnessPolicy::Smart
    }

    fn control(&mut self, command: Control, now: Instant) -> Result<bool, ContractError> {
        match command {
            Control::Policy(policy) => {
                if self.ready && self.options.policy != policy && policy == LoudnessPolicy::OnImport
                {
                    // Process retained upgrade work even without another file change.
                    self.library_at = Some(now);
                }
                self.options.policy = policy;
                self.taps_enabled
                    .store(policy != LoudnessPolicy::Off, Ordering::Release);
                self.update_warming();
                if self.smart_policy() {
                    self.request_rebuild(now);
                } else {
                    self.smart.clear();
                    self.rebuild_at = None;
                }
                Ok(true)
            }
            Control::Device(power, thermal) => {
                let changed = self.device.power != power || self.device.thermal != thermal;
                let first = !self.device.reported;
                // Remember the end of each exemption episode until its
                // removal is durable, even if the device changes state again.
                if changed || first {
                    self.reset_overrides.saver |= power != DevicePower::Saver;
                    self.reset_overrides.thermal |= thermal != DeviceThermal::Severe;
                }
                self.device.conditions(power, thermal);
                if self.device.effective_pause().is_some() {
                    self.interrupt_manual();
                }
                if changed {
                    self.update_warming();
                    self.request_rebuild(now);
                }
                Ok(changed || first)
            }
            Control::Enqueue { scope, user } => {
                let (enqueue, priority) = match &scope {
                    LoudnessScope::RetryFailed => (LoudnessEnqueue::RetryFailed, vec![]),
                    LoudnessScope::AllPending => (LoudnessEnqueue::AllPending, self.priority()?),
                    LoudnessScope::Album { album } => {
                        (LoudnessEnqueue::Album(AlbumKey(album.clone())), vec![])
                    }
                    LoudnessScope::Tracks { tracks } => {
                        (LoudnessEnqueue::Tracks(to_library(tracks)), vec![])
                    }
                    LoudnessScope::Unknown => {
                        return Err(ContractError::unknown_variant("loudness scope")
                            .with_field("command.scope"));
                    }
                };
                let overrides = self.device.resume_overrides();
                let consent = (user && overrides != self.device.overrides).then_some(overrides);
                let result = self.catalog.enqueue_loudness(
                    enqueue,
                    priority,
                    self.options.exclude_tags,
                    consent,
                )?;
                // Refresh the queued retry indication even before a new outcome.
                if !result.retried.is_empty() {
                    self.saved
                        .extend(result.retried.into_iter().map(|t| TrackId(t.0)));
                    self.saved_at.get_or_insert(now + ANNOUNCE);
                }
                if result.changed && user {
                    let targets = self.takeover_targets(&scope);
                    self.takeovers.extend(targets);
                }
                if result.resumed {
                    self.accept_pause(None, overrides);
                    return Ok(true);
                }
                // The enqueue has committed. A following pause refresh
                // failure is recoverable and must not reject this command.
                Ok(result.changed)
            }
            Control::Pause => {
                self.set_pause(Some(LoudnessPauseReason::User), self.device.overrides)
            }
            Control::Resume => self.set_pause(None, self.device.resume_overrides()),
            Control::Clear => {
                let changed = self.catalog.clear_loudness_lane()?;
                // Never wait for another fallible read before cancelling.
                self.interrupt_manual();
                self.manual_budget = ManualBudget::default();
                self.manual_ready.clear();
                self.lane.remaining = 0;
                self.lane.done = 0;
                self.lane.deferred = 0;
                self.manual_head = Err(ManualIdleReason::Empty);
                self.admitted = None;
                self.takeovers.clear();
                self.finished_total = None;
                Ok(changed)
            }
        }
    }

    fn takeover_targets(&self, scope: &LoudnessScope) -> Vec<TrackId> {
        match scope {
            LoudnessScope::Tracks { tracks } => self
                .analysis
                .taps()
                .into_iter()
                .filter(|track| tracks.contains(track))
                .collect(),
            LoudnessScope::Album { album } => self
                .analysis
                .taps()
                .into_iter()
                .filter(|&track| match self.catalog.loudness_source(track) {
                    Ok(source) => source.is_some_and(|source| source.album.as_str() == album),
                    Err(error) => {
                        self.error(error);
                        false
                    }
                })
                .collect(),
            _ => vec![],
        }
    }

    fn update_warming(&self) {
        self.warming.store(
            self.options.automatic
                && self.options.policy != LoudnessPolicy::Off
                && self.device.thermal != DeviceThermal::Severe,
            Ordering::Relaxed,
        );
    }

    fn set_pause(
        &mut self,
        pause: Option<LoudnessPauseReason>,
        overrides: LoudnessOverrides,
    ) -> Result<bool, ContractError> {
        if self.device.pause != pause || self.device.overrides != overrides {
            self.catalog
                .pause_loudness_lane(pause.map(pause_key), overrides)?;
            self.accept_pause(pause, overrides);
            return Ok(true);
        }
        Ok(false)
    }

    fn interrupt_manual(&self) {
        if let Some(job) = &self.active
            && job.lane == Lane::Manual
        {
            job.interrupt();
        }
    }

    fn accept_pause(&mut self, pause: Option<LoudnessPauseReason>, overrides: LoudnessOverrides) {
        // This is the command boundary. No fallible read may precede the
        // cancellation of a job that has yet to reach its commit check.
        if pause.is_some() {
            self.interrupt_manual();
        }
        self.reset_overrides = Default::default();
        self.device.pause = pause;
        self.device.overrides = overrides;
    }

    fn library_changed(&mut self) -> Result<(), ContractError> {
        self.analysis.prune(self.catalog.as_ref());
        if self.options.automatic && self.options.policy == LoudnessPolicy::OnImport {
            let priority = self.priority()?;
            self.catalog.enqueue_loudness(
                match self.device.system_pause() {
                    Some(reason) => {
                        LoudnessEnqueue::ImportPaused(pause_key(reason), self.device.overrides)
                    }
                    None => LoudnessEnqueue::Import,
                },
                priority,
                self.options.exclude_tags,
                None,
            )?;
        } else if self.options.automatic && self.catalog.supports_loudness_scan() {
            self.catalog
                .enqueue_loudness(LoudnessEnqueue::DiscardImport, vec![], false, None)?;
        }
        if self.options.automatic && self.options.policy != LoudnessPolicy::Off {
            self.repair_after = Some(String::new());
        }
        Ok(())
    }

    fn priority(&mut self) -> Result<Vec<TrackId>, ContractError> {
        let (tracks, deadline) = self
            .analysis
            .select_candidates(&self.analysis.taps(), |deferred, _| {
                self.priority_for(deferred)
            })?;
        self.keep_retry(deadline);
        Ok(tracks)
    }

    fn priority_for(&self, deferred: &str) -> Result<Vec<TrackId>, ContractError> {
        let current = self.playback.current;
        let candidates = |source: LoudnessCandidates<'_>, limit| {
            self.catalog.loudness_candidates(
                source,
                limit,
                current,
                self.options.exclude_tags,
                deferred,
            )
        };
        let mut seen = HashSet::new();
        let upcoming: Vec<_> = self
            .upcoming
            .iter()
            .copied()
            .filter(|&track| seen.insert(track))
            .map(|track| mpmp_library::TrackId(track.0))
            .collect();
        let a = candidates(LoudnessCandidates::Queue(&upcoming), MAX_QUEUE)?;
        let album = match current {
            Some(track) => self.catalog.loudness_source(track)?.map(|s| s.album),
            None => None,
        };
        Ok(compose(
            [
                a,
                candidates(LoudnessCandidates::Partial, MAX_QUEUE)?,
                match &album {
                    Some(album) => candidates(LoudnessCandidates::Album(album), MAX_QUEUE)?,
                    None => vec![],
                },
                candidates(LoudnessCandidates::Frequent, MAX_QUEUE)?,
                candidates(LoudnessCandidates::Recent, MAX_QUEUE)?,
            ],
            current,
        ))
    }

    fn database_error(&mut self, error: ContractError) {
        self.manual_head = Err(ManualIdleReason::CatalogError);
        self.db_errors = (self.db_errors + 1).min(7);
        let seconds = (1 << (self.db_errors - 1)).min(60);
        self.recover_at = Some(self.analysis.clock.now() + Duration::from_secs(seconds));
        self.error(error);
    }

    fn refresh_manual(&mut self) {
        self.dirty = false;
        self.recover_at = None;
        self.seen_writes = self.catalog.loudness_writes().0;
        self.manual_ready.clear();
        #[cfg(test)]
        {
            self.full_checks += 1;
        }
        if let Err(error) = self.check_grants().and_then(|()| self.reconcile_manual()) {
            self.database_error(error);
        } else if self.manual_ready.is_empty() {
            self.db_errors = 0;
        }
        // Reconciliation can itself discover an unconfirmed root when a
        // directory scan reported a loss before the host issued release_root.
        if !self.catalog.pending_root_grants() {
            self.grant_retry = None;
        } else if self.grant_retry.is_none() {
            let delay = self
                .options
                .grant_retry
                .clamp(Duration::from_millis(1), CHECK_INTERVAL);
            self.grant_retry = Some((self.analysis.clock.now() + delay, delay));
        }
    }

    // Share one host snapshot across all unconfirmed roots. Progress polls,
    // playback events and other early wakes cannot advance the backoff.
    fn check_grants(&mut self) -> Result<(), ContractError> {
        let Some((at, delay)) = self.grant_retry else {
            return Ok(());
        };
        let now = self.analysis.clock.now();
        if now < at || self.quiescing || !self.catalog.pending_root_grants() {
            return Ok(());
        }
        let delay = delay.saturating_mul(2).min(MAX_GRANT_RETRY);
        self.grant_retry = Some((now + delay, delay));
        let restored = self.catalog.retry_root_grants()?;
        self.request_scan(restored, now);
        Ok(())
    }

    fn settle(
        &mut self,
        admitted: Option<TrackId>,
        expired: Vec<(mpmp_library::TrackId, String)>,
    ) -> Result<(), ContractError> {
        let (lane, finished) = self.catalog.reconcile_loudness_lane(admitted, expired)?;
        self.finished_total = finished;
        self.admitted = None;
        self.lane = lane;
        Ok(())
    }

    /// Rebuild the ordered runnable snapshot on state changes and liveness
    /// checks. Between them, finish() consumes individual results by key.
    fn reconcile_manual(&mut self) -> Result<(), ContractError> {
        self.manual_budget
            .flush(self.catalog.as_ref(), self.analysis.clock.now())?;
        self.lane = self.catalog.loudness_lane()?;
        self.restored = true;
        self.device.pause = self.lane.pause_reason.as_deref().and_then(saved_pause);
        self.device.overrides = self.lane.overrides;
        if self.device.reported {
            let mut desired = self.device;
            desired.conditions(desired.power, desired.thermal);
            desired.overrides.saver &= !self.reset_overrides.saver;
            desired.overrides.thermal &= !self.reset_overrides.thermal;
            let pause =
                if self.lane.remaining > 0 || desired.pause == Some(LoudnessPauseReason::User) {
                    desired.effective_pause()
                } else {
                    None
                };
            // Compare against the actual persisted overrides. A failed
            // write must leave the *effective* in-memory exemptions revoked.
            let update = self.set_pause(pause, desired.overrides);
            self.device.overrides = desired.overrides;
            update?;
            self.reset_overrides = Default::default();
        }
        if let Some(reason) = self.device.pause {
            if self.admitted.is_some() {
                self.settle(self.admitted, vec![])?;
            }
            self.manual_head = Err(ManualIdleReason::Paused(reason));
            return Ok(());
        }
        if self.lane.remaining > 0 {
            self.settle(None, vec![])?;
        }
        if self.lane.remaining == 0 {
            self.manual_budget = ManualBudget::default();
            self.manual_head = Err(ManualIdleReason::Empty);
            return Ok(());
        }

        let entries = self.catalog.loudness_queue_entries()?;
        let tapped = self.analysis.taps();
        let now = self.analysis.clock.now();
        let mut head = None;
        let mut wait = ManualIdleReason::NoEligibleTracks;
        let mut expired = Vec::new();
        let mut roots = BTreeSet::new();
        let mut access = HashMap::new();
        // Check at most once per unavailable root, before any of its rows
        // can spend an attempt on a metadata refresh or reach the decoder.
        for entry in &entries {
            if !entry.ready
                && !entry.released
                && let std::collections::hash_map::Entry::Vacant(slot) = access.entry(entry.root)
            {
                slot.insert(self.catalog.loudness_wait_for_access(
                    TrackId(entry.track.0),
                    &entry.version,
                    false,
                )?);
            }
        }
        for entry in entries {
            let track = TrackId(entry.track.0);
            if entry.released || access.get(&entry.root) == Some(&true) {
                wait = ManualIdleReason::WaitingForAccess;
                continue;
            }
            if tapped.contains(&track) {
                if entry.user && self.takeovers.contains(&track) {
                    if let Some(tap) = self.taps.get(&track) {
                        tap.stop.stop();
                    }
                    self.analysis.clear_failure(track);
                    head.get_or_insert(Err(ManualIdleReason::WaitingForTapCheckpoint));
                } else {
                    wait = ManualIdleReason::TapOwned;
                }
                continue;
            }
            // Do not race a worker that is between recording its result and
            // relinquishing its claim.
            if self
                .active
                .as_ref()
                .is_some_and(|a| a.track == track && a.lane == Lane::Manual)
            {
                head.get_or_insert(Ok(track));
                self.manual_ready.push_back((track, entry.version));
                continue;
            }
            match self.analysis.eligibility(
                &mut self.manual_budget,
                &entry,
                now,
                self.rescan_wait_until.is_some(),
            ) {
                Eligibility::Expired => expired.push((entry.track, entry.version)),
                Eligibility::Rescan(at) => {
                    self.keep_retry(at);
                    roots.insert(RootId(entry.root.0));
                    wait = ManualIdleReason::WaitingForRescan;
                }
                Eligibility::Backoff(at) => {
                    self.keep_retry(Some(at));
                    if !entry.ready {
                        wait = ManualIdleReason::WaitingForRescan;
                    }
                }
                Eligibility::Ready if entry.ready => {
                    head.get_or_insert(Ok(track));
                    self.manual_ready.push_back((track, entry.version));
                }
                Eligibility::Ready => wait = ManualIdleReason::WaitingForRescan,
            }
        }
        if self.manual_budget.flush(self.catalog.as_ref(), now)? {
            self.dirty = true;
            self.keep_retry(Some(now));
            self.manual_head = Err(ManualIdleReason::WaitingForAccess);
            return Ok(());
        }
        if !expired.is_empty() {
            let ids: HashSet<_> = expired.iter().map(|(track, _)| TrackId(track.0)).collect();
            self.settle(None, expired)?;
            // A smart candidate selected before the last manual attempt may
            // still be cached. A later rebuild can select it again.
            self.smart.retain(|id| !ids.contains(id));
            for id in ids {
                self.manual_budget.clear(id);
            }
        }
        self.request_scan(roots.into_iter().collect(), now);
        self.manual_head = if self.lane.remaining == 0 {
            Err(ManualIdleReason::Empty)
        } else {
            head.unwrap_or(Err(wait))
        };
        Ok(())
    }

    fn schedule(&mut self, now: Instant) {
        // Current power and thermal limits also apply during DB recovery.
        let rate =
            if self.smart_policy() && (self.lane.remaining == 0 || self.device.pause.is_some()) {
                self.device.rate(&self.playback, self.options.rates)
            } else {
                None
            };
        let desired = self
            .manual_head
            .ok()
            .map(|t| (t, Lane::Manual))
            .or_else(|| {
                let rate = rate?;
                self.smart
                    .iter()
                    .copied()
                    .find(|&track| {
                        self.playback.current != Some(track) && !self.analysis.tapped(track)
                    })
                    .map(|track| (track, Lane::Smart(rate)))
            });
        if let Some(active) = &self.active {
            let allowed = match active.lane {
                Lane::Manual => {
                    self.device.pause.is_none()
                        && self.device.system_pause().is_none()
                        && self.lane.remaining > 0
                }
                Lane::Smart(pace) => rate == Some(pace),
            };
            let still_head =
                self.recover_at.is_some() || desired == Some((active.track, active.lane));
            let became_current = matches!(active.lane, Lane::Smart(_))
                && self.playback.current == Some(active.track);
            if !(allowed && (still_head || became_current || active.nearly_finished(now))) {
                active.interrupt();
            }
        } else if let Some((track, lane)) = desired
            && self.recover_at.is_none()
            && self.rescan_wait_until.is_none()
        {
            self.start(track, lane, now);
        }
        self.log_manual_idle();
    }

    fn start(&mut self, track: TrackId, lane: Lane, now: Instant) {
        // A playback tap can claim the track after candidate selection. Retry with
        // that claim excluded. TapFinished arrives after the meter saves progress.
        let Some(claim) = self.analysis.ownership(track).claim(Owner::Scheduler) else {
            self.keep_retry(Some(now + ANNOUNCE));
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Progress::default()));
        let decode = Decode {
            resolver: Arc::clone(&self.resolver),
            catalog: Arc::clone(&self.catalog),
            actor: self.actor.clone(),
            analysis: Arc::clone(&self.analysis),
            cancel: Arc::clone(&cancel),
        };
        let manual_version = if lane == Lane::Manual {
            let Some((id, version)) = self.manual_ready.front() else {
                self.dirty = true;
                self.keep_retry(Some(now));
                return;
            };
            debug_assert_eq!(*id, track);
            Some(version.clone())
        } else {
            None
        };
        let tx = self.tx.clone();
        let report_progress = Arc::clone(&progress);
        let result = std::thread::Builder::new()
            .name("core-loudness".into())
            .spawn(move || {
                background_priority();
                let rate = match lane {
                    Lane::Smart(rate) => Some(rate),
                    Lane::Manual => None,
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decode.track(
                        track,
                        rate,
                        &report_progress,
                        Some(&|| {
                            let _ = tx.send(Message::DecoderAcquired);
                        }),
                        manual_version.as_deref(),
                    )
                }));
                let result = result.unwrap_or_else(|_| {
                    if let Some(version) = manual_version {
                        Measured::ManualFailure {
                            version,
                            code: ErrorCode::ScanPanicked,
                        }
                    } else {
                        decode
                            .analysis
                            .worker_failed(track, decode.catalog.as_ref());
                        Measured::Failed { rescan: false }
                    }
                });
                let _ = tx.send(Message::Finished(result));
            });
        match result {
            Ok(thread) => {
                self.active = Some(Active {
                    track,
                    lane,
                    started: None,
                    progress,
                    cancel,
                    thread,
                    _claim: claim,
                })
            }
            Err(error) => {
                self.error(ContractError::failed(
                    ErrorCode::Io,
                    format!("cannot start loudness decode: {error}"),
                ));
                if let Some((_, version)) = self.manual_ready.front()
                    && lane == Lane::Manual
                {
                    self.finish(
                        track,
                        lane,
                        Measured::ManualFailure {
                            version: version.clone(),
                            code: ErrorCode::Io,
                        },
                        now,
                    );
                } else {
                    self.analysis.worker_failed(track, self.catalog.as_ref());
                    self.schedule_retry(now, false);
                }
                self.smart.retain(|t| *t != track);
            }
        }
    }

    fn start_tap(&mut self, job: Arc<TapJob>, input: mpmp_engine::LoudnessTapInput, claim: Claim) {
        let track = job.track;
        let stop = input.stop_handle();
        let catalog = Arc::clone(&self.catalog);
        let tx = self.tx.clone();
        match std::thread::Builder::new()
            .name("core-loudness-tap".into())
            .spawn(move || {
                background_priority();
                let album = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    job.measure(catalog.as_ref(), input)
                })) {
                    Ok(Ok(album)) => album,
                    Ok(Err(code)) => {
                        tracing::debug!(track = track.0, ?code, "playback loudness tap");
                        None
                    }
                    Err(_) => {
                        tracing::warn!(track = track.0, "playback loudness meter panicked");
                        None
                    }
                };
                let _ = tx.send(Message::TapFinished(track, album));
            }) {
            Ok(thread) => {
                self.taps.insert(
                    track,
                    ActiveTap {
                        thread,
                        claim,
                        stop,
                    },
                );
            }
            Err(error) => {
                self.takeovers.remove(&track);
                tracing::warn!(track = track.0, %error, "cannot start playback loudness meter");
            }
        }
    }

    fn note_saved(&mut self, track: TrackId, album: AlbumKey, now: Instant) {
        self.saved.insert(track);
        self.albums.insert(album);
        self.saved_at.get_or_insert(now + ANNOUNCE);
        self.request_rebuild(now);
    }

    fn aggregate_one(&mut self) {
        if let Some(album) = self.albums.pop_first() {
            match aggregate(self.catalog.as_ref(), &album) {
                Ok((tracks, false)) if !tracks.is_empty() => {
                    self.saved.extend(tracks);
                    self.saved_at
                        .get_or_insert(self.analysis.clock.now() + ANNOUNCE);
                }
                Ok((tracks, true)) => {
                    let now = self.analysis.clock.now();
                    self.saved.extend(tracks);
                    self.saved_at.get_or_insert(now + ANNOUNCE);
                    self.request_rebuild(now);
                    if self.options.automatic && self.options.policy == LoudnessPolicy::OnImport {
                        self.library_at = Some(now);
                    }
                }
                Ok(_) => {}
                Err(error) => self.error(error),
            }
        } else if let Some(after) = self.repair_after.take() {
            match self.catalog.loudness_albums_to_rebuild(&after, 32) {
                Ok(albums) if !albums.is_empty() => {
                    self.repair_after = albums.last().map(|album| album.as_str().to_owned());
                    self.albums.extend(albums);
                }
                Ok(_) => {}
                Err(error) => self.error(error),
            }
        }
    }

    fn flush_saved(&mut self) {
        self.saved_at = None;
        if !self.saved.is_empty() {
            let tracks = std::mem::take(&mut self.saved).into_iter().collect();
            let _ = self.actor.send(Msg::LoudnessChanged(tracks));
        }
    }

    fn log_manual_idle(&mut self) {
        let reason = if self.active.as_ref().is_some_and(|job| {
            job.lane == Lane::Manual && job.started.is_some() && !job.cancel.load(Ordering::Relaxed)
        }) {
            None
        } else {
            Some(match self.manual_head {
                Ok(_) | Err(ManualIdleReason::NoEligibleTracks)
                    if self.rescan_wait_until.is_some() =>
                {
                    ManualIdleReason::WaitingForRescan
                }
                Ok(_) => ManualIdleReason::WaitingForDecoder,
                Err(reason) => reason,
            })
        };
        if self.manual_idle_reason != reason {
            self.manual_idle_reason = reason;
            if let Some(reason) = reason {
                tracing::info!(
                    ?reason,
                    remaining = self.lane.remaining,
                    done = self.lane.done,
                    retry_scheduled = self.retry_at.is_some(),
                    "manual loudness lane idle"
                );
            }
        }
    }

    fn notify(&mut self) {
        let manual = self.active.as_ref().filter(|a| {
            a.lane == Lane::Manual && a.started.is_some() && !a.cancel.load(Ordering::Relaxed)
        });
        let reason = self.device.pause;
        let (state, waiting_for) = if reason.is_some() {
            (LoudnessLaneState::Paused, None)
        } else if self.lane.remaining == 0 {
            (LoudnessLaneState::Idle, None)
        } else if manual.is_some() {
            (LoudnessLaneState::Running, None)
        } else {
            let wait = match self.manual_head {
                Err(ManualIdleReason::TapOwned) => LoudnessWait::Playback,
                Err(ManualIdleReason::WaitingForTapCheckpoint) => LoudnessWait::Checkpoint,
                Err(ManualIdleReason::WaitingForAccess) => LoudnessWait::Access,
                Err(ManualIdleReason::WaitingForRescan) => LoudnessWait::Rescan,
                _ if self.rescan_wait_until.is_some() => LoudnessWait::Rescan,
                Ok(_) => LoudnessWait::Decoder,
                _ => LoudnessWait::Retry,
            };
            (LoudnessLaneState::Waiting, Some(wait))
        };
        let status = LoudnessQueueStatus {
            state,
            reason,
            waiting_for,
            next_check_at_ms: waiting_for
                .map(|_| display_deadline(unix_ms(), self.analysis.clock.now(), self.next_check())),
            deferred: self.lane.deferred,
            remaining: self.lane.remaining,
            done: self.lane.done,
            total: self.lane.done + self.lane.remaining,
            current_track: manual.map(|a| a.track),
            fraction: manual.and_then(|a| a.progress().fraction()),
        };
        // Publish natural completions independently of the progress throttle.
        // Another enqueue in the same 100 ms window must not replace this event.
        if let Some(total) = self.finished_total.take() {
            self.queue_at = None;
            let manual = LoudnessQueueStatus {
                state: if reason.is_some() {
                    LoudnessLaneState::Paused
                } else {
                    LoudnessLaneState::Idle
                },
                reason,
                done: total,
                deferred: self.lane.deferred,
                total,
                ..Default::default()
            };
            self.status.store(Arc::new(status));
            let _ = self.actor.send(Msg::LoudnessQueueChanged { manual });
        } else if **self.status.load() != status {
            self.status.store(Arc::new(status));
            let now = self.analysis.clock.now();
            self.queue_at.get_or_insert(now + ANNOUNCE);
        }
    }

    fn flush_queue(&mut self) {
        if self.queue_at.take().is_some() {
            let manual = (**self.status.load()).clone();
            let _ = self.actor.send(Msg::LoudnessQueueChanged { manual });
        }
    }

    fn error(&self, error: ContractError) {
        tracing::warn!(%error, "loudness scheduler");
        let _ = self.actor.send(Msg::Failure(error));
    }
}

/// Project progress onto the live database lane. An out-of-band queue
/// deletion must be visible even before the next scheduler message.
pub(crate) fn project_status(
    mut status: LoudnessQueueStatus,
    lane: &mpmp_library::LoudnessLane,
) -> LoudnessQueueStatus {
    status.deferred = lane.deferred;
    status.remaining = lane.remaining;
    status.done = lane.done;
    status.total = lane.remaining + lane.done;
    status.reason = lane.pause_reason.as_deref().and_then(saved_pause);
    if status.reason.is_some() || lane.remaining == 0 {
        status.state = if status.reason.is_some() {
            LoudnessLaneState::Paused
        } else {
            LoudnessLaneState::Idle
        };
        status.current_track = None;
        status.fraction = None;
        status.waiting_for = None;
        status.next_check_at_ms = None;
    } else if matches!(
        status.state,
        LoudnessLaneState::Idle | LoudnessLaneState::Paused
    ) {
        status.state = LoudnessLaneState::Waiting;
        status.waiting_for = Some(LoudnessWait::Retry);
        status.next_check_at_ms = Some(unix_ms() + CHECK_INTERVAL.as_millis() as u64);
    }
    status
}

pub(crate) fn display_deadline(wall_ms: u64, now: Instant, deadline: Instant) -> u64 {
    wall_ms.saturating_add(deadline.saturating_duration_since(now).as_millis() as u64)
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn to_library(tracks: &[TrackId]) -> Vec<mpmp_library::TrackId> {
    tracks.iter().map(|t| mpmp_library::TrackId(t.0)).collect()
}

fn compose(sources: [Vec<TrackId>; 5], current: Option<TrackId>) -> Vec<TrackId> {
    let mut sources = sources.map(Vec::into_iter);
    let mut result = Vec::with_capacity(MAX_QUEUE);
    let mut seen: HashSet<_> = current.into_iter().collect();
    let mut take = |source: &mut std::vec::IntoIter<TrackId>, quota| -> bool {
        for track in source.filter(|&t| seen.insert(t)).take(quota) {
            result.push(track);
            if result.len() == MAX_QUEUE {
                return true;
            }
        }
        false
    };
    take(&mut sources[0], 2);
    loop {
        if sources.iter().all(|tracks| tracks.len() == 0) {
            break;
        }
        for (tracks, weight) in sources.iter_mut().zip([3, 3, 3, 2, 1]) {
            if take(tracks, weight) {
                return result;
            }
        }
    }
    result
}

fn background_priority() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: On Linux PRIO_PROCESS with id zero selects the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    #[cfg(target_os = "windows")]
    // SAFETY: GetCurrentThread returns a pseudo-handle for this thread.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: This sets the QoS class of the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracks(ids: std::ops::Range<i64>) -> Vec<TrackId> {
        ids.map(TrackId).collect()
    }

    #[test]
    fn priority_takes_two_from_a_then_weighted_rounds_and_skips_duplicates() {
        let queue = compose(
            [
                tracks(0..8),
                tracks(3..12),
                tracks(20..25),
                tracks(30..35),
                tracks(40..45),
            ],
            Some(TrackId(0)),
        );
        assert_eq!(
            queue.into_iter().map(|t| t.0).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6, 7, 8, 20, 21, 22, 30, 31, 40, 9, 10]
        );
        assert_eq!(
            compose([vec![], vec![], vec![], vec![], tracks(40..45)], None),
            tracks(40..45)
        );
        assert!(compose(Default::default(), None).is_empty());
    }

    #[test]
    fn tiers_gate_actual_playback_and_thermal() {
        let rates = LoudnessRates::default();
        let mut d = Device::default();
        let stopped = Playback::default();
        let playing = Playback {
            playing: true,
            ..Default::default()
        };
        let paused = Playback {
            paused: true,
            ..Default::default()
        };
        assert_eq!(d.rate(&playing, rates), Some(10.0));
        assert_eq!(d.rate(&stopped, rates), None);
        assert_eq!(d.rate(&paused, rates), None);
        d.conditions(DevicePower::Charging, DeviceThermal::Normal);
        assert_eq!(d.rate(&stopped, rates), None);
        assert_eq!(d.rate(&playing, rates), Some(25.0));
        assert_eq!(d.rate(&paused, rates), Some(25.0));
        d.conditions(DevicePower::Saver, DeviceThermal::Normal);
        assert_eq!(d.rate(&playing, rates), None);
        d.conditions(DevicePower::Charging, DeviceThermal::Severe);
        assert_eq!(d.rate(&playing, rates), None);
        assert_eq!(d.rate(&paused, rates), None);
    }

    #[test]
    fn consent_before_the_first_device_report_covers_the_saved_pause() {
        let mut device = Device {
            pause: saved_pause("low_battery"),
            ..Device::default()
        };
        device.overrides = device.resume_overrides();
        device.pause = None;
        device.conditions(DevicePower::Saver, DeviceThermal::Normal);
        assert_eq!(device.effective_pause(), None);
        device.conditions(DevicePower::Normal, DeviceThermal::Normal);
        device.conditions(DevicePower::Saver, DeviceThermal::Normal);
        assert_eq!(device.effective_pause(), saved_pause("power_saver"));
    }

    #[test]
    fn system_pause_and_user_override_follow_saver_and_thermal_episodes() {
        let mut d = Device::default();
        d.conditions(DevicePower::Saver, DeviceThermal::Normal);
        let saver = Some(LoudnessPauseReason::System {
            reason: LoudnessSystemPause::PowerSaver,
        });
        let thermal = Some(LoudnessPauseReason::System {
            reason: LoudnessSystemPause::Thermal,
        });
        assert_eq!(d.effective_pause(), saver);
        d.pause = Some(LoudnessPauseReason::User);
        assert_eq!(d.effective_pause(), Some(LoudnessPauseReason::User));
        d.pause = None;
        d.overrides = d.resume_overrides();
        assert_eq!(d.effective_pause(), None);
        d.conditions(DevicePower::Saver, DeviceThermal::Severe);
        assert_eq!(d.effective_pause(), thermal);
        d.overrides = d.resume_overrides();
        assert_eq!(d.effective_pause(), None);
        d.conditions(DevicePower::Charging, DeviceThermal::Severe);
        assert_eq!(d.effective_pause(), None);
        assert_eq!(
            d.rate(
                &Playback {
                    playing: true,
                    ..Default::default()
                },
                LoudnessRates::default(),
            ),
            None
        );
        d.conditions(DevicePower::Saver, DeviceThermal::Severe);
        assert_eq!(d.effective_pause(), saver);
        d.overrides = d.resume_overrides();
        assert_eq!(d.effective_pause(), None);
        d.conditions(DevicePower::Saver, DeviceThermal::Normal);
        assert_eq!(d.effective_pause(), None);
        d.conditions(DevicePower::Saver, DeviceThermal::Severe);
        assert_eq!(d.effective_pause(), thermal);
        d.conditions(DevicePower::Normal, DeviceThermal::Normal);
        assert_eq!(d.effective_pause(), None);
        d.conditions(DevicePower::Saver, DeviceThermal::Normal);
        assert_eq!(d.effective_pause(), saver);
        d.pause = Some(LoudnessPauseReason::User);
        d.conditions(DevicePower::Charging, DeviceThermal::Normal);
        assert_eq!(d.effective_pause(), Some(LoudnessPauseReason::User));
    }

    #[test]
    fn preemption_threshold_uses_remaining_frames_and_current_pace() {
        let known = Progress {
            frames: 44100,
            total: Some(44100 * 12),
            sample_rate: 44100,
            ..Default::default()
        };
        assert!(!known.nearly_finished(10.0));
        assert!(known.nearly_finished(25.0));
        let unknown = Progress {
            total: None,
            ..known
        };
        assert!(!unknown.nearly_finished(25.0));
        assert!(
            !Progress {
                total: Some(44100 * 11),
                ..known
            }
            .nearly_finished(10.0)
        );
    }
}

#[cfg(all(test, feature = "desktop-fs"))]
mod queue_tests;
