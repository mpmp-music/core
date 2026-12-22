//! Model the audible order separately from the worker's prefetch/commit state.
//! Only a user action can change the expected remainder of the queue.
use super::*;
use mpmp_engine::output::{RenderInfo, SampleBufMut};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Media {
    Good,
    Short,
    OtherRate,
    Open,
    Preroll,
    Partial,
    Corrupt,
    Empty,
    PastEnd,
    Missing,
    Unavailable,
}

impl Media {
    fn playable(self) -> bool {
        matches!(self, Self::Good | Self::Short | Self::OtherRate)
    }

    fn install(self, r: &Rig, id: i64, rng: &mut fastrand::Rng) {
        let path = r.dir.path();
        match self {
            Self::Good => r.range(id, 0, Some(rng.u64(2500..7000))),
            Self::Short => r.range(id, 0, Some(rng.u64(20..240))),
            Self::OtherRate => {
                r.uri(id, MediaUri::from_path(fixture("sine48.flac")).unwrap());
                r.range(id, 0, Some(3000));
            }
            Self::Open => r.uri(id, MediaUri::new("content://revoked")),
            Self::Preroll => {
                r.uri(id, broken_aac(path, 11));
                r.range(id, 12 * 1024, None);
            }
            Self::Partial => r.uri(id, broken_aac(path, 4)),
            Self::Corrupt => r.uri(id, corrupt(path)),
            Self::Empty => r.uri(id, empty(path)),
            Self::PastEnd => r.range(id, 200000, None),
            Self::Missing => r.lost(id),
            Self::Unavailable => r.catalog.unavailable.lock().unwrap().push(TrackId(id)),
        }
    }
}

struct Model {
    media: Vec<Media>,
    expected: VecDeque<TrackId>,
    events: Receiver<EventEnvelope>,
    delay: Duration,
    now: Duration,
    // By play number, not queue entry (repeat and manual replays).
    frames: BTreeMap<u64, (TrackId, u64, u64)>,
    touched: BTreeSet<u64>,
    // Match public starts to actual PCM, including short and failed plays.
    announced: BTreeSet<u64>,
    pending_starts: BTreeMap<u64, TrackId>,
}

impl Model {
    fn playable(&self, id: TrackId) -> bool {
        self.media[id.0 as usize - 1].playable()
    }

    // The queue owns shuffle and edit semantics. Read its order only on edits,
    // never from the worker's selected successor or an automatic transition.
    fn edit(&mut self, actor: &Actor) {
        let previous = std::mem::take(&mut self.expected);
        let Some(p) = &actor.playback.playing else {
            return;
        };
        let current = &actor.playback.instances[&p.instance];
        if !current.start_announced && self.playable(current.track.id) {
            self.expected.push_back(current.track.id);
        }
        if actor.limits.stop_after_current.is_some() {
            return;
        }
        // An edit cannot withdraw PCM already committed to the device.
        // Project outstanding starts onto the edited order before predicting
        // the next play, including the case where the queue was cleared.
        let mut queue = actor.playback.queue.clone();
        let mut last = current;
        for id in actor
            .engine
            .submitted_starts()
            .into_iter()
            .filter(|id| id.0 > p.instance)
        {
            let item = &actor.playback.instances[&id.0];
            if self.playable(item.track.id) {
                self.expected.push_back(item.track.id);
            }
            queue.set_current(Some(item.entry));
            last = item;
        }
        let run = if self.playable(last.track.id) {
            0
        } else {
            MAX_CONSECUTIVE_FAILURES - last.failure_budget + 1
        };
        assert!(
            previous
                .iter()
                .take(self.expected.len())
                .eq(self.expected.iter()),
            "committed prefix {:?} vs {previous:?}",
            self.expected
        );
        self.plan(&queue, queue.upcoming(), run);
    }

    fn plan(&mut self, queue: &crate::queue::Queue, mut next: Option<EntryId>, mut run: usize) {
        for _ in 0..128 {
            if run >= MAX_CONSECUTIVE_FAILURES {
                break;
            }
            let Some(entry) = next else { break };
            let id = queue.entry(entry).unwrap().track;
            if self.playable(id) {
                self.expected.push_back(id);
                run = 0;
            } else {
                run += 1;
            }
            next = queue.next_after(Some(entry));
        }
    }

