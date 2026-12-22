//! Hold the actor or decoder at a boundary while the real renderer advances.
use super::*;
use mpmp_engine::{EntryId as Instance, FrameRange, wait_until};
use mpmp_media_io::{ByteSource, ResolvedSource};

const TIMEOUT: Duration = Duration::from_secs(5);
const A: u64 = 37_123;

fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../engine/tests/fixtures")
        .join(name)
}

fn broken_aac(dir: &Path, packet: usize) -> MediaUri {
    let mut bytes = std::fs::read(fixture("sine44_full.m4a")).unwrap();
    // Make just this packet extend past EOF, preserving the seek table.
    let size = bytes.windows(4).position(|w| w == b"stsz").unwrap() + 16 + 4 * packet;
    let length = bytes.len() as u32;
    bytes[size..size + 4].copy_from_slice(&length.to_be_bytes());
    let path = dir.join(format!("truncated-{packet}.m4a"));
    std::fs::write(&path, bytes).unwrap();
    MediaUri::from_path(path).unwrap()
}

fn render_full_chunks_of_a(actor: &Actor, output: &NullOutputHandle) {
    for _ in actor.engine.buffer_status().unwrap().played_frames / 512..A / 512 {
        assert!(wait_until(TIMEOUT, || {
            actor.engine.buffer_status().unwrap().buffered_frames >= 512
        }));
        output.render_f32(512);
    }
}

