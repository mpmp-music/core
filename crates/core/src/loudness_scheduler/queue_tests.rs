//! Exercise the real scheduler thread with deterministic catalog and clock races.
use super::*;
use crate::{LoudnessClock, catalog};
use mpmp_engine::wait_until;
use std::sync::atomic::AtomicUsize;

const TIMEOUT: Duration = Duration::from_secs(5);
const BACKOFF: Duration = Duration::from_secs(30);

struct Clock(Mutex<Instant>);
impl LoudnessClock for Clock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
    fn sleep_until(&self, _: Instant, _: &AtomicBool) {
        unreachable!()
    }
}

// One queued CUE without a sample rate. It needs no physical decoder to
// reach the failure commit, but still takes the shared decoder gate.
struct Queue {
    clock: Arc<Clock>,
    first_read_error: AtomicBool,
    unconfirmed: AtomicBool,
    grant_checks: AtomicUsize,
    paused: AtomicBool,
    system_pause: AtomicBool,
    thermal_pause: AtomicBool,
    overrides: Mutex<LoudnessOverrides>,
    source_error: AtomicBool,
    version: AtomicUsize,
    conflict: AtomicBool,
    deferred: AtomicBool,
    attempts: AtomicUsize,
    write_error: AtomicBool,
    stamp: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    manual_queries: AtomicUsize,
    smart_queries: AtomicUsize,
    stored: AtomicBool,
    drained: AtomicBool,
    commit: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

impl Queue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            clock: Arc::new(Clock(Mutex::new(Instant::now()))),
            first_read_error: false.into(),
            unconfirmed: false.into(),
            grant_checks: 0.into(),
            paused: false.into(),
            system_pause: false.into(),
            thermal_pause: false.into(),
            overrides: Mutex::default(),
            source_error: false.into(),
            version: 1.into(),
            conflict: false.into(),
            deferred: false.into(),
            attempts: 0.into(),
            write_error: false.into(),
            stamp: Mutex::default(),
            manual_queries: 0.into(),
            smart_queries: 0.into(),
            stored: false.into(),
            drained: false.into(),
            commit: Mutex::default(),
        })
    }

    fn scheduler(self: &Arc<Self>) -> Scheduler {
        Scheduler::new(
            Arc::new(mpmp_media_io::FileResolver),
            self.clone(),
            unbounded().0,
            Arc::new(Analysis::with_clock(BACKOFF, self.clock.clone())),
            Arc::new(false.into()),
            Options {
                grant_retry: CHECK_INTERVAL,
                automatic: true,
                exclude_tags: true,
                rates: Default::default(),
                policy: LoudnessPolicy::Smart,
            },
        )
    }

    fn worker(self: &Arc<Self>, analysis: Arc<Analysis>) -> (LoudnessWorker, Receiver<Msg>) {
        let (actor, rx) = unbounded();
        let worker = LoudnessWorker::new(
            Arc::new(mpmp_media_io::FileResolver),
            self.clone(),
            actor,
            analysis,
            Arc::new(AtomicBool::new(false)),
            Options {
                grant_retry: CHECK_INTERVAL,
                automatic: true,
                exclude_tags: true,
                rates: Default::default(),
                policy: LoudnessPolicy::Smart,
            },
        )
        .unwrap();
        (worker, rx)
    }
}

impl catalog::Browse for Queue {
    fn tracks(&self, _: &[TrackId]) -> Result<Vec<TrackInfo>, ContractError> {
        Ok(vec![])
    }
    fn uri_of(&self, _: TrackId) -> Result<Option<MediaUri>, ContractError> {
        Ok(Some(MediaUri::new("content://provider/document/song")))
    }
    fn context_tracks(&self, _: &PlayContext) -> Result<Vec<TrackId>, ContractError> {
        Ok(vec![])
    }
    fn query(&self, _: &Query) -> QueryResult {
        QueryResult::Unknown
    }
}
impl catalog::Playlists for Queue {}
impl catalog::LibraryRoots for Queue {}
impl catalog::Actions for Queue {}
impl catalog::CatalogChecks for Queue {}
impl catalog::AgentPermissions for Queue {}
impl catalog::MediaResources for Queue {}
impl catalog::TagsAndCovers for Queue {}
impl catalog::PlaybackHistory for Queue {
    fn record_play(&self, _: catalog::PlayRecord) {}
}

