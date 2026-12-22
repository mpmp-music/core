//! Library-backed scans through core, with NullOutput only. A gated resolver makes
//! cancellation/file-change races deterministic without long media or timing sleeps.
#[path = "loudness/playback_tap.rs"]
mod playback_tap;
mod support;

use crossbeam_channel::{Receiver, Sender};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::{Accessor, Tag, TagType};
use mpmp_core::contract::*;
use mpmp_core::{CoreConfig, CoreHandle, SubscribeOptions, Subscription};
use mpmp_media_io::{ByteSource, FileResolver, MediaUri, ResolvedSource, SourceResolver};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

struct Gate {
    entered: Sender<()>,
    release: Receiver<()>,
}

/// Analysis decodes: counted (`.1`), by file name (`.3`); `.2`: how many more times a
/// file name supplies readable, invalid media. The last field sets the percentage
/// of the file readable before a one-shot timeout (zero disables the timeout).
#[derive(Default)]
struct Resolver(
    Mutex<Option<Gate>>,
    std::sync::atomic::AtomicUsize,
    Mutex<std::collections::HashMap<String, usize>>,
    Mutex<std::collections::HashMap<String, usize>>,
    std::sync::atomic::AtomicU64,
);

impl Resolver {
    fn corrupt(&self, name: &str, times: usize) {
        self.2.lock().unwrap().insert(name.into(), times);
    }
    fn attempts(&self, name: &str) -> usize {
        self.3.lock().unwrap().get(name).copied().unwrap_or(0)
    }
}

struct InterruptedStream(Arc<dyn ByteSource>, u64);

impl ByteSource for InterruptedStream {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let cutoff = self.len().unwrap() * self.1 / 100;
        if offset >= cutoff {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let count = buf.len().min((cutoff - offset) as usize);
        self.0.read_at(offset, &mut buf[..count])
    }
    fn len(&self) -> Option<u64> {
        self.0.len()
    }
    fn is_seekable(&self) -> bool {
        true
    }
}

impl SourceResolver for Resolver {
    fn open(&self, uri: &MediaUri) -> Result<Arc<dyn ByteSource>, mpmp_media_io::Error> {
        if std::thread::current().name() == Some("core-loudness") {
            let path = uri.to_file_path().unwrap();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if let Some(left) = self.2.lock().unwrap().get_mut(&name)
                && *left > 0
            {
                *left -= 1;
                self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                *self.3.lock().unwrap().entry(name).or_default() += 1;
                let size = path.metadata().unwrap().len() as usize;
                return Ok(Arc::new(mpmp_media_io::MemorySource::new(vec![0; size])));
            }
        }
        if matches!(
            std::thread::current().name(),
            Some("core-loudness" | "core-waveforms")
        ) {
            let percent = self.4.swap(0, std::sync::atomic::Ordering::Relaxed);
            if percent > 0 {
                return Ok(Arc::new(InterruptedStream(
                    mpmp_media_io::open(self.resolve(uri)?)?,
                    percent,
                )));
            }
        }
        mpmp_media_io::open(self.resolve(uri)?)
    }

    fn resolve(&self, uri: &MediaUri) -> Result<ResolvedSource, mpmp_media_io::Error> {
        if matches!(
            std::thread::current().name(),
            Some("core-loudness" | "core-waveforms")
        ) {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = uri.to_file_path().unwrap();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            *self.3.lock().unwrap().entry(name.clone()).or_default() += 1;
        }
        if std::thread::current().name() == Some("core-loudness") {
            let gate = self.0.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.entered.send(()).unwrap();
                gate.release.recv_timeout(TIMEOUT).unwrap();
            }
        }
        FileResolver.resolve(uri)
    }
}

struct Fixture {
    audio: mpmp_engine::NullOutputHandle,
    core: CoreHandle,
    sub: Subscription,
    lib: mpmp_library::Library,
    music: PathBuf,
    ids: Vec<TrackId>,
    resolver: Arc<Resolver>,
    _dir: mpmp_test_support::TempDir,
}

use support::run;

fn ok(result: CommandResult) -> Receipt {
    match result {
        CommandResult::Ok(r) => r,
        other => panic!("{other:?}"),
    }
}

fn wait(sub: &Subscription, predicate: impl Fn(&EventEnvelope) -> bool) -> EventEnvelope {
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        assert!(std::time::Instant::now() < deadline, "event missing");
        if let Ok(e) = sub.events.recv_timeout(Duration::from_millis(20))
            && predicate(&e)
        {
            return e;
        }
    }
}

fn finished(f: &Fixture, job: JobId) -> EventEnvelope {
    wait(
        &f.sub,
        |e| matches!(e.event,Event::JobFinished{job:id,..} if id==job),
    )
}

fn fixture() -> Fixture {
    fixture_with_auto(false)
}

fn fixture_with_auto(automatic: bool) -> Fixture {
    fixture_with(automatic, Resolver::default(), None)
}

