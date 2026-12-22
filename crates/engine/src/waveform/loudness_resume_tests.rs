use super::*;
use mpmp_media_io::FileSource;
use std::path::{Path, PathBuf};

fn fixture(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(file)
}

fn source(path: &Path) -> Arc<dyn ByteSource> {
    Arc::new(FileSource::open(path).unwrap())
}

fn extension(path: &Path) -> Option<&str> {
    path.extension().and_then(|ext| ext.to_str())
}

fn pcm_samples(mut pcm: AnalysisPcm) -> Vec<f32> {
    let mut buffer = Vec::new();
    let mut samples = Vec::new();
    while let Some(chunk) = pcm.next(&mut buffer, true).unwrap() {
        samples.extend_from_slice(chunk);
    }
    assert_eq!(pcm.resume_skip, 0);
    assert!(!pcm.resume_seek_pending);
    samples
}

fn bits_equal(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| x.to_bits() == y.to_bits())
}

fn assert_same_measurement(actual: Loudness, expected: &Loudness) {
    // Identical PCM and state should give stronger guarantees than 0.01 LU and 1e-6.
    assert_eq!(actual.statistics(), expected.statistics());
    assert_eq!(actual.sample_peak.to_bits(), expected.sample_peak.to_bits());
    assert_eq!(
        actual.integrated_lufs.map(f64::to_bits),
        expected.integrated_lufs.map(f64::to_bits)
    );
}

fn assert_resume(path: &Path, range: Option<FrameRange>, exact: bool) {
    let ext = extension(path);
    let cancel = AtomicBool::new(false);
    let open = || Decoder::open(source(path), ext).unwrap();
    let decoder = open();
    let map = decoder.loudness_channels().unwrap().to_vec();
    let rate = decoder.format().sample_rate;
    let bounds = AnalysisBounds::new(range, decoder.format().frames);
    let channels = map.len();
    let full = pcm_samples(AnalysisPcm::new(decoder, bounds).unwrap());
    let frames = full.len() / channels;
    assert!(frames > 4_000);
    let expected = analyze_audio(source(path), ext, range, &cancel, false, true)
        .unwrap()
        .unwrap()
        .loudness
        .unwrap();

    let mut worst_lu = 0.0f64;
    let mut worst_peak = 0.0f64;
    let mut worst_blocks = 0;
    let mut pcm_equal = true;
    for split in [0, 37, frames / 2 + 19, frames - 71, frames] {
        let (prefix, suffix) = full.split_at(split * channels);
        let resumed = AnalysisPcm::resume(open(), source(path), ext, range, split as u64).unwrap();
        if split < frames {
            assert_eq!(
                resumed.resume_skip, 0,
                "unexpected replay for {path:?} at {split}"
            );
        }
        let seeked = pcm_samples(resumed);
        let label = format!("{} range {range:?} at {split}", path.display());
        assert_eq!(seeked.len(), suffix.len(), "{label}");
        let matches = bits_equal(&seeked, suffix);
        pcm_equal &= matches;
        if exact {
            assert!(matches, "{label}");
        }
        let mut meter = Meter::new(rate, &map).unwrap();
        meter.push(prefix).unwrap();
        let checkpoint = LoudnessCheckpoint {
            next_frame: split as u64,
            state: MeterState::from_bytes(&meter.state().to_bytes()).unwrap(),
        };
        let LoudnessAnalysis::Complete(actual) =
            analyze_loudness_resumable(source(path), ext, range, Some(checkpoint), &cancel, None)
                .unwrap()
        else {
            panic!("unexpected cancellation");
        };
        let lu = match (actual.integrated_lufs, expected.integrated_lufs) {
            (Some(a), Some(b)) => (a - b).abs(),
            (None, None) => 0.0,
            _ => panic!("{label}: absolute gate changed"),
        };
        let peak = (actual.sample_peak - expected.sample_peak).abs();
        let (removed, added) = histogram_changes(&actual, &expected);
        let blocks = removed.max(added);
        worst_lu = worst_lu.max(lu);
        worst_peak = worst_peak.max(peak);
        worst_blocks = worst_blocks.max(blocks);
        assert!(
            lu <= 0.01 && peak <= 1e-4 && blocks <= 2,
            "{label}: {lu} LU, peak {peak}, blocks {blocks}"
        );
        if exact {
            assert_same_measurement(actual, &expected);
        }
    }
    println!(
        "{} range {range:?}: PCM identical {pcm_equal}, {worst_lu:.12} LU, peak {worst_peak:.12}, {worst_blocks} blocks",
        path.display()
    );
}

