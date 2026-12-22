use crate::*;
use mpmp_engine::{FrameRange, Loudness, LoudnessAnalysis, LoudnessWork};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

const RATE: u32 = 44_100;

struct CountedResolver {
    analysis: Arc<Resolver>,
    opens: AtomicUsize,
}

impl SourceResolver for CountedResolver {
    fn resolve(&self, uri: &MediaUri) -> Result<ResolvedSource, mpmp_media_io::Error> {
        self.opens.fetch_add(1, Relaxed);
        self.analysis.resolve(uri)
    }
}

struct TapFixture {
    playback: Fixture,
    resolver: Arc<CountedResolver>,
}

impl std::ops::Deref for TapFixture {
    type Target = Fixture;

    fn deref(&self) -> &Self::Target {
        &self.playback
    }
}

fn write_wave(path: &Path, seconds: u32, variant: u32) {
    let mut wav = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 2,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for frame in 0..seconds * RATE {
        let frequency = 220.0 + f64::from(variant) * 55.0;
        let amplitude = 2_500.0 + f64::from(frame / (RATE / 2)) * 550.0;
        let sample = amplitude
            * (f64::from(frame) * frequency * std::f64::consts::TAU / f64::from(RATE)).sin();
        wav.write_sample(sample as i16).unwrap();
        wav.write_sample((-sample * 0.6) as i16).unwrap();
    }
    wav.finalize().unwrap();
}

fn setup(files: usize, cue: bool, config: CoreConfig) -> TapFixture {
    let dir = mpmp_test_support::TempDir::new().unwrap();
    let music = dir.path().join("music");
    std::fs::create_dir(&music).unwrap();
    for i in 0..files {
        write_wave(&music.join(format!("{i}.wav")), 5, i as u32);
    }
    if cue {
        std::fs::write(
            music.join("disc.cue"),
            "PERFORMER \"Artist\"\nTITLE \"Album\"\nFILE \"0.wav\" WAVE\n\
             TRACK 01 AUDIO\n TITLE \"One\"\n INDEX 01 00:00:11\n\
             TRACK 02 AUDIO\n TITLE \"Two\"\n INDEX 01 00:02:23\n",
        )
        .unwrap();
    }
    let lib = mpmp_library::Library::open(&dir.path().join("library.db")).unwrap();
    lib.add_root(&music, mpmp_library::ActionMeta::new("ui"))
        .unwrap();
    let mpmp_library::ScanStart::Started(scan) = lib.scan(|_| {}).unwrap() else {
        panic!()
    };
    scan.wait().unwrap();
    // Keep the existing, independently scheduled waveform decodes out of the open count.
    for id in lib
        .track_ids(&mpmp_library::TrackQuery::default(), 10)
        .unwrap()
    {
        assert!(
            lib.store_waveform(
                id,
                lib.file_version(id).unwrap().unwrap(),
                &mpmp_library::Waveform {
                    buckets: 1,
                    channels: vec![mpmp_library::WaveformChannel {
                        min: vec![0],
                        max: vec![0],
                        rms: vec![0]
                    }],
                },
            )
            .unwrap()
        );
    }
    let resolver = Arc::new(CountedResolver {
        analysis: Arc::new(Resolver::default()),
        opens: AtomicUsize::default(),
    });
    let output = support::null_output();
    let audio = output.handle();
    let core = CoreHandle::start(
        Box::new(output),
        resolver.clone(),
        Arc::new(lib.clone()),
        config,
    )
    .unwrap();
    let sub = core
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap();
    let QueryResult::Tracks { mut tracks, .. } = core.query(Query::Tracks {
        query: TrackQuery::default(),
        offset: 0,
        limit: 10,
        tags: vec![],
    }) else {
        panic!()
    };
    tracks.sort_by(|a, b| (&a.path, &a.title).cmp(&(&b.path, &b.title)));
    let ids = tracks.into_iter().map(|t| t.id).collect::<Vec<_>>();
    assert_eq!(ids.len(), if cue { 2 } else { files });
    TapFixture {
        playback: Fixture {
            audio,
            core,
            sub,
            lib,
            music,
            ids,
            resolver: resolver.analysis.clone(),
            _dir: dir,
        },
        resolver,
    }
}