fn fixture_with(automatic: bool, resolver: Resolver, retry: Option<Duration>) -> Fixture {
    let dir = mpmp_test_support::TempDir::new().unwrap();
    let music = dir.path().join("music");
    std::fs::create_dir(&music).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures");
    for part in ["a", "b", "c"] {
        let path = music.join(format!("{part}.flac"));
        std::fs::copy(source.join(format!("sine44_{part}.flac")), &path).unwrap();
        let mut file = lofty::read_from_path(&path).unwrap();
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title(part.into());
        tag.set_artist("Artist".into());
        tag.set_album("Album".into());
        file.insert_tag(tag);
        file.save_to_path(&path, Default::default()).unwrap();
    }
    let lib = mpmp_library::Library::open(&dir.path().join("library.db")).unwrap();
    let resolver = Arc::new(resolver);
    let output = support::null_output();
    let audio = output.handle();
    let core = CoreHandle::start(
        Box::new(output),
        resolver.clone(),
        Arc::new(lib.clone()),
        CoreConfig {
            automatic_loudness_scan: (!automatic).then_some(false),
            automatic_loudness_retry: retry,
            ..Default::default()
        },
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    let root = ok(run(
        &core,
        Command::AddRoot {
            path: music.to_string_lossy().into_owned(),
        },
        Origin::Ui,
    ));
    wait(
        &sub,
        |e| matches!(e.event,Event::JobFinished{job,..} if Some(job)==root.job),
    );
    wait(&sub, |e| matches!(e.event, Event::LibraryChanged));
    let QueryResult::Tracks { tracks, .. } = core.query(Query::Tracks {
        query: TrackQuery::default(),
        offset: 0,
        limit: 100,
        tags: vec![],
    }) else {
        panic!()
    };
    let mut tracks = tracks;
    tracks.sort_by(|a, b| a.path.cmp(&b.path));
    Fixture {
        audio,
        core,
        sub,
        lib,
        music,
        ids: tracks.into_iter().map(|t| t.id).collect(),
        resolver,
        _dir: dir,
    }
}

fn gate(f: &Fixture) -> (Receiver<()>, Sender<()>) {
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    *f.resolver.0.lock().unwrap() = Some(Gate {
        entered: entered_tx,
        release: release_rx,
    });
    (entered_rx, release_tx)
}

fn data(f: &Fixture, id: TrackId) -> Option<LoudnessInfo> {
    match f.core.query(Query::Loudness { track: id }) {
        QueryResult::Loudness { loudness, .. } => loudness,
        other => panic!("{other:?}"),
    }
}

fn measured(f: &Fixture, check: impl Fn() -> bool) {
    if !check() {
        wait(&f.sub, |e| {
            assert!(!matches!(
                e.event,
                Event::JobProgress {
                    kind: JobKind::LoudnessScan,
                    ..
                } | Event::JobFinished {
                    kind: JobKind::LoudnessScan,
                    ..
                }
            ));
            matches!(e.event, Event::TracksChanged { .. }) && check()
        });
    }
}

fn album_ready(f: &Fixture) {
    measured(f, || {
        f.ids
            .iter()
            .all(|id| data(f, *id).is_some_and(|m| m.album_lufs.is_some()))
    });
}

fn counts(core: &CoreHandle) -> (u64, LoudnessQueueStatus) {
    match core.query(Query::LoudnessStatus) {
        QueryResult::LoudnessStatus {
            measured, manual, ..
        } => (measured, manual),
        other => panic!("{other:?}"),
    }
}

#[test]
fn default_automatically_measures_imports_and_reuses_unchanged_album_members() {
    let f = fixture_with_auto(true);
    album_ready(&f);
    // The same catalog read carries the provenance of the effective gain pairs.
    let QueryResult::TrackRows { tracks } = f.core.query(Query::TrackRows {
        tracks: f.ids.clone(),
        tags: vec![],
    }) else {
        panic!()
    };
    for track in tracks {
        let rg = track.replay_gain.unwrap();
        assert_eq!(rg.track_source, GainDataSource::Automatic);
        assert_eq!(rg.album_source, GainDataSource::Automatic);
    }
    let before: Vec<_> = f.ids.iter().map(|id| data(&f, *id).unwrap()).collect();
    for value in &before {
        assert!(value.album_lufs.is_some());
    }
    let calls = f.resolver.1.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(calls, 3);
    // A scan that finds everything as it was gives no pass anything to do: none runs (the
    // next pass seen below is the one for the edit, which measures one track).
    let job = ok(run(&f.core, Command::Rescan, Origin::Ui)).job.unwrap();
    finished(&f, job);
    assert_eq!(
        f.resolver.1.load(std::sync::atomic::Ordering::Relaxed),
        calls
    );
    // Editing one valid FLAC changes its version. Its siblings retain their statistics.
    let path = f.music.join("a.flac");
    let mut file = lofty::read_from_path(&path).unwrap();
    file.primary_tag_mut()
        .unwrap()
        .set_title("changed title".into());
    file.save_to_path(&path, Default::default()).unwrap();
    let job = ok(run(&f.core, Command::Rescan, Origin::Ui)).job.unwrap();
    finished(&f, job);
    measured(&f, || {
        data(&f, f.ids[0])
            .is_some_and(|m| m.measured_at_ms != before[0].measured_at_ms && m.album_lufs.is_some())
    });
    assert_eq!(
        f.resolver.1.load(std::sync::atomic::Ordering::Relaxed),
        calls + 1
    );
    assert_eq!(
        data(&f, f.ids[1]).unwrap().measured_at_ms,
        before[1].measured_at_ms
    );
    assert_eq!(
        data(&f, f.ids[2]).unwrap().measured_at_ms,
        before[2].measured_at_ms
    );
}

#[test]
fn restart_resumes_from_persistent_statistics_without_decoding_cached_tracks() {
    let f = fixture_with_auto(true);
    album_ready(&f);
    let before: Vec<_> = f.ids.iter().map(|id| data(&f, *id)).collect();
    let calls = f.resolver.1.load(std::sync::atomic::Ordering::Relaxed);
    drop(f.core);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig::default(),
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    // A new file gives a pass work after subscribing, also when the startup pass ended
    // before: only it is decoded.
    // Untagged: in no album, so the others' album values stay as they are.
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures");
    std::fs::copy(source.join("sine44_c.flac"), f.music.join("d.flac")).unwrap();
    let ticket = ok(run(&core, Command::Rescan, Origin::Ui));
    wait(&sub, |e| {
        matches!(
            e.event,
            Event::JobFinished {
                job,
                kind: JobKind::Scan,
                ..
            } if Some(job) == ticket.job,
        )
    });
    wait(&sub, |e| {
        e.origin.is_none() && matches!(e.event, Event::TracksChanged { .. }) && counts(&core).0 == 4
    });
    for (id, before) in f.ids.iter().zip(before) {
        assert_eq!(
            core.query(Query::Loudness { track: *id }),
            QueryResult::Loudness {
                loudness: before,
                partial: None
            }
        );
    }
    assert_eq!(
        f.resolver.1.load(std::sync::atomic::Ordering::Relaxed),
        calls + 1
    );
}

#[test]
fn concurrent_waveform_request_shares_automatic_decode() {
    let f = fixture();
    drop(f.core);
    let (entered_tx, entered) = crossbeam_channel::bounded(1);
    let (release, release_rx) = crossbeam_channel::bounded(1);
    *f.resolver.0.lock().unwrap() = Some(Gate {
        entered: entered_tx,
        release: release_rx,
    });
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig::default(),
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    entered.recv_timeout(TIMEOUT).unwrap();
    let target = counts(&core).1.current_track.unwrap();
    assert_eq!(
        core.query(Query::Waveform { track: target }),
        QueryResult::Waveform { waveform: None }
    );
    ok(run(&core, Command::Pause, Origin::Ui));
    release.send(()).unwrap();
    let mut ready = 0;
    let mut completed = false;
    let deadline = std::time::Instant::now() + TIMEOUT;
    while ready < 2 || !completed {
        assert!(
            std::time::Instant::now() < deadline,
            "analysis events missing"
        );
        if let Ok(event) = sub.events.recv_timeout(Duration::from_millis(10)) {
            match event.event {
                Event::WaveformReady { track } if track == target => ready += 1,
                Event::LoudnessQueueChanged { manual } if manual.remaining == 0 => completed = true,
                _ => {}
            }
        }
    }
    assert_eq!(f.resolver.1.load(std::sync::atomic::Ordering::Relaxed), 3);
}

fn engine_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../engine/tests/fixtures")
        .join(name)
}

fn rescan(f: &Fixture) {
    let job = ok(run(&f.core, Command::Rescan, Origin::Ui)).job.unwrap();
    finished(f, job);
}

#[test]
fn a_track_that_cannot_be_measured_is_not_decoded_again_until_its_file_changes() {
    let resolver = Resolver::default();
    resolver.corrupt("b.flac", usize::MAX);
    let f = fixture_with(true, resolver, None);
    measured(&f, || {
        counts(&f.core).0 == 2 && f.resolver.attempts("b.flac") == 1
    });
    assert!(data(&f, f.ids[1]).is_none());
    assert_eq!(f.resolver.attempts("b.flac"), 1);
    // A later import skips the failed version and decodes the new file.
    std::fs::copy(engine_fixture("sine44_a.flac"), f.music.join("d.flac")).unwrap();
    rescan(&f);
    measured(&f, || counts(&f.core).0 == 3);
    assert!(data(&f, f.ids[1]).is_none());
    assert_eq!(f.resolver.attempts("b.flac"), 1);
    // Another version of the file is tried at once.
    f.resolver.corrupt("b.flac", 0);
    let file = std::fs::File::options()
        .write(true)
        .open(f.music.join("b.flac"))
        .unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    drop(file);
    rescan(&f);
    album_ready(&f);
    assert_eq!(f.resolver.attempts("b.flac"), 2);
    assert!(data(&f, f.ids[0]).unwrap().album_lufs.is_some());
}

