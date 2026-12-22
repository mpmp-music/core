//! Known PCM references measured independently with ffmpeg ebur128=peak=sample.
//! Tests themselves need no ffmpeg and never open an audio device.
mod support;
use mpmp_engine::{AudioAnalysis, FrameRange, album_loudness, analyze_audio, compute_waveform};
use mpmp_media_io::FileSource;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use support::{fixture, write_wav};

fn tone(rate: u32, seconds: f64, amplitude: f64, channels: u16) -> Vec<i32> {
    (0..(f64::from(rate) * seconds) as usize)
        .flat_map(|i| {
            let v = (amplitude
                * 32768.0
                * (std::f64::consts::TAU * 1000.0 * i as f64 / f64::from(rate)).sin())
            .round() as i32;
            std::iter::repeat_n(v, channels as usize)
        })
        .collect()
}

fn analyze(path: &std::path::Path, range: Option<FrameRange>) -> AudioAnalysis {
    analyze_audio(
        Arc::new(FileSource::open(path).unwrap()),
        path.extension().and_then(|e| e.to_str()),
        range,
        &AtomicBool::new(false),
        true,
        true,
    )
    .unwrap()
    .unwrap()
}

#[test]
fn incomplete_decode_retires_tap_at_the_last_good_frame() {
    let first = fixture("sine44_a.ogg");
    let second = fixture("sine44_b.ogg");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chained.ogg");
    let mut chained = std::fs::read(&first).unwrap();
    chained.extend(std::fs::read(second).unwrap());
    std::fs::write(&path, chained).unwrap();

    let cancel = AtomicBool::new(false);
    let mut expected = Vec::new();
    mpmp_engine::analyze_loudness_observed(
        Arc::new(FileSource::open(&first).unwrap()),
        Some("ogg"),
        None,
        mpmp_engine::LoudnessWork {
            resume: None,
            cancel: &cancel,
            waveform: false,
            observe: &mut |packet| expected = packet.state.to_bytes(),
        },
    )
    .unwrap();
    assert!(
        mpmp_engine::analyze_loudness_resumable(
            Arc::new(FileSource::open(&path).unwrap()),
            Some("ogg"),
            None,
            None,
            &cancel,
            None,
        )
        .is_err()
    );

    let mut playback = support::Harness::new(support::format(
        44_100,
        2,
        mpmp_engine::output::SampleType::F32,
    ));
    let mut track = support::track(1, &path);
    let (tx, rx) = crossbeam_channel::bounded::<mpmp_engine::LoudnessTapInput>(1);
    track.loudness_tap = Some(mpmp_engine::LoudnessTapRequest::new(move |input| {
        tx.try_send(input).is_ok()
    }));
    let worker = std::thread::spawn(move || {
        let input = rx.recv_timeout(support::TIMEOUT).unwrap();
        let mut saved = Vec::new();
        let complete = input
            .measure(|packet| saved = packet.state.to_bytes())
            .unwrap();
        assert!(complete.is_none());
        saved
    });
    playback.play_queue(&[track]);
    assert!(!expected.is_empty());
    assert_eq!(worker.join().unwrap(), expected);
}

#[test]
fn reference_levels_rates_and_single_decode_waveform() {
    for rate in [44_100, 48_000, 96_000] {
        for (amp, expected) in [(0.5, -6.0), (0.25, -12.0)] {
            let file = write_wav(
                "loudness-reference.wav",
                rate,
                2,
                16,
                &tone(rate, 3.0, amp, 2),
            );
            let a = analyze(&file.0, None);
            let l = a.loudness.unwrap();
            assert!(
                (l.integrated_lufs.unwrap() - expected).abs() < 0.15,
                "{}",
                l.integrated_lufs.unwrap()
            );
            assert!((l.sample_peak - amp).abs() < 0.0001);
            assert!((l.gain_db().unwrap() - (-18.0 - expected)).abs() < 0.15);
            let w = compute_waveform(
                Arc::new(FileSource::open(&file.0).unwrap()),
                Some("wav"),
                None,
                &AtomicBool::new(false),
            )
            .unwrap()
            .unwrap();
            assert_eq!(a.waveform.unwrap(), w);
            // Finished meters compact their PCM buffers; album statistics still match.
            assert!(
                (album_loudness(&[&l]).unwrap().unwrap().0 - l.integrated_lufs.unwrap()).abs()
                    < 1e-10
            );
        }
    }
}