fn tap_config(policy: LoudnessPolicy) -> CoreConfig {
    CoreConfig {
        startup_scan_by_host: true,
        automatic_loudness_scan: Some(false),
        loudness_policy: policy,
        ..Default::default()
    }
}

fn play(f: &Fixture, tracks: Vec<TrackId>) {
    lane_command(
        &f.core,
        Command::Play {
            context: PlayContext::Tracks { tracks },
            start: 0,
            start_track: None,
        },
    );
    until(|| (snapshot(f).state == PlayState::Playing).then_some(()));
}

fn snapshot(f: &Fixture) -> Snapshot {
    let QueryResult::Snapshot { snapshot } = f.core.query(Query::Snapshot) else {
        panic!()
    };
    *snapshot
}

fn drive(f: &Fixture, ready: impl Fn(&Snapshot) -> bool) {
    until(|| {
        if ready(&snapshot(f)) {
            return Some(());
        }
        if f.audio.is_open() {
            let _ = f.audio.render_f32(512);
        }
        // Make the actor sample the rendered position between blocks.
        lane_command(
            &f.core,
            Command::SetRepeat {
                mode: RepeatMode::Off,
            },
        );
        std::thread::sleep(Duration::from_millis(2));
        None
    });
}

fn at_position(snapshot: &Snapshot, position_ms: u64) -> bool {
    snapshot
        .current
        .as_ref()
        .zip(snapshot.position)
        .is_some_and(|(current, position)| {
            position.entry == current.entry && position.position_ms >= position_ms
        })
}

fn seek(f: &Fixture, position_ms: u64) {
    lane_command(
        &f.core,
        Command::Seek {
            entry: None,
            position_ms,
        },
    );
}

fn partial(f: &Fixture, track: TrackId) -> Option<mpmp_library::LoudnessPartial> {
    f.lib
        .loudness_partial(mpmp_library::TrackId(track.0))
        .unwrap()
}

fn analysis_source(path: &Path) -> Arc<dyn mpmp_media_io::ByteSource> {
    mpmp_media_io::open_uri(&FileResolver, &MediaUri::from_path(path).unwrap()).unwrap()
}

fn reference(path: &Path, range: Option<FrameRange>) -> Loudness {
    let result = mpmp_engine::analyze_loudness_resumable(
        analysis_source(path),
        Some("wav"),
        range,
        None,
        &AtomicBool::new(false),
        None,
    )
    .unwrap();
    let LoudnessAnalysis::Complete(loudness) = result else {
        panic!()
    };
    loudness
}

fn assert_complete(f: &Fixture, id: TrackId, reference: &Loudness) {
    let stored = until(|| {
        f.lib
            .loudness_statistics(mpmp_library::TrackId(id.0))
            .unwrap()
    });
    let stored_info = data(f, id).unwrap();
    assert_eq!(stored, reference.statistics());
    assert_eq!(stored_info.integrated_lufs, reference.integrated_lufs);
    assert_eq!(stored_info.sample_peak, reference.sample_peak);
    assert!(partial(f, id).is_none());
}

fn assert_prefix(f: &Fixture, checkpoint: &mpmp_library::LoudnessPartial) {
    let stop = AtomicBool::new(false);
    let result = mpmp_engine::analyze_loudness_observed(
        analysis_source(&f.music.join("0.wav")),
        Some("wav"),
        None,
        LoudnessWork {
            resume: None,
            cancel: &stop,
            waveform: false,
            observe: &mut |packet| {
                if packet.state.measured_frames() >= checkpoint.next_frame {
                    stop.store(true, Relaxed);
                }
            },
        },
    )
    .unwrap();
    let (LoudnessAnalysis::Cancelled(expected), _) = result else {
        panic!()
    };
    assert_eq!(checkpoint.next_frame, expected.next_frame);
    assert_eq!(checkpoint.state, expected.state.to_bytes());
    assert_eq!(checkpoint.total_frames, Some(5 * u64::from(RATE)));
    let source = f
        .lib
        .loudness_source(mpmp_library::TrackId(f.ids[0].0))
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint.version, source.version);
    assert_eq!((checkpoint.range_start, checkpoint.range_end), (None, None));
}

fn enqueue(f: &Fixture, tracks: Vec<TrackId>) {
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks { tracks },
        },
    );
}

