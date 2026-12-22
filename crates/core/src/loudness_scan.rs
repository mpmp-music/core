//! Shared analysis gate, version checks, retries, and checkpointed track decoding.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::actor::Msg;
use crate::catalog::Catalog;
use crate::contract::{ContractError, ErrorCode, TrackId};
use crossbeam_channel::Sender;
use mpmp_media_io::{ByteSource, SourceResolver};
use mpmp_storage::{FileStamp, StorageError};

/// The longest wait before a track that could not be measured is tried again.
const MAX_RETRY: Duration = Duration::from_secs(30 * 60);
pub(crate) const MAX_ATTEMPTS: u32 = 5;

pub(crate) enum Eligibility {
    Ready,
    Backoff(Instant),
    Rescan(Option<Instant>),
    Expired,
}

/// The first wait (doubling with each further failure of the same file version).
pub(crate) const RETRY: Duration = Duration::from_secs(30);

/// Shared decode gate and transient backoff (e.g. a released root or waveform
/// preheat). Scheduled file failures are stored in the library by version.
pub(crate) struct Analysis {
    pub gate: Mutex<()>,
    #[cfg(test)]
    pub commit_gate: Mutex<Option<CommitGate>>,
    owners: Mutex<HashMap<TrackId, Weak<Ownership>>>,
    failures: Mutex<Failures>,
    retry: Duration,
    pub clock: Arc<dyn crate::LoudnessClock>,
}

#[cfg(test)]
pub(crate) struct CommitGate {
    pub after: bool,
    pub entered: Sender<()>,
    pub release: crossbeam_channel::Receiver<()>,
}

#[cfg(test)]
impl CommitGate {
    fn block(&self) {
        self.entered.send(()).unwrap();
        self.release.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

#[derive(Default)]
pub(crate) struct Ownership(AtomicU8);

pub(crate) struct Claim {
    slot: Arc<Ownership>,
    owner: Owner,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Owner {
    Tap = 1,
    Scheduler = 2,
    Warming = 4,
}

impl Ownership {
    // The new name, `try_update`, is not in the oldest Rust we support.
    #[allow(deprecated)]
    pub fn claim(self: &Arc<Self>, owner: Owner) -> Option<Claim> {
        let bit = owner as u8;
        // The global decode gate already serializes scheduler and warming decodes.
        // A scheduler job waiting for that gate still reserves its track against the tap.
        let conflicts = match owner {
            Owner::Tap => Owner::Tap as u8 | Owner::Scheduler as u8 | Owner::Warming as u8,
            _ => Owner::Tap as u8 | bit,
        };
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & conflicts == 0).then_some(state | bit)
            })
            .ok()?;
        Some(Claim {
            slot: Arc::clone(self),
            owner,
        })
    }

    fn tapped(&self) -> bool {
        self.0.load(Ordering::Acquire) & Owner::Tap as u8 != 0
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.slot
            .0
            .fetch_and(!(self.owner as u8), Ordering::Release);
    }
}

#[derive(Default)]
struct Failures {
    tracks: HashMap<TrackId, Failure>,
    passes: u64,
}

/// Owned by a single scheduler. Automatic probes and waveform warming never
/// read or spend the user's budget. No empty version is a wildcard here.
#[derive(Default)]
pub(crate) struct ManualBudget {
    failures: Failures,
    pending: HashSet<TrackId>,
}

impl ManualBudget {
    pub fn clear(&mut self, id: TrackId) {
        self.failures.tracks.remove(&id);
        self.pending.remove(&id);
    }

    // Only reconstruct an Instant on first observation of this version.
    // A wall-clock correction must not move a live monotonic deadline.
    fn restore(&mut self, entry: &mpmp_library::LoudnessQueueEntry, now: Instant) {
        let id = TrackId(entry.track.0);
        if self
            .failures
            .tracks
            .get(&id)
            .is_some_and(|last| last.version == entry.version)
        {
            return;
        }
        self.clear(id);
        if let Some(retry) = entry.retry {
            let wall = crate::loudness_scheduler::unix_ms() as i64;
            let remaining = retry.retry_at_ms.saturating_sub(wall).max(0) as u64;
            self.failures.tracks.insert(
                id,
                Failure {
                    version: entry.version.clone(),
                    attempts: retry.attempts,
                    retry_at: now + Duration::from_millis(remaining).min(MAX_RETRY),
                    awaiting_metadata: retry.awaiting_metadata,
                    rescan: retry.rescan,
                    code: ErrorCode::TrackUnavailable,
                    pass: 0,
                },
            );
        }
    }

    // Keep unsaved attempts across a temporary writer outage. For a batch
    // of metadata-only rows this is one transaction, not one per entry.
    // Returns true if the writer observed a new access barrier.
    pub fn flush(&mut self, catalog: &dyn Catalog, now: Instant) -> Result<bool, ContractError> {
        if self.pending.is_empty() {
            return Ok(false);
        }
        let wall = crate::loudness_scheduler::unix_ms();
        let retries = self
            .pending
            .iter()
            .map(|id| {
                let last = &self.failures.tracks[id];
                let retry = mpmp_library::LoudnessRetry {
                    attempts: last.attempts,
                    retry_at_ms: crate::loudness_scheduler::display_deadline(
                        wall,
                        now,
                        last.retry_at,
                    ) as i64,
                    rescan: last.rescan,
                    awaiting_metadata: last.awaiting_metadata,
                };
                (mpmp_library::TrackId(id.0), last.version.clone(), retry)
            })
            .collect();
        let suspended = catalog.save_loudness_retries(retries)?;
        self.pending.clear();
        for id in &suspended {
            self.clear(TrackId(id.0));
        }
        Ok(!suspended.is_empty())
    }

    pub fn record(
        &mut self,
        analysis: &Analysis,
        track: TrackId,
        version: &str,
        code: ErrorCode,
    ) -> (Instant, bool) {
        debug_assert!(!version.is_empty());
        self.pending.insert(track);
        let last =
            analysis.record_attempt(&mut self.failures, track, version, Attempt::Decode(code), 0);
        (last.retry_at, last.attempts >= MAX_ATTEMPTS)
    }
}

