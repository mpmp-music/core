//! Parsing, validation, matching and exports run on a bounded (one request)
//! worker. Only the confirmed replacement is serialized with actor mutations.
use super::*;
use crate::contract::{BackupReport, LoudnessPolicy, MissingSong};
use mpmp_library::{
    Library, LibraryError,
    metadata::backup::{Data, Matches},
};
use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

mod commit;
mod input;
mod journal;
pub(crate) use journal::{list, recover, save_newer};

type Result<T> = std::result::Result<T, ContractError>;
pub(crate) type Outcome = Result<Prepared>;
pub(crate) struct Prepared {
    report: BackupReport,
    restore: Option<(Document, Matches, Staging)>,
}

const LIMIT: u64 = 128 << 20;
const FORMAT: &str = "mpmp-backup";
#[derive(Serialize)]
struct Document {
    format: String,
    version: u32,
    created_at: i64,
    app: App,
    #[serde(skip_deserializing)] // Recount validated entries, never trust the header.
    counts: std::collections::BTreeMap<String, u32>,
    core: Data,
    playback: Playback,
    host: serde_json::Value,
}
#[derive(Serialize, Deserialize)]
struct App {
    version: String,
    platform: String,
}

// Separate from state.json, whose lenient decoder intentionally tolerates
// malformed sections and whose output preferences must remain device-local.
#[derive(Serialize, Deserialize)]
struct Playback {
    #[serde(skip)]
    interrupted: Option<mpmp_library::PlayEvent>,
    tracks: Vec<i64>,
    current_index: Option<u32>,
    position_ms: u64,
    shuffle: bool,
    repeat: SavedRepeat,
    context: Option<SavedContext>,
    volume: f32,
    muted: bool,
    replay_gain: SavedReplayGain,
    loudness_policy: LoudnessPolicy,
    lyrics_delay_ms: i32,
}
impl Playback {
    fn capture(actor: &Actor, restoring: bool) -> Self {
        let state = actor.capture_state();
        let q = state.queue;
        // Project the paused play into the safety copy only. Its history
        // becomes durable with that copy, without ending a rejected restore.
        let interrupted = actor
            .playback
            .playing
            .as_ref()
            .filter(|_| restoring)
            .and_then(|play| {
                let item = actor.playback.instances.get(&play.instance)?;
                let played_ms = actor.heard_ms(play.instance);
                if item.ended.is_some()
                    || (played_ms == 0
                        && (item.failed_tail || item.deferred_start && !item.start_announced))
                {
                    return None;
                }
                Some(mpmp_library::PlayEvent {
                    track_id: mpmp_library::TrackId(item.track.id.0),
                    context: actor
                        .playback
                        .queue
                        .context()
                        .map(crate::catalog::context_summary),
                    started_at: play.started_at_ms,
                    played_ms,
                    ended_reason: if item.failed_tail {
                        mpmp_library::EndedReason::Failed
                    } else {
                        mpmp_library::EndedReason::Stopped
                    },
                    origin: Origin::Ui.label(),
                })
            });
        Self {
            interrupted,
            tracks: q.entries.iter().map(|e| e.track).collect(),
            current_index: q.current_index,
            position_ms: q.position_ms,
            shuffle: q.shuffle,
            repeat: q.repeat.unwrap(),
            context: q.context,
            volume: state.audio.volume,
            muted: state.audio.muted,
            replay_gain: state.audio.replay_gain.unwrap(),
            loudness_policy: actor.audio.loudness_policy,
            lyrics_delay_ms: actor.metadata.shared.data().prefs.lyrics_delay_ms,
        }
    }
    fn references(&self) -> Vec<i64> {
        let mut ids = self.tracks.clone();
        if let Some(play) = &self.interrupted {
            ids.push(play.track_id.0);
        }
        if let Some(SavedContext::Tracks { tracks }) = &self.context {
            ids.extend_from_slice(tracks)
        }
        ids
    }
    fn validate(&self, local: bool) -> Result<()> {
        if (!local && self.tracks.len() > 100000)
            || self
                .current_index
                .is_some_and(|i| i as usize >= self.tracks.len())
            || self.position_ms > MAX_SAFE_INTEGER
            || !(0.0..=1.0).contains(&self.volume)
            || !(-24.0..=24.0).contains(&self.replay_gain.preamp_db)
            || !(-24.0..=24.0).contains(&self.replay_gain.fallback_preamp_db)
            || self.loudness_policy == LoudnessPolicy::Unknown
            || !(-10000..=10000).contains(&self.lyrics_delay_ms)
            || self.context.as_ref().is_some_and(|ctx| {
                (!local && serde_json::to_vec(ctx).map_or(true, |v| v.len() > 2 << 20))
                    || match ctx.to_contract() {
                        None => true,
                        Some(PlayContext::Query { query }) => {
                            !crate::catalog::track_query(&query, "query")
                                .is_ok_and(|q| q.validate().is_ok())
                        }
                        Some(PlayContext::Tracks { tracks }) => !local && tracks.len() > 100000,
                        Some(PlayContext::Playlist { playlist, .. }) => playlist.0 <= 0,
                        _ => false,
                    }
            })
        {
            return Err(invalid("invalid_backup"));
        }
        Ok(())
    }
}
fn invalid(reason: &str) -> ContractError {
    ContractError::invalid(ErrorCode::InvalidRequest, reason)
}
fn failure(error: impl std::fmt::Display) -> ContractError {
    let s = error.to_string().to_lowercase();
    if s.contains("no space") || s.contains("disk is full") || s.contains("disk full") {
        return ContractError::failed(ErrorCode::DeviceStorageFull, "no_space");
    }
    if s.contains("backup_too_large") {
        return invalid("backup_too_large");
    }
    ContractError::failed(ErrorCode::Io, "backup_io")
}
fn library_error(err: LibraryError) -> ContractError {
    if err.is_device_full() {
        return ContractError::failed(ErrorCode::DeviceStorageFull, "no_space");
    }
    match err {
        LibraryError::Corrupt(reason) => invalid(&reason),
        e => failure(e),
    }
}
fn host_ok(host: &serde_json::Value) -> bool {
    fn clean(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(o) => o.iter().all(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                !["key", "token", "secret", "credential", "password"]
                    .iter()
                    .any(|name| lower.contains(name))
                    && clean(v)
            }),
            serde_json::Value::Array(a) => a.iter().all(clean),
            _ => true,
        }
    }
    (host.is_null() || host.is_object())
        && clean(host)
        && serde_json::to_vec(host).is_ok_and(|v| v.len() <= 65536)
}
struct HashReader<R> {
    inner: R,
    hash: Sha256,
}
impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}
fn local_data(lib: &Library, playback: &mut Playback, safety: Option<&Path>) -> Result<Data> {
    let mut skipped = 0;
    if safety.is_none() {
        skipped = playback.tracks.len().saturating_sub(100000);
        playback.tracks.truncate(100000);
        if playback.current_index.is_some_and(|i| i >= 100000) {
            playback.current_index = Some(0);
            playback.position_ms = 0;
        }
        if let Some(SavedContext::Tracks { tracks }) = &mut playback.context {
            skipped += tracks.len().saturating_sub(100000);
            tracks.truncate(100000);
        }
        if playback
            .context
            .as_ref()
            .is_some_and(|ctx| serde_json::to_vec(ctx).is_ok_and(|v| v.len() > 2 << 20))
        {
            playback.context = None;
            skipped += 1;
        }
    }
    playback
        .validate(safety.is_some())
        .map_err(|_| invalid("local_data"))?;
    let mut data = lib
        .backup_data(
            &playback.references(),
            matches!(playback.context, Some(SavedContext::Query { .. })),
            safety,
        )
        .map_err(|e| match e {
            LibraryError::Corrupt(ref reason) if reason == "invalid_backup" => {
                invalid("local_data")
            }
            other => library_error(other),
        })?;
    if let Some(play) = playback.interrupted.take() {
        data.add_interrupted_play(play);
    }
    data.limited_rows += skipped as u32;
    let ids = data.track_ids();
    let mut keep = |id: &i64| {
        let found = ids.contains(id);
        if !found {
            data.invalid_rows += 1;
        }
        found
    };
    if let Some(index) = playback.current_index {
        let before = playback.tracks[..index as usize]
            .iter()
            .filter(|id| ids.contains(id))
            .count();
        if !ids.contains(&playback.tracks[index as usize]) {
            playback.position_ms = 0;
        }
        playback.tracks.retain(&mut keep);
        playback.current_index =
            (!playback.tracks.is_empty()).then_some(if before < playback.tracks.len() {
                before as u32
            } else {
                0
            });
    } else {
        playback.tracks.retain(&mut keep);
    }
    if let Some(SavedContext::Tracks { tracks }) = &mut playback.context {
        tracks.retain(keep);
    }
    Ok(data)
}