#[test]
fn full_play_uses_pre_dsp_pcm_and_preserves_this_instances_gain() {
    let f = setup(
        1,
        false,
        CoreConfig {
            engine: mpmp_engine::EngineConfig {
                buffer: Duration::from_millis(650),
                ..Default::default()
            },
            ..tap_config(LoudnessPolicy::OnImport)
        },
    );
    let id = f.ids[0];
    let expected = reference(&f.music.join("0.wav"), None);
    lane_command(&f.core, Command::SetVolume { volume: 0.5 });
    lane_command(
        &f.core,
        Command::SetReplayGain {
            mode: Some(ReplayGainMode::Track),
            preamp_db: None,
            fallback_preamp_db: Some(-7.0),
            prevent_clipping: None,
        },
    );
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 4_500));
    assert_complete(&f, id, &expected);
    wait(
        &f.sub,
        |e| matches!(&e.event, Event::TracksChanged { tracks } if tracks.contains(&id)),
    );
    let gain = || {
        snapshot(&f)
            .current
            .unwrap()
            .signal_path
            .unwrap()
            .stages
            .into_iter()
            .find(|s| s.kind == SignalStageKind::ReplayGain)
            .unwrap()
    };
    assert!(gain().detail.contains("-7.0"), "{:?}", gain());
    drive(&f, |s| s.state == PlayState::Stopped);
    assert_eq!(f.resolver.opens.load(Relaxed), 1);
    play(&f, vec![id]);
    drive(&f, |s| {
        s.current.as_ref().is_some_and(|c| c.signal_path.is_some())
    });
    assert!(!gain().detail.contains("-7.0"), "{:?}", gain());
}

#[test]
fn manual_scan_passes_a_tapped_head_and_resumes_it_after_a_seek() {
    let f = setup(2, false, tap_config(LoudnessPolicy::OnImport));
    let id = f.ids[0];
    let expected = reference(&f.music.join("0.wav"), None);
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 2_000));
    ok(run(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Tracks {
                tracks: f.ids.clone(),
            },
        },
        Origin::System,
    ));
    until(|| {
        let status = counts(&f.core).1;
        (status.done == 1 && status.remaining == 1 && status.current_track.is_none()).then_some(())
    });
    assert!(data(&f, f.ids[1]).is_some());
    assert!(data(&f, id).is_none());
    assert_eq!(f.resolver.analysis.attempts("0.wav"), 0);

    let (entered, release) = gate(&f);
    seek(&f, 3_800);
    entered.recv_timeout(TIMEOUT).unwrap();
    let checkpoint = partial(&f, id).unwrap();
    let fraction = checkpoint.next_frame as f64 / checkpoint.total_frames.unwrap() as f64;
    assert!((0.39..0.48).contains(&fraction), "{fraction}");
    assert_prefix(&f, &checkpoint);
    until(|| {
        let status = counts(&f.core).1;
        (status.current_track == Some(id) && status.fraction == Some(fraction)).then_some(())
    });
    release.send(()).unwrap();
    assert_complete(&f, id, &expected);
    until(|| (counts(&f.core).1.remaining == 0).then_some(()));
    assert_eq!(f.resolver.analysis.attempts("0.wav"), 1);
}

#[test]
fn pause_checkpoints_and_the_same_tap_continues() {
    let f = setup(1, false, tap_config(LoudnessPolicy::OnImport));
    let id = f.ids[0];
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 1_000));
    lane_command(&f.core, Command::Pause);
    let checkpoint = until(|| partial(&f, id));
    assert_prefix(&f, &checkpoint);
    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::AllPending,
        },
    );
    let lane = counts(&f.core).1;
    assert_eq!(lane.current_track, None);
    assert_eq!(lane.state, LoudnessLaneState::Waiting);
    assert_eq!(lane.waiting_for, Some(LoudnessWait::Playback));
    assert_eq!(lane.remaining, 1);
    lane_command(&f.core, Command::Resume);
    drive(&f, |s| s.state == PlayState::Stopped);
    assert_complete(&f, id, &reference(&f.music.join("0.wav"), None));
    until(|| (counts(&f.core).1.remaining == 0).then_some(()));
    assert_eq!(f.resolver.opens.load(Relaxed), 1);
}