fn histogram_changes(actual: &Loudness, expected: &Loudness) -> (u64, u64) {
    let a = actual.statistics();
    let b = expected.statistics();
    a[5..]
        .as_chunks::<8>()
        .0
        .iter()
        .zip(b[5..].as_chunks::<8>().0)
        .map(|(&x, &y)| (u64::from_le_bytes(x), u64::from_le_bytes(y)))
        .fold((0, 0), |(removed, added), (a, b)| {
            (removed + b.saturating_sub(a), added + a.saturating_sub(b))
        })
}

#[test]
fn resume_pcm_and_loudness_match_fixture_formats_and_cue_ranges() {
    for name in [
        "sine44_full.flac",
        "sine44_a.wav",
        "sine44_full.mp3",
        "sine44_full.m4a",
        "sine44_full.ogg",
    ] {
        let path = fixture(name);
        let exact = name.ends_with(".flac") || name.ends_with(".wav");
        assert_resume(&path, None, exact);
        assert_resume(
            &path,
            Some(FrameRange {
                start: 5_123,
                end: Some(33_671),
            }),
            exact,
        );
    }
}

fn music_wav(rate: u32, frames: u32) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer =
        hound::WavWriter::new(std::io::BufWriter::new(file.reopen().unwrap()), spec).unwrap();
    let mut rng = 43u32;
    for frame in 0..frames {
        let t = f64::from(frame) / f64::from(rate);
        let beat = t * 2.4;
        let envelope = (-2.0 * beat.fract()).exp();
        let freq = [130.81, 110.0, 98.0, 146.83][(beat / 2.0) as usize % 4];
        let phase = std::f64::consts::TAU * freq * t;
        let dynamics = [0.7, 0.23, 0.0, 0.86][(beat / 4.0) as usize % 4];
        rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let transient =
            (f64::from(rng as i32) / f64::from(i32::MAX)) * (-35.0 * beat.fract()).exp();
        for pan in [0.2, -0.5] {
            let chord = 0.3 * phase.sin()
                + 0.14 * (1.5 * phase + pan).sin()
                + 0.10 * (2.0 * phase + pan).sin();
            let sample = dynamics * (envelope * chord + 0.26 * transient);
            writer
                .write_sample((sample * f64::from(i16::MAX)).round() as i16)
                .unwrap();
        }
    }
    writer.finalize().unwrap();
    file
}

#[test]
fn resume_synthetic_music_with_variable_energy_and_transients() {
    let wav = music_wav(44_100, 4 * 44_100 + 93);
    assert_resume(wav.path(), None, true);
    assert_resume(
        wav.path(),
        Some(FrameRange {
            start: 9_293,
            end: None,
        }),
        true,
    );
}

#[test]
fn checkpoint_callback_and_cancellation_can_resume_after_reopen() {
    let rate = 8_000;
    let file = music_wav(rate, rate * 62 + 79);
    let range = Some(FrameRange {
        start: 373,
        end: Some(u64::from(rate) * 62),
    });
    let cancel = AtomicBool::new(false);
    let mut stored = None;
    let mut checkpoint = |next, state: &MeterState| {
        assert!(stored.is_none());
        assert_eq!(state.measured_frames(), next);
        assert!((u64::from(rate) * 60..u64::from(rate) * 61).contains(&next));
        stored = Some((next, state.to_bytes()));
        cancel.store(true, Ordering::Relaxed);
    };
    let partial = analyze_loudness_resumable(
        source(file.path()),
        Some("wav"),
        range,
        None,
        &cancel,
        Some(&mut checkpoint),
    )
    .unwrap();
    let LoudnessAnalysis::Cancelled(partial) = partial else {
        panic!("checkpoint did not cancel analysis");
    };
    let (next_frame, bytes) = stored.unwrap();
    assert_eq!(partial.next_frame, next_frame);
    assert_eq!(partial.state.to_bytes(), bytes);
    cancel.store(false, Ordering::Relaxed);
    let checkpoint = LoudnessCheckpoint {
        next_frame,
        state: MeterState::from_bytes(&bytes).unwrap(),
    };
    let resumed = analyze_loudness_resumable(
        source(file.path()),
        Some("wav"),
        range,
        Some(checkpoint),
        &cancel,
        None,
    )
    .unwrap();
    let LoudnessAnalysis::Complete(resumed) = resumed else {
        panic!("unexpected cancellation");
    };
    let expected = analyze_audio(
        source(file.path()),
        Some("wav"),
        range,
        &cancel,
        false,
        true,
    )
    .unwrap()
    .unwrap()
    .loudness
    .unwrap();
    assert_same_measurement(resumed, &expected);
}

