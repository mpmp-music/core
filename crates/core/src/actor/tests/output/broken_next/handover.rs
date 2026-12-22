use super::*;

struct Rig {
    actor: Actor,
    device: Arc<Mutex<Device>>,
    catalog: Arc<CatalogStub>,
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let (actor, device, catalog) = actor();
        Self {
            actor,
            device,
            catalog,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn range(&self, id: i64, start: u64, end: Option<u64>) {
        self.catalog
            .ranges
            .lock()
            .unwrap()
            .insert(TrackId(id), FrameRange { start, end });
    }

    fn uri(&self, id: i64, uri: MediaUri) {
        self.catalog.uris.lock().unwrap().insert(TrackId(id), uri);
    }

    fn play(&mut self, n: i64) -> Vec<EntryId> {
        let tracks = (1..=n).map(TrackId).collect::<Vec<_>>();
        let entries = self.actor.playback.queue.replace(&tracks, None);
        self.actor.play_entry(entries[0], 0).unwrap();
        entries
    }

    fn command(&mut self, command: Command) {
        self.actor
            .apply_command(command, &Origin::Ui, None, None)
            .unwrap();
    }

    fn output(&self) -> NullOutputHandle {
        self.device
            .lock()
            .unwrap()
            .streams
            .last()
            .unwrap()
            .1
            .clone()
    }

    fn settle(&mut self) {
        for _ in 0..32 {
            self.actor.engine.settle_decoder();
            let Ok(event) = self.actor.engine_events.try_recv() else {
                return;
            };
            if let EngineEvent::TrackStarted { entry, .. } = &event {
                assert!(
                    self.heard(entry.0) > 0,
                    "start without rendered content {entry:?}"
                );
            }
            self.actor.on_engine(event);
        }
        panic!("event cycle without a render");
    }

    fn finish(&mut self) {
        for _ in 0..128 {
            self.settle();
            if self.actor.playback.state == PlayState::Stopped {
                return;
            }
            self.output().render_f32(2048);
        }
        panic!(
            "stalled at {:?} with {:?}, pending={:?}",
            self.actor.current_entry(),
            self.actor.engine.buffer_status(),
            self.actor.playback.pending_next
        );
    }

    fn heard(&self, id: u64) -> u64 {
        self.actor
            .engine
            .heard(Instance(id))
            .map_or(0, |h| h.frames)
    }

    // Decoder blocked on B's close with the failure delivered but not reduced.
    fn partial(&mut self, n: i64) -> (EngineEvent, Sender<()>) {
        let uri = broken_aac(self.dir.path(), 4);
        self.uri(2, uri.clone());
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.actor.engine.set_file_access(Arc::new(move |u| {
            if *u == uri {
                return Ok(Box::new(HoldOnClose(rx.clone())));
            }
            Ok(Box::new(()))
        }));
        self.play(n);
        ready(&self.actor);
        let output = self.output();
        output.render_f32(512);
        let start = self.actor.engine_events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(start, EngineEvent::TrackStarted { .. }));
        self.actor.on_engine(start);
        render_full_chunks_of_a(&self.actor, &output);
        let event = self.actor.engine_events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(
            event,
            EngineEvent::TrackFailed {
                entry: Instance(2),
                ..
            }
        ));
        (event, tx)
    }

    fn cross(&self) {
        self.output().render_f32((A % 512 + 1024) as usize);
        assert_eq!(self.heard(2), 1024);
    }

    fn lost(&self, id: i64) {
        self.uri(
            id,
            MediaUri::from_path(self.dir.path().join("gone.flac")).unwrap(),
        );
    }

    fn open_failure(&self) {
        self.uri(2, MediaUri::new("content://removed"));
    }
}

#[test]
fn refused_clear_after_unavailable_c_drains() {
    let mut r = Rig::new();
    r.lost(3);
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.finish();
}

