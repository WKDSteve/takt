// SPDX-License-Identifier: Apache-2.0 OR MIT
//! From the format of a file to the format of the device: channels and rate.
//!
//! The ring and the callback carry interleaved `f32` in the layout and at the
//! rate of the device. A decoded track rarely has both, so the thread that
//! feeds the ring runs it through a [`Mixer`] (channels) and a [`Resampler`]
//! (rate) first. Neither runs in the audio callback, but both are built once
//! and never allocate afterwards: they run on the feeder thread, whose
//! deadline is the ring running dry.
//!
//! # Channels
//!
//! [`Mixer`] maps a source of 1 to 8 channels onto the channels of the
//! device with a fixed matrix. Mono and stereo devices get the downmix of
//! ITU-R BS.775 (centre and surrounds at -3 dB, the LFE left out), scaled so
//! that a full-scale signal on all channels cannot clip. A device with more
//! channels gets the same stereo downmix on its first two channels and silence
//! on the rest; only a source with exactly the channels of the device passes
//! through unchanged.
//!
//! # Rate
//!
//! [`Resampler`] is a polyphase windowed-sinc filter (Kaiser window, 64 taps
//! going up, longer going down). For the usual pairs of rates it has one
//! exact set of weights per position between two input frames (160 for
//! 44.1 to 48 kHz); only a pair without a small common ratio gets a table of
//! fixed size with linear interpolation between its rows.
//! The position in the input is an integer fraction, never a float: after any
//! number of frames the count of output frames is exact, which is what keeps
//! sound and picture together over hours. The filter is centred, so output
//! frame `n` belongs to input time `n * in_rate / out_rate` with no delay; the
//! price is a look-ahead of half the filter, which [`Resampler::drain`] flushes
//! at the end of a track.

use std::fmt;

/// Most channels a source or device may have here.
pub const MAX_CHANNELS: usize = 8;
/// Lowest sample rate the resampler takes.
pub const MIN_RATE: u32 = 8_000;
/// Highest sample rate the resampler takes.
pub const MAX_RATE: u32 = 384_000;

/// Why a [`Mixer`] or [`Resampler`] could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConvertError {
    /// A channel count outside `1..=MAX_CHANNELS`.
    Channels(usize),
    /// A sample rate outside `MIN_RATE..=MAX_RATE`.
    Rate(u32),
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channels(n) => write!(f, "{n} channels (1 to {MAX_CHANNELS} are supported)"),
            Self::Rate(r) => write!(f, "{r} Hz ({MIN_RATE} to {MAX_RATE} Hz are supported)"),
        }
    }
}

impl std::error::Error for ConvertError {}

// Bits of a channel mask, as in WAVEFORMATEXTENSIBLE and in FFmpeg.
const FRONT_LEFT: u64 = 1 << 0;
const FRONT_RIGHT: u64 = 1 << 1;
const FRONT_CENTER: u64 = 1 << 2;
const LOW_FREQUENCY: u64 = 1 << 3;
const BACK_LEFT: u64 = 1 << 4;
const BACK_RIGHT: u64 = 1 << 5;
const FRONT_LEFT_OF_CENTER: u64 = 1 << 6;
const FRONT_RIGHT_OF_CENTER: u64 = 1 << 7;
const BACK_CENTER: u64 = 1 << 8;
const SIDE_LEFT: u64 = 1 << 9;
const SIDE_RIGHT: u64 = 1 << 10;

/// The usual layout of `channels` channels, for a source without a usable
/// mask (the defaults of FFmpeg).
fn default_mask(channels: usize) -> u64 {
    const STEREO: u64 = FRONT_LEFT | FRONT_RIGHT;
    match channels {
        1 => FRONT_CENTER,
        2 => STEREO,
        3 => STEREO | LOW_FREQUENCY,
        4 => STEREO | FRONT_CENTER | BACK_CENTER,
        5 => STEREO | FRONT_CENTER | BACK_LEFT | BACK_RIGHT,
        6 => STEREO | FRONT_CENTER | LOW_FREQUENCY | BACK_LEFT | BACK_RIGHT,
        7 => STEREO | FRONT_CENTER | LOW_FREQUENCY | BACK_CENTER | SIDE_LEFT | SIDE_RIGHT,
        _ => {
            STEREO | FRONT_CENTER | LOW_FREQUENCY | BACK_LEFT | BACK_RIGHT | SIDE_LEFT | SIDE_RIGHT
        }
    }
}