#[test]
fn validates_checkpoint_position_and_format_and_cancels_before_first_frame() {
    let path = fixture("sine44_a.wav");
    let ext = extension(&path);
    let cancel = AtomicBool::new(true);
    let partial =
        analyze_loudness_resumable(source(&path), ext, None, None, &cancel, None).unwrap();
    let LoudnessAnalysis::Cancelled(partial) = partial else {
        panic!("expected cancellation before decoding");
    };
    assert_eq!(partial.next_frame, 0);
    assert_eq!(partial.state.measured_frames(), 0);

    let state = || {
        Meter::new(44_100, &[crate::Channel::Left, crate::Channel::Right])
            .unwrap()
            .into_state()
    };
    let bad_frame = LoudnessCheckpoint {
        next_frame: 1,
        state: state(),
    };
    let bad_format = LoudnessCheckpoint {
        next_frame: 0,
        state: Meter::new(48_000, state().channel_map())
            .unwrap()
            .into_state(),
    };
    let mut meter = Meter::from_state(state());
    meter.push(&vec![0.0; 44_100 * 2]).unwrap();
    let past_end = LoudnessCheckpoint {
        next_frame: 44_100,
        state: meter.into_state(),
    };
    cancel.store(false, Ordering::Relaxed);
    for checkpoint in [bad_frame, bad_format, past_end] {
        assert!(
            analyze_loudness_resumable(source(&path), ext, None, Some(checkpoint), &cancel, None,)
                .is_err()
        );
    }
}

#[test]
fn resume_encoded_music_with_variable_energy_and_transients() {
    // Encodings of the synthetic beat, chords and transients used by music_wav.
    // The 48 kbps LAME fixture reaches a 511-byte reservoir reference. The 8 kbps
    // fixture forces the decoder to refill the reservoir across small MPEG-2 frames.
    // The Vorbis fixture uses libvorbis via libsndfile. The ALAC fixture uses
    // verbatim mono packets at 8 kHz in an MP4 container.
    for (name, codec, exact) in [
        ("resume-music-48.mp3", "MP3", false),
        ("resume-music-8.mp3", "MP3", true),
        ("resume-music.ogg", "Vorbis", false),
        ("resume-music-alac.m4a", "ALAC", true),
    ] {
        let path = fixture(name);
        let decoder = Decoder::open(source(&path), extension(&path)).unwrap();
        assert_eq!(decoder.format().codec, codec);
        let rate = u64::from(decoder.format().sample_rate);
        let range = FrameRange {
            start: rate / 3 + 17,
            end: Some(rate * 5 / 2 + 19),
        };
        assert_resume(&path, None, exact);
        assert_resume(&path, Some(range), exact);
    }
}

struct SourceAccess {
    content: Arc<dyn ByteSource>,
    seekable: bool,
    known_length: bool,
}

impl ByteSource for SourceAccess {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.content.read_at(offset, buf)
    }

    fn len(&self) -> Option<u64> {
        self.known_length.then(|| self.content.len()).flatten()
    }

    fn is_seekable(&self) -> bool {
        self.seekable
    }
}