#[test]
fn enqueue_after_failure_with_no_replacement_plays_c() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(2);
    r.actor.on_engine(failure);
    r.cross();
    r.command(Command::Enqueue {
        tracks: vec![TrackId(3)],
        at: InsertAt::End,
        expected_revision: None,
        expected_current: None,
    });
    release.send(()).unwrap();
    r.finish();
    assert!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.track == TrackId(3) && p.ended == EndReason::Completed)
    );
}

#[test]
fn refused_clear_does_not_duplicate_d() {
    let mut r = Rig::new();
    r.lost(3);
    r.range(4, 0, Some(500));
    let (failure, release) = r.partial(4);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    let refusal = r.actor.engine_events.recv_timeout(TIMEOUT).unwrap();
    assert!(
        matches!(refusal, EngineEvent::NextAlreadyStarted {request,..}
            if request!=r.actor.engine.latest_request())
    );
    r.actor.engine.settle_decoder();
    r.output().render_f32(3200);
    r.actor.engine.settle_decoder();
    r.actor.on_engine(refusal);
    r.actor.engine.settle_decoder();
    r.output().render_f32(1500);
    r.finish();
    assert_eq!(
        r.actor.engine.buffer_status().unwrap().played_frames,
        A + 4096 + 500
    );
}

#[test]
fn clear_before_reducing_failure_and_start() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(2);
    r.cross();
    release.send(()).unwrap();
    r.actor.engine.settle_decoder();
    r.output().render_f32(5000);
    r.actor.engine.settle_decoder();
    r.command(Command::Clear {
        expected_revision: None,
    });
    r.actor.on_engine(failure);
    r.finish();
}

#[test]
fn cancel_fully_decoded_short_replacement() {
    let mut r = Rig::new();
    r.open_failure();
    r.range(1, 0, Some(4096));
    r.range(3, 0, Some(500));
    let entries = r.play(3);
    r.settle();
    assert_eq!(
        r.actor.engine.buffer_status().unwrap().buffered_frames,
        4596
    );
    r.command(Command::Remove {
        entries: vec![entries[2]],
        expected_revision: None,
    });
    r.finish();
    assert_eq!(r.actor.engine.buffer_status().unwrap().played_frames, 4096);
}

#[test]
fn short_replacement_end_queued_before_its_start_is_reduced() {
    let mut r = Rig::new();
    r.open_failure();
    r.range(1, 0, Some(4096));
    r.range(3, 0, Some(500));
    r.play(4);
    r.settle();
    r.output().render_f32(4596);
    r.actor.engine.settle_decoder();
    r.actor.engine.settle_decoder();
    r.output().render_f32(1);
    r.actor.engine.settle_decoder();
    assert!(r.actor.engine_events.len() >= 3);
    r.finish();
    assert!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.track == TrackId(4) && p.ended == EndReason::Completed)
    );
}

#[test]
fn tiny_failed_resampled_tail_drains() {
    let mut r = Rig::new();
    r.device
        .lock()
        .unwrap()
        .format
        .as_mut()
        .unwrap()
        .sample_rate = 48000;
    r.uri(1, MediaUri::from_path(fixture("sine48.flac")).unwrap());
    r.range(1, 0, Some(4096));
    r.uri(2, broken_aac(r.dir.path(), 11));
    r.range(2, 11 * 1024 - 100, None);
    r.play(2);
    r.settle();
    assert!(r.actor.playback.instances[&2].failed_tail);
    r.finish();
    assert!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.track == TrackId(2) && p.ended == EndReason::Failed)
    );
    assert_eq!(r.heard(2), 109);
}

#[test]
fn two_tiny_tracks_prime_and_drain() {
    let mut r = Rig::new();
    r.range(1, 0, Some(100));
    r.range(2, 0, Some(100));
    r.play(2);
    r.finish();
    assert_eq!(r.heard(2), 100);
}

#[test]
fn short_resampled_successor_drains() {
    let mut r = Rig::new();
    r.device
        .lock()
        .unwrap()
        .format
        .as_mut()
        .unwrap()
        .sample_rate = 48000;
    r.range(1, 0, Some(4096));
    r.range(2, 0, Some(100));
    r.play(2);
    r.finish();
    assert!(r.heard(2) > 0);
}