fn drain(actor: &mut Actor, output: &NullOutputHandle, expected: Option<TrackId>) {
    let deadline = Instant::now() + TIMEOUT;
    let mut terminal = Instance(actor.playback.playing.as_ref().unwrap().instance);
    let mut started = None;
    loop {
        while let Ok(event) = actor.engine_events.try_recv() {
            match &event {
                EngineEvent::TrackStarted { entry, .. } => {
                    let track = actor.playback.instances[&entry.0].track.id;
                    if track != TrackId(1) && track != TrackId(2) {
                        assert_eq!(Some(track), expected);
                        assert!(started.replace(track).is_none());
                        terminal = *entry;
                    }
                }
                EngineEvent::EndOfQueue { request } => {
                    if *request != actor.engine.drain_epoch() {
                        continue;
                    }
                    assert_eq!(started, expected);
                    actor.on_engine(event);
                    assert_eq!(actor.playback.state, PlayState::Stopped);
                    assert_eq!(actor.engine.heard(terminal).unwrap().frames, A);
                    return;
                }
                EngineEvent::NextAlreadyStarted { entry, .. } => {
                    assert_eq!(
                        *entry,
                        Instance(2),
                        "only B could have committed before the edit"
                    );
                }
                other => panic!("unexpected event {other:?}"),
            }
            actor.on_engine(event);
        }
        let status = actor.engine.buffer_status().unwrap();
        assert!(
            Instant::now() < deadline,
            "waiting for {expected:?}, pending={:?}, started={started:?}, {status:?}",
            actor.playback.pending_next
        );
        if status.buffered_frames >= 512 || status.end_of_stream {
            output.render_f32(512);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn before_first_frame(preroll: bool, with_c: bool) {
    let (mut actor, device, catalog) = actor();
    let dir = tempfile::tempdir().unwrap();
    let b = if preroll {
        catalog.ranges.lock().unwrap().insert(
            TrackId(2),
            FrameRange {
                start: 12 * 1024,
                end: Some(40 * 1024),
            },
        );
        broken_aac(dir.path(), 11)
    } else {
        // Disappear after core's existence check, just before the prefetch open.
        let path = dir.path().join("removed.wav");
        std::fs::copy(fixture("sine44_b.wav"), &path).unwrap();
        let uri = MediaUri::from_path(&path).unwrap();
        actor.engine.set_file_access(Arc::new(move |uri| {
            if uri.to_file_path().as_ref() == Some(&path) {
                std::fs::remove_file(&path).unwrap();
            }
            Ok(Box::new(()))
        }));
        uri
    };
    catalog.uris.lock().unwrap().insert(TrackId(2), b);
    let tracks = [TrackId(1), TrackId(2), TrackId(3)];
    let entries = actor
        .playback
        .queue
        .replace(&tracks[..if with_c { 3 } else { 2 }], None);
    actor.play_entry(entries[0], 0).unwrap();
    let first = Instance(actor.playback.playing.as_ref().unwrap().instance);
    let second = Instance(actor.playback.pending_next.unwrap());
    let output = device.lock().unwrap().streams.last().unwrap().1.clone();

    // Leave the failure unread until the device has drained A and its end is queued.
    render_full_chunks_of_a(&actor, &output);
    assert!(
        wait_until(TIMEOUT, || actor
            .engine
            .buffer_status()
            .unwrap()
            .end_of_stream),
        "A never finished: {:?}, unread={:?}",
        actor.engine.buffer_status(),
        actor.engine_events.try_iter().collect::<Vec<_>>()
    );
    output.render_f32(512);
    assert_eq!(actor.engine.buffer_status().unwrap().played_frames, A);
    assert!(
        wait_until(TIMEOUT, || actor.engine_events.len() >= 3),
        "missing A end"
    );
    let initial_request = actor.engine.drain_epoch();
    let mut failed = false;
    loop {
        let event = actor.engine_events.recv_timeout(TIMEOUT).unwrap();
        match &event {
            EngineEvent::TrackFailed { entry, .. } => {
                assert_eq!(*entry, second);
                assert!(!failed);
                failed = true;
            }
            EngineEvent::TrackStarted { entry, .. } => assert_eq!(*entry, first),
            EngineEvent::EndOfQueue { request } => {
                assert_eq!(*request, initial_request);
                assert!(failed);
                actor.on_engine(event);
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
        actor.on_engine(event);
    }
    if with_c {
        assert_eq!(
            actor.playback.state,
            PlayState::Playing,
            "stale A end cancelled C"
        );
        drain(&mut actor, &output, Some(TrackId(3)));
    } else {
        assert_eq!(actor.playback.state, PlayState::Stopped);
        assert!(actor.playback.playing.is_none());
        assert!(actor.engine_events.is_empty());
    }
}

#[test]
fn last_preroll_failure_ends_a_once() {
    before_first_frame(true, false);
}

#[test]
fn last_missing_file_ends_a_once() {
    before_first_frame(false, false);
}

#[test]
fn delayed_preroll_failure_keeps_c() {
    before_first_frame(true, true);
}

#[test]
fn delayed_open_failure_keeps_c() {
    before_first_frame(false, true);
}

// A provider that loses the grant part-way through reading a valid WAV.
struct Provider;
struct Revoked(Arc<dyn ByteSource>);

impl SourceResolver for Provider {
    fn resolve(&self, uri: &MediaUri) -> Result<ResolvedSource, mpmp_media_io::Error> {
        FileResolver.resolve(uri)
    }

    fn open(&self, uri: &MediaUri) -> Result<Arc<dyn ByteSource>, mpmp_media_io::Error> {
        if uri.scheme() == Some("content") {
            let source = FileResolver.open(&MediaUri::from_path(fixture("sine44_b.wav"))?)?;
            return Ok(Arc::new(Revoked(source)));
        }
        FileResolver.open(uri)
    }
}

impl ByteSource for Revoked {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = 16384_u64.saturating_sub(offset) as usize;
        if remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "grant revoked",
            ));
        }
        let count = buf.len().min(remaining);
        self.0.read_at(offset, &mut buf[..count])
    }
    fn len(&self) -> Option<u64> {
        self.0.len()
    }
    fn is_seekable(&self) -> bool {
        true
    }
}

struct HoldOnClose(Receiver<()>);

impl Drop for HoldOnClose {
    fn drop(&mut self) {
        // Decoder lease drops after TrackFailed, before the next worker command.
        let _ = self.0.recv_timeout(TIMEOUT);
    }
}

#[derive(PartialEq)]
enum Edit {
    KeepC,
    RemoveLast,
    RemoveBeforeD,
}

fn after_first_frame(revoke: bool, edit: Edit) {
    let (mut actor, device, catalog) = actor_with_source(Arc::new(Provider));
    let dir = tempfile::tempdir().unwrap();
    let b = if revoke {
        MediaUri::new("content://card/b.wav")
    } else {
        broken_aac(dir.path(), 4)
    };
    catalog.uris.lock().unwrap().insert(TrackId(2), b.clone());
    let (release, gate) = crossbeam_channel::bounded(1);
    actor.engine.set_file_access(Arc::new(move |uri| {
        if *uri == b {
            return Ok(Box::new(HoldOnClose(gate.clone())));
        }
        Ok(Box::new(()))
    }));
    let tracks = [TrackId(1), TrackId(2), TrackId(3), TrackId(4)];
    let entries = actor.playback.queue.replace(
        &tracks[..if edit == Edit::RemoveBeforeD { 4 } else { 3 }],
        None,
    );
    actor.play_entry(entries[0], 0).unwrap();
    let second = Instance(actor.playback.pending_next.unwrap());
    let output = device.lock().unwrap().streams.last().unwrap().1.clone();
    ready(&actor);
    output.render_f32(512);
    let start = actor.engine_events.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(start, EngineEvent::TrackStarted { .. }));
    actor.on_engine(start);
    render_full_chunks_of_a(&actor, &output);
    let failure = actor.engine_events.recv_timeout(TIMEOUT).unwrap();
    assert!(
        matches!(&failure, EngineEvent::TrackFailed {entry,reason,..}
            if *entry == second && (!revoke || reason.contains("grant revoked"))),
        "{failure:?}"
    );
    actor.on_engine(failure);
    let c = actor.playback.pending_next.unwrap();
    assert_eq!(actor.playback.instances[&c].entry, entries[2]);
    output.render_f32((A % 512 + 1) as usize);
    assert_eq!(actor.engine.heard(second).unwrap().frames, 1);
    release.send(()).unwrap();
    let rejected = actor.engine_events.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(
        rejected,
        EngineEvent::NextAlreadyStarted {
            entry: second,
            request: actor.engine.latest_request()
        }
    );
    if edit != Edit::KeepC {
        actor
            .apply_command(
                Command::Remove {
                    entries: vec![entries[2]],
                    expected_revision: None,
                },
                &Origin::Ui,
                None,
                None,
            )
            .unwrap();
    }
    let pending = actor.playback.pending_next;
    actor.on_engine(rejected);
    if edit != Edit::KeepC {
        assert_eq!(
            actor.playback.pending_next, pending,
            "stale rejection changed the user's choice"
        );
    }
    let expected = match edit {
        Edit::KeepC => Some(TrackId(3)),
        Edit::RemoveBeforeD => Some(TrackId(4)),
        Edit::RemoveLast => None,
    };
    drain(&mut actor, &output, expected);
}