#[test]
fn explicit_scan_takes_over_playback_without_changing_its_gain() {
    let f = setup(2, false, tap_config(LoudnessPolicy::Smart));
    let [id, other] = f.ids[..] else { panic!() };
    let expected = reference(&f.music.join("0.wav"), None);
    lane_command(
        &f.core,
        Command::SetReplayGain {
            mode: Some(ReplayGainMode::Track),
            preamp_db: None,
            fallback_preamp_db: Some(-7.0),
            prevent_clipping: None,
        },
    );
    set_conditions(&f.core, DevicePower::Saver, DeviceThermal::Severe);
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 1_500));
    let current = snapshot(&f).current.unwrap();
    let (entered, release) = gate(&f);
    enqueue(&f, vec![id, other]);
    entered.recv_timeout(TIMEOUT).unwrap();
    let status = counts(&f.core).1;
    assert_eq!(status.current_track, Some(id));
    assert_eq!(status.reason, None);
    assert!(data(&f, other).is_none());
    let checkpoint = partial(&f, id).unwrap();
    assert_prefix(&f, &checkpoint);
    let fraction = checkpoint.next_frame as f64 / checkpoint.total_frames.unwrap() as f64;
    until(|| (counts(&f.core).1.fraction == Some(fraction)).then_some(()));

    release.send(()).unwrap();
    assert_complete(&f, id, &expected);
    wait(
        &f.sub,
        |e| matches!(&e.event, Event::TracksChanged { tracks } if tracks.contains(&id)),
    );
    let still_playing = snapshot(&f);
    assert_eq!(still_playing.state, PlayState::Playing);
    let still_current = still_playing.current.unwrap();
    assert_eq!(still_current.entry, current.entry);
    assert_eq!(still_current.signal_path, current.signal_path);
    assert_eq!(f.resolver.analysis.attempts("0.wav"), 1);
    drive(&f, |s| s.state == PlayState::Stopped);
    assert_eq!(f.resolver.analysis.attempts("0.wav"), 1);
}

#[test]
fn explicit_scan_waits_for_manual_resume_before_taking_over_a_paused_tap() {
    let f = setup(1, false, tap_config(LoudnessPolicy::Smart));
    let id = f.ids[0];
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 1_000));
    lane_command(&f.core, Command::PauseLoudness);
    enqueue(&f, vec![id]);
    drive(&f, |s| at_position(s, 2_000));
    assert!(partial(&f, id).is_none());
    assert_eq!(counts(&f.core).1.reason, Some(LoudnessPauseReason::User));

    lane_command(&f.core, Command::Pause);
    let checkpoint = until(|| partial(&f, id));
    assert_prefix(&f, &checkpoint);
    let (entered, release) = gate(&f);
    lane_command(&f.core, Command::ResumeLoudness);
    entered.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(counts(&f.core).1.current_track, Some(id));
    assert_eq!(snapshot(&f).state, PlayState::Paused);
    release.send(()).unwrap();
    assert_complete(&f, id, &reference(&f.music.join("0.wav"), None));
}

#[test]
fn album_scan_takes_over_a_gapless_successor_before_it_is_heard() {
    let f = setup(
        1,
        true,
        CoreConfig {
            engine: mpmp_engine::EngineConfig {
                buffer: Duration::from_millis(900),
                ..Default::default()
            },
            ..tap_config(LoudnessPolicy::Smart)
        },
    );
    let [first, next] = f.ids[..] else { panic!() };
    let next_id = mpmp_library::TrackId(next.0);
    let (start, end) = f.lib.frame_range(next_id).unwrap().unwrap();
    let expected = reference(&f.music.join("0.wav"), Some(FrameRange { start, end }));
    let album = f.lib.loudness_source(next_id).unwrap().unwrap().album.0;
    play(&f, f.ids.clone());
    drive(&f, |s| at_position(s, 1_950));
    lane_command(&f.core, Command::Pause);
    assert_eq!(snapshot(&f).current.unwrap().track.id, first);
    until(|| partial(&f, next));

    lane_command(
        &f.core,
        Command::EnqueueLoudness {
            scope: LoudnessScope::Album { album },
        },
    );
    assert_complete(&f, next, &expected);
    let paused = snapshot(&f);
    assert_eq!(paused.state, PlayState::Paused);
    assert_eq!(paused.current.unwrap().track.id, first);
}