#[test]
fn failed_prefetch_spawn_has_an_outcome() {
    let mut r = Rig::new();
    r.open_failure();
    let (tx, events) = crossbeam_channel::unbounded();
    r.actor.publication.subscribers.push(Subscriber {
        tx,
        lagging: false,
        ui: false,
        positions: false,
    });
    let entries = r.play(3);
    r.actor.engine.fail_next_prefetch_spawn();
    r.finish();
    assert!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.track != TrackId(3))
    );
    assert!(events.try_iter().any(
        |e| matches!(e.event, Event::TrackFailed { entry, upcoming: true, .. }
            if entry == entries[2])
    ));
}

#[test]
fn stop_after_current_on_committed_failed_tail_returns() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(2);
    r.actor.on_engine(failure);
    r.cross();
    r.actor.engine.settle_rendered_starts();
    release.send(()).unwrap();
    r.command(Command::SetStopAfterCurrent {
        enabled: true,
        expected_entry: None,
    });
    r.finish();
}

#[test]
fn freeze_during_failed_tail_never_restarts_a() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.settle();
    r.actor.close_output();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    assert_eq!(r.actor.output.output_at.unwrap().1, 0);
}

#[test]
fn freeze_ignores_stale_end_before_rendered_replacement() {
    let mut r = Rig::new();
    r.open_failure();
    r.range(1, 0, Some(4096));
    r.play(3);
    r.actor.engine.settle_decoder();
    r.output().render_f32(4100);
    r.actor.engine.settle_decoder();
    for _ in 0..2 {
        let event = r.actor.engine_events.try_recv().unwrap();
        assert!(!matches!(event, EngineEvent::EndOfQueue { .. }));
        r.actor.on_engine(event);
    }
    r.actor.engine.settle_decoder();
    r.output().render_f32(512);
    r.actor.close_output();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    assert_eq!(r.actor.output.output_at.unwrap().1, 512);
}

#[test]
fn cancelled_b_stays_cancelled_when_c_is_removed() {
    let mut r = Rig::new();
    r.range(3, 0, Some(400));
    let (failure, release) = r.partial(4);
    r.actor.on_engine(failure);
    release.send(()).unwrap();
    r.settle();
    let c = r.actor.playback.queue.entries()[2].id;
    r.command(Command::Remove {
        entries: vec![c],
        expected_revision: None,
    });
    r.finish();
    assert_eq!(r.heard(2), 0);
}

#[test]
fn failed_history_uses_heard_time() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(2);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.finish();
    let plays = r.catalog.plays.lock().unwrap();
    let failed = plays
        .iter()
        .filter(|p| p.track == TrackId(2))
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].played_ms, r.actor.heard_ms(2));
}

fn corrupt(dir: &Path) -> MediaUri {
    let mut bytes = std::fs::read(fixture("sine44_full.m4a")).unwrap();
    let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap() - 4;
    let size = u32::from_be_bytes(bytes[mdat..mdat + 4].try_into().unwrap()) as usize;
    bytes[mdat + 8..mdat + size].fill(1); // Invalid AAC ICS reserved bit in every packet.
    let path = dir.join("corrupt.m4a");
    std::fs::write(&path, bytes).unwrap();
    MediaUri::from_path(path).unwrap()
}

fn empty(dir: &Path) -> MediaUri {
    let path = dir.join("empty.wav");
    hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 2,
            sample_rate: 44100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap()
    .finalize()
    .unwrap();
    MediaUri::from_path(path).unwrap()
}

fn silent(setup: impl FnOnce(&Rig)) {
    let mut r = Rig::new();
    setup(&r);
    r.range(1, 0, Some(4096));
    r.play(3);
    r.finish();
    assert_eq!(r.heard(2), 0);
    assert!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.track == TrackId(3) && p.ended == EndReason::Completed)
    );
}
#[test]
fn empty_cue() {
    silent(|r| r.range(2, 100, Some(100)));
}
#[test]
fn past_end_cue() {
    silent(|r| r.range(2, 200000, None));
}
#[test]
fn empty_wav() {
    silent(|r| r.uri(2, empty(r.dir.path())));
}
#[test]
fn all_corrupt() {
    silent(|r| r.uri(2, corrupt(r.dir.path())));
}

