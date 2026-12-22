use super::*;
use crate::contract::OutputStatus;

/// Drive the real engine's NullOutput renderer only when the simulated device
/// accepts callbacks. The OS can suspend it without reporting an output event.
#[derive(Default)]
pub(super) struct FakeTransport {
    commands: Vec<bool>,
    running: bool,
    suspended: bool,
    ignore_start: bool,
    reject_start: bool,
}

impl FakeTransport {
    pub(super) fn opened(&mut self, start_paused: bool) {
        self.running = !start_paused;
        self.suspended = false;
        self.ignore_start = false;
    }

    pub(super) fn set_running(&mut self, running: bool) -> Result<(), OutputError> {
        self.commands.push(running);
        if running && std::mem::take(&mut self.reject_start) {
            return Err(OutputError::Backend("injected native start failure".into()));
        }
        self.running = running;
        if running && !self.ignore_start {
            self.suspended = false;
        }
        Ok(())
    }
}

fn update(device: &Mutex<Device>, change: impl FnOnce(&mut FakeTransport)) {
    change(device.lock().unwrap().transport.as_mut().unwrap());
}

fn commands(device: &Mutex<Device>) -> Vec<bool> {
    device
        .lock()
        .unwrap()
        .transport
        .as_ref()
        .unwrap()
        .commands
        .clone()
}

fn pull(device: &Mutex<Device>, frames: usize) -> Option<Vec<f32>> {
    let d = device.lock().unwrap();
    let transport = d.transport.as_ref().unwrap();
    (transport.running && !transport.suspended)
        .then(|| d.streams.last().unwrap().1.render_f32(frames))
}

fn advance(actor: &mut Actor, ms: u64) {
    actor.epoch -= Duration::from_millis(ms);
    actor.poll_output();
}

fn begin(actor: &mut Actor, device: &Mutex<Device>) -> Vec<EntryId> {
    device.lock().unwrap().transport = Some(FakeTransport::default());
    let entries = actor
        .playback
        .queue
        .replace(&[TrackId(1), TrackId(2)], None);
    actor.play_entry(entries[0], 0).unwrap();
    assert!(
        pull(device, 256).is_none(),
        "open must not start a paused native stream"
    );
    actor.poll_output();
    actor.poll_output();
    assert_eq!(commands(device), [true]);
    entries
}

fn start(actor: &mut Actor, device: &Mutex<Device>) -> Vec<EntryId> {
    let entries = begin(actor, device);
    ready(actor);
    assert!(
        pull(device, 512)
            .unwrap()
            .iter()
            .any(|&sample| sample != 0.0)
    );
    let event = actor
        .engine_events
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(matches!(event, EngineEvent::TrackStarted { .. }));
    actor.on_engine(event);
    actor.poll_output();
    entries
}

#[test]
fn callback_watchdog_restart_resets_the_timing_baseline() {
    let (mut actor, device, _) = actor();
    begin(&mut actor, &device);
    ready(&actor);
    actor.engine.set_test_time(Duration::ZERO);
    assert!(pull(&device, 512).is_some());

    actor.engine.reset_callback_watch();
    assert!(actor.engine.poll_output_transport(0, true).is_none());
    assert!(actor.engine.poll_output_transport(1_100, true).is_none());
    assert_eq!(commands(&device), [true, false, true]);

    actor.engine.set_test_time(Duration::from_millis(1_100));
    assert!(pull(&device, 512).is_some());
    let restarted = actor.engine.buffer_status().unwrap();
    assert_eq!(restarted.late_callbacks, 0);
    assert_eq!(restarted.max_callback_gap, Duration::ZERO);

    actor.engine.set_test_time(Duration::from_millis(1_160));
    assert!(pull(&device, 512).is_some());
    let late = actor.engine.buffer_status().unwrap();
    assert_eq!(late.late_callbacks, 1);
    assert_eq!(late.max_callback_gap, Duration::from_millis(60));
}

