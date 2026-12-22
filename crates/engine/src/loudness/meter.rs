use super::{Loudness, energy_to_loudness, integrated};
use crate::EngineError;

const MAX_CHANNELS: usize = 64;
const MAX_STEPS: u64 = 1_000_000_000_000;
// Keep the full checkpoint time span representable in frames, including
// high-rate PCM above the old meter's 2,822,400 Hz limit.
const MAX_RATE: u32 = (u64::MAX / MAX_STEPS * 10) as u32;
const NON_FINITE: u32 = f32::INFINITY.to_bits();

/// A BS.1770 channel role, in the order of samples in an interleaved frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Unused = 0,
    Left = 1,
    Right = 2,
    Center = 3,
    LeftSurround = 4,
    RightSurround = 5,
}

impl Channel {
    fn weight(self) -> f64 {
        match self {
            Self::Left | Self::Right | Self::Center => 1.0,
            Self::LeftSurround | Self::RightSurround => 1.41,
            Self::Unused => 0.0,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        [
            Self::Unused,
            Self::Left,
            Self::Right,
            Self::Center,
            Self::LeftSurround,
            Self::RightSurround,
        ]
        .get(usize::from(byte))
        .copied()
    }
}

#[derive(Clone, Copy)]
struct KWeighting {
    shelf: [f64; 3],
    shelf_feedback: [f64; 2],
    high_pass_feedback: [f64; 2],
}

impl KWeighting {
    fn new(rate: u32) -> Self {
        // Bilinear transform of the BS.1770 pre-filter and RLB stage, using the
        // analogue parameters that reproduce the specified 48 kHz response.
        let rate = f64::from(rate);
        let k = (std::f64::consts::PI * 1681.974450955533 / rate).tan();
        let kq = k / 0.7071752369554196;
        let k2 = k * k;
        let high = 10.0f64.powf(3.999843853973347 / 20.0);
        let middle = high.powf(0.4996667741545416);
        let a0 = 1.0 + kq + k2;
        let shelf = [
            (high + middle * kq + k2) / a0,
            2.0 * (k2 - high) / a0,
            (high - middle * kq + k2) / a0,
        ];
        let shelf_feedback = [2.0 * (k2 - 1.0) / a0, (1.0 - kq + k2) / a0];

        let k = (std::f64::consts::PI * 38.13547087602444 / rate).tan();
        let kq = k / 0.5003270373238773;
        let k2 = k * k;
        let a0 = 1.0 + kq + k2;
        let high_pass_feedback = [2.0 * (k2 - 1.0) / a0, (1.0 - kq + k2) / a0];
        Self {
            shelf,
            shelf_feedback,
            high_pass_feedback,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ChannelState {
    shelf: [f64; 2],
    high_pass: [f64; 2],
    // Sum of squares in the current 100 ms step, before applying channel weights.
    energy: f64,
}

impl ChannelState {
    #[inline(always)]
    fn filter(&mut self, pcm: f32, coefficients: &KWeighting) {
        let [s1, s2] = self.shelf;
        let [a1, a2] = coefficients.shelf_feedback;
        let [b0, b1, b2] = coefficients.shelf;
        let s0 = f64::from(pcm) - (a1 * s1 + a2 * s2);
        self.shelf = [s0, s1];
        let signal = (b0 * s0 + b1 * s1) + b2 * s2;

        let [h1, h2] = self.high_pass;
        let [a1, a2] = coefficients.high_pass_feedback;
        let h0 = signal - (a1 * h1 + a2 * h2);
        self.high_pass = [h0, h1];
        let weighted = (h0 - h1) + (h2 - h1);
        self.energy += weighted * weighted;
    }

    fn end_step(&mut self) -> f64 {
        // Clear tails too small to affect any measured energy. Do this at fixed
        // audio positions so chunking and checkpoints cannot change the result.
        for value in self.shelf.iter_mut().chain(&mut self.high_pass) {
            if value.abs() < 1e-100 {
                *value = 0.0;
            }
        }
        std::mem::take(&mut self.energy)
    }
}

/// A checkpoint of a native PCM loudness measurement.
#[derive(Debug)]
pub struct MeterState {
    pub(crate) analysis_incomplete: bool,
    rate: u32,
    map: Box<[Channel]>,
    filters: Box<[ChannelState]>,
    partial_frames: u32,
    previous: [f64; 3],
    steps: u64,
    statistics: Box<[u64; 1000]>,
    // Absolute binary32 bits are ordered by magnitude, including NaNs and infinity.
    peak: u32,
}

impl MeterState {
    // The version covers both the encoded fields and the filter/step arithmetic
    // needed to continue using them.
    const MAGIC: &'static [u8] = b"R128S\x01";
    // A repaired prefix must survive cancellation. Its payload is identical
    // but old readers must not resume it as a clean, seekable prefix.
    const INCOMPLETE_MAGIC: &'static [u8] = b"R128I\x01";
    const HEADER_BYTES: usize = Self::MAGIC.len() + 4 + 1 + 4 + 8 + 4 + 3 * 8;
    const CHANNEL_BYTES: usize = 1 + 5 * 8;
    const HISTOGRAM_BYTES: usize = 1000 * 8;

    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    pub fn channel_map(&self) -> &[Channel] {
        &self.map
    }

    /// The number of interleaved PCM frames already measured.
    pub fn measured_frames(&self) -> u64 {
        self.steps * u64::from(step_frames(self.rate)) + u64::from(self.partial_frames)
    }

    /// Encode a versioned, little-endian checkpoint (8,133 bytes for stereo).
    /// Store the source version and analysis range alongside it when resuming later.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::encoded_len(self.map.len()));
        bytes.extend(if self.analysis_incomplete {
            Self::INCOMPLETE_MAGIC
        } else {
            Self::MAGIC
        });
        bytes.extend(self.rate.to_le_bytes());
        bytes.push(self.map.len() as u8);
        bytes.extend(self.partial_frames.to_le_bytes());
        bytes.extend(self.steps.to_le_bytes());
        bytes.extend(self.peak.to_le_bytes());
        for energy in self.previous {
            bytes.extend(energy.to_le_bytes());
        }
        for (&channel, filter) in self.map.iter().zip(&self.filters) {
            bytes.push(channel as u8);
            for value in filter
                .shelf
                .into_iter()
                .chain(filter.high_pass)
                .chain([filter.energy])
            {
                bytes.extend(value.to_le_bytes());
            }
        }
        for &count in &*self.statistics {
            bytes.extend(count.to_le_bytes());
        }
        bytes
    }

    /// Decode a checkpoint, rejecting unsupported versions and malformed state.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let len = bytes.len();
        let analysis_incomplete = bytes.starts_with(Self::INCOMPLETE_MAGIC);
        let mut bytes = bytes.strip_prefix(if analysis_incomplete {
            Self::INCOMPLETE_MAGIC
        } else {
            Self::MAGIC
        })?;
        fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
            let (value, rest) = bytes.split_first_chunk()?;
            *bytes = rest;
            Some(*value)
        }
        fn energy(bytes: &mut &[u8]) -> Option<f64> {
            let value = f64::from_le_bytes(take(bytes)?);
            // Much larger than any block from finite binary32 PCM at supported rates.
            (0.0..=1e130).contains(&value).then_some(value)
        }
        fn delay(bytes: &mut &[u8]) -> Option<f64> {
            let value = f64::from_le_bytes(take(bytes)?);
            (value.abs() <= 1e60).then_some(value)
        }
        let rate = u32::from_le_bytes(take(&mut bytes)?);
        let channels = usize::from(take::<1>(&mut bytes)?[0]);
        if !valid_format(rate, channels) || len != Self::encoded_len(channels) {
            return None;
        }
        let partial_frames = u32::from_le_bytes(take(&mut bytes)?);
        let steps = u64::from_le_bytes(take(&mut bytes)?);
        let peak = u32::from_le_bytes(take(&mut bytes)?);
        if partial_frames >= step_frames(rate)
            || steps > MAX_STEPS
            || (steps == MAX_STEPS && partial_frames != 0)
            || peak >= NON_FINITE
        {
            return None;
        }
        let previous = [
            energy(&mut bytes)?,
            energy(&mut bytes)?,
            energy(&mut bytes)?,
        ];
        if previous[..3 - steps.min(3) as usize]
            .iter()
            .any(|&value| value != 0.0)
        {
            return None;
        }
        let mut map = Vec::with_capacity(channels);
        let mut filters = Vec::with_capacity(channels);
        for _ in 0..channels {
            let channel = Channel::from_byte(take::<1>(&mut bytes)?[0])?;
            let shelf = [delay(&mut bytes)?, delay(&mut bytes)?];
            let high_pass = [delay(&mut bytes)?, delay(&mut bytes)?];
            let energy = energy(&mut bytes)?;
            if (partial_frames == 0 && energy != 0.0)
                || ((channel == Channel::Unused || (steps == 0 && partial_frames == 0))
                    && shelf
                        .into_iter()
                        .chain(high_pass)
                        .chain([energy])
                        .any(|v| v != 0.0))
            {
                return None;
            }
            map.push(channel);
            filters.push(ChannelState {
                shelf,
                high_pass,
                energy,
            });
        }
        let mut statistics = Box::new([0; 1000]);
        let mut total = 0u64;
        for count in &mut *statistics {
            *count = u64::from_le_bytes(take(&mut bytes)?);
            total = total.checked_add(*count)?;
        }
        if total > steps.saturating_sub(3) || (steps == 0 && partial_frames == 0 && peak != 0) {
            return None;
        }
        Some(Self {
            analysis_incomplete,
            rate,
            map: map.into_boxed_slice(),
            filters: filters.into_boxed_slice(),
            partial_frames,
            previous,
            steps,
            statistics,
            peak,
        })
    }