#[test]
fn pause_and_switch_on_failed_tail_keeps_the_successor() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.settle();
    assert_eq!(
        r.actor.position().unwrap().entry,
        r.actor.current_entry().unwrap()
    );
    r.actor.pause();
    r.actor.close_output();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    assert_eq!(r.actor.position().unwrap().position_ms, 0);
}

#[test]
fn next_during_failed_tail_does_not_retry_it() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.settle();
    r.actor.command_next(&Origin::Ui).unwrap();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
}

#[test]
fn repeat_all_with_only_preroll_errors_stops() {
    let mut r = Rig::new();
    for id in 1..=2 {
        r.uri(id, broken_aac(r.dir.path(), 11));
        r.range(id, 12 * 1024, None);
    }
    r.actor.playback.queue.set_repeat(RepeatMode::All);
    r.play(2);
    r.finish();
}

#[test]
fn sleep_on_failed_tail_does_not_restart_the_previous_track() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.settle();
    r.actor.limits.sleep_deadline = Some(1);
    r.actor.limits.playback_deadline.set(Some(1));
    r.actor.process_playback_limits();
    assert_eq!(r.actor.playback.state, PlayState::Paused);
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    assert_eq!(r.actor.output.output_at.unwrap().1, 0);
}
mod model;

#[test]
fn five_consecutive_failures_are_terminal() {
    let mut r = Rig::new();
    r.range(1, 0, Some(3000));
    for id in 2..=6 {
        r.range(id, 10, Some(10));
    }
    r.play(7);
    r.finish();
    assert_eq!(r.actor.engine.buffer_status().unwrap().played_frames, 3000);
    assert_eq!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ended == EndReason::Failed)
            .count(),
        0
    );
}

#[test]
fn cue_rounding_to_zero_output_advances() {
    let mut r = Rig::new();
    for id in 1..=2 {
        r.uri(id, MediaUri::from_path(fixture("sine48.flac")).unwrap());
    }
    r.range(1, 0, Some(12));
    r.range(2, 0, Some(1));
    r.range(3, 0, Some(1500));
    r.play(3);
    r.finish();
    assert_eq!(r.heard(2), 0);
    assert_eq!(r.actor.engine.buffer_status().unwrap().played_frames, 1512);
}

#[test]
fn seek_back_into_a_does_not_reopen_failed_b() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(2);
    r.actor.on_engine(failure);
    release.send(()).unwrap();
    drop(release);
    r.settle();
    r.command(Command::Seek {
        entry: None,
        position_ms: 10,
    });
    r.finish();
    assert_eq!(r.heard(2), 0);
}

#[test]
fn unplug_on_failed_tail_resumes_at_c() {
    let mut r = Rig::new();
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.settle();
    sink(&r.device).report(OutputEvent::DeviceUnplugged);
    r.actor.on_output();
    assert_eq!(r.actor.playback.state, PlayState::Paused);
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    r.command(Command::Resume);
    r.finish();
    assert_eq!(r.heard(1), A);
    assert!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.track == TrackId(3) && p.ended == EndReason::Completed)
    );
}