    fn starts(&mut self) {
        for e in self.events.try_iter() {
            if let Event::TrackStarted { track, .. } = e.event {
                let id = track.id;
                eprintln!("start {id:?}");
                let (play, expected) = self
                    .pending_starts
                    .pop_first()
                    .expect("duplicate or unrendered start");
                assert!(
                    self.announced.insert(play),
                    "duplicate start for play {play}"
                );
                assert_eq!(
                    id, expected,
                    "missing or out-of-order start for play {play}"
                );
                if self.playable(id) {
                    assert_eq!(
                        self.expected.pop_front(),
                        Some(id),
                        "unexpected start {id:?}, media={:?}",
                        self.media
                    );
                } else {
                    assert_eq!(self.media[id.0 as usize - 1], Media::Partial);
                }
            }
        }
    }

    fn settle(&mut self, r: &mut Rig) {
        r.actor.engine.set_test_time(self.now);
        r.settle();
        self.starts();
        let _ = r.actor.snapshot();
        if r.actor.playback.state == PlayState::Playing {
            assert!(r.actor.engine.is_active() && !r.actor.engine.is_paused());
        }
    }

    // Only the instances a discontinuity can actually cut short are exempt.
    fn interrupt(&mut self, r: &Rig) {
        if let Some(p) = &r.actor.playback.playing {
            self.touched.insert(p.instance);
        }
        if let Some(p) = r.actor.engine.rendered_position() {
            self.touched.insert(p.entry.0);
        }
    }

    fn render(&mut self, r: &Rig, frames: usize) -> bool {
        let engine = &r.actor.engine;
        engine.set_test_time(self.now);
        engine.settle_decoder();
        let rate = u64::from(engine.output_format().unwrap().sample_rate);
        let before = engine.buffer_status().unwrap().played_frames;
        let mut pcm = vec![0.; frames * 2];
        r.output().render_with_info(
            SampleBufMut::F32(&mut pcm),
            &RenderInfo {
                playback_delay: Some(self.delay),
            },
        );
        self.now += Duration::from_nanos((frames as u64 * 1_000_000_000).div_ceil(rate));
        engine.set_test_time(self.now);
        engine.settle_decoder();
        let played = engine.buffer_status().unwrap().played_frames - before;
        assert!(played <= frames as u64);
        if played == 0 {
            return false;
        }
        let submitted = engine.submitted_starts();
        for (&instance, item) in &r.actor.playback.instances {
            let id = item.track.id;
            let heard = r.heard(instance);
            if heard > 0
                && instance >= r.actor.playback.play_floor
                && submitted.contains(&Instance(instance))
                && !self.announced.contains(&instance)
            {
                self.pending_starts.insert(instance, id);
            }
            if heard == 0 || self.touched.contains(&instance) {
                continue;
            }
            let (source, input) = match self.media[id.0 as usize - 1] {
                Media::OtherRate => (48000, 3000),
                // The fifth packet is broken, leaving four full AAC packets.
                Media::Partial => (44100, 4 * 1024),
                Media::Good | Media::Short => {
                    (44100, r.catalog.ranges.lock().unwrap()[&id].end.unwrap())
                }
                kind => panic!("rendered {heard} frames from {kind:?}"),
            };
            // The first and last boundaries round up in the *same* continuous
            // stream. A fresh stream after a committed drain has offset zero.
            let offset = engine.input_offset(Instance(instance)).unwrap();
            let expected =
                ((offset + input) * rate).div_ceil(source) - (offset * rate).div_ceil(source);
            self.frames.insert(instance, (id, expected, heard));
        }
        true
    }

    // Never let another user action rescue a stalled step. Allow the device
    // tail and the actual decoder reply to arrive, then require new content
    // or a terminal transition within three further callbacks.
    fn progress(&mut self, r: &mut Rig, advanced: bool) {
        self.settle(r);
        if advanced || r.actor.playback.state != PlayState::Playing {
            return;
        }
        for _ in 0..3 {
            self.now += self.delay;
            self.settle(r);
            if r.actor.playback.state != PlayState::Playing {
                return;
            }
            let advanced = self.render(r, 512);
            self.settle(r);
            if advanced || r.actor.playback.state != PlayState::Playing {
                return;
            }
        }
        panic!(
            "no rendered progress at {:?}, pending={:?}, status={:?}",
            r.actor.current_entry(),
            r.actor.playback.pending_next,
            r.actor.engine.buffer_status()
        );
    }
}