impl catalog::Loudness for Queue {
    fn loudness_lane(&self) -> Result<mpmp_library::LoudnessLane, ContractError> {
        if self.first_read_error.swap(false, Ordering::SeqCst) {
            return Err(ContractError::failed(
                ErrorCode::Db,
                "injected first read failure",
            ));
        }
        Ok(mpmp_library::LoudnessLane {
            remaining: u64::from(!self.drained.load(Ordering::SeqCst)),
            pause_reason: self
                .paused
                .load(Ordering::SeqCst)
                .then(|| "user".into())
                .or_else(|| {
                    self.system_pause
                        .load(Ordering::SeqCst)
                        .then(|| "power_saver".into())
                })
                .or_else(|| {
                    self.thermal_pause
                        .load(Ordering::SeqCst)
                        .then(|| "thermal".into())
                }),
            overrides: *self.overrides.lock().unwrap(),
            deferred: u64::from(self.deferred.load(Ordering::SeqCst)),
            ..Default::default()
        })
    }
    fn pending_root_grants(&self) -> bool {
        self.unconfirmed.load(Ordering::SeqCst)
    }
    fn retry_root_grants(&self) -> Result<Vec<RootId>, ContractError> {
        self.grant_checks.fetch_add(1, Ordering::SeqCst);
        Ok(vec![])
    }
    fn loudness_queue_entries(
        &self,
    ) -> Result<Vec<mpmp_library::LoudnessQueueEntry>, ContractError> {
        self.manual_queries.fetch_add(1, Ordering::SeqCst);
        Ok(vec![mpmp_library::LoudnessQueueEntry {
            root: mpmp_library::RootId(1),
            track: mpmp_library::TrackId(1),
            version: format!("v{}", self.version.load(Ordering::SeqCst)),
            ready: true,
            released: self.pending_root_grants(),
            user: true,
            retry: None,
        }])
    }
    fn loudness_candidates(
        &self,
        source: LoudnessCandidates<'_>,
        _: usize,
        _: Option<TrackId>,
        _: bool,
        deferred: &str,
    ) -> Result<Vec<TrackId>, ContractError> {
        match source {
            LoudnessCandidates::Manual { .. } => {
                self.manual_queries.fetch_add(1, Ordering::SeqCst);
                if deferred == "[]" {
                    return Ok(vec![TrackId(1)]);
                }
            }
            LoudnessCandidates::Queue(_)
                if self.smart_queries.fetch_add(1, Ordering::SeqCst) == 0 && deferred != "[]" =>
            {
                *self.clock.0.lock().unwrap() += BACKOFF;
            }
            _ => {}
        }
        Ok(vec![])
    }
    fn loudness_source(
        &self,
        _: TrackId,
    ) -> Result<Option<mpmp_library::LoudnessSource>, ContractError> {
        if self.source_error.load(Ordering::SeqCst) {
            return Err(ContractError::failed(
                ErrorCode::Db,
                "injected source read error",
            ));
        }
        Ok(Some(mpmp_library::LoudnessSource {
            retrying: false,
            root: mpmp_library::RootId(1),
            version: format!("v{}", self.version.load(Ordering::SeqCst)),
            audio: mpmp_library::FileVersion {
                size: 10,
                mtime_ms: 20,
            },
            audio_path: "song".into(),
            sidecar: None,
            album: AlbumKey("album".into()),
            cue_missing_rate: true,
            failed: false,
        }))
    }
    fn loudness_file_stamp(
        &self,
        path: &std::path::Path,
    ) -> mpmp_storage::StorageResult<mpmp_storage::FileStamp> {
        if let Some((entered, release)) = self.stamp.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv_timeout(TIMEOUT).unwrap();
        }
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let mtime = if self.conflict.load(Ordering::SeqCst) {
            21
        } else {
            20
        };
        Ok(mpmp_storage::FileStamp::provider(
            path.to_owned(),
            10,
            mtime,
        ))
    }
    fn store_loudness_failure(
        &self,
        _: TrackId,
        _: String,
        code: ErrorCode,
        detail: String,
    ) -> Result<bool, ContractError> {
        assert_eq!(code, ErrorCode::CorruptData);
        assert_eq!(detail, "CUE missing sample rate");
        if let Some((entered, release)) = self.commit.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv_timeout(TIMEOUT).unwrap();
        }
        self.stored.store(true, Ordering::SeqCst);
        Ok(true)
    }
    fn pause_loudness_lane(
        &self,
        reason: Option<&'static str>,
        overrides: LoudnessOverrides,
    ) -> Result<(), ContractError> {
        if self.write_error.swap(false, Ordering::SeqCst) {
            return Err(ContractError::failed(
                ErrorCode::Db,
                "injected pause write failure",
            ));
        }
        *self.overrides.lock().unwrap() = overrides;
        self.thermal_pause
            .store(reason == Some("thermal"), Ordering::SeqCst);
        self.system_pause
            .store(reason == Some("power_saver"), Ordering::SeqCst);
        self.paused.store(reason == Some("user"), Ordering::SeqCst);
        Ok(())
    }
    fn clear_loudness_lane(&self) -> Result<bool, ContractError> {
        self.drained.store(true, Ordering::SeqCst);
        self.first_read_error.store(true, Ordering::SeqCst);
        Ok(true)
    }
    fn enqueue_loudness(
        &self,
        _: LoudnessEnqueue,
        _: Vec<TrackId>,
        _: bool,
        _: Option<LoudnessOverrides>,
    ) -> Result<mpmp_library::LoudnessEnqueueResult, ContractError> {
        self.drained.store(false, Ordering::SeqCst);
        self.first_read_error.store(true, Ordering::SeqCst);
        Ok(mpmp_library::LoudnessEnqueueResult {
            changed: true,
            ..Default::default()
        })
    }
    fn reconcile_loudness_lane(
        &self,
        _: Option<TrackId>,
        expired: Vec<(mpmp_library::TrackId, String)>,
    ) -> Result<(mpmp_library::LoudnessLane, Option<u64>), ContractError> {
        let deferred = expired
            .iter()
            .any(|(_, version)| *version == format!("v{}", self.version.load(Ordering::SeqCst)));
        if deferred {
            self.deferred.store(true, Ordering::SeqCst);
        }
        let finished = ((deferred || self.stored.load(Ordering::SeqCst))
            && !self.drained.swap(true, Ordering::SeqCst))
        .then_some(1);
        Ok((self.loudness_lane()?, finished))
    }
}

#[test]
fn smart_query_crossing_a_manual_deadline_cannot_swallow_the_wakeup() {
    let queue = Queue::new();
    let mut s = queue.scheduler();
    // Seed independent failures in the two lanes with the same deadline.
    s.analysis.worker_failed(TrackId(2), queue.as_ref());
    s.manual_budget
        .record(&s.analysis, TrackId(1), "v1", ErrorCode::Io);
    s.receive(Message::Library);
    s.tick(queue.clock.now());
    assert_eq!(s.status.load().waiting_for, Some(LoudnessWait::Retry));
    *queue.clock.0.lock().unwrap() += REBUILD;
    s.tick(queue.clock.now());
    assert!(s.next_wake(queue.clock.now()) <= queue.clock.now());
    s.tick(queue.clock.now());
    finish_worker(&mut s);
    s.tick(queue.clock.now());
    assert_eq!(s.status.load().remaining, 0);
    assert!(queue.smart_queries.load(Ordering::SeqCst) >= 2);
    assert!(queue.drained.load(Ordering::SeqCst));
}

#[test]
fn failed_first_read_recovers_the_saved_pause_before_selecting_a_head() {
    let queue = Queue::new();
    queue.paused.store(true, Ordering::SeqCst);
    queue.first_read_error.store(true, Ordering::SeqCst);
    let (worker, events) = queue.worker(Arc::new(Analysis::new(BACKOFF)));
    assert!(matches!(events.recv_timeout(TIMEOUT), Ok(Msg::Failure(e)) if e.code == ErrorCode::Db));
    worker.library_changed();
    assert!(wait_until(TIMEOUT, || worker.status.load().state
        == LoudnessLaneState::Paused));
    assert_eq!(worker.status.load().reason, Some(LoudnessPauseReason::User));
    assert_eq!(worker.status.load().remaining, 1);
    assert_eq!(queue.manual_queries.load(Ordering::SeqCst), 0);
    assert!(!queue.stored.load(Ordering::SeqCst));
}

#[test]
fn shared_decoder_gate_reports_waiting_until_acquired() {
    let queue = Queue::new();
    let analysis = Arc::new(Analysis::new(BACKOFF));
    let gate = analysis.gate.lock().unwrap();
    let (worker, _events) = queue.worker(analysis.clone());
    worker
        .control(Control::Policy(LoudnessPolicy::Off))
        .unwrap();
    let waiting = worker.status.load_full();
    drop(gate);
    assert_eq!(waiting.state, LoudnessLaneState::Waiting);
    assert_eq!(waiting.waiting_for, Some(LoudnessWait::Decoder));
    assert_eq!(waiting.current_track, None);
    assert!(wait_until(TIMEOUT, || worker.status.load().remaining == 0));
}

