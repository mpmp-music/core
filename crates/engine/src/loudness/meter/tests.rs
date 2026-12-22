use super::*;
use crate::decode::Decoder;
use ebur128::{EbuR128, Mode};
use mpmp_media_io::FileSource;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MONO: &[Channel] = &[Channel::Center];
const STEREO: &[Channel] = &[Channel::Left, Channel::Right];
const SURROUND: &[Channel] = &[Channel::LeftSurround, Channel::RightSurround];
const FIVE_ONE: &[Channel] = &[
    Channel::Left,
    Channel::Right,
    Channel::Center,
    Channel::Unused,
    Channel::LeftSurround,
    Channel::RightSurround,
];

fn oracle_channels(map: &[Channel]) -> Vec<ebur128::Channel> {
    map.iter()
        .map(|&channel| match channel {
            Channel::Left => ebur128::Channel::Left,
            Channel::Right => ebur128::Channel::Right,
            Channel::Center => ebur128::Channel::Center,
            Channel::LeftSurround => ebur128::Channel::LeftSurround,
            Channel::RightSurround => ebur128::Channel::RightSurround,
            Channel::Unused => ebur128::Channel::Unused,
        })
        .collect()
}

fn noise() -> impl FnMut() -> f32 {
    let mut state = 0xb867_9aa3u32;
    move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state as i32 >> 8) as f32 / 8_388_608.0
    }
}

// The old runtime path, including the extra peak pass and exported momentary histogram.
struct LegacyMeter {
    meter: EbuR128,
    peak: f64,
    statistics: Box<[u64; 1000]>,
    step_samples: usize,
    until_step: usize,
    steps: u64,
}

impl LegacyMeter {
    fn new(rate: u32, map: &[Channel]) -> Self {
        let mut meter = EbuR128::new(map.len() as u32, rate, Mode::I | Mode::HISTOGRAM).unwrap();
        meter.set_channel_map(&oracle_channels(map)).unwrap();
        let step_samples = step_frames(rate) as usize * map.len();
        Self {
            meter,
            peak: 0.0,
            statistics: Box::new([0; 1000]),
            step_samples,
            until_step: step_samples,
            steps: 0,
        }
    }

    fn push(&mut self, mut samples: &[f32]) {
        for &sample in samples {
            assert!(sample.is_finite(), "non-finite PCM in loudness scan");
            self.peak = self.peak.max(f64::from(sample).abs());
        }
        while !samples.is_empty() {
            let take = self.until_step.min(samples.len());
            self.meter.add_frames_f32(&samples[..take]).unwrap();
            self.until_step -= take;
            samples = &samples[take..];
            if self.until_step == 0 {
                self.steps += 1;
                self.until_step = self.step_samples;
                if self.steps >= 4 {
                    let lufs = self.meter.loudness_momentary().unwrap();
                    if lufs.is_finite() && lufs >= -70.0 {
                        let bin = (((lufs + 70.0) * 10.0).floor() as usize).min(999);
                        self.statistics[bin] += 1;
                    }
                }
            }
        }
    }