fn resolve(lib: &Library, path: &str) -> Result<PathBuf> {
    if let Some(id) = path.strip_prefix("safety:") {
        journal::safety_path(lib, id)
    } else if path.is_empty() || path.len() > 16384 {
        Err(invalid("invalid_backup"))
    } else {
        Ok(path.into())
    }
}
impl Document {
    fn new(core: Data, playback: Playback, host: serde_json::Value) -> Self {
        let mut counts = core.counts();
        counts.insert("queue".into(), playback.tracks.len() as u32);
        Self {
            format: FORMAT.into(),
            version: 1,
            created_at: unix_ms(),
            app: App {
                version: env!("CARGO_PKG_VERSION").into(),
                platform: std::env::consts::OS.into(),
            },
            counts,
            core,
            playback,
            host,
        }
    }
    fn fit_export(&mut self, limit: u64) -> io::Result<()> {
        if self.counts["pictures"] == 0 {
            return Ok(());
        }
        // Measure the actual JSON, including base64, without buffering a second document.
        struct Size(u64);
        impl Write for Size {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0 += bytes.len() as u64;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut size = Size(0);
        serde_json::to_writer(&mut size, &self)?;
        if size.0 > limit {
            self.core.trim_export_photos(size.0 - limit);
            self.counts = self.core.counts();
            self.counts
                .insert("queue".into(), self.playback.tracks.len() as u32);
        }
        Ok(())
    }
    fn write(&self, path: &Path, limit: u64) -> io::Result<()> {
        let parent = path.parent().unwrap_or(Path::new("."));
        let mut file = tempfile::Builder::new()
            .prefix(".mpmp-backup-")
            .tempfile_in(parent)?;
        {
            let mut out = io::BufWriter::with_capacity(128 << 10, file.as_file_mut());
            serde_json::to_writer(&mut out, self)?;
            out.flush()?;
        }
        if file.as_file().metadata()?.len() > limit {
            return Err(io::Error::other("backup_too_large"));
        }
        file.as_file().sync_all()?;
        file.persist(path)?;
        journal::sync_dir(parent)
    }
    fn load(path: &Path, safety: bool) -> Result<(Self, Sha256)> {
        let limit = if safety { u64::MAX - 1 } else { LIMIT };
        let info = fs::symlink_metadata(path).map_err(failure)?;
        if !info.is_file() {
            return Err(invalid("invalid_backup"));
        }
        if info.len() > limit {
            return Err(invalid("backup_too_large"));
        }
        let mut reader = io::BufReader::with_capacity(
            128 << 10,
            HashReader {
                inner: fs::File::open(path).map_err(failure)?.take(limit + 1),
                hash: Sha256::new(),
            },
        );
        let mut doc: Self = match input::read(&mut reader, safety) {
            Ok(doc) => doc,
            Err(e) if e.is_io() => return Err(failure(e)),
            Err(_) => {
                // Future versions may no longer deserialize as version 1.
                let header =
                    io::BufReader::new(fs::File::open(path).map_err(failure)?.take(limit + 1));
                if input::newer(header) {
                    return Err(invalid("newer_backup"));
                }
                return Err(invalid("invalid_backup"));
            }
        };
        let reader = reader.into_inner();
        if reader.inner.limit() == 0 {
            return Err(invalid("backup_too_large"));
        }
        if doc.format != FORMAT || doc.version == 0 {
            return Err(invalid("invalid_backup"));
        }
        if doc.version > 1 {
            return Err(invalid("newer_backup"));
        }
        let digest = reader.hash;
        if !host_ok(&doc.host)
            || !(0..=253402300799999).contains(&doc.created_at)
            || doc.app.version.len() > 256
            || doc.app.platform.len() > 256
        {
            return Err(invalid("invalid_backup"));
        }
        doc.playback.validate(safety)?;
        doc.core
            .validate(&doc.playback.references(), path.parent().filter(|_| safety))
            .map_err(library_error)?;
        Ok((doc, digest))
    }
    fn report(&self) -> BackupReport {
        let mut counts = self.core.counts();
        counts.insert("queue".into(), self.playback.tracks.len() as u32);
        let mut warnings = std::collections::BTreeMap::new();
        if self.core.invalid_rows > 0 {
            warnings.insert("invalid_rows".into(), self.core.invalid_rows);
        }
        if self.core.missing_photos > 0 {
            warnings.insert("missing_photos".into(), self.core.missing_photos);
        }
        for (key, n) in [
            ("limited_photos", self.core.limited_photos),
            ("limited_rows", self.core.limited_rows),
        ] {
            if n > 0 {
                warnings.insert(key.into(), n);
            }
        }
        BackupReport {
            warnings,
            version: 1,
            created_at: self.created_at,
            counts,
            ..Default::default()
        }
    }
}
// Own the staging directory until the actor takes responsibility. Dropping
// an undelivered message (including a queued one at shutdown) rolls it back.
struct Staging(Option<PathBuf>);
impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take()
            && let Err(error) = journal::discard(&dir, None)
        {
            tracing::warn!(%error,"could not discard cancelled backup");
        }
    }
}
fn check_cancel(cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err(ContractError::failed(
            ErrorCode::CoreStopped,
            "core stopped",
        ));
    }
    Ok(())
}
fn prepare(
    lib: Library,
    command: Command,
    playback: Option<Playback>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Outcome {
    check_cancel(cancel)?;
    let (path, expected) = match command {
        Command::ExportBackup { path, host } => {
            if !host_ok(&host) {
                return Err(invalid("local_data"));
            }
            if path.starts_with("safety:") {
                return Err(invalid("invalid_backup"));
            }
            let path = resolve(&lib, &path)?;
            let mut playback = playback.expect("export snapshot");
            let data = local_data(&lib, &mut playback, None)?;
            let mut doc = Document::new(data, playback, host);
            doc.fit_export(LIMIT).map_err(failure)?;
            doc.write(&path, LIMIT).map_err(failure)?;
            return Ok(Prepared {
                report: doc.report(),
                restore: None,
            });
        }
        Command::AcknowledgeRestore { safety_id } => {
            let mut report = BackupReport::default();
            if !journal::acknowledge(&lib, &safety_id)? {
                journal::deferred(&mut report);
            }
            return Ok(Prepared {
                report,
                restore: None,
            });
        }
        Command::InspectBackup { path } => (path, None),
        Command::RestoreBackup {
            path,
            expected,
            host,
        } if host_ok(&host) => (path, Some((expected, host))),
        _ => return Err(invalid("local_data")),
    };
    let (mut doc, digest) = Document::load(&resolve(&lib, &path)?, path.starts_with("safety:"))?;
    check_cancel(cancel)?;
    let mut m = lib.match_backup(&doc.core).map_err(library_error)?;
    let token = format!("{:x}", digest.chain_update(&m.fingerprint).finalize());
    let mut report = doc.report();
    report.skipped_plays = doc.core.skipped_plays(&m) as u32;
    report.skipped_choices = doc.core.skipped_choices(&m) as u32;
    report.matched_loudness = doc.core.matched_loudness(&m) as u32;
    report.unmatched = doc.core.missing(&m).count() as u32;
    report.matched = report.counts["tracks"] - report.unmatched;
    for (name, count) in [
        ("albums", m.skipped_albums),
        ("encodings", m.skipped_encodings),
        ("playlists", m.skipped.len()),
    ] {
        if count > 0 {
            report.warnings.insert(name.into(), count as u32);
        }
    }
    report.skipped_playlists = m
        .skipped
        .iter()
        .take(1000)
        .map(|(name, reason)| crate::contract::SkippedPlaylist {
            name: name.chars().take(256).collect(),
            reason: reason.to_string(),
        })
        .collect();
    if let Some(SavedContext::Query { query }) = &mut doc.playback.context {
        let contract =
            serde_json::from_value(query.clone()).map_err(|_| invalid("invalid_backup"))?;
        let mut filter = crate::catalog::track_query(&contract, "query")?;
        if m.remap_query(&mut filter).is_err() {
            doc.playback.context = None;
            report.warnings.insert("queue_query".into(), 1);
        } else {
            *query = serde_json::to_value(
                crate::catalog::contract_query(&filter).map_err(|_| invalid("invalid_backup"))?,
            )
            .map_err(failure)?;
        }
    }
    let restore = if let Some((expected, host)) = expected {
        if token != expected {
            return Err(invalid("backup_changed"));
        }
        doc.core
            .prepare_album_gains(&mut m)
            .map_err(library_error)?;
        report.missing = doc
            .core
            .missing(&m)
            .take(1000)
            .map(|t| MissingSong {
                title: t.title.chars().take(256).collect(),
                artist: t.artist.chars().take(256).collect(),
                relative_path: t.relative_path.chars().take(512).collect(),
            })
            .collect();
        check_cancel(cancel)?;
        let mut playback = playback.expect("safety snapshot");
        let dir = lib.backup_directory();
        if dir.join(journal::TXN).try_exists().map_err(failure)? {
            return Err(invalid("restore_finishing"));
        }
        journal::begin(dir)?;
        let staging = Staging(Some(dir.to_owned()));
        let data = local_data(&lib, &mut playback, Some(&dir.join(journal::TXN)))?;
        check_cancel(cancel)?;
        journal::prepare(
            dir,
            Document::new(data, playback, host),
            &mut report,
            &doc.host,
        )?;
        check_cancel(cancel)?;
        Some((doc, m, staging))
    } else {
        report.token = Some(token);
        None
    };
    Ok(Prepared { report, restore })
}

impl Actor {
    pub(super) fn start_backup(&mut self, answer: Answer) {
        let Some(lib) = self.catalog.metadata_store().cloned() else {
            return self.finish(answer, Err(crate::catalog::not_supported("backup")));
        };
        if self.requests.backup.is_some()
            || (!self.scans.jobs.is_empty()
                && !matches!(answer.command, Command::AcknowledgeRestore { .. }))
        {
            return self.finish(
                answer,
                Err(ContractError::failed(ErrorCode::JobBusy, "scan_running").retryable()),
            );
        }
        if matches!(answer.command, Command::RestoreBackup { .. }) {
            // Do not admit a restore while another accepted command still
            // has a continuation that could change the user snapshot.
            if !self.requests.waiting.is_empty()
                || !self.roots.releasing.is_empty()
                || !self.workers.tag_jobs.is_empty()
                || self.metadata.waiting().next().is_some()
            {
                return self.finish(
                    answer,
                    Err(ContractError::failed(ErrorCode::JobBusy, "restore_busy").retryable()),
                );
            }
            self.pause();
        }
        let cancel = self.cancel_backup.clone();
        let tx = self.tx.clone();
        let command = answer.command.clone();
        let playback = matches!(
            command,
            Command::RestoreBackup { .. } | Command::ExportBackup { .. }
        )
        .then(|| Playback::capture(self, matches!(command, Command::RestoreBackup { .. })));
        let spawned = std::thread::Builder::new()
            .name("backup".into())
            .stack_size(8 << 20)
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    prepare(lib, command, playback, &cancel)
                }))
                .unwrap_or_else(|_| Err(invalid("invalid_backup")));
                let _ = tx.send(Msg::Backup(Box::new(outcome)));
            });
        match spawned {
            Err(e) => self.finish(answer, Err(failure(e))),
            Ok(thread) => {
                self.requests.backup_thread = Some(thread);
                self.requests.backup = Some(answer);
            }
        }
    }
    pub(super) fn join_backup(&mut self) {
        if let Some(worker) = self.requests.backup_thread.take() {
            let _ = worker.join();
        }
    }
    pub(super) fn backup_ready(&mut self, outcome: Outcome) {
        self.join_backup();
        let Some(answer) = self.requests.backup.take() else {
            return;
        };
        self.publication.cause = Some(answer.origin.clone());
        let result = outcome.and_then(
            |Prepared {
                 mut report,
                 restore,
             }| {
                if let Some((doc, matches, mut staging)) = restore {
                    check_cancel(&self.cancel_backup)?;
                    staging.0.take();
                    self.commit_restore(doc, matches, &mut report)?;
                }
                Ok(Receipt {
                    changed: !matches!(answer.command, Command::InspectBackup { .. }),
                    backup: (!matches!(answer.command, Command::AcknowledgeRestore { .. })
                        || !report.warnings.is_empty())
                    .then(|| Box::new(report)),
                    queue_revision: self.playback.queue.revision(),
                    ..Default::default()
                })
            },
        );
        self.finish(answer, result);
        self.publication.cause = None;
        for msg in std::mem::take(&mut self.requests.deferred_scans) {
            self.handle(msg);
        }
    }
}