#[test]
fn an_unheard_drain_preserves_the_resampled_seam() {
    fn render(split: bool) -> Vec<f32> {
        let mut r = Rig::new();
        r.device
            .lock()
            .unwrap()
            .format
            .as_mut()
            .unwrap()
            .sample_rate = 48000;
        let file = MediaUri::from_path(fixture("sine44_a.wav")).unwrap();
        for id in 1..=3 {
            r.uri(id, file.clone());
        }
        if split {
            r.range(1, 0, Some(2205));
            r.range(2, 2205, Some(6615));
            r.range(3, 6615, Some(8820));
            r.play(3);
        } else {
            r.range(1, 0, Some(8820));
            r.play(1);
        }
        r.settle();
        let out = r.output();
        // B is heard, but its final resampler block is still in the ring.
        let mut pcm = out.render_f32(2600);
        r.settle();
        pcm.extend(out.render_f32(7000));
        r.finish();
        assert_eq!(r.actor.engine.buffer_status().unwrap().played_frames, 9600);
        pcm
    }
    let whole = render(false);
    let joined = render(true);
    assert_eq!(
        joined.iter().zip(whole).position(|(a, b)| *a != b),
        None,
        "first different sample"
    );
}

#[test]
fn resume_in_last_mp3_packet_is_completion() {
    let mut r = Rig::new();
    let mut bytes = std::fs::read(fixture("sine44_a.mp3")).unwrap();
    // Keep the Info duration, but drop the final 192 kb/s packet. The seek
    // lands in preroll, with no more PCM at the requested resume point.
    bytes.truncate(bytes.len() - 627);
    let path = r.dir.path().join("short.mp3");
    std::fs::write(&path, bytes).unwrap();
    r.uri(1, MediaUri::from_path(path).unwrap());
    let first = r.actor.playback.queue.replace(&[TrackId(1)], None)[0];
    r.actor.play_entry(first, 840).unwrap();
    r.finish();
    assert_eq!(r.heard(1), 0);
    assert_eq!(
        r.catalog.plays.lock().unwrap()[0].ended,
        EndReason::Completed
    );
}

fn paused_crossing(repeat: bool) -> Rig {
    let mut r = Rig::new();
    if repeat {
        r.actor.playback.queue.set_repeat(RepeatMode::One);
    }
    for id in 1..=3 {
        r.range(id, 0, Some(4096));
    }
    r.play(3);
    r.settle();
    r.output().render_f32(4000);
    r.settle();
    r.command(Command::Pause);
    r.output().render_f32(512);
    r.settle();
    assert!(r.heard(2) > 0);
    assert_eq!(r.actor.playback.playing.as_ref().unwrap().instance, 1);
    r
}

#[test]
fn seek_does_not_supersede_refused_successor() {
    let mut r = paused_crossing(true);
    r.command(Command::SetRepeat {
        mode: RepeatMode::Off,
    });
    r.actor.engine.settle_decoder();
    let refusal = r.actor.engine_events.try_recv().unwrap();
    assert!(matches!(refusal, EngineEvent::NextAlreadyStarted { .. }));
    r.command(Command::Seek {
        entry: None,
        position_ms: 10,
    });
    r.actor.on_engine(refusal);
    r.settle();
    r.command(Command::Resume);
    r.finish();
    assert_eq!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.track.0)
            .collect::<Vec<_>>(),
        [1, 1, 2, 3]
    );
}

#[test]
fn paused_seek_discards_old_successor_start() {
    let mut r = paused_crossing(false);
    r.command(Command::Seek {
        entry: None,
        position_ms: 10,
    });
    r.settle();
    r.command(Command::Resume);
    r.settle();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(1));
    assert!(r.catalog.plays.lock().unwrap().is_empty());
    r.finish();
    assert_eq!(
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.track.0)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

#[test]
fn selected_play_owns_late_start() {
    for selected in [4, 1] {
        let mut r = Rig::new();
        let (failure, release) = r.partial(4);
        r.actor.on_engine(failure);
        r.cross();
        release.send(()).unwrap();
        drop(release);
        r.actor.engine.settle_decoder();
        let entry = r.actor.playback.queue.entries()[selected - 1].id;
        r.actor.command_play_entry(entry, &Origin::Ui).unwrap();
        r.settle();
        assert_eq!(r.actor.current_entry(), Some(entry));
        assert!(
            !r.catalog
                .plays
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ended == EndReason::Completed)
        );
        r.finish();
    }
}