#[test]
fn tag_edits_and_removed_folders_keep_measurements_and_rebuild_albums_without_decoding() {
    let f = fixture_with_auto(true);
    album_ready(&f);
    let calls = f.resolver.1.load(std::sync::atomic::Ordering::Relaxed);
    let before = data(&f, f.ids[0]).unwrap();
    // Only tags change: the measurement moves to the file's new stamp; the album (whose
    // aggregate an edit drops) comes back from the stored statistics.
    let job = ok(run(
        &f.core,
        Command::EditTags {
            tracks: vec![f.ids[0]],
            changes: vec![TagChange::Set {
                key: "title".into(),
                values: vec!["retitled".into()],
            }],
        },
        Origin::Ui,
    ))
    .job
    .unwrap();
    finished(&f, job);
    album_ready(&f);
    let after = data(&f, f.ids[0]).unwrap();
    assert_eq!(after.measured_at_ms, before.measured_at_ms);
    assert_eq!(after.integrated_lufs, before.integrated_lufs);
    // A second folder with a member of the same album: removing the folder drops the
    // album's aggregate; a pass rebuilds it for the members left.
    let other = f.music.parent().unwrap().join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::copy(f.music.join("c.flac"), other.join("c2.flac")).unwrap();
    let added = ok(run(
        &f.core,
        Command::AddRoot {
            path: other.to_string_lossy().into_owned(),
        },
        Origin::Ui,
    ));
    finished(&f, added.job.unwrap());
    measured(&f, || {
        counts(&f.core).0 == 4 && data(&f, f.ids[0]).is_some_and(|m| m.album_lufs.is_some())
    });
    let with_four = data(&f, f.ids[0]).unwrap().album_lufs;
    ok(run(
        &f.core,
        Command::RemoveRoot {
            root: added.root.unwrap(),
        },
        Origin::Ui,
    ));
    album_ready(&f);
    assert!(data(&f, f.ids[0]).unwrap().album_lufs.is_some());
    assert!(with_four.is_some());
    assert_eq!(
        f.resolver.1.load(std::sync::atomic::Ordering::Relaxed),
        calls + 1
    );
}

#[test]
fn a_failed_import_stays_idle_until_explicit_retry() {
    let resolver = Resolver::default();
    resolver.corrupt("b.flac", 1);
    let f = fixture_with(true, resolver, Some(Duration::from_millis(200)));
    wait_for_drain(&f, 3);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.resolver.attempts("b.flac"), 1);
    assert_eq!(counts(&f.core).1, LoudnessQueueStatus::default());
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::RetryFailed,
        },
    );
    album_ready(&f);
    assert_eq!(f.lib.loudness_counts().unwrap().failed, 0);
    assert_eq!(f.resolver.attempts("b.flac"), 2);
}

#[test]
fn automatic_progress_and_saved_values_are_announced_in_batches() {
    let f = fixture_with_auto(true);
    album_ready(&f);
    let tracks = 120;
    for i in 0..tracks {
        let path = f.music.join(format!("{i:03}.flac"));
        std::fs::copy(engine_fixture("sine44_a.flac"), &path).unwrap();
        let mut file = lofty::read_from_path(&path).unwrap();
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title(format!("{i}"));
        tag.set_artist("Artist".into());
        tag.set_album(format!("Album {}", i / 2));
        file.insert_tag(tag);
        file.save_to_path(&path, Default::default()).unwrap();
    }
    rescan(&f);
    let mut changes = 0;
    let mut sequence = 0;
    let mut progress_at = Vec::new();
    let started = std::time::Instant::now();
    loop {
        let e = f
            .sub
            .events
            .recv_timeout(TIMEOUT)
            .expect("manual lane did not finish");
        assert!(!matches!(e.event, Event::Resync { .. }));
        assert!(!matches!(
            e.event,
            Event::JobProgress {
                kind: JobKind::LoudnessScan,
                ..
            } | Event::JobFinished {
                kind: JobKind::LoudnessScan,
                ..
            }
        ));
        assert!(e.seq > sequence);
        sequence = e.seq;
        match e.event {
            Event::TracksChanged { .. } if e.origin.is_none() => changes += 1,
            Event::LoudnessQueueChanged { manual } => {
                progress_at.push(std::time::Instant::now());
                if manual.remaining == 0 && counts(&f.core).0 == (tracks + 3) {
                    break;
                }
            }
            _ => {}
        }
    }
    let batches = started.elapsed().as_millis() as usize / 100 + 3;
    assert!(progress_at.len() <= batches, "{progress_at:?}");
    assert!(changes <= batches, "{changes} > {batches}");
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    until(|| {
        let albums = conn
            .query_row("SELECT count(*) FROM album_loudness", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        (albums as u64 == tracks / 2 + 1).then_some(())
    });
}

#[test]
fn missing_statistics_backfill_rebuilds_an_existing_album_with_all_members_on_one_page() {
    let f = fixture();
    let mut members: Vec<_> = f
        .ids
        .iter()
        .map(|id| {
            let track = mpmp_library::TrackId(id.0);
            let source = f.lib.loudness_source(track).unwrap().unwrap();
            (track, source)
        })
        .collect();
    members.sort_by_key(|(id, _)| *id);
    let stored = f
        .lib
        .store_loudness(
            members
                .iter()
                .map(|(track, source)| mpmp_library::LoudnessUpdate {
                    analysis_incomplete: false,
                    track: *track,
                    version: source.version.clone(),
                    integrated_lufs: Some(-10.0),
                    sample_peak: 0.5,
                    statistics: None,
                })
                .collect(),
            vec![mpmp_library::AlbumLoudnessUpdate {
                album: members[0].1.album.clone(),
                members: members
                    .iter()
                    .map(|(id, source)| (*id, source.version.clone()))
                    .collect(),
                integrated_lufs: -10.0,
                sample_peak: 0.5,
            }],
        )
        .unwrap();
    assert_eq!(stored.album_count, 1);
    let Fixture {
        core,
        lib,
        resolver,
        music,
        ids,
        audio,
        _dir,
        sub,
    } = f;
    drop(core);
    drop(sub);
    drop(lib);
    let path = _dir.path().join("library.db");
    // Keep the current schema. Measurements without gating statistics are a valid
    // persistent state and must resume automatic analysis after a restart.
    let lib = mpmp_library::Library::open(&path).unwrap();
    let page = lib.automatic_loudness_tracks(0, 128).unwrap();
    assert_eq!(page.len(), 3);
    assert!(page.iter().all(|c| !c.measured && !c.album_pending));
    assert!(
        lib.loudness(mpmp_library::TrackId(ids[0].0))
            .unwrap()
            .unwrap()
            .album_lufs
            .is_some()
    );
    // Gate startup so the completion cannot be published before subscription.
    let (entered_tx, entered) = crossbeam_channel::bounded(1);
    let (release, release_rx) = crossbeam_channel::bounded(1);
    *resolver.0.lock().unwrap() = Some(Gate {
        entered: entered_tx,
        release: release_rx,
    });
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        resolver.clone(),
        Arc::new(lib.clone()),
        CoreConfig::default(),
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    let f = Fixture {
        core,
        lib,
        resolver,
        music,
        ids,
        audio,
        _dir,
        sub,
    };
    entered.recv_timeout(TIMEOUT).unwrap();
    release.send(()).unwrap();
    measured(&f, || {
        f.ids.iter().all(|id| {
            let statistics = f
                .lib
                .loudness_statistics(mpmp_library::TrackId(id.0))
                .unwrap();
            statistics.is_some() && data(&f, *id).is_some_and(|m| m.album_lufs.is_some())
        })
    });
    for id in &f.ids {
        assert!(data(&f, *id).unwrap().album_lufs.is_some());
        assert!(
            f.lib
                .loudness_statistics(mpmp_library::TrackId(id.0))
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn a_tag_job_that_catalogues_a_new_version_during_analysis_needs_no_rescan() {
    let f = fixture_with(true, Resolver::default(), Some(Duration::from_millis(100)));
    album_ready(&f);
    let (entered, release) = gate(&f);
    let path = f
        .lib
        .uri_of(mpmp_library::TrackId(f.ids[0].0))
        .unwrap()
        .unwrap()
        .to_file_path()
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    rescan(&f);
    entered.recv_timeout(TIMEOUT).unwrap();
    let job = ok(run(
        &f.core,
        Command::EditTags {
            tracks: vec![f.ids[0]],
            changes: vec![TagChange::Set {
                key: "title".into(),
                values: vec!["retagged during analysis".into()],
            }],
        },
        Origin::Ui,
    ))
    .job
    .unwrap();
    finished(&f, job);
    release.send(()).unwrap();
    album_ready(&f);
    let until = std::time::Instant::now() + Duration::from_millis(450);
    while let Ok(event) = f
        .sub
        .events
        .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
    {
        assert!(
            !matches!(
                event.event,
                Event::JobProgress {
                    kind: JobKind::Scan,
                    ..
                }
            ),
            "{event:?}"
        );
        if std::time::Instant::now() >= until {
            break;
        }
    }
}

#[test]
fn removed_manual_loudness_commands_are_unknown_and_automatic_analysis_remains() {
    let f = fixture_with_auto(true);
    album_ready(&f);
    assert!(data(&f, f.ids[0]).is_some());
    for name in ["scan_loudness", "clear_loudness", "cancel_loudness_scan"] {
        let json = serde_json::json!({
        "request_id":1,
        "command":{
        "type":name,
        "tracks":[f.ids[0].0],
        "job":1}
        }
        )
        .to_string();

        let response: Response =
            serde_json::from_str(&f.core.execute_json(&json, Origin::Ui)).unwrap();
        assert!(matches!(
            response.result,
            CommandResult::Err { error } if error.code == ErrorCode::UnknownCommand,
        ));
    }
    let QueryResult::Snapshot { snapshot } = f.core.query(Query::Snapshot) else {
        panic!()
    };
    assert!(snapshot.features.iter().any(|s| s == "automatic_loudness"));
    assert!(!snapshot.features.iter().any(|s| s == "loudness_scan"));
}

#[test]
fn root_release_waits_for_analysis_and_resume_reenables_measurement() {
    let f = fixture_with_auto(true);
    album_ready(&f);
    let root = f.lib.roots().unwrap()[0].id;
    let (entered, release) = gate(&f);
    let path = f
        .lib
        .uri_of(mpmp_library::TrackId(f.ids[0].0))
        .unwrap()
        .unwrap()
        .to_file_path()
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    rescan(&f);
    entered.recv_timeout(TIMEOUT).unwrap();
    let core = f.core.clone();
    let (tx, rx) = crossbeam_channel::bounded(1);
    let thread = std::thread::spawn(move || {
        tx.send(run(
            &core,
            Command::ReleaseRoot {
                root: RootId(root.0),
            },
            Origin::Ui,
        ))
        .unwrap()
    });
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !f.lib.root_released(root) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(
        rx.try_recv().is_err(),
        "release cannot acknowledge while analysis holds the root"
    );
    release.send(()).unwrap();
    assert!(ok(rx.recv_timeout(TIMEOUT).unwrap()).changed);
    thread.join().unwrap();
    assert!(f.lib.file_lease(mpmp_library::TrackId(f.ids[0].0)).is_err());
    assert!(
        matches!(
            f.core.query(Query::Loudness { track: f.ids[0] }),
            QueryResult::Loudness { .. }
        ),
        "cached values remain readable without opening the released folder"
    );
    let resumed = ok(run(
        &f.core,
        Command::ResumeRoot {
            root: RootId(root.0),
        },
        Origin::Ui,
    ));
    assert!(resumed.changed);
    assert!(f.lib.file_lease(mpmp_library::TrackId(f.ids[0].0)).is_ok());
}

fn lane_command(core: &CoreHandle, command: Command) {
    ok(run(core, command, Origin::Ui));
}

fn set_conditions(core: &CoreHandle, power: DevicePower, thermal: DeviceThermal) {
    ok(run(
        core,
        Command::SetDeviceConditions { power, thermal },
        Origin::System,
    ));
}

fn until<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    let end = std::time::Instant::now() + TIMEOUT;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(
            std::time::Instant::now() < end,
            "condition did not become true"
        );
        std::thread::yield_now();
    }
}

fn wait_for_drain(f: &Fixture, total: u64) {
    let event = wait(&f.sub, |e| {
        matches!(&e.event,
        Event::LoudnessQueueChanged { manual } if manual.remaining == 0)
    });
    let Event::LoudnessQueueChanged { manual } = event.event else {
        unreachable!()
    };
    assert_eq!(manual.state, LoudnessLaneState::Idle);
    assert_eq!((manual.done, manual.total), (total, total));
    assert_eq!(manual.current_track, None);
    assert_eq!(counts(&f.core).1, LoudnessQueueStatus::default());
}

#[test]
fn manual_failures_advance_progress_and_drain_the_queue() {
    let f = fixture();
    f.resolver.corrupt("a.flac", usize::MAX);
    f.resolver.corrupt("b.flac", usize::MAX);
    let (entered, release) = gate(&f);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: f.ids.clone(),
            },
        },
    );
    entered.recv_timeout(TIMEOUT).unwrap();
    let lane = until(|| {
        let lane = counts(&f.core).1;
        (lane.state == LoudnessLaneState::Running).then_some(lane)
    });
    release.send(()).unwrap();
    assert_eq!(lane.current_track, Some(f.ids[2]));
    assert_eq!((lane.done, lane.remaining, lane.total), (2, 1, 3));
    wait_for_drain(&f, 3);
    let QueryResult::LoudnessStatus {
        measured,
        pending,
        partial,
        failed,
        failures,
        ..
    } = f.core.query(Query::LoudnessStatus)
    else {
        panic!()
    };
    assert_eq!((measured, pending, partial, failed), (1, 0, 0, 2));
    assert_eq!(failures.len(), 2);
    for failure in &failures {
        assert!(failure.failed_at_ms.unwrap() > 0);
        let detail = failure.detail.as_deref().unwrap();
        assert!(detail.starts_with("unsupported media:") || detail.starts_with("decode error:"));
        assert!(!detail.is_empty() && detail.len() <= 200);
        assert!(!detail.contains(['/', '\\']));
    }
    for &track in &f.ids[..2] {
        assert!(failures.iter().any(|item| item.track == track
            && matches!(
                item.code,
                ErrorCode::UnsupportedFormat | ErrorCode::DecodeError
            )));
        assert!(data(&f, track).is_none());
    }
    assert!(matches!(
        f.core.query(Query::LoudnessNeeded {
            list: LoudnessList::Library
        }),
        QueryResult::LoudnessNeeded { needed: false }
    ));
    lane_command(&f.core, Command::ClearLoudnessQueue);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    assert_eq!(counts(&f.core).1, LoudnessQueueStatus::default());
    assert_eq!(f.lib.loudness_counts().unwrap().failed, 2);
    for name in ["a.flac", "b.flac", "c.flac"] {
        assert_eq!(f.resolver.attempts(name), 1);
    }
}