/// What the speaker `bit` contributes to the left and the right channel of a
/// stereo downmix. Speakers without a place in it (the LFE, height channels)
/// contribute nothing.
fn stereo_weights(bit: u64) -> (f32, f32) {
    const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match bit {
        FRONT_LEFT => (1.0, 0.0),
        FRONT_RIGHT => (0.0, 1.0),
        FRONT_CENTER => (HALF_POWER, HALF_POWER),
        BACK_LEFT | SIDE_LEFT | FRONT_LEFT_OF_CENTER => (HALF_POWER, 0.0),
        BACK_RIGHT | SIDE_RIGHT | FRONT_RIGHT_OF_CENTER => (0.0, HALF_POWER),
        BACK_CENTER => (0.5, 0.5),
        _ => (0.0, 0.0),
    }
}

/// A fixed matrix from the channels of a source to the channels of a device.
#[derive(Debug, Clone)]
pub struct Mixer {
    ins: usize,
    outs: usize,
    /// `outs` rows of `ins` weights.
    matrix: Vec<f32>,
    identity: bool,
}

impl Mixer {
    /// A mixer from `in_channels` channels laid out as `in_mask` says to
    /// `out_channels` channels. A mask that does not name exactly
    /// `in_channels` speakers (0 included) is replaced by the usual layout of
    /// that many channels, and so is one that names only speakers the
    /// downmix has no place for: nothing would be heard of it.
    ///
    /// # Errors
    ///
    /// [`ConvertError::Channels`] for a count outside `1..=MAX_CHANNELS`.
    pub fn new(
        in_channels: usize,
        in_mask: u64,
        out_channels: usize,
    ) -> Result<Self, ConvertError> {
        for n in [in_channels, out_channels] {
            if !(1..=MAX_CHANNELS).contains(&n) {
                return Err(ConvertError::Channels(n));
            }
        }
        let mut matrix = vec![0.0_f32; in_channels * out_channels];
        if in_channels == out_channels {
            for c in 0..in_channels {
                matrix[c * in_channels + c] = 1.0;
            }
            return Ok(Self {
                ins: in_channels,
                outs: out_channels,
                matrix,
                identity: true,
            });
        }
        let mask = if usize::try_from(in_mask.count_ones()) == Ok(in_channels) {
            in_mask
        } else {
            default_mask(in_channels)
        };
        let weights = |mask: u64| {
            // The speakers of the source in the order of its channels:
            // ascending bits, as both WAVE and FFmpeg's native layouts order
            // them.
            let speakers = (0..u64::BITS)
                .map(|bit| 1_u64 << bit)
                .filter(|bit| mask & bit != 0);
            let mut left = [0.0_f32; MAX_CHANNELS];
            let mut right = [0.0_f32; MAX_CHANNELS];
            for (c, bit) in speakers.enumerate().take(in_channels) {
                (left[c], right[c]) = if in_channels == 1 {
                    // A mono source plays at full level on both sides.
                    (1.0, 1.0)
                } else {
                    stereo_weights(bit)
                };
            }
            (left, right)
        };
        let sum = |row: &[f32; MAX_CHANNELS]| row.iter().sum::<f32>();
        let (mut left, mut right) = weights(mask);
        if sum(&left) + sum(&right) <= 0.0 {
            // Only speakers without a place in the downmix (height channels,
            // say): a mask like that would be complete silence. Sound in the
            // usual layout is the better guess.
            (left, right) = weights(default_mask(in_channels));
        }
        // One scale for both sides, so the image does not shift: a full-scale
        // signal on every channel stays within [-1, 1].
        let scale = 1.0 / sum(&left).max(sum(&right)).max(1.0);
        for c in 0..in_channels {
            if out_channels == 1 {
                matrix[c] = (left[c] + right[c]) * 0.5 * scale;
            } else {
                matrix[c] = left[c] * scale;
                matrix[in_channels + c] = right[c] * scale;
            }
        }
        Ok(Self {
            ins: in_channels,
            outs: out_channels,
            matrix,
            identity: false,
        })
    }

    /// Channels of a frame that goes in.
    #[must_use]
    pub fn in_channels(&self) -> usize {
        self.ins
    }

    /// Channels of a frame that comes out.
    #[must_use]
    pub fn out_channels(&self) -> usize {
        self.outs
    }