#[test]
fn limit_conflict_restores_normal_next() {
    let mut r = Rig::new();
    r.range(1, 0, Some(4096));
    let entries = r.play(3);
    r.settle();
    r.output().render_f32(4000);
    r.settle();
    assert_eq!(
        r.actor.engine.rendered_position().unwrap().entry,
        Instance(1)
    );
    // Callback between the read-only expectation check and settlement.
    r.output().render_f32(512);
    let error = r
        .actor
        .commit_stop_limit(true, Some(entries[0]))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::EntryNotCurrent);
    assert_eq!(r.actor.current_entry(), Some(entries[1]));
    assert!(r.actor.playback.pending_next.is_some());
    r.finish();
    assert_eq!(
        r.catalog.plays.lock().unwrap().last().unwrap().track,
        TrackId(3)
    );
}

fn switch_removed_tail(shuffle: bool) {
    let mut r = Rig::new();
    let (failure, release) = r.partial(3);
    r.actor.on_engine(failure);
    r.cross();
    release.send(()).unwrap();
    r.settle();
    if shuffle {
        // Keep A before B in the shuffled order and C after it.
        let q = &mut r.actor.playback.queue;
        let ids = q.entries().iter().map(|e| e.id).collect::<Vec<_>>();
        fastrand::seed(43);
        q.set_current(Some(ids[0]));
        q.set_shuffle(true);
        while q.upcoming() != Some(ids[1]) {
            q.start_at(ids[0]);
        }
        q.set_current(Some(ids[1]));
    }
    let b = r.actor.current_entry().unwrap();
    r.command(Command::Remove {
        entries: vec![b],
        expected_revision: None,
    });
    assert_eq!(
        r.actor.playback.queue.upcoming(),
        Some(r.actor.playback.queue.entries()[1].id)
    );
    r.actor.rebuild_output();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    r.finish();
    assert_eq!(r.heard(1), A);
}

#[test]
fn switch_after_removed_tail() {
    switch_removed_tail(false)
}
#[test]
fn shuffled_switch_after_removed_tail() {
    switch_removed_tail(true)
}

#[test]
fn fifth_failure_with_a_rendered_tail_still_exhausts_budget() {
    let mut r = Rig::new();
    r.range(1, 0, Some(3000));
    for id in 2..6 {
        r.range(id, 10, Some(10));
    }
    r.uri(6, broken_aac(r.dir.path(), 4));
    r.play(7);
    r.finish();
    assert_eq!(r.heard(6), 4096);
    assert!(
        !r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.track == TrackId(7))
    );
}

#[test]
fn seek_at_exact_boundary_does_not_fade_in_the_unplayed_successor() {
    let mut r = Rig::new();
    r.range(1, 0, Some(4096));
    r.range(2, 0, Some(1800));
    r.play(2);
    r.settle();
    r.output().render_f32(4096);
    r.settle();
    assert_eq!(r.heard(2), 0);
    r.command(Command::Seek {
        entry: None,
        position_ms: 10,
    });
    r.finish();
    assert_eq!(r.heard(2), 1800);
}

#[test]
fn delayed_repeat_edit_is_relative_to_the_committed_successor() {
    let mut r = paused_crossing(false);
    r.command(Command::SetRepeat {
        mode: RepeatMode::One,
    });
    r.settle();
    r.command(Command::Resume);
    r.output().render_f32(4400);
    r.settle();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(2));
    r.output().render_f32(4400);
    r.settle();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(2));
    r.command(Command::SetRepeat {
        mode: RepeatMode::Off,
    });
    r.finish();
}

#[test]
fn frozen_completed_repeat_is_followed_by_a_new_play() {
    let mut r = Rig::new();
    r.range(1, 0, Some(4096));
    r.actor.playback.queue.set_repeat(RepeatMode::One);
    r.play(1);
    r.settle();
    r.output().render_f32(8500);
    r.actor.engine.settle_decoder();
    r.actor.rebuild_output();
    assert_eq!(r.actor.playback.state, PlayState::Playing);
    assert!(r.actor.playback.playing.as_ref().unwrap().instance > 2);
    r.command(Command::SetRepeat {
        mode: RepeatMode::Off,
    });
    r.finish();
}