#[test]
fn album_merges_energy_and_applies_relative_gate() {
    let make = |amplitude| {
        let file = write_wav(
            "loudness-album.wav",
            48_000,
            2,
            16,
            &tone(48_000, 3.0, amplitude, 2),
        );
        analyze(&file.0, None).loudness.unwrap()
    };
    let loud = make(0.5);
    let quiet = make(0.25);
    let gated = make(0.005);
    let album = album_loudness(&[&loud, &quiet]).unwrap().unwrap();
    assert!((album.0 - (-8.04)).abs() < 0.15, "{}", album.0);
    assert!(
        (album.0 - (loud.integrated_lufs.unwrap() + quiet.integrated_lufs.unwrap()) / 2.0).abs()
            > 0.7
    );
    let album = album_loudness(&[&loud, &gated]).unwrap().unwrap();
    assert!((album.0 - loud.integrated_lufs.unwrap()).abs() < 0.1);
    assert_eq!(album.1, loud.sample_peak);
}

#[test]
fn silence_short_ranges_and_cancellation_are_finite() {
    for samples in [
        vec![0; 96_000],
        tone(48_000, 0.2, 0.5, 2),
        tone(48_000, 1.0, 0.00003, 2),
    ] {
        let file = write_wav("loudness-empty.wav", 48_000, 2, 16, &samples);
        let l = analyze(&file.0, None).loudness.unwrap();
        assert_eq!(l.integrated_lufs, None);
        assert_eq!(l.gain_db(), None);
        assert!(l.sample_peak.is_finite());
        assert_eq!(album_loudness(&[&l]).unwrap(), None);
    }
    let mut samples = tone(48_000, 1.0, 0.5, 2);
    samples.extend(tone(48_000, 1.0, 0.25, 2));
    let file = write_wav("loudness-cue.wav", 48_000, 2, 16, &samples);
    let a = analyze(
        &file.0,
        Some(FrameRange {
            start: 48_000,
            end: Some(96_000),
        }),
    );
    assert_eq!(a.waveform.unwrap().frames, 48_000);
    assert!((a.loudness.unwrap().integrated_lufs.unwrap() + 12.0).abs() < 0.15);
    assert!(
        analyze_audio(
            Arc::new(FileSource::open(&file.0).unwrap()),
            Some("wav"),
            None,
            &AtomicBool::new(true),
            true,
            true
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn lossless_decoding_matches_pcm() {
    let wav = analyze(&fixture("sine44_a.wav"), None);
    let flac = analyze(&fixture("sine44_a.flac"), None);
    let a = wav.loudness.unwrap();
    let b = flac.loudness.unwrap();
    assert!((a.integrated_lufs.unwrap() - b.integrated_lufs.unwrap()).abs() < 0.001);
    assert_eq!(a.sample_peak, b.sample_peak);
    assert_eq!(wav.waveform, flac.waveform);
}

fn play_and_measure(
    path: &std::path::Path,
    expect_waveform: bool,
) -> (Vec<f32>, mpmp_engine::Loudness) {
    let mut playback = support::Harness::new(support::format(
        44_100,
        2,
        mpmp_engine::output::SampleType::F32,
    ));
    let samples = playback.play_queue(&[support::track(1, path)]);
    assert!(samples.iter().all(|s| s.is_finite()));
    assert!(samples.iter().any(|s| s.abs() > 0.1));
    let analysis = analyze(path, None);
    assert_eq!(
        analysis.waveform.map(|w| w.frames as usize * 2),
        expect_waveform.then_some(samples.len())
    );
    let measured = analysis.loudness.unwrap();
    assert!(measured.integrated_lufs.unwrap().is_finite());
    assert!(measured.sample_peak.is_finite());
    let mpmp_engine::LoudnessAnalysis::Complete(scheduled) =
        mpmp_engine::analyze_loudness_resumable(
            Arc::new(FileSource::open(path).unwrap()),
            path.extension().and_then(|e| e.to_str()),
            None,
            None,
            &AtomicBool::new(false),
            None,
        )
        .unwrap()
    else {
        panic!("unexpected cancellation")
    };
    assert_eq!(scheduled.analysis_incomplete, measured.analysis_incomplete);
    assert_eq!(scheduled.statistics(), measured.statistics());
    assert_eq!(scheduled.sample_peak, measured.sample_peak);
    (samples, measured)
}

#[test]
fn mp3_mode_switch_plays_and_measures_the_new_run() {
    // MPEG-1 Layer III, 128 kb/s, 44.1 kHz, mono, zero side info (silence).
    let mut frame = vec![0; 417];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0xc0]);
    let mut stream = frame.repeat(20);
    let stereo = std::fs::read(fixture("sine44_a.mp3")).unwrap();
    let first = stereo.windows(2).position(|w| w == [0xff, 0xfb]).unwrap();
    stream.extend_from_slice(&stereo[first..]);
    stream.extend(frame.repeat(10));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("switch.mp3");
    std::fs::write(&path, stream).unwrap();
    let (samples, measured) = play_and_measure(&path, true);
    assert!(measured.analysis_incomplete);
    assert!(samples.len() > (30 * 1152 + 37_000) * 2);
    assert!(samples.as_chunks::<2>().0.iter().all(|s| s[0] == s[1]));
    assert!(samples[..20 * 1152 * 2].iter().all(|&s| s == 0.0));
    assert_repaired_resume(&path, 35_000, &measured);
}

#[test]
fn corrupt_mp3_packet_is_skipped_without_losing_the_rest_of_the_song() {
    let mut stream = std::fs::read(fixture("sine44_full.mp3")).unwrap();
    // Keep a valid MPEG-1 stereo header. Invalid big_values in side
    // information makes the decoder reject this packet, not the demuxer.
    let bad = stream
        .windows(4)
        .enumerate()
        .filter(|(_, header)| *header == [0xff, 0xfb, 0xb2, 0x44])
        .nth(40)
        .unwrap()
        .0;
    stream[bad + 4..bad + 36].fill(0xff);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("skipped.mp3");
    std::fs::write(&path, stream).unwrap();
    let (samples, measured) = play_and_measure(&path, false);
    assert!(measured.analysis_incomplete);
    assert!((125_000..132_300).contains(&(samples.len() / 2)));
    assert!(samples[240_000..].iter().any(|s| s.abs() > 0.1));
    assert_repaired_resume(&path, 70_000, &measured);
}

#[test]
fn normal_eof_after_most_mp3_packets_were_lost_is_not_a_measurement() {
    let mut bytes = std::fs::read(fixture("sine44_full.mp3")).unwrap();
    let bad: Vec<_> = bytes
        .windows(4)
        .enumerate()
        .filter_map(|(i, h)| (h == [0xff, 0xfb, 0xb2, 0x44]).then_some(i))
        .skip(5)
        .take(80)
        .collect();
    assert_eq!(bad.len(), 80);
    for offset in bad {
        bytes[offset + 4..offset + 36].fill(0xff);
    }
    let source = Arc::new(mpmp_media_io::MemorySource::new(bytes));
    let err = analyze_audio(
        source,
        Some("mp3"),
        None,
        &AtomicBool::new(false),
        true,
        true,
    )
    .unwrap_err();
    assert!(
        matches!(err, mpmp_engine::EngineError::Decode(msg) if msg.contains("corrupt packets"))
    );
}

#[test]
fn gapless_mp3_shorter_than_its_declared_length_cannot_supply_a_full_waveform() {
    // The MPEG demuxer can turn a short packet into ordinary EOF. The
    // gapless frame count in the Info tag still describes the full song.
    let mut bytes = std::fs::read(fixture("sine44_full.mp3")).unwrap();
    bytes.truncate(bytes.len() - 3_000);
    let source = Arc::new(mpmp_media_io::MemorySource::new(bytes));
    let cancel = AtomicBool::new(false);
    let analysis = analyze_audio(source.clone(), Some("mp3"), None, &cancel, true, true)
        .unwrap()
        .unwrap();
    assert!(analysis.waveform.is_none());
    assert!(analysis.loudness.unwrap().analysis_incomplete);
    assert!(compute_waveform(source, Some("mp3"), None, &cancel).is_err());
}

#[test]
fn damaged_flac_tail_keeps_the_decodable_prefix() {
    let mut bytes = std::fs::read(fixture("sine44_full.flac")).unwrap();
    bytes.truncate(bytes.len() - 1500);
    bytes.extend([0x42; 256]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tail.flac");
    std::fs::write(&path, bytes).unwrap();
    let mut playback = support::Harness::new(support::format(
        44_100,
        2,
        mpmp_engine::output::SampleType::F32,
    ));
    playback.engine.play(support::track(1, &path)).unwrap();
    let samples = playback.play_to_end();
    assert!((119_070..132_300).contains(&(samples.len() / 2)));
    assert!(samples.iter().any(|s| s.abs() > 0.1));
    // As on the original playback path, the valid prefix plays and the
    // truncated packet reports a track failure. Only offline loudness accepts it.
    assert!(
        playback
            .seen
            .iter()
            .any(|e| matches!(e, mpmp_engine::EngineEvent::TrackFailed { .. }))
    );
    let analysis = analyze(&path, None);
    assert!(analysis.waveform.is_none());
    let measured = analysis.loudness.unwrap();
    assert!(measured.analysis_incomplete);
    assert_eq!(measured.sample_peak, 0.5);
    let source = Arc::new(FileSource::open(&path).unwrap());
    let cancel = AtomicBool::new(false);
    assert!(compute_waveform(source.clone(), Some("flac"), None, &cancel).is_err());
    let (result, waveform) = mpmp_engine::analyze_loudness_observed(
        source,
        Some("flac"),
        None,
        mpmp_engine::LoudnessWork {
            resume: None,
            waveform: true,
            cancel: &cancel,
            observe: &mut |_| {},
        },
    )
    .unwrap();
    assert!(waveform.is_none());
    let mpmp_engine::LoudnessAnalysis::Complete(scheduled) = result else {
        panic!("unexpected cancellation")
    };
    assert_eq!(scheduled.statistics(), measured.statistics());
    assert!(scheduled.analysis_incomplete);
}

#[test]
fn unknown_speaker_weights_measure_the_stereo_playback_mix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unusual-layout.wav");
    // The WAVE extensible mask for nine channels includes front-of-centre
    // speakers, for which the meter has no native channel role.
    let mut writer = hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 9,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for sample in tone(44_100, 1.0, 0.5, 1) {
        for channel in 0..9 {
            writer
                .write_sample(if channel < 2 { sample as i16 } else { i16::MAX })
                .unwrap();
        }
    }
    writer.finalize().unwrap();
    let (_, measured) = play_and_measure(&path, true);
    assert!(measured.analysis_incomplete);
    assert_eq!(measured.sample_peak, 0.5);
    assert!((measured.integrated_lufs.unwrap() + 6.0).abs() < 0.15);
}

#[test]
fn float_wav_replaces_nonfinite_pcm_and_preserves_peak() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repaired.wav");
    let mut writer = hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    for (i, sample) in tone(44_100, 1.0, 0.5, 2).into_iter().enumerate() {
        writer
            .write_sample(match i {
                133 => f32::NAN,
                134 => f32::INFINITY,
                135 => f32::NEG_INFINITY,
                _ => sample as f32 / 32768.0,
            })
            .unwrap();
    }
    writer.finalize().unwrap();
    let (samples, measured) = play_and_measure(&path, true);
    assert_eq!(samples[133..136], [0.0; 3]);
    assert!(measured.analysis_incomplete);
    assert_eq!(measured.sample_peak, 0.5);
    assert!((measured.integrated_lufs.unwrap() + 6.0).abs() < 0.15);

    assert_repaired_resume(&path, 1, &measured);
}