fn needs_rescan(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::FileChanged | ErrorCode::FileMissing | ErrorCode::RescanNeeded
    )
}

enum Attempt {
    Metadata,
    Decode(ErrorCode),
}

struct Failure {
    version: String,
    code: ErrorCode,
    attempts: u32,
    awaiting_metadata: bool,
    rescan: bool,
    retry_at: Instant,
    /// The last automatic pass that came to the track.
    pass: u64,
}

impl Analysis {
    #[cfg(all(test, feature = "desktop-fs"))]
    pub fn new(retry: Duration) -> Self {
        Self::with_clock(retry, Arc::new(crate::config::SystemLoudnessClock))
    }

    pub fn with_clock(retry: Duration, clock: Arc<dyn crate::LoudnessClock>) -> Self {
        Self {
            gate: Mutex::new(()),
            #[cfg(test)]
            commit_gate: Mutex::default(),
            owners: Mutex::default(),
            failures: Mutex::default(),
            retry,
            clock,
        }
    }

    /// One admission point for successful measurements and verified
    /// failures. Ordered against Active::interrupt before any catalog write.
    fn admit(&self, cancel: &AtomicBool) -> bool {
        #[cfg(test)]
        let gate = self.commit_gate.lock().unwrap().take();
        #[cfg(test)]
        if let Some(gate) = &gate
            && !gate.after
        {
            gate.block();
        }
        let admitted = !cancel.load(Ordering::SeqCst);
        #[cfg(test)]
        if let Some(gate) = gate
            && gate.after
        {
            gate.block();
        }
        admitted
    }

    fn owners(&self) -> MutexGuard<'_, HashMap<TrackId, Weak<Ownership>>> {
        self.owners.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn ownership(&self, track: TrackId) -> Arc<Ownership> {
        let mut owners = self.owners();
        if let Some(slot) = owners.get(&track).and_then(Weak::upgrade) {
            return slot;
        }
        if owners.len() >= 64 {
            owners.retain(|_, slot| slot.strong_count() > 0);
        }
        let slot = Arc::new(Ownership::default());
        owners.insert(track, Arc::downgrade(&slot));
        slot
    }

    pub fn tapped(&self, track: TrackId) -> bool {
        self.owners()
            .get(&track)
            .and_then(Weak::upgrade)
            .is_some_and(|slot| slot.tapped())
    }

    pub fn taps(&self) -> HashSet<TrackId> {
        self.owners()
            .iter()
            .filter_map(|(&track, slot)| slot.upgrade().filter(|slot| slot.tapped()).map(|_| track))
            .collect()
    }

    fn failures(&self) -> MutexGuard<'_, Failures> {
        self.failures.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn next_pass(&self) -> u64 {
        let mut failures = self.failures();
        failures.passes += 1;
        failures.passes
    }

    /// The code of this version's last failure while its retry is not due: not decoded
    /// again. `pass`: the automatic pass looking at it (it still needs one).
    fn deferred(&self, track: TrackId, version: &str, pass: Option<u64>) -> Option<ErrorCode> {
        let mut failures = self.failures();
        let failure = failures.tracks.get_mut(&track)?;
        if failure.version != version {
            // Another version of the file: a fresh start.
            failures.tracks.remove(&track);
            return None;
        }
        if let Some(pass) = pass {
            failure.pass = pass;
        }
        (self.clock.now() < failure.retry_at).then_some(failure.code)
    }

    /// Records a failed attempt; true for the first failure of this version.
    fn failed(&self, track: TrackId, version: &str, code: ErrorCode, pass: u64) -> bool {
        let mut failures = self.failures();
        let last = self.record_attempt(&mut failures, track, version, Attempt::Decode(code), pass);
        // Keep a cheap automatic recovery probe for temporarily inaccessible
        // providers, without a repeated high-frequency background retry loop.
        if last.attempts >= MAX_ATTEMPTS {
            last.retry_at = self.clock.now() + Duration::from_secs(3600);
            last.rescan = false;
        }
        last.attempts == 1
    }