    fn finish(self) -> Loudness {
        let lufs = self.meter.loudness_global().unwrap();
        Loudness {
            analysis_incomplete: false,
            integrated_lufs: lufs.is_finite().then_some(lufs),
            sample_peak: self.peak,
            statistics: self.statistics,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Signal {
    Sine,
    Noise,
    Bursts,
    Quiet,
    Short,
}

fn signal(rate: u32, map: &[Channel], kind: Signal) -> Vec<f32> {
    let frames = if matches!(kind, Signal::Short) {
        rate / 3
    } else {
        rate * 2
    };
    let mut noise = noise();
    let mut samples = Vec::with_capacity(frames as usize * map.len());
    for i in 0..frames {
        let t = f64::from(i) / f64::from(rate);
        for (c, &role) in map.iter().enumerate() {
            let sine =
                (std::f64::consts::TAU * (997.0 + 107.0 * c as f64) * t + c as f64).sin() as f32;
            samples.push(if role == Channel::Unused {
                0.84 * sine
            } else {
                match kind {
                    Signal::Sine | Signal::Short => 0.37 * sine,
                    Signal::Noise => 0.26 * noise(),
                    Signal::Bursts => {
                        let amp =
                            [0.61, 0.0, 0.034, 0.0, 0.19, 0.004, 0.0][(i * 5 / rate % 7) as usize];
                        amp * (0.8 * sine + 0.2 * noise())
                    }
                    Signal::Quiet => 0.00001 * sine,
                }
            });
        }
    }
    samples
}

#[test]
fn matches_oracle_across_rates_layouts_and_gates() {
    println!("rate / layout / worst |LU delta| vs histogram / vs exact blocks");
    for rate in [
        8_000, 11_025, 22_050, 44_100, 48_000, 88_200, 96_000, 192_000,
    ] {
        for (name, map) in [
            ("mono", MONO),
            ("stereo", STEREO),
            ("5.1", FIVE_ONE),
            ("surround", SURROUND),
        ] {
            let mut worst = 0.0f64;
            let mut worst_exact = 0.0f64;
            for kind in [
                Signal::Sine,
                Signal::Noise,
                Signal::Bursts,
                Signal::Quiet,
                Signal::Short,
            ] {
                let samples = signal(rate, map, kind);
                let mut reference = LegacyMeter::new(rate, map);
                let mut exact = EbuR128::new(map.len() as u32, rate, Mode::I).unwrap();
                exact.set_channel_map(&oracle_channels(map)).unwrap();
                let mut meter = Meter::new(rate, map).unwrap();
                for chunk in samples.chunks(389 * map.len()) {
                    reference.push(chunk);
                    exact.add_frames_f32(chunk).unwrap();
                    meter.push(chunk).unwrap();
                }
                let actual = meter.finish().unwrap();
                let expected = reference.finish();
                let label = format!("{rate} / {name} / {kind:?}");
                assert_eq!(actual.sample_peak, expected.sample_peak, "{label}");
                assert_eq!(actual.statistics, expected.statistics, "{label}");
                if matches!(kind, Signal::Quiet | Signal::Short) {
                    assert_eq!(actual.integrated_lufs, None, "{label}");
                    assert_eq!(expected.integrated_lufs, None, "{label}");
                } else {
                    let result = actual.integrated_lufs.unwrap();
                    let delta = (result - expected.integrated_lufs.unwrap()).abs();
                    assert!(delta <= 0.01, "{label}: {delta} LU");
                    worst = worst.max(delta);
                    worst_exact =
                        worst_exact.max((result - exact.loudness_global().unwrap()).abs());
                }
            }
            println!("{rate} {name:8} {worst:.9} {worst_exact:.6}");
        }
    }
}

#[test]
fn checkpoints_preserve_exact_results_across_frame_boundaries() {
    let rate = 11_025;
    for map in [MONO, STEREO, FIVE_ONE, SURROUND, &[Channel::Unused][..]] {
        let samples = signal(rate, map, Signal::Bursts);
        let mut whole = Meter::new(rate, map).unwrap();
        whole.push(&samples).unwrap();
        let expected = whole.finish().unwrap();
        let step = step_frames(rate) as usize;
        for split in [
            0,
            1,
            step - 1,
            step,
            4 * step + 7,
            rate as usize + 31,
            samples.len() / map.len(),
        ] {
            let (a, b) = samples.split_at(split * map.len());
            let mut meter = Meter::new(rate, map).unwrap();
            meter.push(a).unwrap();
            let bytes = meter.into_state().to_bytes();
            let state = MeterState::from_bytes(&bytes).unwrap();
            assert_eq!(state.to_bytes(), bytes);
            assert_eq!(state.measured_frames(), split as u64);
            assert_eq!(state.sample_rate(), rate);
            assert_eq!(state.channel_map(), map);
            let mut meter = Meter::from_state(state);
            for chunk in b.chunks(61 * map.len()) {
                meter.push(chunk).unwrap();
            }
            let actual = meter.finish().unwrap();
            assert_eq!(actual.statistics, expected.statistics);
            assert_eq!(actual.sample_peak.to_bits(), expected.sample_peak.to_bits());
            assert_eq!(
                actual.integrated_lufs.map(f64::to_bits),
                expected.integrated_lufs.map(f64::to_bits)
            );
        }
    }
}

#[test]
fn rejects_malformed_checkpoints() {
    let mut meter = Meter::new(8_000, FIVE_ONE).unwrap();
    meter
        .push(&signal(8_000, FIVE_ONE, Signal::Bursts))
        .unwrap();
    let bytes = meter.state().to_bytes();
    for len in 0..bytes.len() {
        assert!(MeterState::from_bytes(&bytes[..len]).is_none());
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(MeterState::from_bytes(&trailing).is_none());
    let channel = MeterState::HEADER_BYTES;
    let histogram = channel + MeterState::CHANNEL_BYTES * FIVE_ONE.len();
    let corrupt = |offset: usize, value: &[u8]| {
        let mut bad = bytes.clone();
        bad[offset..offset + value.len()].copy_from_slice(value);
        assert!(MeterState::from_bytes(&bad).is_none(), "offset {offset}");
    };
    corrupt(5, &[2]); // version
    corrupt(6, &0u32.to_le_bytes()); // sample rate
    corrupt(10, &[0]); // channels
    corrupt(11, &800u32.to_le_bytes()); // partial frames
    corrupt(15, &0u64.to_le_bytes()); // impossible block count
    corrupt(15, &(MAX_STEPS + 1).to_le_bytes());
    corrupt(23, &f32::NAN.to_bits().to_le_bytes()); // peak
    corrupt(27, &(-1.0f64).to_le_bytes()); // previous energy
    corrupt(channel, &[6]); // channel role
    corrupt(channel + 1, &f64::INFINITY.to_le_bytes()); // filter delay
    corrupt(channel + 33, &0.125f64.to_le_bytes()); // energy with no partial frames
    corrupt(histogram, &u64::MAX.to_le_bytes());
}

#[test]
fn switched_packets_sum_channel_power_without_phase_cancellation_or_peak_boost() {
    let mono = signal(48_000, MONO, Signal::Sine);
    let mut scratch = vec![];
    let mut reference = Meter::new(48_000, MONO).unwrap();
    reference.push(&mono).unwrap();
    let reference = reference.finish().unwrap();
    for (left, right, expected_lu) in [(0.0, 1.0, 0.0), (1.0, 1.0, 3.01), (1.0, -1.0, 3.01)] {
        let pair: Vec<_> = mono.iter().flat_map(|x| [left * x, right * x]).collect();
        let mut meter = Meter::new(48_000, MONO).unwrap();
        meter.push_switched(&pair, 2, &mut scratch).unwrap();
        let measured = meter.finish().unwrap();
        let gain = measured.integrated_lufs.unwrap() - reference.integrated_lufs.unwrap();
        assert!((gain - expected_lu).abs() < 0.11, "{gain} LU");
        assert_eq!(measured.sample_peak, reference.sample_peak);
    }

    // A stereo meter must count a mono run once. Switch back halfway through
    // a step and verify that the filter state and accumulated energy survive.
    let mut meter = Meter::new(48_000, STEREO).unwrap();
    meter.push_switched(&mono, 1, &mut scratch).unwrap();
    assert_eq!(meter.finish().unwrap().statistics(), reference.statistics());
    let mut meter = Meter::new(48_000, MONO).unwrap();
    meter.push(&mono[..1337]).unwrap();
    let rest: Vec<_> = mono[1337..].iter().flat_map(|&x| [x, 0.0]).collect();
    meter.push_switched(&rest, 2, &mut scratch).unwrap();
    assert_eq!(meter.finish().unwrap().statistics(), reference.statistics());
}

#[test]
fn high_rate_pcm_can_resume_but_impossible_formats_are_unsupported() {
    let mut meter = Meter::new(5_644_800, STEREO).unwrap();
    meter.push(&[0.5, -0.5]).unwrap();
    let saved = MeterState::from_bytes(&meter.state().to_bytes()).unwrap();
    assert_eq!(saved.measured_frames(), 1);
    assert_eq!(saved.sample_rate(), 5_644_800);
    for (rate, channels) in [(0, STEREO), (u32::MAX, STEREO), (44_100, &[][..])] {
        assert!(matches!(
            Meter::new(rate, channels),
            Err(EngineError::Unsupported(_))
        ));
    }
}

#[test]
fn invalid_pcm_keeps_checkpoint_at_last_valid_step() {
    for map in [MONO, STEREO, FIVE_ONE, &[Channel::Unused][..]] {
        let frames = 800;
        let mut samples = vec![0.1; (frames + 1) * map.len()];
        let mut valid = Meter::new(8_000, map).unwrap();
        valid.push(&samples[..frames * map.len()]).unwrap();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            *samples.last_mut().unwrap() = bad;
            let mut meter = Meter::new(8_000, map).unwrap();
            assert!(meter.push(&samples).is_err());
            assert_eq!(meter.state().to_bytes(), valid.state().to_bytes());
        }
    }
}

#[test]
#[ignore = "release-mode throughput benchmark"]
fn benchmark_loudness() {
    const RATE: u32 = 44_100;
    const SECONDS: u32 = 240;
    let frames = RATE as usize * SECONDS as usize;
    let mut noise = noise();
    let samples: Vec<_> = (0..frames * 2).map(|_| noise() * 0.4).collect();
    let file = tempfile::NamedTempFile::new().unwrap();
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer =
        hound::WavWriter::new(std::io::BufWriter::new(file.reopen().unwrap()), spec).unwrap();
    for &sample in &samples {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();

    let decode = |feed: &mut dyn FnMut(&[f32])| {
        let source = Arc::new(FileSource::open(file.path()).unwrap());
        let mut decoder = Decoder::open(source, Some("wav")).unwrap();
        let mut buffer = Vec::new();
        let mut decoded = 0;
        while decoder.next_chunk(&mut buffer).unwrap().is_some() {
            feed(&buffer);
            decoded += buffer.len();
        }
        assert_eq!(decoded, samples.len());
    };
    let memory = |feed: &mut dyn FnMut(&[f32])| {
        for chunk in samples.chunks(1152 * 2) {
            feed(chunk);
        }
    };
    for (label, input) in [
        ("meter only", &memory as &dyn Fn(&mut dyn FnMut(&[f32]))),
        ("decode + meter", &decode as &dyn Fn(&mut dyn FnMut(&[f32]))),
    ] {
        let mut old = [Duration::ZERO; 7];
        let mut new = [Duration::ZERO; 7];
        for (old, new) in old.iter_mut().zip(&mut new) {
            let start = Instant::now();
            let mut legacy = LegacyMeter::new(RATE, STEREO);
            input(&mut |pcm| legacy.push(black_box(pcm)));
            black_box(legacy.finish());
            *old = start.elapsed();

            let start = Instant::now();
            let mut meter = Meter::new(RATE, STEREO).unwrap();
            input(&mut |pcm| meter.push(black_box(pcm)).unwrap());
            black_box(meter.finish().unwrap());
            *new = start.elapsed();
        }
        old.sort_unstable();
        new.sort_unstable();
        let (old, new) = (old[3].as_secs_f64(), new[3].as_secs_f64());
        println!(
            "{label:14} legacy {:7.1}x ({:6.1} ms) ours {:7.1}x ({:6.1} ms) speedup {:.2}x",
            f64::from(SECONDS) / old,
            old * 1000.0,
            f64::from(SECONDS) / new,
            new * 1000.0,
            old / new
        );
    }
}