#[test]
fn skip_and_stop_save_each_tracks_contiguous_checkpoint() {
    let f = setup(2, false, tap_config(LoudnessPolicy::OnImport));
    play(&f, f.ids.clone());
    drive(&f, |s| at_position(s, 1_000));
    lane_command(&f.core, Command::Next);
    assert_prefix(&f, &until(|| partial(&f, f.ids[0])));
    drive(&f, |s| {
        s.current.as_ref().is_some_and(|c| c.track.id == f.ids[1]) && at_position(s, 1_000)
    });
    lane_command(&f.core, Command::Stop);
    let checkpoint = until(|| partial(&f, f.ids[1]));
    assert_eq!(
        mpmp_engine::MeterState::from_bytes(&checkpoint.state)
            .unwrap()
            .measured_frames(),
        checkpoint.next_frame,
    );
    assert!(
        (22_050..5 * u64::from(RATE)).contains(&checkpoint.next_frame),
        "{}",
        checkpoint.next_frame
    );
}

#[test]
fn off_and_middle_resume_leave_no_measurement() {
    let f = setup(1, false, tap_config(LoudnessPolicy::Off));
    let id = f.ids[0];
    play(&f, vec![id]);
    drive(&f, |s| s.state == PlayState::Stopped);
    assert!(data(&f, id).is_none());
    assert!(partial(&f, id).is_none());

    play(&f, vec![id]);
    lane_command(&f.core, Command::Stop);
    seek(&f, 2_000);
    lane_command(
        &f.core,
        Command::SetLoudnessPolicy {
            policy: LoudnessPolicy::OnImport,
        },
    );
    lane_command(&f.core, Command::Resume);
    drive(&f, |s| at_position(s, 2_300));
    drive(&f, |s| s.state == PlayState::Stopped);
    assert!(f.core.shutdown_and_wait(TIMEOUT));
    let lib = mpmp_library::Library::open(&f._dir.path().join("library.db")).unwrap();
    let id = mpmp_library::TrackId(id.0);
    assert!(lib.loudness_statistics(id).unwrap().is_none());
    assert!(lib.loudness_partial(id).unwrap().is_none());
}

#[test]
fn complete_and_nonzero_partial_tracks_keep_their_existing_statistics() {
    let f = setup(2, false, tap_config(LoudnessPolicy::OnImport));
    let first = mpmp_library::TrackId(f.ids[0].0);
    let expected = reference(&f.music.join("1.wav"), None);
    // Install deliberately different statistics to detect an unexpected tap commit.
    f.lib
        .store_automatic_loudness(vec![mpmp_library::LoudnessUpdate {
            analysis_incomplete: false,
            track: first,
            version: f.lib.loudness_source(first).unwrap().unwrap().version,
            integrated_lufs: expected.integrated_lufs,
            sample_peak: expected.sample_peak,
            statistics: Some(expected.statistics()),
        }])
        .unwrap();
    let second = f.ids[1];
    play(&f, vec![second]);
    drive(&f, |s| at_position(s, 1_000));
    lane_command(&f.core, Command::Stop);
    let saved = until(|| partial(&f, second));
    play(&f, f.ids.clone());
    drive(&f, |s| s.state == PlayState::Stopped);
    assert!(f.core.shutdown_and_wait(TIMEOUT));
    let lib = mpmp_library::Library::open(&f._dir.path().join("library.db")).unwrap();
    assert_eq!(
        lib.loudness_statistics(first).unwrap().unwrap(),
        expected.statistics()
    );
    let second = mpmp_library::TrackId(second.0);
    assert_eq!(
        lib.loudness_partial(second).unwrap().unwrap().state,
        saved.state
    );
    assert!(lib.loudness_statistics(second).unwrap().is_none());
}

#[test]
fn saver_and_severe_thermal_allow_both_gapless_taps() {
    let f = setup(2, false, tap_config(LoudnessPolicy::Smart));
    set_conditions(&f.core, DevicePower::Saver, DeviceThermal::Normal);
    play(&f, f.ids.clone());
    drive(&f, |s| at_position(s, 1_000));
    set_conditions(&f.core, DevicePower::Normal, DeviceThermal::Severe);
    drive(&f, |s| s.state == PlayState::Stopped);
    for (i, &id) in f.ids.iter().enumerate() {
        assert_complete(&f, id, &reference(&f.music.join(format!("{i}.wav")), None));
    }
    assert_eq!(f.resolver.opens.load(Relaxed), 2);
}