#[test]
fn damaged_files_finish_once_alongside_real_flac() {
    let f = fixture();
    f.resolver.corrupt("a.flac", usize::MAX);
    // Seed indexed rows directly. A metadata scan can reject malformed
    // headers before loudness ever sees the file.
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    let root = f.lib.roots().unwrap()[0].id.0;
    let flac = std::fs::read(engine_fixture("sine44_a.flac")).unwrap();
    for (name, bytes) in [
        ("truncated.flac", &flac[..32]),
        ("empty.flac", &[][..]),
        ("unsupported.ape", b"MAC unsupported data".as_slice()),
    ] {
        let path = f.music.join(name);
        std::fs::write(&path, bytes).unwrap();
        let stamp = f.lib.loudness_file_stamp(&path).unwrap();
        conn.execute(
            "INSERT INTO tracks(root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at)
             VALUES(?1,?2,?3,?4,'bad',0,0)",
            rusqlite::params![root, name, stamp.size as i64, stamp.modified_ms],
        )
        .unwrap();
    }
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    wait_for_drain(&f, 6);
    let counts = f.lib.loudness_counts().unwrap();
    assert_eq!(
        (
            counts.measured,
            counts.failed,
            counts.pending,
            counts.partial
        ),
        (2, 4, 0, 0)
    );
    assert_eq!(counts.failures.len(), 4);
    assert!(
        counts
            .failures
            .iter()
            .all(|f| matches!(f.code.as_str(), "unsupported_format" | "decode_error"))
    );
    let failed = counts.failures.iter().map(|f| TrackId(f.track.0)).collect();
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks { tracks: failed },
        },
    );
    wait_for_drain(&f, 4);
    let mut after = f.lib.loudness_counts().unwrap();
    for (new, old) in after.failures.iter_mut().zip(&counts.failures) {
        assert!(new.failed_at_ms.unwrap() >= old.failed_at_ms.unwrap());
        new.failed_at_ms = old.failed_at_ms;
    }
    assert_eq!(after, counts);
    for name in ["a.flac", "truncated.flac", "empty.flac", "unsupported.ape"] {
        assert_eq!(f.resolver.attempts(name), 2);
    }
}