    const fn encoded_len(channels: usize) -> usize {
        Self::HEADER_BYTES + channels * Self::CHANNEL_BYTES + Self::HISTOGRAM_BYTES
    }
}

fn valid_format(rate: u32, channels: usize) -> bool {
    (16..=MAX_RATE).contains(&rate) && Meter::supports_channels(channels)
}

const fn step_frames(rate: u32) -> u32 {
    (rate + 5) / 10
}

/// Streaming BS.1770-4 meter for native interleaved PCM.
pub struct Meter {
    state: MeterState,
    coefficients: KWeighting,
    step_frames: u32,
    block_scale: f64,
}

impl Meter {
    pub(crate) fn supports_channels(count: usize) -> bool {
        (1..=MAX_CHANNELS).contains(&count)
    }

    /// Start a measurement with the channel map in PCM buffer order.
    /// Unused channels (including LFE) contribute to sample peak.
    pub fn new(rate: u32, channels: &[Channel]) -> Result<Self, EngineError> {
        if !valid_format(rate, channels.len()) {
            return Err(EngineError::Unsupported(format!(
                "unsupported loudness format ({rate} Hz, {} channels)",
                channels.len()
            )));
        }
        Ok(Self::from_state(MeterState {
            analysis_incomplete: false,
            rate,
            map: channels.into(),
            filters: vec![ChannelState::default(); channels.len()].into_boxed_slice(),
            partial_frames: 0,
            previous: [0.0; 3],
            steps: 0,
            statistics: Box::new([0; 1000]),
            peak: 0,
        }))
    }