#[test]
fn gapless_cue_taps_keep_ranges_separate_and_aggregate_the_album() {
    let f = setup(1, true, tap_config(LoudnessPolicy::OnImport));
    let path = f.music.join("0.wav");
    let reference: Vec<_> = f
        .ids
        .iter()
        .map(|&id| {
            let (start, end) = f
                .lib
                .frame_range(mpmp_library::TrackId(id.0))
                .unwrap()
                .unwrap();
            reference(&path, Some(FrameRange { start, end }))
        })
        .collect();
    play(&f, f.ids.clone());
    drive(&f, |s| s.state == PlayState::Stopped);
    for (&id, expected) in f.ids.iter().zip(&reference) {
        assert_complete(&f, id, expected);
    }
    let expected_album = mpmp_engine::album_loudness(&[&reference[0], &reference[1]])
        .unwrap()
        .unwrap();
    for &id in &f.ids {
        let album = until(|| data(&f, id)?.album_lufs);
        assert_eq!(album, expected_album.0);
        assert_eq!(data(&f, id).unwrap().album_peak, Some(expected_album.1));
    }
    assert_eq!(f.resolver.opens.load(Relaxed), 2);
}

#[test]
fn an_in_flight_scheduler_scan_owns_the_track_when_playback_starts() {
    let f = setup(1, false, tap_config(LoudnessPolicy::OnImport));
    let id = f.ids[0];
    let (entered, release) = gate(&f);
    enqueue(&f, vec![id]);
    entered.recv_timeout(TIMEOUT).unwrap();
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 1_000));
    lane_command(&f.core, Command::Pause);
    lane_command(&f.core, Command::Stop);
    assert!(partial(&f, id).is_none());
    assert!(data(&f, id).is_none());
    assert_eq!(counts(&f.core).1.current_track, Some(id));
    release.send(()).unwrap();
    assert_complete(&f, id, &reference(&f.music.join("0.wav"), None));
    assert_eq!(f.resolver.opens.load(Relaxed), 2);
}

#[test]
fn smart_rebuild_prioritizes_the_tap_checkpoint_after_leaving_the_track() {
    let (clock, packets) = PacketClock::new(true);
    let f = setup(
        3,
        false,
        CoreConfig {
            automatic_loudness_scan: Some(true),
            loudness_clock: Some(clock.clone()),
            ..tap_config(LoudnessPolicy::Smart)
        },
    );
    rescan(&f);
    set_conditions(&f.core, DevicePower::Saver, DeviceThermal::Normal);
    play(&f, vec![f.ids[0]]);
    drive(&f, |s| at_position(s, 1_000));
    play(&f, vec![f.ids[1]]);
    drive(&f, |s| {
        s.current.as_ref().is_some_and(|c| c.track.id == f.ids[1]) && at_position(s, 500)
    });
    assert_prefix(&f, &until(|| partial(&f, f.ids[0])));
    let (entered, release) = gate(&f);
    set_conditions(&f.core, DevicePower::Normal, DeviceThermal::Normal);
    until(|| {
        clock.advance(Duration::from_millis(250));
        set_conditions(&f.core, DevicePower::Normal, DeviceThermal::Normal);
        entered.recv_timeout(Duration::from_millis(5)).ok()
    });
    assert_eq!(f.resolver.analysis.attempts("0.wav"), 1);
    assert_eq!(f.resolver.analysis.attempts("1.wav"), 0);
    assert_eq!(f.resolver.analysis.attempts("2.wav"), 0);
    release.send(()).unwrap();
    packets.recv_timeout(TIMEOUT).unwrap();
}

#[test]
fn orderly_shutdown_flushes_the_playback_checkpoint_before_catalog_close() {
    let f = setup(1, false, tap_config(LoudnessPolicy::OnImport));
    let id = f.ids[0];
    play(&f, vec![id]);
    drive(&f, |s| at_position(s, 1_000));
    assert!(f.core.shutdown_and_wait(TIMEOUT));
    let lib = mpmp_library::Library::open(&f._dir.path().join("library.db")).unwrap();
    let checkpoint = lib
        .loudness_partial(mpmp_library::TrackId(id.0))
        .unwrap()
        .unwrap();
    assert!((22_050..5 * u64::from(RATE)).contains(&checkpoint.next_frame));
}