#[test]
fn committed_successor_removed_before_announcement_keeps_its_place() {
    let mut r = paused_crossing(false);
    let b = r.actor.playback.queue.entries()[1].id;
    r.command(Command::Remove {
        entries: vec![b],
        expected_revision: None,
    });
    r.settle();
    r.command(Command::Resume);
    r.finish();
    assert_eq!(
        r.catalog.plays.lock().unwrap().last().unwrap().track,
        TrackId(3)
    );
}

#[test]
fn committed_successor_failing_after_announcement_keeps_its_pcm() {
    let mut r = Rig::new();
    // A and B together exceed the ring. The final broken packet cannot
    // be decoded until the renderer has already entered B.
    r.range(1, 0, Some(5175));
    r.uri(2, broken_aac(r.dir.path(), 4));
    r.play(3);
    r.actor.engine.set_test_time(Duration::ZERO);
    r.actor.engine.settle_decoder();
    r.actor.engine.set_test_time(Duration::from_secs(1));
    r.output().render_f32(6002);
    r.actor.engine.set_test_time(Duration::from_secs(2));
    r.settle();
    r.actor.engine.set_test_time(Duration::from_nanos(u64::MAX));
    r.finish();
    assert_eq!(r.heard(2), 4096);
    assert_eq!(r.heard(3), A);
}

#[test]
fn early_seek_announces_the_first_start_with_new_audio() {
    use mpmp_engine::output::{RenderInfo, SampleBufMut};
    let mut r = Rig::new();
    r.range(2, 0, Some(5000));
    let entries = r.play(2);
    let render = |r: &Rig| {
        r.output().render_with_info(
            SampleBufMut::F32(&mut [0.; 2048]),
            &RenderInfo {
                playback_delay: Some(Duration::from_millis(280)),
            },
        );
    };
    r.actor.engine.set_test_time(Duration::ZERO);
    r.settle();
    render(&r);
    r.actor.engine.set_test_time(Duration::from_secs(1));
    r.settle();
    r.actor.command_play_entry(entries[1], &Origin::Ui).unwrap();
    let b = r.actor.playback.playing.as_ref().unwrap().instance;
    r.settle();
    render(&r);
    r.settle();
    // The full ring may first have to discard the rest of A.
    if r.heard(b) == 0 {
        render(&r);
        r.settle();
    }
    assert!(r.heard(b) > 0);
    assert!(!r.actor.playback.instances[&b].start_announced);

    for (second, position_ms) in [(2, 10), (3, 20)] {
        r.command(Command::Seek {
            entry: None,
            position_ms,
        });
        r.settle();
        r.actor.engine.set_test_time(Duration::from_secs(second));
        r.actor.engine.settle_decoder();
        assert!(
            r.actor.engine_events.is_empty(),
            "old audio announced a start"
        );
        render(&r);
        r.actor
            .engine
            .set_test_time(Duration::from_millis(second * 1000 + 350));
        r.actor.engine.settle_decoder();
        if second == 2 {
            let start = r
                .actor
                .engine_events
                .try_recv()
                .expect("missing first start after seek");
            assert!(
                matches!(start, EngineEvent::TrackStarted { entry, .. } if entry == Instance(b))
            );
            r.actor.on_engine(start);
            assert!(
                r.actor
                    .playback
                    .playing
                    .as_ref()
                    .unwrap()
                    .signal_path
                    .is_some()
            );
        }
        assert!(r.actor.engine_events.is_empty(), "duplicate start");
    }
}