    /// Whether the mixer copies its input unchanged.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.identity
    }

    /// Mixes whole frames of `input` into `output` and returns how many: the
    /// smaller of the two in frames. Never allocates.
    pub fn mix(&self, input: &[f32], output: &mut [f32]) -> usize {
        let frames = (input.len() / self.ins).min(output.len() / self.outs);
        if self.identity {
            let samples = frames * self.ins;
            output[..samples].copy_from_slice(&input[..samples]);
            return frames;
        }
        let frames_in = input.chunks_exact(self.ins);
        let frames_out = output.chunks_exact_mut(self.outs);
        for (source, target) in frames_in.zip(frames_out) {
            for (out, row) in target.iter_mut().zip(self.matrix.chunks_exact(self.ins)) {
                *out = source.iter().zip(row).map(|(s, w)| s * w).sum();
            }
        }
        frames
    }
}

/// Most weights a filter table holds (4 MiB). A ratio with more positions
/// between two input frames than fit gets fewer rows and interpolation.
const TABLE_WEIGHTS: u32 = 1 << 20;
/// Rows of an interpolated table at least, whatever the length of the filter.
const MIN_PHASES: u32 = 64;
/// Taps of the filter at a ratio of 1 or above (output rate at least the
/// input rate). Going down, the filter widens with the ratio.
const BASE_TAPS: u32 = 64;
/// Shape of the Kaiser window: about 90 dB of stop-band attenuation.
const KAISER_BETA: f64 = 8.6;
/// The cutoff as a share of the lower Nyquist frequency: room for the
/// transition band of the filter.
const CUTOFF: f64 = 0.96;
/// Frames of input the resampler keeps beyond one filter length.
const BLOCK: usize = 1_024;