    fn record_attempt<'a>(
        &self,
        failures: &'a mut Failures,
        track: TrackId,
        version: &str,
        attempt: Attempt,
        pass: u64,
    ) -> &'a mut Failure {
        let (code, awaiting_metadata) = match attempt {
            Attempt::Metadata => (ErrorCode::TrackUnavailable, true),
            Attempt::Decode(code) => (code, false),
        };
        let (attempts, pass) = match failures.tracks.get(&track) {
            // A successful refresh and the resulting decode are the same
            // attempt. A second failed refresh still spends another one.
            Some(f) if f.version == version && f.awaiting_metadata && !awaiting_metadata => {
                (f.attempts, f.pass)
            }
            Some(f) if f.version == version => (
                (f.attempts + 1).min(MAX_ATTEMPTS),
                if pass == 0 { f.pass } else { pass },
            ),
            // Waveform warming belongs to the latest pass for cleanup purposes too.
            _ => (1, if pass == 0 { failures.passes } else { pass }),
        };
        let wait = self
            .retry
            .saturating_mul(1u32 << (attempts - 1).min(16))
            .min(MAX_RETRY.max(self.retry));
        let failure = Failure {
            version: version.to_owned(),
            code,
            attempts,
            awaiting_metadata,
            rescan: needs_rescan(code),
            retry_at: self.clock.now() + wait,
            pass,
        };
        failures
            .tracks
            .entry(track)
            .insert_entry(failure)
            .into_mut()
    }

    /// Classify a queue row against the same bounded budget used by the
    /// decoder. A row without usable catalog data spends an attempt on a
    /// rescan instead. Give that last scan time to finish before deferring it.
    pub fn eligibility(
        &self,
        manual: &mut ManualBudget,
        entry: &mpmp_library::LoudnessQueueEntry,
        now: Instant,
        scanning: bool,
    ) -> Eligibility {
        let id = TrackId(entry.track.0);
        manual.restore(entry, now);
        let failures = &mut manual.failures;
        if let Some(last) = failures.tracks.get_mut(&id) {
            if entry.ready && last.awaiting_metadata {
                // A successful refresh (including SAF re-grant) must let the
                // reserved attempt reach the decoder, even on the fifth try.
                // Keep the reservation until completion or a real failure.
                return Eligibility::Ready;
            } else if last.attempts >= MAX_ATTEMPTS
                && (!last.awaiting_metadata || (!scanning && last.retry_at <= now))
            {
                return Eligibility::Expired;
            } else if last.retry_at > now {
                return Eligibility::Backoff(last.retry_at);
            } else if entry.ready && last.rescan && !scanning {
                last.rescan = false;
                manual.pending.insert(id);
                return Eligibility::Rescan(None);
            }
        }
        if entry.ready || scanning {
            return Eligibility::Ready;
        }
        let last = self.record_attempt(failures, id, &entry.version, Attempt::Metadata, 0);
        manual.pending.insert(id);
        Eligibility::Rescan(Some(last.retry_at))
    }

    pub fn clear_failure(&self, track: TrackId) {
        self.failures().tracks.remove(&track);
    }

    /// When the earliest failure is due again. After a complete pass, a failure it did not
    /// come to is forgotten (the track is gone, or was measured some other way).
    fn finish_pass(&self, pass: u64, complete: bool) -> Option<Instant> {
        let mut failures = self.failures();
        if complete {
            failures.tracks.retain(|_, f| f.pass == pass);
        }
        failures.tracks.values().map(|f| f.retry_at).min()
    }

    /// Both the SQL exclusions and their wake-up deadline come from the same
    /// snapshot. A deadline reached during a slow query invalidates its answer.
    pub fn select_candidates<T>(
        &self,
        tapped: &HashSet<TrackId>,
        mut select: impl FnMut(&str, &str) -> Result<T, ContractError>,
    ) -> Result<(T, Option<Instant>), ContractError> {
        loop {
            let (all, deferred, deadline) = {
                let failures = self.failures();
                let now = self.clock.now();
                let mut deadline = None;
                let mut pairs = Vec::new();
                for (id, failure) in &failures.tracks {
                    if failure.retry_at > now {
                        deadline = Some(
                            deadline.map_or(failure.retry_at, |d: Instant| d.min(failure.retry_at)),
                        );
                        pairs.push((
                            id.0,
                            (!failure.version.is_empty()).then_some(failure.version.as_str()),
                        ));
                    }
                }
                let deferred = serde_json::to_string(&pairs).unwrap();
                pairs.extend(tapped.iter().map(|id| (id.0, None)));
                (serde_json::to_string(&pairs).unwrap(), deferred, deadline)
            };
            let result = select(&all, &deferred)?;
            if deadline.is_none_or(|at| self.clock.now() < at) {
                return Ok((result, deadline));
            }
        }
    }

    pub fn next_rescan(&self) -> Option<Instant> {
        self.failures()
            .tracks
            .values()
            .filter(|f| f.rescan)
            .map(|f| f.retry_at)
            .min()
    }

    pub fn take_due_rescans(&self, now: Instant) -> Vec<(TrackId, String)> {
        let mut failures = self.failures();
        let mut due = Vec::new();
        for (&track, failure) in &mut failures.tracks {
            if failure.rescan && failure.retry_at <= now {
                failure.rescan = false;
                due.push((track, failure.version.clone()));
            }
        }
        due
    }

    pub fn worker_failed(&self, track: TrackId, catalog: &dyn Catalog) {
        let source = catalog.loudness_source(track).ok().flatten();
        let version = source.as_ref().map_or("", |s| s.version.as_str());
        self.failed(track, version, ErrorCode::ScanPanicked, 0);
    }

    pub fn next_retry(&self) -> Option<Instant> {
        let now = self.clock.now();
        self.failures()
            .tracks
            .values()
            .map(|f| f.retry_at)
            .filter(|at| *at > now)
            .min()
    }

    pub fn prune(&self, catalog: &dyn Catalog) {
        self.failures()
            .tracks
            .retain(|_, failure| failure.code != ErrorCode::RootReleased);
        let pass = self.next_pass();
        let mut tracks: HashSet<_> = self.failures().tracks.keys().copied().collect();
        if tracks.is_empty() {
            return;
        }
        // An unavailable or metadata-pending queue row has no loudness_source.
        // Its rescan budget must survive unrelated library changes.
        if let Ok(entries) = catalog.loudness_queue_entries() {
            for entry in entries {
                let id = TrackId(entry.track.0);
                if tracks.remove(&id) {
                    self.deferred(id, &entry.version, Some(pass));
                }
            }
        } else {
            return;
        }
        for track in tracks {
            if let Ok(Some(source)) = catalog.loudness_source(track) {
                self.deferred(track, &source.version, Some(pass));
            }
        }
        // Keep failures recorded by the waveform thread during this sweep.
        self.finish_pass(pass, true);
    }
}

fn checked_stamp(
    catalog: &dyn Catalog,
    path: &Path,
    expected: mpmp_library::FileVersion,
) -> Result<FileStamp, ErrorCode> {
    let stamp = catalog
        .loudness_file_stamp(path)
        .map_err(|error| match error {
            StorageError::Unsupported {
                operation: mpmp_storage::Operation::FileStamp,
            } => ErrorCode::RescanNeeded,
            StorageError::NotRegular => ErrorCode::NotARegularFile,
            StorageError::LocationChanged => ErrorCode::FileChanged,
            StorageError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ErrorCode::FileMissing
            }
            StorageError::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                ErrorCode::PermissionDenied
            }
            _ => ErrorCode::Io,
        })?;
    // A provider can supply a stamp for document queries but omit it from
    // every directory listing. Keep checking access first so revocation and
    // I/O failures remain retryable even with incomplete catalog metadata.
    if !expected.has_known_stamp() {
        return Err(ErrorCode::RescanNeeded);
    }
    if (stamp.size, stamp.modified_ms) != (expected.size, expected.mtime_ms) {
        return Err(ErrorCode::FileChanged);
    }
    Ok(stamp)
}