#[test]
fn unavailable_seek_replays_the_prefix_exactly() {
    // Ogg cannot seek with an unknown byte length even if the source itself can.
    for (name, seekable) in [("sine44_full.mp3", false), ("sine44_full.ogg", true)] {
        let path = fixture(name);
        let extension = extension(&path);
        let cancel = AtomicBool::new(false);
        let source: Arc<dyn ByteSource> = Arc::new(SourceAccess {
            content: source(&path),
            seekable,
            known_length: false,
        });
        let open = || Decoder::open(source.clone(), extension).unwrap();
        let decoder = open();
        let bounds = AnalysisBounds::new(None, decoder.format().frames);
        let mut meter = loudness_meter(&decoder, None).unwrap();
        let channels = meter.state().channel_map().len();
        let full = pcm_samples(AnalysisPcm::new(decoder, bounds).unwrap());
        let next_frame = (full.len() / channels / 2 + 19) as u64;
        if seekable {
            let mut probe = open();
            let preroll_start = next_frame.saturating_sub(probe.loudness_preroll_frames());
            assert!(probe.seek_to_frame(preroll_start).is_err());
        }
        let pcm = AnalysisPcm::resume(open(), source.clone(), extension, None, next_frame).unwrap();
        assert_eq!(pcm.resume_skip, next_frame);
        let (prefix, suffix) = full.split_at(next_frame as usize * channels);
        assert!(bits_equal(&pcm_samples(pcm), suffix));

        meter.push(prefix).unwrap();
        let state = MeterState::from_bytes(&meter.state().to_bytes()).unwrap();
        let checkpoint = LoudnessCheckpoint { next_frame, state };
        let LoudnessAnalysis::Complete(actual) =
            analyze_loudness_resumable(source, extension, None, Some(checkpoint), &cancel, None)
                .unwrap()
        else {
            panic!("unexpected cancellation");
        };
        meter.push(suffix).unwrap();
        assert_same_measurement(actual, &meter.finish().unwrap());
    }
}

#[test]
#[ignore = "release-mode MP3 resume benchmark"]
fn benchmark_mp3_resume() {
    use std::{hint::black_box, time::Instant};

    const RUNS: usize = 100;
    let path = fixture("sine44_full.mp3");
    let source = source(&path);
    let forward_only: Arc<dyn ByteSource> = Arc::new(SourceAccess {
        content: source.clone(),
        seekable: false,
        known_length: true,
    });
    let extension = Some("mp3");
    let cancel = AtomicBool::new(false);
    let decoder = Decoder::open(source.clone(), extension).unwrap();
    let mut meter = loudness_meter(&decoder, None).unwrap();
    let rate = meter.state().sample_rate();
    let channels = meter.state().channel_map().len();
    let full = pcm_samples(AnalysisPcm::new(decoder, AnalysisBounds::new(None, None)).unwrap());
    let frames = full.len() / channels;
    let split = frames * 7 / 10 + 13;
    let next_frame = split as u64;
    meter.push(&full[..split * channels]).unwrap();
    let bytes = meter.state().to_bytes();
    let saved = || LoudnessCheckpoint {
        next_frame,
        state: MeterState::from_bytes(&bytes).unwrap(),
    };
    let measure = |source: Arc<dyn ByteSource>, state| {
        let LoudnessAnalysis::Complete(result) =
            analyze_loudness_resumable(source, extension, None, state, &cancel, None).unwrap()
        else {
            panic!("unexpected cancellation");
        };
        result
    };

    let decoder = Decoder::open(source.clone(), extension).unwrap();
    let pcm = AnalysisPcm::resume(decoder, source.clone(), extension, None, next_frame).unwrap();
    assert_eq!(pcm.resume_skip, 0);
    let decoded = frames as u64 - pcm.next_frame as u64;
    let expected = measure(source.clone(), None);
    assert_same_measurement(measure(source.clone(), Some(saved())), &expected);
    assert_same_measurement(measure(forward_only.clone(), Some(saved())), &expected);

    let mut full_ms = Vec::with_capacity(RUNS);
    let mut resume_ms = Vec::with_capacity(RUNS);
    let mut replay_ms = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let start = Instant::now();
        black_box(measure(source.clone(), None));
        full_ms.push(start.elapsed());
        let start = Instant::now();
        black_box(measure(source.clone(), Some(saved())));
        resume_ms.push(start.elapsed());
        let start = Instant::now();
        black_box(measure(forward_only.clone(), Some(saved())));
        replay_ms.push(start.elapsed());
    }
    let median_ms = |mut runs: Vec<std::time::Duration>| {
        runs.sort_unstable();
        runs[RUNS / 2].as_secs_f64() * 1_000.0
    };
    let full = median_ms(full_ms);
    let resume = median_ms(resume_ms);
    let replay = median_ms(replay_ms);
    println!(
        "{RUNS} runs of a {:.2} s MP3: full {full:.3} ms, resume at 70% {resume:.3} ms ({:.1}% of full), replay {replay:.3} ms; {decoded}/{frames} frames decoded with seek",
        frames as f64 / f64::from(rate),
        resume / full * 100.0,
    );
}