#[test]
fn pause_after_final_commit_admission_survives_the_completion_event() {
    let queue = Queue::new();
    let (enter, entered) = bounded(1);
    let (release, released) = bounded(1);
    *queue.commit.lock().unwrap() = Some((enter, released));
    let (worker, events) = queue.worker(Arc::new(Analysis::new(BACKOFF)));
    entered.recv_timeout(TIMEOUT).unwrap();
    worker.control(Control::Pause).unwrap();
    release.send(()).unwrap();
    let until = Instant::now() + TIMEOUT;
    loop {
        if let Msg::LoudnessQueueChanged { manual } = events.recv_deadline(until).unwrap()
            && manual.done == 1
        {
            assert_eq!((manual.total, manual.remaining), (1, 0));
            assert_eq!(manual.state, LoudnessLaneState::Paused);
            assert_eq!(manual.reason, Some(LoudnessPauseReason::User));
            assert_eq!(worker.status.load().reason, manual.reason);
            break;
        }
    }
}

fn command(scheduler: &mut Scheduler, control: Control) -> bool {
    let (reply, result) = bounded(1);
    scheduler.receive(Message::Control(control, reply));
    result.recv_timeout(TIMEOUT).unwrap().unwrap()
}

fn finish_worker(scheduler: &mut Scheduler) {
    while scheduler.active.is_some() {
        let message = scheduler.rx.recv_timeout(TIMEOUT).unwrap();
        scheduler.receive(message);
    }
}

#[test]
fn grant_checks_back_off_independently_of_early_wakes_and_stop_after_confirmation() {
    let queue = Queue::new();
    queue.unconfirmed.store(true, Ordering::SeqCst);
    let mut s = queue.scheduler();
    s.tick(queue.clock.now());
    for (count, seconds) in [60, 120, 240, 480, 900, 900].into_iter().enumerate() {
        let due = queue.clock.now() + Duration::from_secs(seconds);
        assert_eq!(s.grant_retry.unwrap().0, due);
        while queue.clock.now() < due {
            let now = queue.clock.now();
            s.refresh_manual();
            s.tick(now);
            assert_eq!(queue.grant_checks.load(Ordering::SeqCst), count);
            assert!(s.active.is_none());
            let status = s.status.load();
            assert_eq!(status.waiting_for, Some(LoudnessWait::Access));
            assert!(status.next_check_at_ms.is_some());
            let wake = s.next_check();
            assert!(wake > now && wake <= (now + CHECK_INTERVAL).min(due));
            *queue.clock.0.lock().unwrap() = wake;
        }
        s.tick(due);
        assert_eq!(queue.grant_checks.load(Ordering::SeqCst), count + 1);
    }
    queue.unconfirmed.store(false, Ordering::SeqCst);
    s.refresh_manual();
    assert!(s.grant_retry.is_none());
    assert_eq!(s.manual_head, Ok(TrackId(1)));
}

#[test]
fn one_device_report_survives_either_a_lane_read_or_pause_write_error() {
    for read in [true, false] {
        let queue = Queue::new();
        queue.system_pause.store(true, Ordering::SeqCst);
        let mut s = queue.scheduler();
        s.tick(queue.clock.now());
        assert_eq!(s.status.load().state, LoudnessLaneState::Paused);
        queue.first_read_error.store(read, Ordering::SeqCst);
        queue.write_error.store(!read, Ordering::SeqCst);
        assert!(command(
            &mut s,
            Control::Device(DevicePower::Normal, DeviceThermal::Normal)
        ));
        assert!(s.recover_at.is_some());
        // No more messages or device reports.
        let wake = s.next_wake(queue.clock.now());
        assert!(wake <= queue.clock.now() + CHECK_INTERVAL);
        *queue.clock.0.lock().unwrap() = wake;
        s.tick(wake);
        assert!(s.active.is_some());
        finish_worker(&mut s);
        s.tick(wake);
        assert!(!queue.system_pause.load(Ordering::SeqCst));
        assert_eq!(s.status.load().remaining, 0);
    }
}

#[test]
fn failed_restore_keeps_policy_and_committed_retry_survives_a_failed_refresh() {
    let queue = Queue::new();
    queue.drained.store(true, Ordering::SeqCst);
    let mut s = queue.scheduler();
    queue.first_read_error.store(true, Ordering::SeqCst);
    s.refresh_manual();
    queue.first_read_error.store(true, Ordering::SeqCst);
    assert!(command(&mut s, Control::Policy(LoudnessPolicy::Off)));
    assert!(!s.restored);
    assert_eq!(s.options.policy, LoudnessPolicy::Off);
    assert!(!s.taps_enabled.load(Ordering::Acquire));
    assert!(command(
        &mut s,
        Control::Enqueue {
            scope: LoudnessScope::RetryFailed,
            user: true
        }
    ));
    assert!(s.recover_at.is_some());
    let wake = s.next_wake(queue.clock.now());
    *queue.clock.0.lock().unwrap() = wake;
    s.tick(wake);
    assert!(s.active.is_some());
    finish_worker(&mut s);
    s.tick(wake);
    assert_eq!(s.status.load().remaining, 0);
    assert_eq!(s.options.policy, LoudnessPolicy::Off);
}

#[test]
fn clear_cancels_nearly_finished_failure_before_the_first_post_commit_read() {
    cancel_before_commit(false);
}

#[test]
fn pause_interrupts_before_a_failed_refresh_can_release_the_commit_barrier() {
    cancel_before_commit(true);
}

fn cancel_before_commit(pause: bool) {
    let queue = Queue::new();
    let mut s = queue.scheduler();
    let (enter, entered) = bounded(1);
    let (release, released) = bounded(1);
    *queue.stamp.lock().unwrap() = Some((enter, released));
    s.tick(queue.clock.now());
    entered.recv_timeout(TIMEOUT).unwrap();
    s.receive(s.rx.recv_timeout(TIMEOUT).unwrap());
    *queue.clock.0.lock().unwrap() += Duration::from_secs(1);
    let active = s.active.as_ref().unwrap();
    *active.progress.lock().unwrap() = Progress {
        start: 0,
        frames: 44100,
        total: Some(44101),
        sample_rate: 44100,
    };
    assert!(active.nearly_finished(queue.clock.now()));
    if pause {
        queue.first_read_error.store(true, Ordering::SeqCst);
        assert!(command(&mut s, Control::Pause));
        assert_eq!(s.status.load().reason, Some(LoudnessPauseReason::User));
        for _ in 0..3 {
            queue.first_read_error.store(true, Ordering::SeqCst);
            *queue.clock.0.lock().unwrap() = s.recover_at.unwrap();
            s.tick(queue.clock.now());
        }
        assert_eq!(s.status.load().remaining, 1);
    } else {
        assert!(command(&mut s, Control::Clear));
        assert_eq!(s.status.load().remaining, 0);
    }
    assert!(s.recover_at.is_some());
    release.send(()).unwrap();
    finish_worker(&mut s);
    assert!(!queue.stored.load(Ordering::SeqCst));
}