pub(crate) fn has_statistics(catalog: &dyn Catalog, track: TrackId) -> Result<bool, ErrorCode> {
    let Some(statistics) = catalog.loudness_statistics(track).map_err(|e| e.code)? else {
        return Ok(false);
    };
    Ok(catalog
        .loudness(track)
        .map_err(|e| e.code)?
        .is_some_and(|info| {
            mpmp_engine::Loudness::from_statistics(&statistics, info.sample_peak).is_some()
        }))
}

pub(crate) fn matching_partial(
    catalog: &dyn Catalog,
    track: TrackId,
    version: &str,
    range: Option<mpmp_engine::FrameRange>,
) -> Result<Option<mpmp_library::LoudnessPartial>, ErrorCode> {
    Ok(catalog
        .loudness_partial(track)
        .map_err(|e| e.code)?
        .filter(|s| {
            s.version == version
                && s.range_start == range.map(|r| r.start)
                && s.range_end == range.and_then(|r| r.end)
        }))
}

/// One version and playback range, shared by live and offline writers.
pub(crate) struct Measurement<'a> {
    catalog: &'a dyn Catalog,
    track: TrackId,
    source: &'a mpmp_library::LoudnessSource,
    range: Option<mpmp_engine::FrameRange>,
    audio: FileStamp,
    sidecar: Option<FileStamp>,
}

impl<'a> Measurement<'a> {
    pub fn new(
        catalog: &'a dyn Catalog,
        track: TrackId,
        source: &'a mpmp_library::LoudnessSource,
        range: Option<mpmp_engine::FrameRange>,
    ) -> Result<Self, ErrorCode> {
        Ok(Self {
            catalog,
            track,
            source,
            range,
            audio: checked_stamp(catalog, &source.audio_path, source.audio)?,
            sidecar: source
                .sidecar
                .as_ref()
                .map(|(p, v)| checked_stamp(catalog, p, *v))
                .transpose()?,
        })
    }

    fn verify(&self) -> Result<(), ErrorCode> {
        if checked_stamp(self.catalog, &self.source.audio_path, self.source.audio)? != self.audio {
            return Err(ErrorCode::FileChanged);
        }
        if let Some((path, version)) = &self.source.sidecar
            && Some(checked_stamp(self.catalog, path, *version)?) != self.sidecar
        {
            return Err(ErrorCode::FileChanged);
        }
        Ok(())
    }

    pub fn partial(&self) -> Result<Option<mpmp_library::LoudnessPartial>, ErrorCode> {
        matching_partial(self.catalog, self.track, &self.source.version, self.range)
    }

    pub fn save(&self, state: &mpmp_engine::MeterState, total_frames: Option<u64>) -> bool {
        if state.measured_frames() == 0 || self.verify().is_err() {
            return false;
        }
        match self.catalog.store_loudness_partial(
            self.track,
            mpmp_library::LoudnessPartial {
                version: self.source.version.clone(),
                range_start: self.range.map(|r| r.start),
                range_end: self.range.and_then(|r| r.end),
                next_frame: state.measured_frames(),
                total_frames,
                state: state.to_bytes(),
            },
        ) {
            Ok(saved) => saved,
            Err(error) => {
                tracing::warn!(track = self.track.0, %error, "cannot save loudness progress");
                false
            }
        }
    }

    pub fn complete(
        &self,
        loudness: mpmp_engine::Loudness,
        guard: Option<(&Analysis, &AtomicBool)>,
    ) -> Result<Option<mpmp_library::AlbumKey>, ErrorCode> {
        self.verify()?;
        let update = mpmp_library::LoudnessUpdate {
            analysis_incomplete: loudness.analysis_incomplete,
            track: mpmp_library::TrackId(self.track.0),
            version: self.source.version.clone(),
            integrated_lufs: loudness.integrated_lufs,
            sample_peak: loudness.sample_peak,
            statistics: Some(loudness.statistics()),
        };
        // This is the commit boundary. An interrupt that reaches it first leaves the
        // existing checkpoint in place. Once admitted, the write can finish.
        if guard.is_some_and(|(analysis, cancel)| !analysis.admit(cancel)) {
            return Ok(None);
        }
        let committed = self
            .catalog
            .store_automatic_loudness(vec![update])
            .map_err(|e| e.code)?;
        Ok((!committed.tracks.is_empty()).then(|| self.source.album.clone()))
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Progress {
    pub start: u64,
    pub frames: u64,
    pub total: Option<u64>,
    pub sample_rate: u32,
}

impl Progress {
    pub fn fraction(self) -> Option<f64> {
        self.total
            .map(|total| (self.frames as f64 / total as f64).min(1.0))
    }

    pub fn nearly_finished(self, rate: f64) -> bool {
        self.total.is_some_and(|total| {
            self.sample_rate > 0
                && total.saturating_sub(self.frames) as f64 / f64::from(self.sample_rate) / rate
                    < 1.0
        })
    }
}

pub(crate) struct Decode {
    pub resolver: Arc<dyn SourceResolver>,
    pub catalog: Arc<dyn Catalog>,
    pub actor: Sender<Msg>,
    pub analysis: Arc<Analysis>,
    pub cancel: Arc<AtomicBool>,
}

pub(crate) enum Measured {
    Saved(mpmp_library::AlbumKey),
    Skipped,
    RecordedFailure,
    Failed { rescan: bool },
    ManualFailure { version: String, code: ErrorCode },
    Database(ContractError),
}

/// Decoder probing can translate a provider error into Unsupported, Decode,
/// or even a short successful stream. Keep the underlying read outcome.
pub(crate) struct AnalysisBytes {
    inner: Arc<dyn ByteSource>,
    expected: u64,
    interrupted: AtomicBool,
}

impl AnalysisBytes {
    pub(crate) fn new(inner: Arc<dyn ByteSource>, expected: u64) -> Arc<Self> {
        Arc::new(Self {
            interrupted: AtomicBool::new(inner.len().is_some_and(|len| len < expected)),
            inner,
            expected,
        })
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Relaxed)
    }
}

impl ByteSource for AnalysisBytes {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read_at(offset, buf);
        if read.is_err() || (matches!(read, Ok(0)) && !buf.is_empty() && offset < self.expected) {
            self.interrupted.store(true, Ordering::Relaxed);
        }
        read
    }