#[test]
fn unchanged_file_recovers_automatically_after_midstream_timeout() {
    let f = fixture_with(false, Resolver::default(), Some(Duration::from_millis(300)));
    f.resolver.4.store(50, std::sync::atomic::Ordering::Relaxed);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[0]],
            },
        },
    );
    until(|| {
        let lane = counts(&f.core).1;
        (lane.waiting_for == Some(LoudnessWait::Retry)).then_some(())
    });
    let lane = counts(&f.core).1;
    assert_eq!(lane.state, LoudnessLaneState::Waiting);
    assert_eq!((lane.done, lane.remaining), (0, 1));
    assert_eq!(f.lib.loudness_counts().unwrap().failed, 0);
    assert!(data(&f, f.ids[0]).is_none());
    wait_for_drain(&f, 1);
    assert_eq!(f.resolver.attempts("a.flac"), 2);
    assert!(data(&f, f.ids[0]).is_some());
}

#[test]
fn late_provider_timeout_keeps_a_flagged_measurement_without_retry() {
    let f = fixture();
    f.resolver.4.store(99, std::sync::atomic::Ordering::Relaxed);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[0]],
            },
        },
    );
    wait_for_drain(&f, 1);
    assert!(data(&f, f.ids[0]).unwrap().analysis_incomplete);
    assert_eq!(f.resolver.attempts("a.flac"), 1);
    assert!(
        f.lib
            .waveform(mpmp_library::TrackId(f.ids[0].0))
            .unwrap()
            .is_none()
    );
}

#[test]
fn interrupted_waveform_is_not_cached_and_a_fresh_request_can_succeed() {
    let f = fixture();
    let track = f.ids[0];
    let id = mpmp_library::TrackId(track.0);
    f.resolver.4.store(99, std::sync::atomic::Ordering::Relaxed);
    // The second request is a barrier on the single waveform worker.
    for &track in &f.ids[..2] {
        assert_eq!(
            f.core.query(Query::Waveform { track }),
            QueryResult::Waveform { waveform: None }
        );
    }
    wait(
        &f.sub,
        |e| matches!(e.event, Event::WaveformReady { track } if track == f.ids[1]),
    );
    assert!(f.lib.waveform(id).unwrap().is_none());
    assert_eq!(f.resolver.attempts("a.flac"), 1);
    assert_eq!(
        f.core.query(Query::Waveform { track }),
        QueryResult::Waveform { waveform: None }
    );
    wait(
        &f.sub,
        |e| matches!(e.event, Event::WaveformReady { track: ready } if ready == track),
    );
    assert!(f.lib.waveform(id).unwrap().is_some());
    assert_eq!(f.resolver.attempts("a.flac"), 2);
}

#[test]
fn cue_without_sample_rate_finishes_the_whole_queue_and_retries_after_repair() {
    let f = fixture();
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    conn.execute(
        "UPDATE tracks SET cue_sheet=rel_path,cue_number=1,cue_start=0,\
        sample_rate=NULL WHERE id=?1",
        [f.ids[0].0],
    )
    .unwrap();
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    wait_for_drain(&f, 3);
    let status = f.lib.loudness_counts().unwrap();
    assert_eq!((status.measured, status.failed, status.pending), (2, 1, 0));
    assert_eq!(status.failures.len(), 1);
    assert_eq!(status.failures[0].track.0, f.ids[0].0);
    assert_eq!(status.failures[0].code, "corrupt_data");
    assert_eq!(
        status.failures[0].detail.as_deref(),
        Some("CUE missing sample rate")
    );
    assert_eq!(f.resolver.attempts("a.flac"), 0);
    conn.execute(
        "UPDATE tracks SET sample_rate=44100 WHERE id=?1",
        [f.ids[0].0],
    )
    .unwrap();
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    wait_for_drain(&f, 1);
    assert_eq!(counts(&f.core).0, 3);
}

#[test]
fn first_reconcile_database_error_recovers_without_an_external_event() {
    let f = fixture();
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_reconcile BEFORE DELETE ON loudness_queue
                        BEGIN SELECT RAISE(ABORT,'temporary reconcile error'); END;",
    )
    .unwrap();
    f.resolver.corrupt("a.flac", usize::MAX);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[0]],
            },
        },
    );
    until(|| (counts(&f.core).1.waiting_for == Some(LoudnessWait::Retry)).then_some(()));
    assert_eq!(f.lib.loudness_counts().unwrap().failed, 1);
    assert_eq!(f.lib.loudness_lane().unwrap().remaining, 1);
    // Removing the DB fault sends no message to the worker.
    conn.execute_batch("DROP TRIGGER block_reconcile").unwrap();
    wait_for_drain(&f, 1);
    assert_eq!(f.resolver.attempts("a.flac"), 1);
}

#[test]
fn two_completions_in_one_throttle_window_both_arrive_in_order() {
    let f = fixture();
    drop(f.core);
    let (clock, _) = PacketClock::new(false);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            loudness_clock: Some(clock),
            automatic_loudness_scan: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    for tracks in [f.ids[..1].to_vec(), f.ids[1..].to_vec()] {
        lane_command(
            &core,
            Command::EnqueueLoudness {
                scope: LoudnessScope::Tracks { tracks },
            },
        );
        until(|| (counts(&core).1.remaining == 0).then_some(()));
    }
    for n in [1, 2] {
        let event = wait(&sub, |e| {
            matches!(e.event, Event::LoudnessQueueChanged { .. })
        });
        assert!(matches!(event.event, Event::LoudnessQueueChanged { manual }
                if manual.done == n && manual.total == n && manual.remaining == 0));
    }
}

#[test]
fn smart_rebuilds_after_sixteen_bad_files_without_a_playback_change() {
    let f = fixture();
    drop(f.core);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            startup_scan_by_host: true,
            loudness_policy: LoudnessPolicy::Smart,
            ..Default::default()
        },
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    let job = ok(run(&core, Command::Rescan, Origin::Ui)).job.unwrap();
    wait(
        &sub,
        |e| matches!(e.event,Event::JobFinished{job:id,..} if id==job),
    );
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    conn.execute(
        "UPDATE tracks SET album_key='playing' WHERE id=?1",
        [f.ids[2].0],
    )
    .unwrap();
    let root = f.lib.roots().unwrap()[0].id.0;
    for i in 0..16 {
        let name = format!("invalid{i}.flac");
        let path = f.music.join(&name);
        std::fs::write(&path, b"bad media").unwrap();
        let stamp = f.lib.loudness_file_stamp(&path).unwrap();
        conn.execute(
            "INSERT INTO tracks(root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at)
                      VALUES(?1,?2,?3,?4,'bad',9223372036854775807,0)",
            rusqlite::params![root, name, stamp.size as i64, stamp.modified_ms],
        )
        .unwrap();
    }
    lane_command(
        &core,
        Command::Play {
            context: PlayContext::Tracks {
                tracks: vec![f.ids[2]],
            },
            start: 0,
            start_track: None,
        },
    );
    lane_command(&core, Command::Pause);
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    until(|| {
        let status = f.lib.loudness_counts().unwrap();
        (status.failed == 16 && status.measured >= 1).then_some(())
    });
    assert!(
        matches!(core.query(Query::Snapshot), QueryResult::Snapshot { snapshot }
            if snapshot.state == PlayState::Paused)
    );
    assert_eq!(counts(&core).1.remaining, 0);
    for i in 0..16 {
        assert_eq!(f.resolver.attempts(&format!("invalid{i}.flac")), 1);
    }
}