// Control the next open while holding the real analysis gate. The scheduler,
// decoder, file-version checks, SQLite queue and commit paths are production code.
#[derive(Default)]
struct Inject(AtomicUsize);
impl SourceResolver for Inject {
    fn resolve(
        &self,
        uri: &MediaUri,
    ) -> Result<mpmp_media_io::ResolvedSource, mpmp_media_io::Error> {
        mpmp_media_io::FileResolver.resolve(uri)
    }
    fn open(
        &self,
        uri: &MediaUri,
    ) -> Result<Arc<dyn mpmp_media_io::ByteSource>, mpmp_media_io::Error> {
        match self.0.load(Ordering::SeqCst) {
            0 => mpmp_media_io::open(self.resolve(uri)?),
            1 => {
                let size = uri.to_file_path().unwrap().metadata().unwrap().len();
                Ok(Arc::new(mpmp_media_io::MemorySource::new(vec![
                    0;
                    size
                        as usize
                ])))
            }
            _ => Err(mpmp_media_io::Error::Io(
                std::io::ErrorKind::TimedOut.into(),
            )),
        }
    }
}

fn assert_snapshot(s: &Scheduler, lib: &mpmp_library::Library) {
    let lane = lib.loudness_lane().unwrap();
    let status = s.status.load();
    assert_eq!(status.remaining, lane.remaining);
    assert_eq!(status.done, lane.done);
    assert_eq!(status.total, lane.done + lane.remaining);
    assert_eq!(status.deferred, lane.deferred);
    if lane.remaining > 0 && lane.pause_reason.is_none() {
        let now = s.analysis.clock.now();
        assert!(s.next_wake(now) <= now + CHECK_INTERVAL);
        if s.active.is_none() {
            assert_eq!(status.state, LoudnessLaneState::Waiting);
            assert!(status.waiting_for.is_some() && status.next_check_at_ms.is_some());
        }
    }
}

// Exercise a real worker and SQLite on both sides of the last cancellation
// check. A permutation of 24 cases covers both kinds of writes at each barrier.
fn commit_interleaving(lib: &Arc<mpmp_library::Library>, conn: &rusqlite::Connection, seed: u64) {
    use crate::loudness_scan::CommitGate;
    let case = (seed * 17 + 13) % 24;
    let after = case & 1 != 0;
    let failure = case & 2 != 0;
    let action = case / 4;
    let id = mpmp_library::TrackId(1);
    assert!(
        lib.enqueue_loudness(LoudnessEnqueue::Tracks(vec![id]), vec![], false)
            .unwrap()
    );
    let resolver = Arc::new(Inject::default());
    resolver.0.store(failure as usize, Ordering::SeqCst);
    let clock = Arc::new(Clock(Mutex::new(Instant::now())));
    let analysis = Arc::new(Analysis::with_clock(BACKOFF, clock.clone()));
    let (enter, entered) = bounded(1);
    let (release, released) = bounded(1);
    *analysis.commit_gate.lock().unwrap() = Some(CommitGate {
        after,
        entered: enter,
        release: released,
    });
    let (actor, events) = unbounded();
    let mut s = Scheduler::new(
        resolver.clone(),
        lib.clone(),
        actor,
        analysis.clone(),
        Arc::new(false.into()),
        Options {
            grant_retry: CHECK_INTERVAL,
            automatic: false,
            exclude_tags: true,
            rates: Default::default(),
            policy: LoudnessPolicy::Off,
        },
    );
    s.refresh_manual();
    s.tick(clock.now());
    assert_snapshot(&s, lib);
    let acquired = s.rx.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(acquired, Message::DecoderAcquired));
    s.receive(acquired);
    s.tick(clock.now());
    entered.recv_timeout(TIMEOUT).unwrap();
    assert_snapshot(&s, lib);
    assert_eq!(s.status.load().state, LoudnessLaneState::Running);
    match action {
        0 => assert!(command(&mut s, Control::Pause)),
        1 => assert!(command(&mut s, Control::Clear)),
        2 => s.active.as_ref().unwrap().interrupt(),
        3 => {
            conn.execute("UPDATE tracks SET sample_rate=48000 WHERE id=1", [])
                .unwrap();
        }
        4 => {
            let table = if failure {
                "track_loudness_failure"
            } else {
                "track_loudness"
            };
            conn.execute_batch(&format!(
                "CREATE TRIGGER reject_result BEFORE INSERT ON {table}
                BEGIN SELECT RAISE(ABORT,'commit failed'); END;"
            ))
            .unwrap();
        }
        _ => {
            let mut stats = b"R128\x01".to_vec();
            stats.resize(8005, 0);
            lib.store_automatic_loudness(vec![mpmp_library::LoudnessUpdate {
                analysis_incomplete: false,
                track: id,
                version: lib.loudness_source(id).unwrap().unwrap().version,
                integrated_lufs: None,
                sample_peak: 0.0,
                statistics: Some(stats),
            }])
            .unwrap();
        }
    }
    s.tick(clock.now());
    assert_snapshot(&s, lib);
    assert_eq!(s.lane.remaining, u64::from(action != 1));
    release.send(()).unwrap();
    let finished = s.rx.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(finished, Message::Finished(_)));
    s.receive(finished);
    let gate = analysis.gate.lock().unwrap();
    s.tick(clock.now());
    assert_snapshot(&s, lib);
    let committed = (action < 3 && after) || action == 5;
    let failed = committed && failure && action != 5;
    let counts = lib.loudness_counts().unwrap();
    assert_eq!(counts.failed, u64::from(failed), "case {case}");
    assert_eq!(
        counts.measured,
        u64::from(committed && !failed),
        "case {case}"
    );
    assert_eq!(
        s.lane.remaining,
        u64::from(!committed && action != 1),
        "case {case}"
    );
    assert_eq!(s.lane.deferred, 0);
    if action == 4 {
        conn.execute_batch("DROP TRIGGER reject_result").unwrap();
        *clock.0.lock().unwrap() = s.recover_at.unwrap();
    }
    if action == 0 {
        assert_eq!(s.status.load().state, LoudnessLaneState::Paused);
        assert!(command(&mut s, Control::Resume));
        assert_snapshot(&s, lib);
    }
    resolver.0.store(0, Ordering::SeqCst);
    s.tick(clock.now());
    assert_snapshot(&s, lib);
    drop(gate);
    while s.active.is_some() {
        let message = s.rx.recv_timeout(TIMEOUT).unwrap();
        s.receive(message);
        s.tick(clock.now());
        assert_snapshot(&s, lib);
    }
    assert_eq!((s.lane.remaining, s.lane.deferred), (0, 0));
    let completions = events
        .try_iter()
        .filter(|e| {
            matches!(e, Msg::LoudnessQueueChanged {manual}
                if manual.total == 1 && manual.done == 1 && manual.remaining == 0)
        })
        .count();
    assert_eq!(completions, usize::from(action != 1), "case {case}");
    conn.execute_batch(
        "DELETE FROM track_loudness; DELETE FROM track_loudness_failure;
        UPDATE tracks SET sample_rate=NULL WHERE id=1",
    )
    .unwrap();
}