    fn len(&self) -> Option<u64> {
        self.inner.len()
    }

    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }
}

enum AttemptError {
    Retry(ErrorCode),
    Verified(ErrorCode, String),
}

impl From<ErrorCode> for AttemptError {
    fn from(code: ErrorCode) -> Self {
        Self::Retry(code)
    }
}

impl Decode {
    pub fn track(
        &self,
        track: TrackId,
        rate: Option<f64>,
        progress: &Mutex<Progress>,
        on_acquired: Option<&dyn Fn()>,
        manual_version: Option<&str>,
    ) -> Measured {
        let _analysis = self.analysis.gate.lock().unwrap_or_else(|p| p.into_inner());
        if self.cancel.load(Ordering::Relaxed) {
            return Measured::Skipped;
        }
        let _warming;
        if let Some(acquired) = on_acquired {
            acquired();
        } else {
            _warming = self.analysis.ownership(track).claim(Owner::Warming);
            if _warming.is_none() {
                return Measured::Skipped;
            }
        }
        let source = self.catalog.loudness_source(track);
        // A catalog outage has no reliable file identity. It must neither
        // create a retry record nor reset an already known version's budget.
        if let Err(error) = &source
            && error.code == ErrorCode::Db
        {
            return Measured::Database(error.clone());
        }
        let version = match &source {
            Ok(Some(s))
                if manual_version
                    .map_or(s.failed, |v| v != s.version || (s.failed && !s.retrying)) =>
            {
                return Measured::Skipped;
            }
            Ok(Some(s)) => s.version.as_str(),
            Ok(None) => return Measured::Skipped,
            Err(_) => manual_version.unwrap_or_default(),
        };
        if manual_version.is_none() && self.analysis.deferred(track, version, None).is_some() {
            return Measured::Skipped;
        }
        let result = match &source {
            Ok(Some(source)) => self.measure(track, source, rate, progress),
            Ok(None) => unreachable!(),
            Err(error) => Err(error.code.into()),
        };
        match result {
            Ok(Some(album)) => {
                self.analysis.clear_failure(track);
                Measured::Saved(album)
            }
            Ok(None) => Measured::Skipped,
            Err(_) if self.cancel.load(Ordering::Relaxed) => Measured::Skipped,
            Err(error) => {
                let (code, detail) = match error {
                    AttemptError::Verified(code, detail) => (code, Some(detail)),
                    AttemptError::Retry(code) => (code, None),
                };
                if code == ErrorCode::Db {
                    return Measured::Database(ContractError::failed(
                        code,
                        "loudness catalog operation failed",
                    ));
                }
                if code == ErrorCode::FileChanged
                    && !version.is_empty()
                    && self
                        .catalog
                        .loudness_source(track)
                        .is_ok_and(|s| s.is_some_and(|s| s.version != version))
                {
                    return Measured::Skipped;
                }
                if on_acquired.is_some()
                    && let Some(detail) = detail
                {
                    // Same commit boundary as a successful measurement, after
                    // the potentially blocking audio and CUE version checks.
                    if !self.analysis.admit(&self.cancel) {
                        return Measured::Skipped;
                    }
                    match self.catalog.store_loudness_failure(
                        track,
                        version.to_owned(),
                        code,
                        detail,
                    ) {
                        Ok(true) => {
                            self.analysis.clear_failure(track);
                            return Measured::RecordedFailure;
                        }
                        // A newer catalog version or successful measurement won.
                        Ok(false) => return Measured::Skipped,
                        Err(error) => return Measured::Database(error),
                    }
                }
                if manual_version.is_some() {
                    return Measured::ManualFailure {
                        version: version.to_owned(),
                        code,
                    };
                }
                self.analysis.failed(track, version, code, 0);
                Measured::Failed {
                    rescan: needs_rescan(code),
                }
            }
        }
    }

    fn measure(
        &self,
        track: TrackId,
        source: &mpmp_library::LoudnessSource,
        rate: Option<f64>,
        progress: &Mutex<Progress>,
    ) -> Result<Option<mpmp_library::AlbumKey>, AttemptError> {
        // A waveform may have completed the measurement while this task waited for the gate.
        if has_statistics(self.catalog.as_ref(), track)? {
            return Ok(None);
        }
        let _lease = self.catalog.file_lease(track).map_err(|e| e.code)?;
        let uri = self
            .catalog
            .uri_of(track)
            .map_err(|e| e.code)?
            .ok_or(ErrorCode::TrackNotFound)?;
        if source.cue_missing_rate {
            // Only this specific catalog condition makes the CUE range
            // impossible to compute. Other catalog errors remain retryable.
            Measurement::new(self.catalog.as_ref(), track, source, None)?;
            return Err(AttemptError::Verified(
                ErrorCode::CorruptData,
                "CUE missing sample rate".into(),
            ));
        }
        let range = self.catalog.frame_range(track).map_err(|e| e.code)?;
        let measurement = Measurement::new(self.catalog.as_ref(), track, source, range)?;
        let mut saved = measurement.partial()?;
        let resume = saved.as_ref().and_then(|saved| {
            let state = mpmp_engine::MeterState::from_bytes(&saved.state)?;
            (state.measured_frames() == saved.next_frame).then_some(
                mpmp_engine::LoudnessCheckpoint {
                    next_frame: saved.next_frame,
                    state,
                },
            )
        });
        let discard = |saved| {
            self.catalog
                .discard_loudness_partial(track, saved)
                .map_err(|e| e.code)
        };
        if resume.is_none()
            && let Some(invalid) = saved.take()
        {
            discard(invalid)?;
        }
        let total = saved.as_ref().and_then(|p| p.total_frames);
        let attempt = self.decode_audio(&measurement, &uri, rate, progress, resume, total);
        // The engine detects format and EOF mismatches only after opening
        // the stream. A resumed decode alone cannot prove a media failure.
        if matches!(attempt, Err(AttemptError::Verified(..)))
            && let Some(invalid) = saved
            && !self.cancel.load(Ordering::SeqCst)
        {
            discard(invalid)?;
            return self.decode_audio(&measurement, &uri, rate, progress, None, None);
        }
        attempt
    }