#[test]
fn manual_requests_dedupe_and_persist_order_pause_and_policy() {
    let f = fixture();
    drop(f.core);
    let config = CoreConfig {
        automatic_loudness_scan: Some(false),
        state_file: Some(f._dir.path().join("state.json")),
        ..Default::default()
    };
    let open = || {
        CoreHandle::start(
            Box::new(support::null_output()),
            f.resolver.clone(),
            Arc::new(f.lib.clone()),
            config.clone(),
        )
        .unwrap()
    };
    let core = open();
    lane_command(
        &core,
        Command::SetLoudnessPolicy {
            policy: LoudnessPolicy::Off,
        },
    );
    lane_command(&core, Command::PauseLoudness);
    lane_command(
        &core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    lane_command(
        &core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[0], f.ids[0]],
            },
        },
    );
    lane_command(
        &core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[1]],
            },
        },
    );
    drop(core);
    let core = open();
    let (_, manual) = counts(&core);
    assert_eq!(manual.state, LoudnessLaneState::Paused);
    assert_eq!(manual.reason, Some(LoudnessPauseReason::User));
    assert_eq!((manual.done, manual.remaining, manual.total), (0, 3, 3));
    let head = f
        .lib
        .loudness_candidates(
            mpmp_library::LoudnessCandidates::Manual {
                include_import: true,
            },
            3,
            None,
            false,
            "[]",
        )
        .unwrap();
    assert_eq!(
        head,
        [f.ids[1], f.ids[0], f.ids[2]].map(|t| mpmp_library::TrackId(t.0))
    );
    let QueryResult::Snapshot { snapshot } = core.query(Query::Snapshot) else {
        panic!()
    };
    assert_eq!(snapshot.audio.loudness_policy, Some(LoudnessPolicy::Off));
    // A user pause survives every condition transition.
    set_conditions(&core, DevicePower::Saver, DeviceThermal::Severe);
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    assert_eq!(counts(&core).1.reason, Some(LoudnessPauseReason::User));
    lane_command(&core, Command::ClearLoudnessQueue);
    let (_, manual) = counts(&core);
    assert_eq!((manual.done, manual.remaining, manual.total), (0, 0, 0));
    assert_eq!(f.resolver.attempts("b.flac"), 0);
}

#[test]
fn manual_queue_progress_counts_completed_and_skipped_entries_across_restart() {
    let f = fixture();
    let [a, b, c] = f.ids[..] else { panic!() };
    let enqueue = |core: &CoreHandle, tracks| {
        lane_command(
            core,
            Command::EnqueueLoudness {
                scope: LoudnessScope::Tracks { tracks },
            },
        );
    };
    let progress = |manual: &LoudnessQueueStatus| (manual.done, manual.remaining, manual.total);
    let (a_entered, a_release) = gate(&f);
    enqueue(&f.core, vec![a, b]);
    a_entered.recv_timeout(TIMEOUT).unwrap();
    let (b_entered, b_release) = gate(&f);
    a_release.send(()).unwrap();
    b_entered.recv_timeout(TIMEOUT).unwrap();
    lane_command(&f.core, Command::PauseLoudness);
    let paused = counts(&f.core).1;
    assert_eq!(progress(&paused), (1, 1, 2));
    assert_eq!(paused.reason, Some(LoudnessPauseReason::User));
    assert_eq!(paused.current_track, None);

    // A cached result becomes available while the cancelled decode is still exiting.
    // The paused queue should retain the entry until resume.
    let track = mpmp_library::TrackId(b.0);
    let source = f.lib.loudness_source(track).unwrap().unwrap();
    let mut meter = mpmp_engine::Meter::new(44100, &[mpmp_engine::Channel::Center]).unwrap();
    meter.push(&vec![0.0; 44100]).unwrap();
    let measured = meter.finish().unwrap();
    f.lib
        .store_automatic_loudness(vec![mpmp_library::LoudnessUpdate {
            analysis_incomplete: false,
            track,
            version: source.version,
            integrated_lufs: measured.integrated_lufs,
            sample_peak: measured.sample_peak,
            statistics: Some(measured.statistics()),
        }])
        .unwrap();
    b_release.send(()).unwrap();
    drop(f.core);

    let persisted = f.lib.loudness_lane().unwrap();
    assert_eq!(persisted.pause_reason.as_deref(), Some("user"));
    assert_eq!((persisted.done, persisted.remaining), (1, 1));
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            automatic_loudness_scan: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(counts(&core).1, paused);
    enqueue(&core, vec![c, c]);
    assert_eq!(progress(&counts(&core).1), (1, 2, 3));

    let (enter, entered) = crossbeam_channel::bounded(1);
    let (release, released) = crossbeam_channel::bounded(1);
    *f.resolver.0.lock().unwrap() = Some(Gate {
        entered: enter,
        release: released,
    });
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Severe);
    lane_command(&core, Command::ResumeLoudness);
    entered.recv_timeout(TIMEOUT).unwrap();
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Severe);
    let manual = counts(&core).1;
    assert_eq!(progress(&manual), (2, 1, 3));
    assert_eq!(manual.current_track, Some(c));
    assert_eq!(manual.reason, None);

    lane_command(&core, Command::ClearLoudnessQueue);
    assert_eq!(counts(&core).1, LoudnessQueueStatus::default());
    enqueue(&core, vec![c]);
    assert_eq!(progress(&counts(&core).1), (0, 1, 1));
    release.send(()).unwrap();
    until(|| (counts(&core).1 == LoudnessQueueStatus::default()).then_some(()));
}

#[test]
fn off_does_not_import_and_device_reporting_refuses_non_host_origins() {
    let f = fixture();
    drop(f.core);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            loudness_policy: LoudnessPolicy::Off,
            ..Default::default()
        },
    )
    .unwrap();
    for origin in [
        Origin::agent("test"),
        Origin::Remote {
            device: "test".into(),
        },
    ] {
        let response = run(
            &core,
            Command::SetDeviceConditions {
                power: DevicePower::Charging,
                thermal: DeviceThermal::Normal,
            },
            origin,
        );
        assert!(matches!(response, CommandResult::Err { error }
                if error.code == ErrorCode::OriginNotAllowed));
    }
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    std::fs::copy(engine_fixture("sine44_a.flac"), f.music.join("new.flac")).unwrap();
    let job = ok(run(&core, Command::Rescan, Origin::Ui)).job.unwrap();
    wait(
        &sub,
        |e| matches!(e.event, Event::JobFinished { job: id, .. } if id == job),
    );
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Normal);
    assert_eq!(counts(&core), (0, LoudnessQueueStatus::default()));
    assert_eq!(f.resolver.1.load(std::sync::atomic::Ordering::Relaxed), 0);
}

struct PacketClock {
    epoch: std::time::Instant,
    elapsed: Mutex<Duration>,
    packets: Sender<Duration>,
    hold: std::sync::atomic::AtomicBool,
}

impl PacketClock {
    fn new(hold: bool) -> (Arc<Self>, Receiver<Duration>) {
        let (packets, rx) = crossbeam_channel::unbounded();
        (
            Arc::new(Self {
                epoch: std::time::Instant::now(),
                elapsed: Mutex::new(Duration::ZERO),
                packets,
                hold: std::sync::atomic::AtomicBool::new(hold),
            }),
            rx,
        )
    }

    fn advance(&self, delta: Duration) {
        *self.elapsed.lock().unwrap() += delta;
    }
}

impl mpmp_core::LoudnessClock for PacketClock {
    fn now(&self) -> std::time::Instant {
        self.epoch + *self.elapsed.lock().unwrap()
    }

    fn sleep_until(&self, deadline: std::time::Instant, cancel: &std::sync::atomic::AtomicBool) {
        use std::sync::atomic::Ordering::Relaxed;
        let elapsed = deadline.duration_since(self.epoch);
        {
            let mut clock = self.elapsed.lock().unwrap();
            *clock = (*clock).max(elapsed);
        }
        let _ = self.packets.send(elapsed);
        while self.hold.load(Relaxed) && !cancel.load(Relaxed) {
            std::thread::park();
        }
    }
}