type SeededLibrary = (
    mpmp_test_support::TempDir,
    Arc<mpmp_library::Library>,
    rusqlite::Connection,
    mpmp_library::RootId,
);

fn seeded_library() -> SeededLibrary {
    seeded_tracks(6)
}

fn seeded_tracks(count: i64) -> SeededLibrary {
    use mpmp_library::{ActionMeta, Library};
    let dir = mpmp_test_support::TempDir::new().unwrap();
    let db = dir.path().join("library.db");
    let lib = Arc::new(Library::open(&db).unwrap());
    let conn = rusqlite::Connection::open(db).unwrap();
    let music = dir.path().join("music");
    std::fs::create_dir(&music).unwrap();
    let root = lib.add_root(&music, ActionMeta::new("ui")).unwrap().value;
    for id in 1..=count {
        let name = format!("{id}.wav");
        let path = music.join(&name);
        // Keep real decode/commit outcomes cheap across hundreds of attempts.
        let mut wav = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 44100,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for _ in 0..1024 {
            wav.write_sample(0i16).unwrap();
        }
        wav.finalize().unwrap();
        let stamp = lib.loudness_file_stamp(&path).unwrap();
        conn.execute(
            "INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at)
                      VALUES(?1,?2,?3,?4,?5,'album',0,0)",
            rusqlite::params![id, root.0, name, stamp.size as i64, stamp.modified_ms],
        )
        .unwrap();
    }
    conn.execute_batch("CREATE TEMP TABLE original AS SELECT id,size,mtime_ms FROM tracks")
        .unwrap();
    (dir, lib, conn, root)
}

#[test]
fn import_policy_automatically_rechecks_thirty_legacy_decode_errors_once() {
    recheck_legacy_errors(LoudnessPolicy::OnImport);
}

#[test]
fn enabling_import_after_upgrade_rechecks_old_errors_without_another_library_event() {
    recheck_legacy_errors(LoudnessPolicy::Off);
}

fn recheck_legacy_errors(policy: LoudnessPolicy) {
    // One ordinary import while disabled must stay pending on re-enable.
    let ordinary = i64::from(policy == LoudnessPolicy::Off);
    let (_dir, lib, conn, _) = seeded_tracks(30 + ordinary);
    // Reproduce the rows left by the v5 -> v6 migration, including the
    // import signal. No library rescan or explicit enqueue follows.
    for id in 1..=30 {
        let version = lib
            .loudness_source(mpmp_library::TrackId(id))
            .unwrap()
            .unwrap()
            .version;
        conn.execute(
            "INSERT INTO track_loudness_failure(track_id,version,code) VALUES(?1,?2,'decode_error')",
            rusqlite::params![id, version],
        ).unwrap();
    }
    conn.execute(
        "INSERT OR IGNORE INTO loudness_import SELECT id FROM tracks",
        [],
    )
    .unwrap();
    let clock = Arc::new(Clock(Mutex::new(Instant::now())));
    let (actor, _events) = unbounded();
    let resolver = Arc::new(Inject::default());
    let mut s = Scheduler::new(
        resolver.clone(),
        lib.clone(),
        actor,
        Arc::new(Analysis::with_clock(BACKOFF, clock.clone())),
        Arc::new(false.into()),
        Options {
            grant_retry: CHECK_INTERVAL,
            automatic: true,
            exclude_tags: true,
            rates: Default::default(),
            policy,
        },
    );
    s.receive(Message::Library);
    if policy == LoudnessPolicy::Off {
        s.tick(clock.now());
        assert!(s.active.is_none());
        assert_eq!(lib.loudness_lane().unwrap().remaining, 0);
        assert!(
            s.control(Control::Policy(LoudnessPolicy::OnImport), clock.now())
                .unwrap()
        );
    }
    let mut attempted = HashSet::new();
    for i in 0..30 {
        resolver.0.store(usize::from(i == 0), Ordering::SeqCst);
        s.tick(clock.now());
        assert!(attempted.insert(s.active.as_ref().unwrap().track));
        finish_worker(&mut s);
    }
    s.receive(Message::Library);
    s.tick(clock.now());
    assert!(s.active.is_none());
    let (counts, lane) = lib.loudness_status_for(true).unwrap();
    assert_eq!(
        (counts.measured, counts.failed, counts.pending),
        (29, 1, ordinary as u64)
    );
    assert_eq!(lane.remaining, 0);
    assert!(counts.failures[0].detail.is_some());
}

#[test]
fn retry_thirty_failures_then_clear_after_ten_fail_again() {
    clear_retry_after_ten(0);
}

#[test]
fn retry_thirty_failures_then_clear_after_three_successes_and_seven_failures() {
    clear_retry_after_ten(3);
}

fn clear_retry_after_ten(successes: u64) {
    let (_dir, lib, _conn, _) = seeded_tracks(30);
    for id in 1..=30 {
        let track = mpmp_library::TrackId(id);
        let version = lib.loudness_source(track).unwrap().unwrap().version;
        assert!(
            lib.store_loudness_failure_with_detail(
                track,
                version,
                "decode_error".into(),
                "previous failure".into(),
            )
            .unwrap()
        );
    }
    let resolver = Arc::new(Inject::default());
    let clock = Arc::new(Clock(Mutex::new(Instant::now())));
    let (actor, _events) = unbounded();
    let mut s = Scheduler::new(
        resolver.clone(),
        lib.clone(),
        actor,
        Arc::new(Analysis::with_clock(BACKOFF, clock.clone())),
        Arc::new(false.into()),
        Options {
            grant_retry: CHECK_INTERVAL,
            automatic: false,
            exclude_tags: true,
            rates: Default::default(),
            policy: LoudnessPolicy::Off,
        },
    );
    let check = |measured, done, remaining, retrying| {
        let (c, lane) = lib.loudness_status_for(true).unwrap();
        assert_eq!((lane.done, lane.remaining), (done, remaining));
        assert_eq!((c.measured, c.failed), (measured, 30 - measured));
        assert_eq!(
            (
                c.pending,
                c.partial,
                c.tagged,
                c.batch_pending,
                c.outside_queue
            ),
            (0, 0, 0, 0, 0)
        );
        assert_eq!(c.failures.len() as u64, c.failed);
        assert_eq!(c.failures.iter().filter(|f| f.retrying).count(), retrying);
        c.failures
    };
    let before = check(0, 0, 0, 0);
    assert!(
        s.control(
            Control::Enqueue {
                scope: LoudnessScope::RetryFailed,
                user: true
            },
            clock.now()
        )
        .unwrap()
    );
    s.refresh_manual();
    check(0, 0, 30, 30);
    for done in 1..=10 {
        resolver
            .0
            .store(usize::from(done > successes), Ordering::SeqCst);
        s.tick(clock.now());
        assert_eq!(s.active.as_ref().unwrap().track, TrackId(done as i64));
        finish_worker(&mut s);
        // Full reconciliation must not mistake the old failures for new outcomes.
        s.refresh_manual();
        check(done.min(successes), done, 30 - done, (30 - done) as usize);
    }
    if successes > 0 {
        assert!(command(&mut s, Control::Pause));
        check(successes, 10, 20, 0);
    }
    assert!(command(&mut s, Control::Clear));
    assert_snapshot(&s, &lib);
    let after = check(successes, 0, 0, 0);
    assert_eq!(after[10 - successes as usize..], before[10..]);
    for failure in &after[..10 - successes as usize] {
        assert_ne!(failure.detail.as_deref(), Some("previous failure"));
        assert!(failure.failed_at_ms.is_some());
    }
}