    fn decode_audio(
        &self,
        measurement: &Measurement<'_>,
        uri: &mpmp_media_io::MediaUri,
        rate: Option<f64>,
        progress: &Mutex<Progress>,
        resume: Option<mpmp_engine::LoudnessCheckpoint>,
        total: Option<u64>,
    ) -> Result<Option<mpmp_library::AlbumKey>, AttemptError> {
        let Measurement {
            track,
            source,
            range,
            ..
        } = *measurement;
        let start = resume.as_ref().map_or(0, |p| p.next_frame);
        *progress.lock().unwrap_or_else(|p| p.into_inner()) = Progress {
            start,
            frames: start,
            total,
            sample_rate: resume.as_ref().map_or(0, |p| p.state.sample_rate()),
        };
        let audio =
            mpmp_media_io::open_uri(self.resolver.as_ref(), uri).map_err(|error| match error {
                mpmp_media_io::Error::Open { source, .. } | mpmp_media_io::Error::Io(source) => {
                    match source.kind() {
                        std::io::ErrorKind::NotFound => ErrorCode::FileMissing,
                        std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
                        _ => ErrorCode::OpenFailed,
                    }
                }
                _ => ErrorCode::OpenFailed,
            })?;
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if audio.len().is_some_and(|len| len != source.audio.size) {
            measurement.verify()?;
            return Err(ErrorCode::RescanNeeded.into());
        }
        let audio = AnalysisBytes::new(audio, source.audio.size);
        let started = self.analysis.clock.now();
        let mut last_checkpoint = start;
        let mut observe = |packet: mpmp_engine::LoudnessPacket<'_>| {
            let frames = packet.state.measured_frames();
            let sample_rate = packet.state.sample_rate();
            *progress.lock().unwrap_or_else(|p| p.into_inner()) = Progress {
                start,
                frames,
                total: packet.total_frames,
                sample_rate,
            };
            if frames - last_checkpoint >= u64::from(sample_rate) * 60 {
                measurement.save(packet.state, packet.total_frames);
                last_checkpoint = frames;
            }
            if let Some(rate) = rate {
                let elapsed = Duration::from_secs_f64(
                    (frames - start) as f64 / f64::from(sample_rate) / rate,
                );
                self.analysis
                    .clock
                    .sleep_until(started + elapsed, &self.cancel);
            }
        };
        let decoded = mpmp_engine::analyze_loudness_observed(
            audio.clone(),
            uri.extension().as_deref(),
            range,
            mpmp_engine::LoudnessWork {
                resume,
                cancel: &self.cancel,
                waveform: rate.is_none(),
                observe: &mut observe,
            },
        );
        let interrupted = audio.interrupted();
        let (result, waveform) = match decoded {
            // Keep short provider reads retryable even if probing reported a media error.
            Err(_) if interrupted => return Err(ErrorCode::Io.into()),
            Ok(output) => output,
            Err(error) => {
                let code = match error {
                    mpmp_engine::EngineError::Unsupported(_) => ErrorCode::UnsupportedFormat,
                    mpmp_engine::EngineError::Decode(_) => ErrorCode::DecodeError,
                    _ => return Err(ErrorCode::Io.into()),
                };
                measurement.verify()?;
                return Err(AttemptError::Verified(code, error.to_string()));
            }
        };
        let loudness = match result {
            mpmp_engine::LoudnessAnalysis::Cancelled(saved) => {
                measurement.verify()?;
                measurement.save(
                    &saved.state,
                    progress.lock().unwrap_or_else(|p| p.into_inner()).total,
                );
                return Ok(None);
            }
            mpmp_engine::LoudnessAnalysis::Complete(mut loudness) => {
                if interrupted {
                    // A demuxer can turn a provider error into ordinary EOF.
                    let p = *progress.lock().unwrap_or_else(|p| p.into_inner());
                    if !mpmp_engine::sufficient_loudness_coverage(p.frames, p.total, p.sample_rate)
                    {
                        return Err(ErrorCode::Io.into());
                    }
                    loudness.analysis_incomplete = true;
                }
                loudness
            }
        };
        let album = measurement.complete(loudness, Some((&self.analysis, &self.cancel)))?;
        if album.is_none() {
            return Ok(None);
        }
        if !interrupted
            && let Some(waveform) = waveform
            && let Ok(Some(current)) = self.catalog.loudness_source(track)
            && current.version == source.version
            && let Ok(Some(version)) = self.catalog.file_version(track)
        {
            let mtime = source
                .sidecar
                .as_ref()
                .map_or(source.audio.mtime_ms, |(_, v)| {
                    v.mtime_ms.max(source.audio.mtime_ms)
                });
            if version.size == source.audio.size && version.mtime_ms == mtime {
                let waveform = crate::waveform_worker::contract_waveform(waveform);
                if let Ok(true) = self.catalog.store_waveform(track, version, &waveform) {
                    let _ = self.actor.send(Msg::WaveformReady(track));
                }
            }
        }
        Ok(album)
    }
}