    /// Restore a meter at the frame immediately after the saved PCM.
    pub fn from_state(state: MeterState) -> Self {
        let step_frames = step_frames(state.rate);
        Self {
            coefficients: KWeighting::new(state.rate),
            block_scale: 1.0 / (4.0 * f64::from(step_frames)),
            step_frames,
            state,
        }
    }

    pub(crate) fn mark_incomplete(&mut self) {
        self.state.analysis_incomplete = true;
    }

    /// BS.1770 sums independently filtered channel powers. A mono segment
    /// occupies one unity-weight channel, even if playback duplicates it.
    /// Widen at most once, retaining the mono filter, peak and partial step.
    pub(crate) fn push_switched(
        &mut self,
        samples: &[f32],
        channels: usize,
        scratch: &mut Vec<f32>,
    ) -> Result<(), EngineError> {
        self.mark_incomplete();
        match (channels, self.state.map.len()) {
            (2, 1) => {
                self.state.map = Box::new([Channel::Left, Channel::Right]);
                self.state.filters = Box::new([self.state.filters[0], ChannelState::default()]);
                self.push(samples)
            }
            (1, 2) => {
                scratch.clear();
                scratch.extend(samples.iter().flat_map(|&sample| [sample, 0.0]));
                self.push(scratch)
            }
            _ => unreachable!("only mono/stereo switches reach the native meter"),
        }
    }

    pub fn state(&self) -> &MeterState {
        &self.state
    }

    pub fn into_state(self) -> MeterState {
        self.state
    }