#[test]
fn smart_runs_while_manual_is_user_paused_and_checkpoints_on_pause_and_shutdown() {
    use std::sync::atomic::Ordering::Relaxed;
    let f = fixture();
    drop(f.core);
    let (clock, packets) = PacketClock::new(true);
    let config = CoreConfig {
        startup_scan_by_host: true,
        loudness_policy: LoudnessPolicy::Smart,
        loudness_clock: Some(clock.clone()),
        loudness_rates: mpmp_core::LoudnessRates {
            normal: 10.0,
            charging: 10.0,
        },
        ..Default::default()
    };
    let open = || {
        let core = CoreHandle::start(
            Box::new(support::null_output()),
            f.resolver.clone(),
            Arc::new(f.lib.clone()),
            config.clone(),
        )
        .unwrap();
        let sub = core
            .subscribe(Origin::Ui, SubscribeOptions::default())
            .unwrap();
        let job = ok(run(&core, Command::Rescan, Origin::Ui)).job.unwrap();
        wait(
            &sub,
            |e| matches!(e.event, Event::JobFinished { job: id, .. } if id == job),
        );
        core
    };
    let start_paused = |core: &CoreHandle| {
        lane_command(
            core,
            Command::Play {
                context: PlayContext::Tracks {
                    tracks: vec![f.ids[2], f.ids[0]],
                },
                start: 0,
                start_track: None,
            },
        );
        lane_command(core, Command::Pause);
        assert!(
            matches!(core.query(Query::Snapshot), QueryResult::Snapshot { snapshot }
                if snapshot.state == PlayState::Paused)
        );
    };
    let core = open();
    lane_command(&core, Command::PauseLoudness);
    lane_command(
        &core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[1]],
            },
        },
    );
    start_paused(&core);
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    // Two changes inside the window postpone the smart queue's first decode.
    clock.advance(Duration::from_millis(750));
    lane_command(
        &core,
        Command::SetRepeat {
            mode: RepeatMode::All,
        },
    );
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    clock.advance(Duration::from_millis(500));
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    assert!(packets.try_recv().is_err());
    clock.advance(Duration::from_millis(501));
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    packets
        .recv_timeout(TIMEOUT)
        .expect("no paced smart decode");
    assert_eq!(counts(&core).1.reason, Some(LoudnessPauseReason::User));
    assert_eq!(counts(&core).1.current_track, None);
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Normal);
    let id = f.ids[0];
    let partial = until(|| match core.query(Query::Loudness { track: id }) {
        QueryResult::Loudness {
            loudness: None,
            partial,
        } => partial,
        _ => None,
    });
    let total = partial.total_frames.unwrap();
    assert!(partial.measured_frames < total);
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    clock.advance(Duration::from_secs(2));
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    packets.recv_timeout(TIMEOUT).unwrap();
    lane_command(&core, Command::ResumeLoudness);
    let preempted = until(|| {
        let (measured, manual) = counts(&core);
        (measured == 1 && manual.remaining == 0)
            .then(|| f.lib.loudness_partial(mpmp_library::TrackId(id.0)).unwrap())
            .flatten()
    });
    assert!(preempted.next_frame > partial.measured_frames);
    lane_command(&core, Command::PauseLoudness);
    clock.advance(Duration::from_secs(2));
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    packets.recv_timeout(TIMEOUT).unwrap();
    drop(core);
    let checkpoint = f
        .lib
        .loudness_partial(mpmp_library::TrackId(id.0))
        .unwrap()
        .unwrap();
    assert!(checkpoint.next_frame > preempted.next_frame);

    // Reopen with the manual lane still paused and run the rest at 10× virtual time.
    clock.hold.store(false, Relaxed);
    let core = open();
    start_paused(&core);
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    clock.advance(Duration::from_secs(2));
    set_conditions(&core, DevicePower::Charging, DeviceThermal::Normal);
    let first = packets.recv_timeout(TIMEOUT).unwrap();
    let mut last = first;
    let mut sleeps = 1;
    until(|| {
        while let Ok(at) = packets.try_recv() {
            assert!(at >= last);
            last = at;
            sleeps += 1;
        }
        matches!(
            core.query(Query::Loudness { track: id }),
            QueryResult::Loudness {
                loudness: Some(_),
                partial: None
            }
        )
        .then_some(())
    });
    assert!(sleeps > 2);
    let state = mpmp_engine::MeterState::from_bytes(&checkpoint.state).unwrap();
    let remaining = (total - checkpoint.next_frame) as f64 / f64::from(state.sample_rate());
    assert!((last.saturating_sub(first).as_secs_f64() - remaining / 10.0).abs() < 0.02);
}

#[test]
fn manual_queue_event_has_a_virtual_time_throttle_and_trailing_snapshot() {
    let f = fixture();
    drop(f.core);
    let (clock, _) = PacketClock::new(false);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            loudness_clock: Some(clock.clone()),
            automatic_loudness_scan: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    lane_command(&core, Command::PauseLoudness);
    lane_command(
        &core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    clock.advance(Duration::from_millis(99));
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Normal);
    assert!(
        !sub.events
            .try_iter()
            .any(|e| matches!(e.event, Event::LoudnessQueueChanged { .. }))
    );
    lane_command(&core, Command::ClearLoudnessQueue);
    clock.advance(Duration::from_millis(1));
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Normal);
    let event = wait(&sub, |e| {
        matches!(e.event, Event::LoudnessQueueChanged { .. })
    });
    assert_eq!(
        event.event,
        Event::LoudnessQueueChanged {
            manual: counts(&core).1
        }
    );
    assert!(event.origin.is_none());
    lane_command(&core, Command::ResumeLoudness);
    assert_eq!(counts(&core).1.state, LoudnessLaneState::Idle);
    clock.advance(Duration::from_millis(99));
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Normal);
    assert!(
        !sub.events
            .try_iter()
            .any(|e| matches!(e.event, Event::LoudnessQueueChanged { .. }))
    );
    clock.advance(Duration::from_millis(1));
    set_conditions(&core, DevicePower::Normal, DeviceThermal::Normal);
    let event = wait(&sub, |e| {
        matches!(e.event, Event::LoudnessQueueChanged { .. })
    });
    assert_eq!(
        event.event,
        Event::LoudnessQueueChanged {
            manual: LoudnessQueueStatus::default()
        }
    );
}

#[test]
fn starting_an_empty_lane_with_a_user_enqueue_consents_for_current_conditions() {
    let f = fixture();
    let core = &f.core;
    let enqueue = || {
        lane_command(
            core,
            Command::EnqueueLoudness {
                scope: LoudnessScope::AllPending,
            },
        )
    };
    let manual = || counts(core).1;
    let (entered, release) = gate(&f);

    // Low battery and power saver both use Saver. A user starting an empty lane
    // consents to every active condition, including simultaneous severe thermal.
    set_conditions(core, DevicePower::Saver, DeviceThermal::Severe);
    assert_eq!(manual().state, LoudnessLaneState::Idle);
    enqueue();
    entered.recv_timeout(TIMEOUT).unwrap();
    until(|| (manual().state == LoudnessLaneState::Running).then_some(()));
    assert_eq!(manual().reason, None);
    set_conditions(core, DevicePower::Saver, DeviceThermal::Severe);
    assert_eq!(manual().reason, None);
    set_conditions(core, DevicePower::Saver, DeviceThermal::Normal);
    assert_eq!(manual().reason, None);
    set_conditions(core, DevicePower::Saver, DeviceThermal::Severe);
    let thermal = Some(LoudnessPauseReason::System {
        reason: LoudnessSystemPause::Thermal,
    });
    assert_eq!(manual().reason, thermal);
    enqueue();
    assert_eq!(
        manual().reason,
        thermal,
        "a nonempty lane still needs an explicit resume"
    );
    set_conditions(core, DevicePower::Normal, DeviceThermal::Normal);
    assert_eq!(manual().reason, None);
    set_conditions(core, DevicePower::Saver, DeviceThermal::Normal);
    assert_eq!(
        manual().reason,
        Some(LoudnessPauseReason::System {
            reason: LoudnessSystemPause::PowerSaver
        })
    );

    lane_command(core, Command::PauseLoudness);
    lane_command(core, Command::ClearLoudnessQueue);
    enqueue();
    assert_eq!(manual().reason, Some(LoudnessPauseReason::User));
    release.send(()).unwrap();
}