/// Returns the affected members, or the one member whose cache needs repair.
pub(crate) fn aggregate(
    catalog: &dyn Catalog,
    album: &mpmp_library::AlbumKey,
) -> Result<(Vec<TrackId>, bool), ContractError> {
    let members = catalog.pending_album_loudness(album)?;
    let mut merged: Option<mpmp_engine::Loudness> = None;
    for (id, _, peak) in &members {
        let track = TrackId(id.0);
        let Some(stored) = catalog.loudness_statistics(track)? else {
            return Ok((vec![], false));
        };
        let Some(stats) = mpmp_engine::Loudness::from_statistics(&stored, *peak) else {
            let repaired = catalog.repair_loudness_statistics(track, stored)?;
            return Ok((if repaired { vec![track] } else { vec![] }, repaired));
        };
        if let Some(combined) = &mut merged {
            combined
                .merge_statistics(&stats)
                .map_err(|e| ContractError::failed(ErrorCode::DecodeError, e.to_string()))?;
        } else {
            merged = Some(stats);
        }
    }
    let Some(merged) = merged else {
        return Ok((vec![], false));
    };
    let Some(integrated_lufs) = merged.integrated_lufs else {
        return Ok((vec![], false));
    };
    let tracks = members.iter().map(|(id, _, _)| TrackId(id.0)).collect();
    let update = mpmp_library::AlbumLoudnessUpdate {
        album: album.clone(),
        members: members.into_iter().map(|(id, v, _)| (id, v)).collect(),
        integrated_lufs,
        sample_peak: merged.sample_peak,
    };
    Ok((
        if catalog.store_automatic_album_loudness(update)? {
            tracks
        } else {
            vec![]
        },
        false,
    ))
}

pub(crate) fn warm_automatic_track(
    resolver: Arc<dyn SourceResolver>,
    catalog: Arc<dyn Catalog>,
    actor: Sender<Msg>,
    analysis: Arc<Analysis>,
    cancel: Arc<AtomicBool>,
    track: TrackId,
) {
    let decode = Decode {
        resolver,
        catalog,
        actor,
        analysis,
        cancel,
    };
    match decode.track(track, None, &Mutex::new(Progress::default()), None, None) {
        Measured::Saved(album) => {
            let _ = decode.actor.send(Msg::LoudnessWarmed { track, album });
        }
        Measured::Failed { rescan: true } => {
            let _ = decode.actor.send(Msg::AutomaticRescan);
        }
        _ => {}
    }
}

#[cfg(all(test, feature = "desktop-fs"))]
mod tests {
    use super::*;
    use crate::catalog::PlayRecord;
    use crate::contract::{PlayContext, Query, QueryResult, TrackInfo};
    use crossbeam_channel::unbounded;

    #[test]
    fn backoff_expiring_during_the_query_reselects_without_a_wakeup() {
        struct Clock(Mutex<Instant>);
        impl crate::LoudnessClock for Clock {
            fn now(&self) -> Instant {
                *self.0.lock().unwrap()
            }
            fn sleep_until(&self, _: Instant, _: &AtomicBool) {
                unreachable!()
            }
        }
        let start = Instant::now();
        let clock = Arc::new(Clock(Mutex::new(start)));
        let analysis = Analysis::with_clock(RETRY, clock.clone());
        analysis.failed(TrackId(7), "version", ErrorCode::Io, 0);
        let mut queries = 0;
        let (ready, deadline) = analysis
            .select_candidates(&HashSet::new(), |all, deferred| {
                assert_eq!(all, deferred);
                queries += 1;
                *clock.0.lock().unwrap() = start + RETRY;
                Ok(deferred == "[]")
            })
            .unwrap();
        assert_eq!(queries, 2);
        assert!(ready);
        assert!(deadline.is_none());
    }

    #[test]
    fn metadata_recovery_and_decode_share_one_attempt_even_after_restart() {
        let analysis = Analysis::new(RETRY);
        let id = TrackId(7);
        let now = analysis.clock.now();
        for attempts in 1..=MAX_ATTEMPTS {
            let mut manual = ManualBudget::default();
            let mut entry = mpmp_library::LoudnessQueueEntry {
                root: mpmp_library::RootId(1),
                track: mpmp_library::TrackId(id.0),
                version: "v1".into(),
                ready: false,
                released: false,
                user: true,
                retry: Some(mpmp_library::LoudnessRetry {
                    attempts,
                    retry_at_ms: 0,
                    rescan: false,
                    awaiting_metadata: true,
                }),
            };
            let missing = analysis.eligibility(&mut manual, &entry, now, false);
            if attempts == MAX_ATTEMPTS {
                assert!(matches!(missing, Eligibility::Expired));
            } else {
                assert!(matches!(missing, Eligibility::Rescan(Some(_))));
                assert_eq!(manual.failures.tracks[&id].attempts, attempts + 1);
            }

            // Recreate the scheduler with the same persisted reservation,
            // but this time the provider has successfully restored the row.
            let mut restored = ManualBudget::default();
            entry.ready = true;
            assert!(matches!(
                analysis.eligibility(&mut restored, &entry, now, false),
                Eligibility::Ready
            ));
            let (_, exhausted) = restored.record(&analysis, id, &entry.version, ErrorCode::Io);
            assert_eq!(exhausted, attempts == MAX_ATTEMPTS);
            let failure = &restored.failures.tracks[&id];
            assert_eq!(failure.attempts, attempts);
            assert!(!failure.awaiting_metadata);
        }
    }

    #[test]
    fn waveform_failure_keeps_the_pass_and_its_retry_after_a_complete_traversal() {
        let analysis = Analysis::new(RETRY);
        let track = TrackId(1);
        let gone = TrackId(2);
        let old_pass = analysis.next_pass();
        analysis.failed(track, "v1", ErrorCode::OpenFailed, old_pass);
        analysis.failed(gone, "gone", ErrorCode::OpenFailed, old_pass);
        let pass = analysis.next_pass();
        analysis.failures().tracks.get_mut(&track).unwrap().retry_at = Instant::now();
        assert_eq!(analysis.deferred(track, "v1", Some(pass)), None);
        // The traversal visited this track, then waveform warming retried it before
        // the traversal finished the rest of the library.
        assert!(!analysis.failed(track, "v1", ErrorCode::DecodeError, 0));
        let retry = analysis.finish_pass(pass, true).unwrap();
        let failures = analysis.failures();
        let failure = &failures.tracks[&track];
        assert_eq!(failure.attempts, 2);
        assert_eq!(failure.code, ErrorCode::DecodeError);
        assert_eq!(failure.retry_at, retry);
        assert!(retry > Instant::now() + RETRY);
        assert!(!failures.tracks.contains_key(&gone));
    }