#[test]
fn restarting_the_scheduler_before_each_attempt_still_defers_on_the_fifth() {
    let (_dir, lib, conn, _root) = seeded_library();
    let id = mpmp_library::TrackId(1);
    lib.enqueue_loudness(LoudnessEnqueue::Tracks(vec![id]), vec![], false)
        .unwrap();
    for attempt in 1..=5 {
        let clock = Arc::new(Clock(Mutex::new(Instant::now())));
        let (actor, _events) = unbounded();
        let mut s = Scheduler::new(
            Arc::new(Inject(AtomicUsize::new(2))),
            lib.clone(),
            actor,
            Arc::new(Analysis::with_clock(BACKOFF, clock.clone())),
            Arc::new(false.into()),
            Options {
                grant_retry: CHECK_INTERVAL,
                automatic: false,
                exclude_tags: true,
                rates: Default::default(),
                policy: LoudnessPolicy::Off,
            },
        );
        s.refresh_manual();
        if attempt > 1 {
            let at = s.retry_at.unwrap();
            assert!(at > clock.now());
            *clock.0.lock().unwrap() = at;
        }
        if attempt == 3 {
            conn.execute_batch(
                "CREATE TRIGGER reject_budget BEFORE INSERT ON loudness_queue_retry
                BEGIN SELECT RAISE(ABORT,'temporary failure'); END;",
            )
            .unwrap();
        }
        s.tick(clock.now());
        assert!(s.active.is_some());
        finish_worker(&mut s);
        if attempt == 3 {
            conn.execute_batch("DROP TRIGGER reject_budget").unwrap();
            *clock.0.lock().unwrap() = s.recover_at.unwrap();
        }
        s.tick(clock.now());
        assert_snapshot(&s, &lib);
        assert!(s.active.is_none());
        if attempt < 5 {
            assert_eq!(
                lib.loudness_queue_entries().unwrap()[0]
                    .retry
                    .unwrap()
                    .attempts,
                attempt
            );
        } else {
            assert_eq!((s.lane.remaining, s.lane.deferred), (0, 1));
            assert_eq!(lib.loudness_counts().unwrap().failed, 0);
        }
    }
}