#[test]
fn long_native_pause_preserves_position_fade_signal_path_and_gapless_successor() {
    let (mut actor, device, catalog) = actor();
    catalog
        .short_first
        .store(true, std::sync::atomic::Ordering::Release);
    let entries = start(&mut actor, &device);
    let generation = actor.engine.output_generation();
    let successor = actor.playback.pending_next.unwrap();
    let signal = actor.snapshot().current.unwrap().signal_path.unwrap();
    assert!(actor.pause());
    let position = actor.position().unwrap().position_ms;
    actor.poll_output();
    assert_eq!(commands(&device), [true], "must wait for the fade");
    let fade = pull(&device, 512).unwrap();
    assert!(fade.iter().any(|&sample| sample != 0.0));
    assert_eq!(&fade[fade.len() - 16..], &[0.0; 16]);
    assert!(mpmp_engine::wait_until(Duration::from_secs(1), || {
        actor.poll_output();
        commands(&device) == [true, false]
    }));
    let rendered = actor.engine.rendered_position().unwrap();
    let callbacks = actor.engine.callback_count();
    advance(&mut actor, 120_000);
    assert!(pull(&device, 512).is_none());
    assert_eq!(actor.engine.callback_count(), callbacks);
    assert_eq!(actor.position().unwrap().position_ms, position);
    assert_eq!(actor.output_state().status, OutputStatus::Ready);

    // The system may have suspended the native track in addition to our pause.
    update(&device, |transport| transport.suspended = true);
    assert!(actor.resume(&Origin::System));
    actor.poll_output();
    assert_eq!(commands(&device), [true, false, true]);
    let first = pull(&device, 512).unwrap();
    assert!(first[0].abs() < 0.002, "resume must fade in");
    assert!(first.iter().any(|&sample| sample.abs() > 0.01));
    assert_eq!(
        actor.engine.rendered_position().unwrap().frame,
        rendered.frame + 512
    );
    assert_eq!(actor.playback.pending_next, Some(successor));
    assert_eq!(
        actor.snapshot().current.unwrap().signal_path.unwrap(),
        signal
    );

    assert!(mpmp_engine::wait_until(Duration::from_secs(5), || {
        assert!(pull(&device, 256).is_some());
        while let Ok(event) = actor.engine_events.try_recv() {
            actor.on_engine(event);
        }
        actor.current_entry() == Some(entries[1])
    }));
    assert_eq!(actor.playback.playing.as_ref().unwrap().instance, successor);
    assert_eq!(actor.engine.output_generation(), generation);
    let history = catalog.plays.lock().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].ended, EndReason::Completed);
}

#[test]
fn external_pause_before_fade_closes_and_notification_resume_reopens_at_frozen_frame() {
    let (mut actor, device, _) = actor();
    let entries = start(&mut actor, &device);
    let frozen_frame = actor.engine.rendered_position().unwrap().frame;
    let generation = actor.engine.output_generation();
    let old_output = device.lock().unwrap().streams.last().unwrap().1.clone();
    update(&device, |transport| transport.suspended = true);
    assert!(actor.pause());
    actor.poll_output();
    assert!(pull(&device, 512).is_none());
    advance(&mut actor, 1100);
    assert!(!old_output.is_open());
    assert_eq!(actor.playback.state, PlayState::Paused);
    assert_eq!(actor.output_state().status, OutputStatus::Unavailable);
    assert_eq!(actor.current_entry(), Some(entries[0]));
    assert_eq!(commands(&device), [true]);

    assert!(actor.resume(&Origin::System));
    actor.poll_output();
    assert_eq!(actor.engine.output_generation(), generation + 1);
    ready(&actor);
    assert!(pull(&device, 512).is_some());
    assert_eq!(
        actor.engine.rendered_position().unwrap().frame,
        frozen_frame + 512
    );
}

#[test]
fn playing_callback_stall_restarts_native_stream_without_reopening_or_moving_position() {
    let (mut actor, device, _) = actor();
    start(&mut actor, &device);
    let generation = actor.engine.output_generation();
    let position = actor.engine.rendered_position().unwrap();
    update(&device, |transport| transport.suspended = true);
    assert!(pull(&device, 512).is_none());
    advance(&mut actor, 900);
    assert_eq!(commands(&device), [true]);
    advance(&mut actor, 200);
    assert_eq!(commands(&device), [true, false, true]);
    assert_eq!(
        actor.engine.rendered_position().unwrap().frame,
        position.frame
    );

    assert!(pull(&device, 512).is_some());
    advance(&mut actor, 1100);
    assert_eq!(
        actor.engine.rendered_position().unwrap().frame,
        position.frame + 512
    );
    assert_eq!(actor.engine.output_generation(), generation);
    assert_eq!(commands(&device), [true, false, true]);
}