    #[test]
    fn first_waveform_failure_during_a_pass_survives_until_the_next_pass() {
        let analysis = Analysis::new(RETRY);
        let pass = analysis.next_pass();
        assert!(analysis.failed(TrackId(1), "v1", ErrorCode::OpenFailed, 0));
        assert!(analysis.finish_pass(pass, true).is_some());
        // If the next traversal never visits it, it has gone away.
        let next = analysis.next_pass();
        assert!(analysis.finish_pass(next, true).is_none());
    }

    struct Unreadable(ErrorCode);
    impl crate::catalog::Browse for Unreadable {
        fn tracks(&self, _: &[TrackId]) -> Result<Vec<TrackInfo>, ContractError> {
            Ok(vec![])
        }

        fn uri_of(&self, _: TrackId) -> Result<Option<mpmp_media_io::MediaUri>, ContractError> {
            Ok(None)
        }

        fn context_tracks(&self, _: &PlayContext) -> Result<Vec<TrackId>, ContractError> {
            Ok(vec![])
        }

        fn query(&self, _: &Query) -> QueryResult {
            QueryResult::Unknown
        }
    }

    impl crate::catalog::Playlists for Unreadable {}

    impl crate::catalog::LibraryRoots for Unreadable {}

    impl crate::catalog::Actions for Unreadable {}

    impl crate::catalog::CatalogChecks for Unreadable {}

    impl crate::catalog::AgentPermissions for Unreadable {}

    impl crate::catalog::MediaResources for Unreadable {}

    impl crate::catalog::Loudness for Unreadable {
        fn loudness_file_stamp(&self, path: &Path) -> mpmp_storage::StorageResult<FileStamp> {
            Ok(FileStamp::provider(path.to_owned(), 1024, 17))
        }

        fn loudness_source(
            &self,
            _: TrackId,
        ) -> Result<Option<mpmp_library::LoudnessSource>, ContractError> {
            Err(ContractError::new(
                self.0.kind(),
                self.0,
                "file no longer matches the catalog",
            ))
        }
    }

    impl crate::catalog::TagsAndCovers for Unreadable {}

    impl crate::catalog::PlaybackHistory for Unreadable {
        fn record_play(&self, _: PlayRecord) {}
    }

    #[test]
    fn cancelled_decode_cannot_commit_a_finished_meter() {
        let catalog = Unreadable(ErrorCode::FileMissing);
        let source = mpmp_library::LoudnessSource {
            retrying: false,
            root: mpmp_library::RootId(1),
            failed: false,
            cue_missing_rate: false,
            version: "v1".into(),
            audio: mpmp_library::FileVersion {
                size: 1024,
                mtime_ms: 17,
            },
            audio_path: "content://provider/tree/root/d_opaque".into(),
            sidecar: None,
            album: mpmp_library::AlbumKey("album".into()),
        };
        let measurement = Measurement::new(&catalog, TrackId(1), &source, None).unwrap();
        let mut meter = mpmp_engine::Meter::new(44100, &[mpmp_engine::Channel::Center]).unwrap();
        meter.push(&vec![0.0; 44100]).unwrap();
        let loudness = meter.finish().unwrap();
        let cancel = AtomicBool::new(true);
        // The fake catalog rejects writes, so a call to storage would return an error.
        assert_eq!(
            measurement.complete(loudness, Some((&Analysis::new(RETRY), &cancel))),
            Ok(None)
        );
    }

    #[test]
    fn a_live_stamp_cannot_repair_an_incomplete_directory_listing() {
        let catalog = Unreadable(ErrorCode::FileMissing);
        let path = Path::new("content://provider/tree/root/d_opaque");
        let listed = mpmp_library::FileVersion {
            size: 1024,
            mtime_ms: i64::MIN,
        };
        assert_eq!(
            checked_stamp(&catalog, path, listed),
            Err(ErrorCode::RescanNeeded)
        );
    }

    #[test]
    fn provider_stamp_mismatch_is_file_changed() {
        let catalog = Unreadable(ErrorCode::FileMissing);
        let path = Path::new("content://provider/tree/root/d_opaque");
        let before = mpmp_library::FileVersion {
            size: 1024,
            mtime_ms: 17,
        };
        assert!(checked_stamp(&catalog, path, before).is_ok());
        assert_eq!(
            checked_stamp(
                &catalog,
                path,
                mpmp_library::FileVersion {
                    mtime_ms: 18,
                    ..before
                }
            ),
            Err(ErrorCode::FileChanged)
        );
        assert_eq!(
            checked_stamp(
                &catalog,
                path,
                mpmp_library::FileVersion {
                    size: 1025,
                    ..before
                }
            ),
            Err(ErrorCode::FileChanged)
        );
    }

    #[test]
    fn first_waveform_file_failure_requests_a_rescan_once() {
        for code in [
            ErrorCode::FileChanged,
            ErrorCode::FileMissing,
            ErrorCode::DecodeError,
        ] {
            let (actor, events) = unbounded();
            let analysis = Arc::new(Analysis::new(RETRY));
            let warm = || {
                warm_automatic_track(
                    Arc::new(mpmp_media_io::FileResolver),
                    Arc::new(Unreadable(code)),
                    actor.clone(),
                    Arc::clone(&analysis),
                    Arc::new(AtomicBool::new(false)),
                    TrackId(1),
                )
            };
            warm();
            if matches!(code, ErrorCode::FileChanged | ErrorCode::FileMissing) {
                assert!(matches!(events.try_recv(), Ok(Msg::AutomaticRescan)));
            }
            assert!(events.is_empty());
            warm();
            assert!(
                events.is_empty(),
                "deferred failure must not schedule repeated rescans"
            );
            assert_eq!(analysis.failures().tracks[&TrackId(1)].attempts, 1);
        }
    }
}