#[test]
fn importing_into_an_empty_lane_still_respects_active_system_pauses() {
    let f = fixture();
    drop(f.core);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            startup_scan_by_host: true,
            ..Default::default()
        },
    )
    .unwrap();
    set_conditions(&core, DevicePower::Saver, DeviceThermal::Severe);
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    let job = ok(run(&core, Command::Rescan, Origin::Ui)).job.unwrap();
    wait(
        &sub,
        |e| matches!(e.event, Event::JobFinished { job: id, .. } if id == job),
    );
    let manual = until(|| {
        let manual = counts(&core).1;
        (manual.remaining != 0).then_some(manual)
    });
    assert_eq!(manual.state, LoudnessLaneState::Paused);
    assert_eq!(
        manual.reason,
        Some(LoudnessPauseReason::System {
            reason: LoudnessSystemPause::Thermal
        })
    );
    assert_eq!(f.resolver.1.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn bad_format_and_past_end_checkpoints_restart_once_before_classifying_media() {
    let f = fixture();
    for (i, (rate, frames)) in [(48000, 256), (44100, 88200), (48000, 256)]
        .into_iter()
        .enumerate()
    {
        let id = mpmp_library::TrackId(f.ids[i].0);
        let mut meter = mpmp_engine::Meter::new(
            rate,
            &[mpmp_engine::Channel::Left, mpmp_engine::Channel::Right],
        )
        .unwrap();
        meter.push(&vec![0.0; frames * 2]).unwrap();
        assert!(
            f.lib
                .store_loudness_partial(
                    id,
                    mpmp_library::LoudnessPartial {
                        version: f.lib.loudness_source(id).unwrap().unwrap().version,
                        range_start: None,
                        range_end: None,
                        next_frame: frames as u64,
                        total_frames: None,
                        state: meter.state().to_bytes(),
                    }
                )
                .unwrap()
        );
    }
    f.resolver.corrupt("c.flac", usize::MAX);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    wait_for_drain(&f, 3);
    for name in ["a.flac", "b.flac", "c.flac"] {
        assert_eq!(f.resolver.attempts(name), 2, "{name}");
    }
    for id in &f.ids {
        assert!(
            f.lib
                .loudness_partial(mpmp_library::TrackId(id.0))
                .unwrap()
                .is_none()
        );
    }
    let status = f.lib.loudness_counts().unwrap();
    assert_eq!((status.measured, status.failed), (2, 1));
    assert_eq!(status.failures[0].track.0, f.ids[2].0);
}

#[test]
fn restored_imports_drain_even_when_new_automatic_work_is_disabled() {
    let f = fixture();
    drop(f.core);
    assert!(
        f.lib
            .enqueue_loudness(mpmp_library::LoudnessEnqueue::Import, vec![], false)
            .unwrap()
    );
    assert_eq!(f.lib.loudness_lane().unwrap().remaining, 3);
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        f.resolver.clone(),
        Arc::new(f.lib.clone()),
        CoreConfig {
            automatic_loudness_scan: Some(false),
            startup_scan_by_host: true,
            ..Default::default()
        },
    )
    .unwrap();
    until(|| (counts(&core).1.remaining == 0).then_some(()));
    assert_eq!(counts(&core).0, 3);
}

#[test]
fn reconcile_consumes_external_success_and_failure_during_a_decode() {
    let f = fixture();
    let (entered, release) = gate(&f);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: f.ids.clone(),
            },
        },
    );
    entered.recv_timeout(TIMEOUT).unwrap();
    let shared = f.lib.clone();
    let b = mpmp_library::TrackId(f.ids[1].0);
    let c = mpmp_library::TrackId(f.ids[2].0);
    let mut stats = b"R128\x01".to_vec();
    stats.resize(8005, 0);
    shared
        .store_automatic_loudness(vec![mpmp_library::LoudnessUpdate {
            analysis_incomplete: false,
            track: b,
            version: shared.loudness_source(b).unwrap().unwrap().version,
            integrated_lufs: None,
            sample_peak: 0.0,
            statistics: Some(stats),
        }])
        .unwrap();
    assert!(
        shared
            .store_loudness_failure(
                c,
                shared.loudness_source(c).unwrap().unwrap().version,
                "corrupt_data".into()
            )
            .unwrap()
    );
    // No notification to core. Even before A finishes, the timer reads both results.
    assert!(mpmp_engine::wait_until(Duration::from_secs(5), || shared
        .loudness_lane()
        .unwrap()
        .remaining
        == 1));
    release.send(()).unwrap();
    wait_for_drain(&f, 3);
    assert_eq!(
        f.resolver.attempts("b.flac") + f.resolver.attempts("c.flac"),
        0
    );
    assert_eq!(shared.loudness_counts().unwrap().failed, 1);
}

#[test]
fn queued_metadata_refresh_retries_after_the_first_rescan_fails() {
    let f = fixture_with(false, Resolver::default(), Some(Duration::from_millis(200)));
    lane_command(&f.core, Command::PauseLoudness);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: vec![f.ids[0]],
            },
        },
    );
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    conn.execute("UPDATE tracks SET mtime_ms=-1 WHERE id=?1", [f.ids[0].0])
        .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_refresh BEFORE UPDATE ON tracks WHEN OLD.mtime_ms=-1
                         BEGIN SELECT RAISE(ABORT,'temporary metadata failure'); END;",
    )
    .unwrap();
    lane_command(&f.core, Command::ResumeLoudness);
    let waiting = counts(&f.core).1;
    assert_eq!(waiting.waiting_for, Some(LoudnessWait::Rescan));
    assert!(waiting.next_check_at_ms.is_some());
    wait(&f.sub, |e| matches!(e.event, Event::JobFinished { .. }));
    assert_eq!(f.lib.loudness_lane().unwrap().remaining, 1);
    conn.execute_batch("DROP TRIGGER block_refresh").unwrap();
    wait_for_drain(&f, 1);
    assert!(data(&f, f.ids[0]).is_some());
}

#[test]
fn accepted_flac_prefix_and_clean_track_keep_distinct_stored_flags() {
    let f = fixture();
    let mut bytes = std::fs::read(engine_fixture("sine44_full.flac")).unwrap();
    bytes.truncate(bytes.len() - 1500);
    bytes.extend([0x42; 256]);
    let path = f.music.join("a.flac");
    std::fs::write(&path, bytes).unwrap();
    let stamp = f.lib.loudness_file_stamp(&path).unwrap();
    let conn = rusqlite::Connection::open(f._dir.path().join("library.db")).unwrap();
    conn.execute(
        "UPDATE tracks SET size=?1,mtime_ms=?2 WHERE id=?3",
        rusqlite::params![
            i64::try_from(stamp.size).unwrap(),
            stamp.modified_ms,
            f.ids[0].0
        ],
    )
    .unwrap();
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    wait_for_drain(&f, 3);
    let result = data(&f, f.ids[0]).unwrap();
    assert!(result.analysis_incomplete);
    assert!(result.integrated_lufs.unwrap().is_finite());
    assert_eq!(result.sample_peak, 0.5);
    assert!(!data(&f, f.ids[1]).unwrap().analysis_incomplete);
    assert!(
        f.lib
            .waveform(mpmp_library::TrackId(f.ids[0].0))
            .unwrap()
            .is_none()
    );
    assert!(
        f.lib
            .waveform(mpmp_library::TrackId(f.ids[1].0))
            .unwrap()
            .is_some()
    );
    assert_eq!(counts(&f.core).0, 3);
    assert_eq!(
        conn.query_row(
            "SELECT sum(analysis_incomplete) FROM track_loudness",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}