#[test]
fn committed_failed_next_keeps_c() {
    after_first_frame(false, Edit::KeepC);
}

#[test]
fn committed_revoked_next_keeps_c() {
    after_first_frame(true, Edit::KeepC);
}

#[test]
fn removing_c_before_rejection_keeps_d() {
    after_first_frame(false, Edit::RemoveBeforeD);
}

#[test]
fn removing_last_c_before_rejection_stops() {
    after_first_frame(false, Edit::RemoveLast);
}

#[test]
fn repeat_stops_when_every_reopen_loses_access() {
    for mode in [RepeatMode::One, RepeatMode::All] {
        let (mut actor, device, catalog) = actor();
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = opens.clone();
        actor.engine.set_file_access(Arc::new(move |_| {
            if count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                Ok(Box::new(()))
            } else {
                Err(EngineError::Source(
                    std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                ))
            }
        }));
        let entries = actor
            .playback
            .queue
            .replace(&[TrackId(1), TrackId(2)], None);
        actor.playback.queue.set_repeat(mode);
        actor.play_entry(entries[0], 0).unwrap();
        let output = device.lock().unwrap().streams.last().unwrap().1.clone();
        let attempts = if mode == RepeatMode::One { 1 } else { 2 };
        for _ in 0..attempts {
            let failure = actor.engine_events.recv_timeout(TIMEOUT).unwrap();
            assert!(matches!(
                failure,
                EngineEvent::TrackFailed {
                    kind: mpmp_engine::FailureKind::Open,
                    ..
                }
            ));
            actor.on_engine(failure);
        }
        assert_eq!(actor.playback.pending_next, None);
        drain(&mut actor, &output, None);
        assert_eq!(
            opens.load(std::sync::atomic::Ordering::Relaxed),
            attempts + 1
        );
        assert_eq!(
            catalog
                .plays
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.ended == EndReason::Failed)
                .count(),
            0
        );
    }
}
mod handover;

#[test]
fn predicted_failures_follow_the_current_natural_order() {
    let (mut actor, _, _) = actor();
    let queue = &mut actor.playback.queue;
    let ids = queue.replace(&[TrackId(1), TrackId(2), TrackId(3), TrackId(4)], None);
    queue.set_current(Some(ids[0]));
    actor.playback.failed_next = vec![ids[2], ids[1]];
    let failures = |actor: &Actor| {
        let summary = serde_json::to_value(actor.queue_summary()).unwrap();
        summary["failed_upcoming"].clone()
    };
    assert_eq!(failures(&actor), serde_json::json!([ids[1], ids[2]]));
    actor.playback.queue.move_entry(ids[2], 3, None).unwrap();
    assert_eq!(failures(&actor), serde_json::json!([ids[1]]));
    actor.playback.queue.set_current(Some(ids[3]));
    assert_eq!(failures(&actor), serde_json::json!([ids[2]]));
    actor.playback.queue.set_shuffle(true);
    let next = actor.playback.queue.upcoming().unwrap();
    actor.playback.failed_next = vec![next];
    assert_eq!(failures(&actor), serde_json::json!([next]));
    actor.playback.queue.set_repeat(RepeatMode::One);
    actor.playback.failed_next = vec![ids[3]];
    assert_eq!(failures(&actor), serde_json::json!([ids[3]]));
}