    /// Add complete interleaved frames. If a batch contains non-finite PCM, discard
    /// that batch back to the last step boundary reached by this call.
    pub fn push(&mut self, mut samples: &[f32]) -> Result<(), EngineError> {
        let channels = self.state.map.len();
        if !samples.len().is_multiple_of(channels) {
            return Err(EngineError::Decode(
                "incomplete PCM frame in loudness scan".into(),
            ));
        }
        if (samples.len() / channels) as u64
            > MAX_STEPS * u64::from(self.step_frames) - self.state.measured_frames()
        {
            return Err(EngineError::Decode(
                "loudness measurement is too long".into(),
            ));
        }
        while !samples.is_empty() {
            let frames = ((self.step_frames - self.state.partial_frames) as usize)
                .min(samples.len() / channels);
            let block;
            (block, samples) = samples.split_at(frames * channels);
            match &*self.state.map {
                [channel] if *channel != Channel::Unused => self.process_fixed::<1>(block)?,
                [left, right] if *left != Channel::Unused && *right != Channel::Unused => {
                    self.process_fixed::<2>(block)?;
                }
                _ => self.process_mapped(block)?,
            }
            self.state.partial_frames += frames as u32;
            if self.state.partial_frames == self.step_frames {
                self.end_step();
            }
        }
        Ok(())
    }

    // Fixed frame widths keep mono and stereo filter delays and accumulators in registers.
    fn process_fixed<const N: usize>(&mut self, samples: &[f32]) -> Result<(), EngineError> {
        let states = self.state.filters.first_chunk_mut::<N>().unwrap();
        let mut filters = *states;
        let mut peaks = [0; N];
        for frame in samples.as_chunks::<N>().0 {
            for ((filter, peak), &sample) in filters.iter_mut().zip(&mut peaks).zip(frame) {
                *peak = (*peak).max(magnitude_bits(sample));
                filter.filter(sample, &self.coefficients);
            }
        }
        update_peak(&mut self.state.peak, peaks.into_iter().max().unwrap())?;
        *states = filters;
        Ok(())
    }

    fn process_mapped(&mut self, samples: &[f32]) -> Result<(), EngineError> {
        let mut scratch = [ChannelState::default(); MAX_CHANNELS];
        let filters = &mut scratch[..self.state.map.len()];
        filters.copy_from_slice(&self.state.filters);
        let mut peak = 0;
        for frame in samples.chunks_exact(filters.len()) {
            for ((filter, &channel), &sample) in filters.iter_mut().zip(&self.state.map).zip(frame)
            {
                peak = peak.max(magnitude_bits(sample));
                if channel != Channel::Unused {
                    filter.filter(sample, &self.coefficients);
                }
            }
        }
        update_peak(&mut self.state.peak, peak)?;
        self.state.filters.copy_from_slice(filters);
        Ok(())
    }

    fn end_step(&mut self) {
        let state = &mut self.state;
        let energy: f64 = state
            .filters
            .iter_mut()
            .zip(&state.map)
            .map(|(filter, &channel)| filter.end_step() * channel.weight())
            .sum();
        state.steps += 1;
        state.partial_frames = 0;
        if state.steps >= 4 {
            let [a, b, c] = state.previous;
            let lufs = energy_to_loudness((a + b + c + energy) * self.block_scale);
            if lufs >= -70.0 {
                let bin = (((lufs + 70.0) * 10.0).floor() as usize).min(999);
                state.statistics[bin] += 1;
            }
        }
        state.previous = [state.previous[1], state.previous[2], energy];
    }

    /// Finish with the 0.1 LU histogram used for track and album gating.
    ///
    /// Bin centres approximate the retained blocks' loudness within 0.05 LU at
    /// ordinary levels. If quantization changes which blocks pass the relative
    /// gate, the difference from unquantized integration can be larger. The
    /// highest bin also saturates, as in the persisted statistics format.
    /// Roundoff in filtering and summation can affect blocks at the absolute gate
    /// or at a bin edge when compared with another implementation.
    pub fn finish(self) -> Result<Loudness, EngineError> {
        Ok(Loudness {
            analysis_incomplete: self.state.analysis_incomplete,
            integrated_lufs: integrated(&self.state.statistics),
            sample_peak: f64::from(f32::from_bits(self.state.peak)),
            statistics: self.state.statistics,
        })
    }
}

fn magnitude_bits(sample: f32) -> u32 {
    // A non-finite magnitude wins the unsigned peak reduction, so one check
    // after each batch detects invalid PCM even in channels excluded from gating.
    sample.to_bits() & 0x7fff_ffff
}

fn update_peak(peak: &mut u32, batch_peak: u32) -> Result<(), EngineError> {
    if batch_peak >= NON_FINITE {
        return Err(EngineError::Decode(
            "non-finite PCM in loudness scan".into(),
        ));
    }
    *peak = (*peak).max(batch_peak);
    Ok(())
}

#[cfg(test)]
mod tests;