/// Modified Bessel function of the first kind, order 0 (power series).
fn bessel_i0(x: f64) -> f64 {
    let quarter = x * x / 4.0;
    let (mut sum, mut term, mut k) = (1.0_f64, 1.0_f64, 1.0_f64);
    while term > sum * 1e-17 {
        term *= quarter / (k * k);
        sum += term;
        k += 1.0;
    }
    sum
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// A streaming sample-rate converter for interleaved `f32`.
#[derive(Debug, Clone)]
pub struct Resampler {
    channels: usize,
    /// One output frame advances the input by `num / den` frames (reduced).
    num: u32,
    den: u32,
    taps: usize,
    /// Rows of the table per input frame: `den` where that fits (every
    /// position has its own row), fewer otherwise.
    phases: u32,
    /// `phases + 1` rows of `taps` weights.
    table: Vec<f32>,
    /// The weights of the output frame being computed.
    weights: Vec<f32>,
    /// Input not fully used yet, `capacity` frames at most.
    pending: Vec<f32>,
    capacity: usize,
    /// Frames in `pending`.
    len: usize,
    /// First frame in `pending` under the filter of the next output frame.
    pos: usize,
    /// Position between two input frames, in `0..den`.
    frac: u32,
    /// Frames of silence [`drain`](Self::drain) still has to feed.
    tail: usize,
}

impl Resampler {
    /// A converter for `channels` channels from `in_rate` to `out_rate`.
    /// Everything it will ever need is allocated here.
    ///
    /// # Errors
    ///
    /// [`ConvertError`] for a channel count or a rate outside the limits.
    pub fn new(channels: usize, in_rate: u32, out_rate: u32) -> Result<Self, ConvertError> {
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(ConvertError::Channels(channels));
        }
        for rate in [in_rate, out_rate] {
            if !(MIN_RATE..=MAX_RATE).contains(&rate) {
                return Err(ConvertError::Rate(rate));
            }
        }
        let common = gcd(in_rate, out_rate);
        let (num, den) = (in_rate / common, out_rate / common);
        // Going down, the cutoff drops to the output's Nyquist frequency and
        // the filter gets longer by the same factor.
        let stretch = num.div_ceil(den);
        let taps = BASE_TAPS * stretch;
        let cutoff = CUTOFF * (f64::from(den) / f64::from(num)).min(1.0);
        let half = f64::from(taps / 2);
        let i0_beta = bessel_i0(KAISER_BETA);
        let phases = if den <= TABLE_WEIGHTS / taps {
            den
        } else {
            (TABLE_WEIGHTS / taps).max(MIN_PHASES)
        };
        let mut table = Vec::with_capacity((phases as usize + 1) * taps as usize);
        let mut row = vec![0.0_f64; taps as usize];
        for phase in 0..=phases {
            let shift = f64::from(phase) / f64::from(phases);
            for (tap, weight) in (0..taps).zip(row.iter_mut()) {
                // Distance of this tap from the output position, in input
                // frames: the taps reach from -(taps/2 - 1) to taps/2.
                let distance = f64::from(tap) - (half - 1.0) - shift;
                let x = distance / half;
                let window = if x.abs() < 1.0 {
                    bessel_i0(KAISER_BETA * (1.0 - x * x).sqrt()) / i0_beta
                } else {
                    0.0
                };
                let angle = std::f64::consts::PI * cutoff * distance;
                let sinc = if angle.abs() < 1e-12 {
                    1.0
                } else {
                    angle.sin() / angle
                };
                *weight = cutoff * sinc * window;
            }
            // Unity gain at DC in every phase: no ripple on a constant.
            let sum: f64 = row.iter().sum();
            // The table is f32 like the samples; the loss is the point.
            #[allow(clippy::cast_possible_truncation)]
            table.extend(row.iter().map(|w| (w / sum) as f32));
        }
        let taps = taps as usize;
        let capacity = taps + BLOCK;
        let mut resampler = Self {
            channels,
            num,
            den,
            taps,
            phases,
            table,
            weights: vec![0.0; taps],
            pending: vec![0.0; capacity * channels],
            capacity,
            len: 0,
            pos: 0,
            frac: 0,
            tail: 0,
        };
        resampler.reset();
        Ok(resampler)
    }

    /// Forgets everything fed so far: the next input frame is time 0 again.
    /// For a seek. Never allocates.
    pub fn reset(&mut self) {
        // Silence before the first frame, so the centred filter has a past.
        let lead = self.taps / 2 - 1;
        self.pending[..lead * self.channels].fill(0.0);
        self.len = lead;
        self.pos = 0;
        self.frac = 0;
        self.tail = self.taps / 2;
    }

    /// Channels of a frame.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Whether input and output rate are the same; the converter then copies.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.num == self.den
    }

    /// Input frames the filter looks ahead: the output lags the input by this
    /// many frames in arrival (not in time), until [`drain`](Self::drain).
    #[must_use]
    pub fn lookahead_frames(&self) -> usize {
        if self.is_identity() { 0 } else { self.taps / 2 }
    }

    /// Converts whole frames from `input` into `output` until one of them is
    /// used up, and returns the frames `(consumed, produced)`. Call again with
    /// the rest. Never allocates.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) -> (usize, usize) {
        if self.is_identity() {
            let frames = (input.len() / self.channels).min(output.len() / self.channels);
            let samples = frames * self.channels;
            output[..samples].copy_from_slice(&input[..samples]);
            return (frames, frames);
        }
        self.pump(Some(input), input.len() / self.channels, output)
    }

    /// Writes the frames that are still inside the filter at the end of a
    /// track, and returns how many. Call until [`is_drained`](Self::is_drained);
    /// after that only [`reset`](Self::reset) makes the converter usable
    /// again. Never allocates.
    pub fn drain(&mut self, output: &mut [f32]) -> usize {
        if self.is_identity() {
            return 0;
        }
        let (fed, produced) = self.pump(None, self.tail, output);
        self.tail -= fed;
        produced
    }

    /// Whether [`drain`](Self::drain) has written everything.
    #[must_use]
    pub fn is_drained(&self) -> bool {
        self.is_identity() || (self.tail == 0 && self.pos + self.taps > self.len)
    }

    /// The loop of `process` and `drain`: `input` or, without one, silence.
    fn pump(
        &mut self,
        input: Option<&[f32]>,
        in_frames: usize,
        output: &mut [f32],
    ) -> (usize, usize) {
        let channels = self.channels;
        let out_frames = output.len() / channels;
        let (mut consumed, mut produced) = (0, 0);
        loop {
            while produced < out_frames && self.pos + self.taps <= self.len {
                self.emit(&mut output[produced * channels..(produced + 1) * channels]);
                produced += 1;
            }
            if produced == out_frames || consumed == in_frames {
                break;
            }
            // Out of input under the filter: drop what is used, take more.
            // `pos` never passes `len`: one output frame advances it by at
            // most ceil(num / den) frames, and the filter is longer.
            if self.pos > 0 {
                self.pending
                    .copy_within(self.pos * channels..self.len * channels, 0);
                self.len -= self.pos;
                self.pos = 0;
            }
            // Never 0: here `len < taps < capacity`.
            let frames = (self.capacity - self.len).min(in_frames - consumed);
            let target = &mut self.pending[self.len * channels..(self.len + frames) * channels];
            match input {
                Some(input) => target
                    .copy_from_slice(&input[consumed * channels..(consumed + frames) * channels]),
                None => target.fill(0.0),
            }
            self.len += frames;
            consumed += frames;
        }
        (consumed, produced)
    }

    /// One output frame from the input at `pos`, then one step forward.
    fn emit(&mut self, frame: &mut [f32]) {
        let scaled = u64::from(self.frac) * u64::from(self.phases);
        let den = u64::from(self.den);
        // Below `phases`, because `frac < den`.
        #[allow(clippy::cast_possible_truncation)]
        let phase = (scaled / den) as usize;
        // A weight in [0, 1) for the filter, not a time: both operands are
        // below 2^24 (`den <= MAX_RATE`), so they are exact in f32. With a
        // row per position (`phases == den`) it is 0.
        #[allow(clippy::cast_precision_loss)]
        let blend = (scaled % den) as f32 / self.den as f32;
        let here = &self.table[phase * self.taps..(phase + 1) * self.taps];
        let next = &self.table[(phase + 1) * self.taps..(phase + 2) * self.taps];
        for (weight, (a, b)) in self.weights.iter_mut().zip(here.iter().zip(next)) {
            *weight = a + (b - a) * blend;
        }
        let window =
            &self.pending[self.pos * self.channels..(self.pos + self.taps) * self.channels];
        frame.fill(0.0);
        for (input, weight) in window.chunks_exact(self.channels).zip(&self.weights) {
            for (out, sample) in frame.iter_mut().zip(input) {
                *out += sample * weight;
            }
        }
        self.frac += self.num;
        self.pos += (self.frac / self.den) as usize;
        self.frac %= self.den;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEREO: u64 = FRONT_LEFT | FRONT_RIGHT;
    const SURROUND_51: u64 = STEREO | FRONT_CENTER | LOW_FREQUENCY | BACK_LEFT | BACK_RIGHT;

    fn close(a: f32, b: f32, tolerance: f32) -> bool {
        (a - b).abs() <= tolerance
    }

    /// `frames` frames of a sine of `hz` at `rate`, one channel.
    fn sine(hz: u32, rate: u32, frames: u32) -> Vec<f32> {
        (0..frames)
            .map(|n| {
                let turns = f64::from(n) * f64::from(hz) / f64::from(rate);
                #[allow(clippy::cast_possible_truncation)]
                let sample = (turns * std::f64::consts::TAU).sin() as f32;
                sample
            })
            .collect()
    }

    /// Everything the converter makes of `input`, fed in parts of `chunk`
    /// frames into an output of `out_chunk` frames, drained at the end.
    fn convert(
        resampler: &mut Resampler,
        input: &[f32],
        chunk: usize,
        out_chunk: usize,
    ) -> Vec<f32> {
        let channels = resampler.channels();
        let mut all = Vec::new();
        let mut out = vec![0.0_f32; out_chunk * channels];
        for part in input.chunks(chunk * channels) {
            let mut rest = part;
            while !rest.is_empty() {
                let (consumed, produced) = resampler.process(rest, &mut out);
                all.extend_from_slice(&out[..produced * channels]);
                rest = &rest[consumed * channels..];
            }
        }
        while !resampler.is_drained() {
            let produced = resampler.drain(&mut out);
            all.extend_from_slice(&out[..produced * channels]);
        }
        all
    }

    fn rms(samples: &[f32]) -> f64 {
        let sum: f64 = samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
        (sum / f64::from(u32::try_from(samples.len()).unwrap())).sqrt()
    }

    #[test]
    fn counts_and_rates_outside_the_limits_are_refused() {
        assert_eq!(Mixer::new(0, 0, 2).unwrap_err(), ConvertError::Channels(0));
        assert_eq!(Mixer::new(2, 0, 9).unwrap_err(), ConvertError::Channels(9));
        assert_eq!(
            Resampler::new(9, 48_000, 48_000).unwrap_err(),
            ConvertError::Channels(9)
        );
        assert_eq!(
            Resampler::new(2, 7_999, 48_000).unwrap_err(),
            ConvertError::Rate(7_999)
        );
        assert_eq!(
            Resampler::new(2, 48_000, 384_001).unwrap_err(),
            ConvertError::Rate(384_001)
        );
        assert!(Resampler::new(8, 8_000, 384_000).is_ok());
    }

    #[test]
    fn the_same_channels_pass_through_unchanged() {
        let mixer = Mixer::new(6, SURROUND_51, 6).unwrap();
        assert!(mixer.is_identity());
        let input: Vec<f32> = (0_u8..12).map(|n| f32::from(n) / 16.0).collect();
        let mut out = [0.0_f32; 12];
        assert_eq!(mixer.mix(&input, &mut out), 2);
        assert_eq!(out.as_slice(), input.as_slice());
    }

    #[test]
    fn mono_plays_on_both_sides_at_full_level() {
        let mixer = Mixer::new(1, 0, 2).unwrap();
        let mut out = [0.0_f32; 6];
        assert_eq!(mixer.mix(&[0.5, -0.25, 1.0], &mut out), 3);
        assert_eq!(out, [0.5, 0.5, -0.25, -0.25, 1.0, 1.0]);
    }

    #[test]
    fn stereo_becomes_mono_as_the_mean() {
        let mixer = Mixer::new(2, STEREO, 1).unwrap();
        let mut out = [0.0_f32; 2];
        assert_eq!(mixer.mix(&[1.0, 0.0, 0.5, -0.5], &mut out), 2);
        assert_eq!(out, [0.5, 0.0]);
    }

    #[test]
    fn surround_folds_down_without_the_lfe_and_cannot_clip() {
        let mixer = Mixer::new(6, SURROUND_51, 2).unwrap();
        let scale = 1.0 / (1.0 + 2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let mut out = [0.0_f32; 2];
        // Front left only: left only.
        mixer.mix(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0], &mut out);
        assert!(close(out[0], scale, 1e-6) && out[1] == 0.0, "{out:?}");
        // The centre: both sides, 3 dB down.
        mixer.mix(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0], &mut out);
        let centre = scale * std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            close(out[0], centre, 1e-6) && close(out[1], centre, 1e-6),
            "{out:?}"
        );
        // The LFE: nowhere.
        mixer.mix(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0], &mut out);
        assert_eq!(out, [0.0, 0.0]);
        // Back right: right only.
        mixer.mix(&[0.0, 0.0, 0.0, 0.0, 0.0, 1.0], &mut out);
        assert!(out[0] == 0.0 && close(out[1], centre, 1e-6), "{out:?}");
        // Full scale everywhere stays within full scale.
        mixer.mix(&[1.0; 6], &mut out);
        assert!(out.iter().all(|s| *s <= 1.0 && *s > 0.99), "{out:?}");
    }

    #[test]
    fn a_mask_that_does_not_fit_the_count_falls_back_to_the_usual_layout() {
        let with_mask = Mixer::new(6, SURROUND_51, 2).unwrap();
        for mask in [0, STEREO, u64::MAX] {
            let fallback = Mixer::new(6, mask, 2).unwrap();
            assert_eq!(fallback.matrix, with_mask.matrix, "mask {mask:#x}");
        }
    }

    /// Two channels that are both height speakers: every weight would be 0.
    #[test]
    fn a_mask_without_a_speaker_of_the_downmix_is_no_silence() {
        const TOP_BACK: u64 = 0x6000_0000;
        let usual = Mixer::new(2, STEREO, 1).unwrap();
        let odd = Mixer::new(2, TOP_BACK, 1).unwrap();
        assert_eq!(odd.matrix, usual.matrix);
        let mut out = [9.0_f32; 1];
        odd.mix(&[0.5, 0.5], &mut out);
        assert!(close(out[0], 0.5, 1e-6), "{out:?}");
        // Three such channels to stereo: the usual three, not nothing.
        let three = Mixer::new(3, TOP_BACK | (1 << 28), 2).unwrap();
        assert_eq!(three.matrix, Mixer::new(3, 0, 2).unwrap().matrix);
        assert!(three.matrix.iter().any(|w| *w > 0.0));
    }

    #[test]
    fn a_wider_device_gets_the_downmix_in_front_and_silence_behind() {
        let mixer = Mixer::new(2, STEREO, 6).unwrap();
        let mut out = [9.0_f32; 12];
        assert_eq!(mixer.mix(&[0.5, -0.5, 0.25, 0.75], &mut out), 2);
        assert_eq!(
            out,
            [
                0.5, -0.5, 0.0, 0.0, 0.0, 0.0, 0.25, 0.75, 0.0, 0.0, 0.0, 0.0
            ]
        );
    }

    #[test]
    fn the_mixer_stops_at_the_shorter_side() {
        let mixer = Mixer::new(2, STEREO, 1).unwrap();
        let mut out = [7.0_f32; 3];
        // Five samples are two whole frames.
        assert_eq!(mixer.mix(&[1.0; 5], &mut out), 2);
        assert_eq!(out, [1.0, 1.0, 7.0]);
        assert_eq!(mixer.mix(&[1.0; 10], &mut out[..1]), 1);
    }

    #[test]
    fn the_same_rate_copies() {
        let mut resampler = Resampler::new(2, 48_000, 48_000).unwrap();
        assert!(resampler.is_identity() && resampler.is_drained());
        assert_eq!(resampler.lookahead_frames(), 0);
        let input: Vec<f32> = (0_u8..20).map(|n| f32::from(n) / 32.0).collect();
        let mut out = [0.0_f32; 12];
        assert_eq!(resampler.process(&input, &mut out), (6, 6));
        assert_eq!(out.as_slice(), &input[..12]);
        assert_eq!(resampler.drain(&mut out), 0);
    }

    #[test]
    fn a_sine_comes_out_as_the_same_sine_without_delay() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (8_000, 48_000),
            (44_100, 47_999),
        ] {
            // A pair of rates whose ratio is too large for a row per position
            // (47 999 of them) is interpolated and a little less exact.
            let tolerance = if to == 47_999 { 2e-4 } else { 2e-5 };
            let mut resampler = Resampler::new(1, from, to).unwrap();
            let input = sine(1_000, from, from);
            let output = convert(&mut resampler, &input, 4_096, 4_096);
            let expected = sine(1_000, to, to);
            assert_eq!(output.len(), expected.len(), "{from} -> {to}");
            // Away from the ends, where the filter sees the silence around:
            // its length in input frames, counted in output frames.
            let edge = 2 * resampler.taps * to.div_ceil(from) as usize;
            let worst = output[edge..output.len() - edge]
                .iter()
                .zip(&expected[edge..])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0_f32, f32::max);
            assert!(worst < tolerance, "{from} -> {to}: off by {worst}");
        }
    }

    #[test]
    fn the_frame_count_is_exact_however_the_input_is_cut() {
        // 2 s at 44.1 kHz, two channels with different content.
        let left = sine(440, 44_100, 88_200);
        let right = sine(3_000, 44_100, 88_200);
        let input: Vec<f32> = left
            .iter()
            .zip(&right)
            .flat_map(|(l, r)| [*l, *r])
            .collect();
        let mut resampler = Resampler::new(2, 44_100, 48_000).unwrap();
        let whole = convert(&mut resampler, &input, 88_200, 96_000);
        assert_eq!(whole.len(), 96_000 * 2);
        // The channels do not leak into each other.
        let edge = 2 * resampler.taps;
        let (frames, _) = whole.as_chunks::<2>();
        for (n, frame) in frames.iter().enumerate().skip(edge).take(90_000) {
            let n = u32::try_from(n).unwrap();
            let at = |hz: u32| {
                let turns = f64::from(n) * f64::from(hz) / 48_000.0;
                (turns * std::f64::consts::TAU).sin()
            };
            assert!((f64::from(frame[0]) - at(440)).abs() < 1e-4, "left at {n}");
            assert!(
                (f64::from(frame[1]) - at(3_000)).abs() < 1e-4,
                "right at {n}"
            );
        }
        for (chunk, out_chunk) in [(1, 1), (7, 3), (1_000, 17), (1_024, 4_800), (5_000, 1)] {
            resampler.reset();
            let cut = convert(&mut resampler, &input, chunk, out_chunk);
            assert!(
                cut == whole,
                "{chunk} frames in, {out_chunk} out: not bit-exact"
            );
        }
    }

    #[test]
    fn two_minutes_have_the_exact_number_of_frames() {
        // Fed block by block as a feeder does; the content does not matter.
        let block = vec![0.0_f32; 4_410];
        let mut out = vec![0.0_f32; 4_800];
        let mut resampler = Resampler::new(1, 44_100, 48_000).unwrap();
        let mut produced = 0_u64;
        for _ in 0..1_200 {
            let mut rest = block.as_slice();
            while !rest.is_empty() {
                let (consumed, made) = resampler.process(rest, &mut out);
                rest = &rest[consumed..];
                produced += u64::try_from(made).unwrap();
            }
        }
        // Before the end of the track the output is behind by the look-ahead
        // of the filter and never more.
        let behind = 120 * 48_000 - produced;
        assert!(behind <= 36, "{behind} frames behind");
        while !resampler.is_drained() {
            produced += u64::try_from(resampler.drain(&mut out)).unwrap();
        }
        assert_eq!(produced, 120 * 48_000);
    }

    #[test]
    fn an_odd_length_rounds_the_frame_count_up() {
        // 1 001 frames at 48 kHz are 919.67 frames at 44.1 kHz: the last
        // output frame at input time 1000.27 > 1000 does not exist.
        let mut resampler = Resampler::new(1, 48_000, 44_100).unwrap();
        let output = convert(&mut resampler, &vec![0.25; 1_001], 100, 100);
        assert_eq!(output.len(), 920);
        resampler.reset();
        let output = convert(&mut resampler, &[0.25], 1, 8);
        assert_eq!(output.len(), 1);
    }

    #[test]
    fn a_constant_stays_that_constant() {
        let mut resampler = Resampler::new(1, 44_100, 48_000).unwrap();
        let output = convert(&mut resampler, &vec![0.5; 8_820], 512, 512);
        let edge = 2 * resampler.taps;
        for sample in &output[edge..output.len() - edge] {
            assert!(close(*sample, 0.5, 1e-5), "{sample}");
        }
    }

    #[test]
    fn going_down_removes_what_the_lower_rate_cannot_carry() {
        // 30 kHz does not exist at 48 kHz: without the filter it would fold
        // down to 18 kHz at full level.
        let mut resampler = Resampler::new(1, 96_000, 48_000).unwrap();
        let output = convert(&mut resampler, &sine(30_000, 96_000, 96_000), 4_096, 4_096);
        let level = rms(&output[1_000..47_000]);
        assert!(level < 1e-4, "an alias at {level}");
        // What it can carry stays: 10 kHz at full level.
        resampler.reset();
        let output = convert(&mut resampler, &sine(10_000, 96_000, 96_000), 4_096, 4_096);
        let level = rms(&output[1_000..47_000]);
        assert!(
            (level - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-3,
            "{level}"
        );
    }

    #[test]
    fn going_up_keeps_the_top_of_the_audible_band() {
        let mut resampler = Resampler::new(1, 44_100, 48_000).unwrap();
        let output = convert(&mut resampler, &sine(18_000, 44_100, 44_100), 4_096, 4_096);
        // Sample by sample, not just the level: the phase is right too.
        let expected = sine(18_000, 48_000, 48_000);
        let worst = output[1_000..47_000]
            .iter()
            .zip(&expected[1_000..])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(worst < 1e-3, "18 kHz off by {worst}");
        let level = rms(&output[1_000..47_000]);
        assert!(
            (level - std::f64::consts::FRAC_1_SQRT_2).abs() < 2e-3,
            "{level}"
        );
    }

    #[test]
    fn a_reset_starts_at_time_zero_again() {
        let input = sine(1_000, 44_100, 4_410);
        let mut resampler = Resampler::new(1, 44_100, 48_000).unwrap();
        let first = convert(&mut resampler, &input, 300, 300);
        // Half a track, then a seek: nothing of it may leak into the next.
        let mut out = vec![0.0_f32; 1_000];
        resampler.reset();
        resampler.process(&[0.9; 777], &mut out);
        resampler.reset();
        let second = convert(&mut resampler, &input, 300, 300);
        assert!(first == second);
    }

    #[test]
    fn the_extreme_ratios_run() {
        let mut down = Resampler::new(1, 384_000, 8_000).unwrap();
        let output = convert(&mut down, &vec![0.5; 38_400], 4_096, 64);
        assert_eq!(output.len(), 800);
        assert!(close(output[400], 0.5, 1e-4), "{}", output[400]);
        let mut up = Resampler::new(1, 8_000, 384_000).unwrap();
        let output = convert(&mut up, &vec![0.5; 800], 64, 4_096);
        assert_eq!(output.len(), 38_400);
        assert!(close(output[19_200], 0.5, 1e-4), "{}", output[19_200]);
    }
}