#[test]
fn seeded_queues_always_have_work_or_a_bounded_wake_and_eventually_drain() {
    let (_dir, lib, conn, root) = seeded_library();
    let mut coverage = [0; 11];
    let mut outcomes = [0; 4];
    let (mut db_errors, mut cancellations, mut external_writes) = (0, 0, 0);
    let mut checked_deadlines = 0;
    for seed in 1..=64u64 {
        let mut rng = seed;
        let mut draw = |n: u64| {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            (rng >> 32) % n
        };
        lib.resume_root(root).unwrap();
        lib.pause_loudness_lane(None, Default::default()).unwrap();
        conn.execute_batch(
            "DELETE FROM track_loudness; DELETE FROM track_loudness_failure;
            UPDATE tracks SET (size,mtime_ms)=(SELECT size,mtime_ms FROM original WHERE \
            id=tracks.id)",
        )
        .unwrap();
        commit_interleaving(&lib, &conn, seed);
        let mut attempts = std::collections::HashMap::new();
        let mut deadlines = std::collections::HashMap::new();
        let count = 3 + draw(4);
        let tracks = (1..=count)
            .map(|id| mpmp_library::TrackId(id as i64))
            .collect();
        assert!(
            lib.enqueue_loudness(LoudnessEnqueue::Tracks(tracks), vec![], false)
                .unwrap()
        );
        let resolver = Arc::new(Inject::default());
        let clock = Arc::new(Clock(Mutex::new(Instant::now())));
        let analysis = Arc::new(Analysis::with_clock(BACKOFF, clock.clone()));
        let (actor, _events) = unbounded();
        let mut s = Scheduler::new(
            resolver.clone(),
            lib.clone(),
            actor,
            analysis.clone(),
            Arc::new(false.into()),
            Options {
                grant_retry: CHECK_INTERVAL,
                automatic: false,
                exclude_tags: true,
                rates: Default::default(),
                policy: LoudnessPolicy::Off,
            },
        );
        s.refresh_manual();
        // Inject disturbances for 24 steps. Then restore grants and resume
        // once. No external event (even ScanFinished) is required thereafter.
        for step in 0..192 {
            let action = if step < 24 { draw(11) as usize } else { 0 };
            coverage[action] += 1;
            let entries = lib.loudness_queue_entries().unwrap();
            if entries.is_empty() {
                s.tick(clock.now());
                assert_eq!(s.status.load().remaining, 0);
                assert!(s.active.is_none());
                break;
            }
            let id = entries[draw(entries.len() as u64) as usize].track;
            if step == 24 {
                lib.resume_root(root).unwrap();
                s.control(Control::Resume, clock.now()).unwrap();
            }
            match action {
                1 => {
                    lib.release_root(root).unwrap();
                }
                2 => {
                    lib.resume_root(root).unwrap();
                }
                3 => {
                    s.control(Control::Pause, clock.now()).unwrap();
                }
                4 => {
                    s.control(Control::Resume, clock.now()).unwrap();
                }
                5 => {
                    conn.execute("UPDATE tracks SET size=size+1 WHERE id=?1", [id.0])
                        .unwrap();
                }
                6 => {
                    conn.execute("UPDATE tracks SET mtime_ms=-1 WHERE id=?1", [id.0])
                        .unwrap();
                }
                7 => {
                    // A database error inside the reconciliation transaction.
                    conn.execute_batch(
                        "CREATE TRIGGER fail_settle BEFORE DELETE ON loudness_queue
                        BEGIN SELECT RAISE(ABORT,'temporary failure'); END;",
                    )
                    .unwrap();
                    if let Some(source) = lib.loudness_source(id).unwrap() {
                        lib.store_loudness_failure(id, source.version, "corrupt_data".into())
                            .unwrap();
                    }
                }
                8 => {
                    s.receive(Message::ScanFinished);
                }
                _ => {}
            }
            // Direct catalog mutations below model the corresponding library signal.
            s.dirty |= (1..=7).contains(&action) || step == 24;
            let gate = analysis.gate.lock().unwrap();
            let now = clock.now();
            s.tick(now);
            if action == 7 {
                db_errors += usize::from(s.recover_at.is_some());
                conn.execute_batch("DROP TRIGGER fail_settle").unwrap();
            }
            let lane = lib.loudness_lane().unwrap();
            let status = s.status.load_full();
            assert_eq!(status.remaining, lane.remaining, "seed {seed}, step {step}");
            let wake = s.next_wake(now);
            if lane.remaining == 0 {
                assert!(s.active.is_none());
                assert_eq!(status.state, LoudnessLaneState::Idle);
                break;
            }
            if lane.pause_reason.is_some() {
                assert_eq!(status.state, LoudnessLaneState::Paused);
            } else {
                assert!(wake <= now + CHECK_INTERVAL, "seed {seed}, step {step}");
                // This run has no automatic lane. Model the manual deadlines
                // independently from the persisted attempt numbers. The fake
                // clock stands still while a worker is running.
                for entry in lib.loudness_queue_entries().unwrap() {
                    if let Some(retry) = entry.retry {
                        let deadline = *deadlines
                            .entry((entry.track, entry.version, retry.attempts))
                            .or_insert_with(|| now + BACKOFF * (1 << (retry.attempts - 1)));
                        if !entry.released && deadline > now && s.recover_at.is_none() {
                            checked_deadlines += 1;
                            assert!(wake <= deadline, "seed {seed}, step {step}");
                        }
                    }
                }
                if s.active.is_none() {
                    assert_eq!(status.state, LoudnessLaneState::Waiting);
                    assert!(status.waiting_for.is_some());
                    let at = status.next_check_at_ms.unwrap();
                    assert!(at <= unix_ms() + 60_000);
                    assert!(wake <= s.next_check());
                }
            }
            if let Some(active) = &s.active {
                if action == 9 {
                    cancellations += 1;
                    active.interrupt();
                }
                if action == 10
                    && let Some(source) = lib.loudness_source(id).unwrap()
                {
                    assert!(
                        lib.store_loudness_failure(id, source.version, "unsupported_format".into())
                            .unwrap()
                    );
                    external_writes += 1;
                }
                resolver.0.store(
                    if step < 24 {
                        draw(4) as usize
                    } else {
                        (seed % 3) as usize
                    },
                    Ordering::SeqCst,
                );
                drop(gate);
                while s.active.is_some() {
                    let msg = s.rx.recv_timeout(TIMEOUT).unwrap();
                    if let Message::Finished(result) = &msg {
                        if let Measured::ManualFailure { version, .. } = result {
                            let key = (s.active.as_ref().unwrap().track, version.clone());
                            let n = attempts.entry(key).or_insert(0_u32);
                            *n += 1;
                            assert!(*n <= crate::loudness_scan::MAX_ATTEMPTS);
                        }
                        outcomes[match result {
                            Measured::Saved(_) => 0,
                            Measured::RecordedFailure => 1,
                            Measured::Failed { .. }
                            | Measured::ManualFailure { .. }
                            | Measured::Database(_) => 2,
                            Measured::Skipped => 3,
                        }] += 1;
                    }
                    s.receive(msg);
                    if s.active.is_some() {
                        s.tick(clock.now());
                    } else {
                        // The next step injects its inputs before dispatch.
                        s.notify();
                    }
                    assert_snapshot(&s, &lib);
                }
            } else {
                drop(gate);
                *clock.0.lock().unwrap() = wake;
            }
        }
        assert_eq!(lib.loudness_lane().unwrap().remaining, 0, "seed {seed}");
    }
    assert!(db_errors > 0 && cancellations > 0 && external_writes > 0);
    assert!(checked_deadlines > 0);
    assert!(coverage.iter().all(|n| *n > 0));
    assert!(outcomes.iter().all(|n| *n > 0), "{outcomes:?}");
}

#[test]
fn automatic_conflict_is_scoped_limited_and_does_not_spend_manual_attempts() {
    let queue = Queue::new();
    queue.drained.store(true, Ordering::SeqCst);
    queue.conflict.store(true, Ordering::SeqCst);
    let mut s = queue.scheduler();
    let (actor, events) = unbounded();
    s.actor = actor;
    let mut scans = 0;
    for _ in 0..8 {
        s.start(TrackId(1), Lane::Smart(1.0), queue.clock.now());
        finish_worker(&mut s);
        *queue.clock.0.lock().unwrap() = s.retry_at.unwrap();
        s.tick(queue.clock.now());
        for event in events.try_iter() {
            if let Msg::LoudnessRetryScan(roots) = event {
                assert_eq!(roots, [RootId(1)]);
                scans += 1;
                s.receive(Message::ScanFinished);
            }
        }
    }
    assert_eq!(scans, 1);
    assert_eq!(queue.attempts.load(Ordering::SeqCst), 8);
    // The same version now opens. Its first manual attempt must reach the
    // missing-rate check, even during a new automatic backoff.
    s.start(TrackId(1), Lane::Smart(1.0), queue.clock.now());
    finish_worker(&mut s);
    queue.conflict.store(false, Ordering::SeqCst);
    queue.drained.store(false, Ordering::SeqCst);
    s.dirty = true;
    s.tick(queue.clock.now());
    assert!(s.active.is_some());
    finish_worker(&mut s);
    assert!(queue.stored.load(Ordering::SeqCst));
    assert!(!queue.deferred.load(Ordering::SeqCst));
}

#[test]
fn automatic_scans_have_a_rolling_limit_even_across_different_versions() {
    let queue = Queue::new();
    queue.drained.store(true, Ordering::SeqCst);
    queue.conflict.store(true, Ordering::SeqCst);
    let mut s = queue.scheduler();
    let (actor, events) = unbounded();
    s.actor = actor;
    for version in 1..=5 {
        queue.version.store(version, Ordering::SeqCst);
        if version == 5 {
            *queue.clock.0.lock().unwrap() += AUTOMATIC_SCAN_WINDOW;
        }
        s.start(TrackId(1), Lane::Smart(1.0), queue.clock.now());
        finish_worker(&mut s);
        *queue.clock.0.lock().unwrap() += BACKOFF;
        s.tick(queue.clock.now());
        assert_eq!(
            events
                .try_iter()
                .filter(|e| matches!(e, Msg::LoudnessRetryScan(_)))
                .count(),
            usize::from(matches!(version, 1 | 2 | 5))
        );
        s.receive(Message::ScanFinished);
    }
}