#[test]
fn failed_restart_or_missing_callbacks_after_restart_rebuilds_at_frozen_frame() {
    for reject_start in [false, true] {
        let (mut actor, device, _) = actor();
        start(&mut actor, &device);
        let (tx, rx) = crossbeam_channel::bounded(128);
        actor.publication.subscribers.push(Subscriber {
            tx,
            lagging: false,
            ui: true,
            positions: false,
        });
        let generation = actor.engine.output_generation();
        let position = actor.engine.rendered_position().unwrap();
        let signal = actor.snapshot().current.unwrap().signal_path;
        update(&device, |transport| {
            transport.suspended = true;
            transport.reject_start = reject_start;
            transport.ignore_start = true;
        });
        advance(&mut actor, 1100);
        if !reject_start {
            assert_eq!(actor.engine.output_generation(), generation);
            assert!(pull(&device, 512).is_none());
            advance(&mut actor, 1100);
        }
        assert_eq!(actor.engine.output_generation(), generation + 1);
        let statuses = rx
            .try_iter()
            .filter_map(|event| match event.event {
                Event::OutputChanged { output } => Some(output.status),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(statuses, [OutputStatus::Rebuilding, OutputStatus::Ready]);
        actor.poll_output();
        ready(&actor);
        assert!(pull(&device, 512).is_some());
        let resumed = actor.engine.rendered_position().unwrap();
        assert_eq!(resumed.entry, position.entry);
        assert_eq!(resumed.frame, position.frame + 512);
        assert_eq!(actor.playback.state, PlayState::Playing);
        assert_eq!(actor.snapshot().current.unwrap().signal_path, signal);
    }
}

#[test]
fn replacement_that_cannot_start_pauses_until_a_new_resume() {
    let (mut actor, device, _) = actor();
    start(&mut actor, &device);
    let generation = actor.engine.output_generation();
    let position = actor.engine.rendered_position().unwrap();
    update(&device, |transport| {
        transport.suspended = true;
        transport.ignore_start = true;
    });
    advance(&mut actor, 1100);
    advance(&mut actor, 1100);
    assert_eq!(actor.engine.output_generation(), generation + 1);
    update(&device, |transport| transport.reject_start = true);
    actor.poll_output();
    assert_eq!(actor.playback.state, PlayState::Paused);
    assert_eq!(actor.output_state().status, OutputStatus::Unavailable);
    advance(&mut actor, 120_000);
    assert_eq!(actor.engine.output_generation(), generation + 1);

    assert!(actor.resume(&Origin::System));
    actor.poll_output();
    ready(&actor);
    assert!(pull(&device, 512).is_some());
    assert_eq!(
        actor.engine.rendered_position().unwrap().frame,
        position.frame + 512
    );
}

#[test]
fn watchdog_grants_a_fresh_window_for_startup_seek_track_and_device_switch() {
    let (mut actor, device, _) = actor();
    let entries = begin(&mut actor, &device);
    let generation = actor.engine.output_generation();
    advance(&mut actor, 900);
    assert_eq!(commands(&device), [true]);
    assert!(pull(&device, 0).is_some());
    actor.poll_output();

    advance(&mut actor, 800);
    actor.seek_to(entries[0], 20).unwrap();
    actor.poll_output();
    advance(&mut actor, 600);
    assert_eq!(commands(&device), [true]);
    assert!(pull(&device, 0).is_some());
    actor.poll_output();

    advance(&mut actor, 800);
    actor.play_entry(entries[1], 0).unwrap();
    actor.poll_output();
    advance(&mut actor, 600);
    assert_eq!(commands(&device), [true]);
    assert_eq!(actor.engine.output_generation(), generation);
    assert!(pull(&device, 0).is_some());
    actor.poll_output();

    advance(&mut actor, 800);
    device.lock().unwrap().format.as_mut().unwrap().sample_rate = 48_000;
    sink(&device).report_route(switch());
    actor.poll_output();
    output_timer(&mut actor);
    output_timer(&mut actor);
    assert_eq!(actor.engine.output_generation(), generation + 1);
    actor.poll_output();
    actor.poll_output();
    advance(&mut actor, 900);
    assert_eq!(commands(&device), [true, true]);
    assert!(pull(&device, 0).is_some());
    actor.poll_output();
    assert_eq!(actor.playback.state, PlayState::Playing);
}

#[test]
fn resume_during_pause_fade_keeps_native_stream_running() {
    let (mut actor, device, _) = actor();
    start(&mut actor, &device);
    for frames in [0, 32, 96] {
        assert!(actor.pause());
        if frames > 0 {
            pull(&device, frames).unwrap();
        }
        actor.poll_output();
        assert!(actor.resume(&Origin::Ui));
        ready(&actor);
        assert!(pull(&device, 1024).unwrap().iter().any(|&v| v != 0.0));
        actor.poll_output();
        assert_eq!(actor.playback.state, PlayState::Playing);
        assert!(!actor.engine.is_paused());
        assert_eq!(commands(&device), [true]);
    }
}

#[test]
fn history_keeps_zero_time_skip_and_five_seconds_before_failure() {
    let (mut actor, device, catalog) = actor();
    let file = tempfile::NamedTempFile::with_suffix(".wav").unwrap();
    let mut wav = hound::WavWriter::create(
        file.path(),
        hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for _ in 0..44_100 * 6 * 2 {
        wav.write_sample(4096_i16).unwrap();
    }
    wav.finalize().unwrap();
    catalog
        .uris
        .lock()
        .unwrap()
        .insert(TrackId(2), MediaUri::from_path(file.path()).unwrap());
    begin(&mut actor, &device);
    actor.command_next(&Origin::Ui).unwrap();
    for _ in 0..250 {
        ready(&actor);
        pull(&device, 882).unwrap();
    }
    let instance = actor.playback.playing.as_ref().unwrap().instance;
    actor.on_engine(EngineEvent::TrackFailed {
        entry: mpmp_engine::EntryId(instance),
        kind: mpmp_engine::FailureKind::Decode,
        reason: "truncated".into(),
        has_audio: false,
    });
    let plays = catalog.plays.lock().unwrap();
    assert_eq!(
        plays
            .iter()
            .map(|p| (p.track, p.ended, p.played_ms))
            .collect::<Vec<_>>(),
        [
            (TrackId(1), EndReason::Skipped, 0),
            (TrackId(2), EndReason::Failed, 5000)
        ]
    );
}