#[test]
fn shuffle_while_failed_b_is_in_device_queue_replaces_c_after_b() {
    use mpmp_engine::output::{RenderInfo, SampleBufMut};

    let mut r = Rig::new();
    r.range(1, 0, Some(3000));
    r.uri(2, broken_aac(r.dir.path(), 4));
    r.range(3, 0, Some(200));
    r.range(4, 0, Some(1000));
    r.play(4);
    r.actor.engine.set_test_time(Duration::ZERO);
    r.actor.engine.settle_decoder();
    r.output().render_with_info(
        SampleBufMut::F32(&mut [0.; 3200 * 2]),
        &RenderInfo {
            playback_delay: Some(Duration::from_millis(280)),
        },
    );
    r.settle();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(1));
    assert_eq!(r.heard(2), 200);
    let c = r.actor.playback.pending_next.unwrap();
    assert_eq!(r.actor.playback.instances[&c].track.id, TrackId(3));

    // A is still audible. In the new order C follows A, but B has
    // already committed, and the next uncommitted play must be D.
    fastrand::seed(2);
    r.command(Command::SetShuffle { shuffle: true });
    assert_eq!(
        r.actor.playback.queue.upcoming_tracks(),
        [TrackId(3), TrackId(2), TrackId(4)]
    );
    r.settle();
    r.output().render_f32(4096 - 200 + 1);
    assert_eq!(r.heard(c), 0);
    let d = r.actor.playback.pending_next.unwrap();
    assert_eq!(r.actor.playback.instances[&d].track.id, TrackId(4));
    assert_eq!(r.heard(d), 1);
}

#[test]
fn pause_during_skip_fade_preserves_the_next_packet() {
    let mut r = Rig::new();
    r.range(1, 0, Some(4000));
    r.uri(2, broken_aac(r.dir.path(), 4));
    r.play(2);
    r.settle();
    r.output().render_f32(512);
    r.settle();
    // Start the skip below full gain, so the fade reaches silence
    // before its nominal 220 frames have elapsed.
    r.command(Command::Pause);
    r.output().render_f32(220);
    r.command(Command::Resume);
    r.command(Command::Next);
    let next = r.actor.playback.playing.as_ref().unwrap().instance;
    r.settle();
    r.output().render_f32(186);
    r.command(Command::Pause);
    r.output().render_f32(128);
    r.settle();
    r.command(Command::Resume);
    r.finish();
    assert_eq!(r.heard(next), 4096);
}

#[test]
fn freezing_during_seek_fade_announces_the_rendered_failed_track_once() {
    use mpmp_engine::output::{RenderInfo, SampleBufMut};

    let mut r = Rig::new();
    let (tx, events) = crossbeam_channel::unbounded();
    r.actor.publication.subscribers.push(Subscriber {
        tx,
        lagging: false,
        ui: true,
        positions: false,
    });
    r.uri(2, broken_aac(r.dir.path(), 4));
    r.play(3);
    r.actor.engine.set_test_time(Duration::ZERO);
    r.settle();
    r.output().render_f32(512);
    r.settle();
    r.command(Command::Next);
    let b = r.actor.playback.playing.as_ref().unwrap().instance;
    r.settle();
    let delayed = RenderInfo {
        playback_delay: Some(Duration::from_millis(280)),
    };
    for _ in 0..2 {
        r.output()
            .render_with_info(SampleBufMut::F32(&mut [0.; 1024]), &delayed);
        r.settle();
    }
    assert!(r.actor.playback.instances[&b].failed_tail);
    assert!(r.heard(b) > 0);
    r.command(Command::Seek {
        entry: None,
        position_ms: 10,
    });
    r.settle();
    r.output()
        .render_with_info(SampleBufMut::F32(&mut [0.; 128]), &delayed);
    r.settle();
    assert!(r.actor.engine.submitted_starts().is_empty());
    assert!(!r.actor.playback.instances[&b].start_announced);

    // Only the old fade reached the device. The failed play cannot
    // restart on the new stream, but its rendered start still counts.
    r.actor.close_output();
    assert_eq!(r.actor.current_track().unwrap().id, TrackId(3));
    let starts: Vec<_> = events
        .try_iter()
        .filter_map(|e| match e.event {
            Event::TrackStarted { track, .. } => Some(track.id),
            _ => None,
        })
        .collect();
    assert_eq!(starts, [TrackId(1), TrackId(2)]);
}