// Cancel after the repair, then persist and reopen the same checkpoint.
fn assert_repaired_resume(path: &std::path::Path, after: u64, measured: &mpmp_engine::Loudness) {
    use mpmp_engine::{LoudnessAnalysis, LoudnessWork, MeterState};
    use std::sync::atomic::Ordering;
    let cancel = AtomicBool::new(false);
    let source = Arc::new(FileSource::open(path).unwrap());
    let extension = path.extension().and_then(|e| e.to_str());
    let (LoudnessAnalysis::Cancelled(mut saved), _) = mpmp_engine::analyze_loudness_observed(
        source.clone(),
        extension,
        None,
        LoudnessWork {
            resume: None,
            waveform: false,
            cancel: &cancel,
            observe: &mut |packet| {
                cancel.store(packet.state.measured_frames() >= after, Ordering::Relaxed)
            },
        },
    )
    .unwrap() else {
        panic!("expected cancellation")
    };
    saved.state = MeterState::from_bytes(&saved.state.to_bytes()).unwrap();
    cancel.store(false, Ordering::Relaxed);
    let LoudnessAnalysis::Complete(resumed) = mpmp_engine::analyze_loudness_resumable(
        source,
        extension,
        None,
        Some(saved),
        &cancel,
        None,
    )
    .unwrap() else {
        panic!("unexpected cancellation")
    };
    assert!(resumed.analysis_incomplete);
    assert_eq!(measured.statistics(), resumed.statistics());
    assert_eq!(measured.sample_peak, resumed.sample_peak);
}

#[test]
fn short_prefix_is_rejected_only_on_interruption() {
    use mpmp_engine::sufficient_loudness_coverage as enough;
    assert!(!enough(90, Some(101), 44_100));
    assert!(enough(91, Some(101), 44_100));
    assert!(!enough(30 * 44_100 - 1, None, 44_100));
    assert!(enough(30 * 44_100, None, 44_100));
    let bytes = std::fs::read(fixture("sine44_full.flac")).unwrap();
    let source = Arc::new(mpmp_media_io::MemorySource::new(
        bytes[..bytes.len() / 2].to_vec(),
    ));
    let err = analyze_audio(
        source,
        Some("flac"),
        None,
        &AtomicBool::new(false),
        false,
        true,
    )
    .unwrap_err();
    assert!(matches!(err, mpmp_engine::EngineError::Decode(_)));
}