#[test]
fn manual_rescan_demand_ends_at_pause_or_clear() {
    for control in [Control::Pause, Control::Clear] {
        let queue = Queue::new();
        queue.conflict.store(true, Ordering::SeqCst);
        let mut s = queue.scheduler();
        let (actor, events) = unbounded();
        s.actor = actor;
        s.tick(queue.clock.now());
        finish_worker(&mut s);
        s.tick(queue.clock.now());
        assert!(command(&mut s, control));
        *queue.clock.0.lock().unwrap() += CHECK_INTERVAL;
        s.tick(queue.clock.now());
        assert!(
            !events
                .try_iter()
                .any(|event| matches!(event, Msg::LoudnessRetryScan(_)))
        );
    }
}

#[test]
fn source_database_errors_cannot_expire_a_never_attempted_version() {
    let queue = Queue::new();
    queue.source_error.store(true, Ordering::SeqCst);
    let mut s = queue.scheduler();
    for _ in 0..5 {
        s.tick(queue.clock.now());
        assert!(s.active.is_some());
        finish_worker(&mut s);
        assert_eq!(s.lane.remaining, 1);
        *queue.clock.0.lock().unwrap() = s.recover_at.unwrap();
    }
    queue.version.store(2, Ordering::SeqCst);
    queue.source_error.store(false, Ordering::SeqCst);
    s.tick(queue.clock.now());
    assert!(s.active.is_some());
    finish_worker(&mut s);
    assert_eq!(queue.attempts.load(Ordering::SeqCst), 1);
    assert!(queue.stored.load(Ordering::SeqCst));
    assert!(!queue.deferred.load(Ordering::SeqCst));
}

#[test]
fn saver_and_thermal_exemptions_end_even_when_the_normal_window_is_offline() {
    for (power, thermal) in [
        (DevicePower::Saver, DeviceThermal::Normal),
        (DevicePower::Normal, DeviceThermal::Severe),
    ] {
        for read in [true, false] {
            let queue = Queue::new();
            let mut s = queue.scheduler();
            let analysis = s.analysis.clone();
            let gate = analysis.gate.lock().unwrap();
            assert!(command(&mut s, Control::Device(power, thermal)));
            assert!(command(&mut s, Control::Resume));
            assert_ne!(
                *queue.overrides.lock().unwrap(),
                LoudnessOverrides::default()
            );
            for _ in 0..3 {
                queue.first_read_error.store(read, Ordering::SeqCst);
                queue.write_error.store(!read, Ordering::SeqCst);
                command(
                    &mut s,
                    Control::Device(DevicePower::Normal, DeviceThermal::Normal),
                );
                assert!(s.recover_at.is_some());
            }
            assert!(command(&mut s, Control::Device(power, thermal)));
            assert_eq!(s.status.load().state, LoudnessLaneState::Paused);
            assert_eq!(
                *queue.overrides.lock().unwrap(),
                LoudnessOverrides::default()
            );
            drop(gate);
            finish_worker(&mut s);
            assert!(!queue.stored.load(Ordering::SeqCst));
        }
    }
}

#[test]
fn waiting_display_uses_the_current_wall_clock_after_a_jump() {
    let now = Instant::now();
    let deadline = now + BACKOFF;
    for wall in [1_800_000_000_000, 1_800_000_600_000, 1_799_999_400_000] {
        assert_eq!(display_deadline(wall, now, deadline), wall + 30_000);
        assert_eq!(display_deadline(wall, deadline + BACKOFF, deadline), wall);
    }
}

/// A deterministic workload size and operation counts, with wall time for
/// diagnostics only. Run explicitly because it commits 8,500 transactions.
#[test]
#[ignore = "large SQLite queue timing probe"]
fn queue_cost_for_twenty_thousand_tracks() {
    let dir = mpmp_test_support::TempDir::new().unwrap();
    let db = dir.path().join("library.db");
    let lib = Arc::new(mpmp_library::Library::open(&db).unwrap());
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "INSERT INTO roots(id,path,added_at) VALUES(1,'content://test/tree',0);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000)
        INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at)
        SELECT i,1,printf('%05d.flac',i),1024,17,'album',i,i FROM n;",
    )
    .unwrap();
    let clock = Arc::new(Clock(Mutex::new(Instant::now())));
    let analysis = Arc::new(Analysis::with_clock(BACKOFF, clock.clone()));
    let (actor, _rx) = unbounded();
    let mut s = Scheduler::new(
        Arc::new(mpmp_media_io::FileResolver),
        lib.clone(),
        actor,
        analysis.clone(),
        Arc::new(false.into()),
        Options {
            grant_retry: CHECK_INTERVAL,
            automatic: false,
            exclude_tags: true,
            rates: Default::default(),
            policy: LoudnessPolicy::Off,
        },
    );
    for count in [1000, 2500, 5000] {
        conn.execute_batch("DELETE FROM track_loudness_failure")
            .unwrap();
        conn.execute(
            "INSERT INTO loudness_queue(track_id,sequence,origin) SELECT id,id,'user' FROM tracks WHERE id<=?1",
            [count],
        )
        .unwrap();
        let gate = analysis.gate.lock().unwrap();
        s.dirty = true;
        s.tick(clock.now());
        s.receive(Message::DecoderAcquired);
        let mut wakes = Vec::new();
        for _ in 0..11 {
            *clock.0.lock().unwrap() += CHECK_INTERVAL;
            let start = Instant::now();
            s.tick(clock.now());
            wakes.push(start.elapsed());
        }
        wakes.sort();
        let before = s.full_checks;
        let start = Instant::now();
        for frames in 1..=500 {
            s.active.as_ref().unwrap().progress.lock().unwrap().frames = frames;
            *clock.0.lock().unwrap() += ANNOUNCE;
            s.tick(clock.now());
        }
        let poll = start.elapsed() / 500;
        assert_eq!(s.full_checks, before, "progress must not rebuild the queue");
        s.active.as_ref().unwrap().interrupt();
        drop(gate);
        finish_worker(&mut s);
        s.refresh_manual();
        // Prepopulate verified results outside the timing interval. Each
        // Finished still performs the real, durable queue transaction.
        conn.execute_batch("INSERT INTO track_loudness_failure(track_id,version,code)
            SELECT id,json_array(size,mtime_ms,cue_sheet,cue_number,cue_start,cue_end,cue_size,cue_mtime_ms,
                    rel_path,root_id,sample_rate,channels),'corrupt_data'
            FROM tracks JOIN loudness_queue ON track_id=id").unwrap();
        let now = clock.now();
        let start = Instant::now();
        for id in 1..=count {
            assert_eq!(s.manual_head, Ok(TrackId(id)));
            s.finish(TrackId(id), Lane::Manual, Measured::RecordedFailure, now);
            s.notify();
            assert!(!s.dirty);
            assert_eq!(s.lane.remaining, (count - id) as u64);
        }
        let total = start.elapsed();
        assert_eq!(s.full_checks, before + 1);
        assert!(s.manual_ready.is_empty());
        eprintln!(
            "queue={count} full_median={:?} progress_mean={poll:?} completion_mean={:?} drain={total:?}",
            wakes[5],
            total / count as u32
        );
    }
}