fn scenario(seed: u64, edit: bool, race: bool) {
    use Media::*;
    fastrand::seed(seed);
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut r = Rig::new();
    let mut media = vec![
        Good,
        Short,
        OtherRate,
        Open,
        Preroll,
        Partial,
        Corrupt,
        Empty,
        PastEnd,
        Missing,
        Unavailable,
        Good,
        Short,
    ];
    rng.shuffle(&mut media[1..]);
    // Keep the unedited oracle below the five-failure stop policy.
    let mut run = 0;
    for i in (0..media.len()).rev() {
        if media[i].playable() {
            run = 0;
        } else {
            run += 1;
            if run == MAX_CONSECUTIVE_FAILURES {
                media.insert(i + 1, Good);
                run = 1;
            }
        }
    }
    media.push(Good);
    for (i, m) in media.iter().enumerate() {
        m.install(&r, i as i64 + 1, &mut rng);
    }
    let (tx, events) = crossbeam_channel::unbounded();
    r.actor.publication.subscribers.push(Subscriber {
        tx,
        lagging: false,
        ui: true,
        positions: false,
    });
    let expected: VecDeque<_> = media
        .iter()
        .enumerate()
        .filter(|(_, m)| m.playable())
        .map(|(i, _)| TrackId(i as i64 + 1))
        .collect();
    let playable = expected.clone();
    let mut model = Model {
        media,
        expected,
        events,
        delay: Duration::from_millis(if race || !edit {
            [5, 45, 280][seed as usize % 3]
        } else {
            0
        }),
        now: Duration::ZERO,
        frames: BTreeMap::new(),
        touched: BTreeSet::new(),
        announced: BTreeSet::new(),
        pending_starts: BTreeMap::new(),
    };
    r.device
        .lock()
        .unwrap()
        .format
        .as_mut()
        .unwrap()
        .sample_rate = if seed % 2 == 1 { 48000 } else { 44100 };
    r.play(model.media.len() as i64);
    // Vary whether the renderer or actor first sees the successor.
    let mut advanced = model.render(&r, rng.usize(64..8000));
    if !race {
        model.progress(&mut r, advanced);
    }
    for step in 0..128 {
        if r.actor.playback.state == PlayState::Stopped {
            break;
        }
        let act = edit && step < 16 && rng.bool();
        if race && (!act || !advanced) {
            model.progress(&mut r, advanced);
            if r.actor.playback.state == PlayState::Stopped {
                break;
            }
        }
        if act {
            let action = rng.u8(0..10);
            eprintln!(
                "step {step} action {action} current {:?} expected {:?}",
                r.actor.current_track().map(|t| t.id),
                model.expected.front()
            );
            let mut changed_order = true;
            match action {
                0 => {
                    model.interrupt(&r);
                    let queue = r.actor.playback.queue.clone();
                    r.command(Command::Next);
                    model.starts();
                    // A manual selection cancels device-queued starts of the old play.
                    model
                        .pending_starts
                        .retain(|&play, _| play >= r.actor.playback.play_floor);
                    model.expected.clear();
                    model.plan(&queue, queue.skip_target(), 0);
                    changed_order = false;
                }
                1 => {
                    let play = r.actor.playback.playing.as_ref().unwrap().instance;
                    let item = &r.actor.playback.instances[&play];
                    // Stay inside even the shortest range on an early seek.
                    let mut position_ms = rng.u64(0..20);
                    if !item.start_announced && model.media[item.track.id.0 as usize - 1] == Short {
                        position_ms = 0;
                    }
                    model.interrupt(&r);
                    r.command(Command::Seek {
                        entry: None,
                        position_ms,
                    });
                    r.actor.engine.settle_decoder();
                    // An applied seek clears the old submitted generation.
                    // Keep the target's obligation until its new PCM starts.
                    if r.actor.engine.submitted_starts().is_empty() {
                        model.pending_starts.retain(|&id, _| id <= play);
                    }
                    changed_order = false;
                }
                2 => {
                    r.command(Command::Pause);
                    model.settle(&mut r);
                    if r.actor.playback.state == PlayState::Paused {
                        model.render(&r, 128);
                        model.settle(&mut r);
                    }
                    if r.actor.playback.state == PlayState::Paused {
                        r.command(Command::Resume);
                    }
                    changed_order = false;
                }
                3 => {
                    let id = model.media.len() as i64 + 1;
                    model.media.push(Good);
                    Good.install(&r, id, &mut rng);
                    r.command(Command::Enqueue {
                        tracks: vec![TrackId(id)],
                        at: InsertAt::End,
                        expected_revision: None,
                        expected_current: None,
                    });
                }
                4 => {
                    if let Some(entry) = rng.choice(r.actor.playback.queue.entries().iter()) {
                        r.command(Command::Remove {
                            entries: vec![entry.id],
                            expected_revision: None,
                        });
                    }
                }
                5 => r.command(Command::Clear {
                    expected_revision: None,
                }),
                6 => r.command(Command::SetRepeat {
                    mode: if rng.bool() {
                        RepeatMode::One
                    } else {
                        RepeatMode::All
                    },
                }),
                7 => r.command(Command::SetShuffle {
                    shuffle: !r.actor.playback.queue.shuffle(),
                }),
                8 => {
                    let enabled = r.actor.limits.stop_after_current.is_none();
                    if let Err(err) = r.actor.set_stop_after_current(enabled, None) {
                        assert_eq!(err.code, ErrorCode::NothingPlaying);
                        assert_eq!(r.actor.playback.state, PlayState::Stopped);
                    }
                }
                _ => {
                    let rate = r.device.lock().unwrap().format.unwrap().sample_rate;
                    r.device
                        .lock()
                        .unwrap()
                        .format
                        .as_mut()
                        .unwrap()
                        .sample_rate = if rate == 44100 { 48000 } else { 44100 };
                    model.interrupt(&r);
                    r.actor.rebuild_output();
                    changed_order = false;
                }
            }
            if changed_order {
                model.starts();
                model.edit(&r.actor);
                if race && (3..=7).contains(&action) {
                    // Let the worker answer this edit, but keep the reply
                    // (including a refusal) queued across a second edit.
                    r.actor.engine.settle_decoder();
                    if !r.actor.engine_events.is_empty() {
                        eprintln!("shuffle before processing the reply");
                        r.command(Command::SetShuffle {
                            shuffle: !r.actor.playback.queue.shuffle(),
                        });
                        model.starts();
                        model.edit(&r.actor);
                    }
                }
            }
            model.settle(&mut r);
            if r.actor.playback.state == PlayState::Stopped {
                break;
            }
        }
        if step == 16 && r.actor.playback.queue.repeat() != RepeatMode::Off {
            r.command(Command::SetRepeat {
                mode: RepeatMode::Off,
            });
            model.edit(&r.actor);
            model.settle(&mut r);
        }
        advanced = model.render(&r, rng.usize(1..3200));
        if !race {
            model.progress(&mut r, advanced);
        }
    }
    assert_eq!(r.actor.playback.state, PlayState::Stopped);
    assert!(
        model.expected.is_empty(),
        "lost {:?}, media={:?}, plays={:?}",
        model.expected,
        model.media,
        r.catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .map(|p| (p.track, p.ended))
            .collect::<Vec<_>>()
    );
    assert!(
        model.pending_starts.is_empty(),
        "heard without a start: {:?}",
        model.pending_starts
    );
    for (instance, (id, expected, heard)) in &model.frames {
        if !model.touched.contains(instance) {
            assert_eq!(
                heard, expected,
                "wrong frame count for {id:?} play {instance}"
            );
        }
    }
    if !edit {
        assert_eq!(
            model
                .frames
                .values()
                .filter(|(id, _, _)| model.playable(*id))
                .count(),
            playable.len()
        );
        let actual = r
            .catalog
            .plays
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ended == EndReason::Completed)
            .map(|p| p.track)
            .collect::<Vec<_>>();
        assert_eq!(playable, actual);
    }
    r.command(Command::Pause);
    assert_eq!(r.actor.snapshot().state, PlayState::Stopped);
}

#[test]
fn seeded_handover() {
    // Explicit bounds always run in full, irrespective of machine load.
    let range = std::env::var("MPMP_HANDOVER_SEEDS").ok().map(|value| {
        let (start, end) = value.split_once("..").expect("expected start..end");
        let range = start.parse::<u64>().unwrap()..end.parse::<u64>().unwrap();
        assert!(!range.is_empty(), "empty seed range");
        range
    });
    let started = Instant::now();
    let timed = range.is_none();
    let mut bad = Vec::new();
    for seed in range.unwrap_or(10000..u64::MAX) {
        if timed && started.elapsed() >= Duration::from_secs(20) {
            break;
        }
        for (edit, race) in [(false, false), (true, false), (true, true)] {
            eprintln!("handover seed {seed} edit={edit} race={race}");
            if std::panic::catch_unwind(|| scenario(seed, edit, race)).is_err() {
                bad.push((seed, edit, race));
                eprintln!("BAD {seed} {edit} {race}");
            }
        }
    }
    assert!(bad.is_empty(), "failed seeds {bad:?}");
}
