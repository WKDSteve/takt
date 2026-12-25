// SPDX-License-Identifier: GPL-3.0-or-later
//! The sound of a file on its way to the device: decoded blocks in, the ring
//! of the output on its timeline out.
//!
//! A [`Feed`] is the feeding side of a gated ring (`takt_audio::Gate`). It
//! converts every block to the channels and the rate of the device, puts it
//! at its place in time and starts and stops the sound at known positions:
//!
//! - **A start** ([`Feed::begin`], after an open, a jump or a change of
//!   track): the gate is closed and the ring emptied, the sound from the
//!   target is written, the gate opened. [`Feed::tick`] then says at which
//!   device position the first frame plays; the media clock is released
//!   there (`SeekableClock::release_at`), so the picture and the sound start
//!   together. A caller whose first picture is still being decoded keeps the
//!   gate closed until it is there ([`Feed::wait_for_picture`]).
//! - **The place of a block**: frame 0 of the ring is the target of the
//!   start. A block that begins later than the sound before it ended gets
//!   silence in front, one that begins earlier loses its beginning. So a
//!   hole in the file or a decoder that dropped a packet moves nothing after
//!   it.
//! - **A pause** closes the gate, which drops what the ring holds. The feed
//!   keeps the last [`HISTORY_FRAMES`] it wrote and writes them again from
//!   the paused position on ([`Feed::resume`]); nothing is decoded twice.
//! - **The end** of the track closes the gate once the ring has played out,
//!   so that the device does not count every buffer after it as an underrun.
//!
//! Nothing here runs on the audio thread, and nothing waits: the caller
//! calls [`Feed::tick`] every few milliseconds and hands over blocks while
//! [`Feed::wants`] says so. A device whose callback does not run would keep
//! a start waiting forever; after [`GATE_WAIT`] the feed gives up
//! ([`Tick::Stalled`]): that device sets no clock either, so the caller
//! replaces the sound path.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use takt_audio::convert::{Mixer, Resampler};
use takt_audio::{Gate, Producer};
use takt_core::{Rational, Timestamp};
use takt_decode::AudioBlock;

/// Frames in the ring before the gate opens: 50 ms at 48 kHz.
const PREROLL_FRAMES: u64 = 2_400;
/// How long a start waits for that much sound before it opens with less.
const PREROLL_WAIT: Duration = Duration::from_millis(250);
/// How long a start waits for the first picture before the sound plays
/// without it: a decoder that takes longer than this is too slow for the film.
pub const PICTURE_WAIT: Duration = Duration::from_secs(1);
/// How long a start waits for the callback of the device.
pub const GATE_WAIT: Duration = Duration::from_millis(500);
/// Frames of written sound the feed keeps for a resume: 1.5 s at 48 kHz.
pub const HISTORY_FRAMES: usize = 72_000;
/// Converted frames waiting for room in the ring above which no block is
/// asked for.
const STAGED_FRAMES: usize = 4_800;
/// A block within this of its place is taken as in its place: the times of a
/// block are whole ticks of its container (1 ms in Matroska).
const IN_PLACE_NANOS: i64 = 10_000_000;
/// Silence put in front of one block at most; a longer hole closes over
/// several blocks.
const MAX_GAP_NANOS: i64 = 1_000_000_000;
/// Changes of format a start may see. Building a converter for an odd pair
/// of rates takes tens of milliseconds; a stream that changes with every
/// block is damaged and stays silent.
const MAX_REBUILDS: u32 = 8;
/// Frames converted in one step.
const STEP_FRAMES: usize = 1_024;

const NANOS: i128 = 1_000_000_000;

/// What [`Feed::tick`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// Nothing to tell.
    Idle,
    /// A start is on its way: the media clock stays held.
    Waiting,
    /// The first frame of the start plays at this device position (frames
    /// handed to the device, the latency taken off): release the clock there.
    Started(u64),
    /// The device did not answer in [`GATE_WAIT`]: it plays nothing and sets no
    /// clock. The caller builds a new sound path.
    Stalled,
}

/// What a feed did to keep the sound in its place, for the diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedStats {
    /// Frames of silence written where the track had none (source frames).
    pub gap_frames: u64,
    /// Frames thrown away because their place was taken or had passed.
    pub dropped_frames: u64,
    /// Blocks thrown away because no converter could be built for them.
    pub unconverted_blocks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// No timeline: the gate is closed.
    Stopped,
    /// Closed, waiting for the callback to empty the ring.
    Flushing(Instant),
    /// Writing the first sound of a start.
    Filling(Instant),
    /// Open, waiting for the callback to say where the sound began.
    Opening(Instant),
    Playing,
    Paused,
}

/// The format of the blocks the converter is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Format {
    rate: u32,
    channels: u8,
    mask: u64,
}

struct Convert {
    format: Format,
    mixer: Mixer,
    resampler: Resampler,
}

/// The feeding side of the ring of the device (see the module text).
pub struct Feed {
    tx: Producer,
    gate: Arc<Gate>,
    /// Frames per second of the device.
    rate: u32,
    /// Channels of the ring.
    channels: usize,
    state: State,
    convert: Option<Convert>,
    rebuilds: u32,
    /// The media time of frame 0 of the ring, in nanoseconds.
    origin: i64,
    /// The media time the source frames are counted from, and how many came
    /// since: where the next block belongs.
    base: i64,
    fed: u64,
    /// No block came since the start.
    first: bool,
    /// Converted frames that wait for room in the ring.
    staged: VecDeque<f32>,
    /// Frames to throw away before anything is staged: their place has passed.
    late: u64,
    /// The last frames written to the ring, for a resume.
    history: VecDeque<f32>,
    /// Frames written to the ring since frame 0.
    written: u64,
    ended: bool,
    /// The start waits for the first picture ([`Feed::wait_for_picture`]).
    pictureless: bool,
    stats: FeedStats,
    // Scratch for one step of the conversion.
    mixed: Vec<f32>,
    out: Vec<f32>,
}

fn nanos_of(time: Timestamp) -> i64 {
    time.rescale(Rational::NANOS).map_or(0, Timestamp::ticks)
}

/// `nanos` as frames at `rate`, rounded down; 0 for a time before zero.
fn frames_in(nanos: i64, rate: u32) -> u64 {
    let frames = i128::from(nanos.max(0)) * i128::from(rate) / NANOS;
    u64::try_from(frames).unwrap_or(u64::MAX)
}

/// `frames` at `rate` as nanoseconds, rounded down.
fn nanos_in(frames: u64, rate: u32) -> i64 {
    let nanos = i128::from(frames) * NANOS / i128::from(rate.max(1));
    i64::try_from(nanos).unwrap_or(i64::MAX)
}

impl Feed {
    /// A feed for the ring `tx` of a device at `rate` frames per second,
    /// behind `gate`. Nothing plays until [`begin`](Self::begin).
    #[must_use]
    pub fn new(tx: Producer, gate: Arc<Gate>, rate: u32) -> Self {
        let channels = tx.channels();
        Self {
            tx,
            gate,
            rate,
            channels,
            state: State::Stopped,
            convert: None,
            rebuilds: 0,
            origin: 0,
            base: 0,
            fed: 0,
            first: true,
            staged: VecDeque::new(),
            late: 0,
            history: VecDeque::with_capacity(HISTORY_FRAMES * channels),
            written: 0,
            ended: false,
            pictureless: false,
            stats: FeedStats::default(),
            mixed: vec![0.0; STEP_FRAMES * channels],
            out: vec![0.0; STEP_FRAMES * channels],
        }
    }

    /// Starts the sound anew at the media time `at`: what was on its way is
    /// dropped, the blocks that come next are placed from `at` on.
    pub fn begin(&mut self, at: Timestamp, now: Instant) {
        self.gate.close();
        self.staged.clear();
        self.history.clear();
        self.written = 0;
        self.late = 0;
        self.ended = false;
        self.pictureless = false;
        self.first = true;
        self.rebuilds = 0;
        self.origin = nanos_of(at);
        self.base = self.origin;
        self.fed = 0;
        if let Some(convert) = &mut self.convert {
            convert.resampler.reset();
        }
        self.state = State::Flushing(now);
    }

    /// Keeps the start that [`begin`](Self::begin) set off from playing until
    /// [`picture_ready`](Self::picture_ready), at most [`PICTURE_WAIT`] from
    /// the first sound on. The sound is written meanwhile.
    pub fn wait_for_picture(&mut self) {
        self.pictureless = true;
    }

    /// The first picture is there: the sound may start.
    pub fn picture_ready(&mut self) {
        self.pictureless = false;
    }

    /// Ends the sound: the gate closes, nothing plays until the next
    /// [`begin`](Self::begin).
    pub fn stop(&mut self) {
        self.gate.close();
        self.staged.clear();
        self.history.clear();
        self.ended = true;
        self.state = State::Stopped;
    }

    /// Whether a start is on its way: the media clock is to stay held.
    #[cfg(test)]
    #[must_use]
    pub const fn is_starting(&self) -> bool {
        matches!(
            self.state,
            State::Flushing(_) | State::Filling(_) | State::Opening(_)
        )
    }

    /// Whether the feed takes another block now.
    #[must_use]
    pub fn wants(&self) -> bool {
        !self.ended
            && !matches!(self.state, State::Stopped | State::Paused)
            && self.staged.len() < STAGED_FRAMES * self.channels
    }

    /// What the feed did to keep the sound in its place.
    #[must_use]
    pub const fn stats(&self) -> FeedStats {
        self.stats
    }

    /// Takes the next block of the track. Its time is on the timeline of the
    /// pictures; a block without one follows the block before it.
    pub fn push(&mut self, block: &AudioBlock) {
        let channels = usize::from(block.channels);
        if channels == 0 || self.ended || self.state == State::Stopped {
            return;
        }
        let format = Format {
            rate: block.rate,
            channels: block.channels,
            mask: block.channel_mask,
        };
        if self.convert.as_ref().map(|c| c.format) != Some(format) && !self.rebuild(format) {
            self.stats.unconverted_blocks += 1;
            return;
        }
        let mut samples = block.samples.as_slice();
        let expected = self.base.saturating_add(nanos_in(self.fed, block.rate));
        if let Some(pts) = block.pts {
            // The first block is put exactly where it belongs: it is what the picture
            // starts with. Later ones only when they are off by more than their times
            // are exact.
            let off = nanos_of(pts).saturating_sub(expected);
            let exact = if self.first { 0 } else { IN_PLACE_NANOS };
            if off > exact {
                let gap = frames_in(off.min(MAX_GAP_NANOS), block.rate);
                self.silence(gap);
                self.stats.gap_frames += gap;
            } else if off < -exact {
                let over = frames_in(off.saturating_neg(), block.rate);
                let cut = usize::try_from(over)
                    .unwrap_or(usize::MAX)
                    .min(samples.len() / channels);
                samples = &samples[cut * channels..];
                self.stats.dropped_frames += cut as u64;
            }
        }
        self.first = false;
        self.fed += (samples.len() / channels) as u64;
        self.convert(Some(samples));
    }

    /// The track has no more blocks: what the converter still holds is
    /// written, and the gate closes when the ring has played out.
    pub fn end(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.convert(None);
    }

    /// A converter for `format`, when one may and can be built.
    fn rebuild(&mut self, format: Format) -> bool {
        let before = self.convert.take();
        if self.rebuilds >= MAX_REBUILDS {
            return false;
        }
        self.rebuilds += 1;
        // The time goes on where the old format left it.
        if let Some(before) = &before {
            self.base = self
                .base
                .saturating_add(nanos_in(self.fed, before.format.rate));
            self.fed = 0;
        }
        let Ok(mixer) = Mixer::new(usize::from(format.channels), format.mask, self.channels) else {
            return false;
        };
        // The same rates: the filter is the costly part, keep it.
        let resampler = match before {
            Some(before) if before.format.rate == format.rate => Ok(before.resampler),
            _ => Resampler::new(self.channels, format.rate, self.rate),
        };
        let Ok(resampler) = resampler else {
            return false;
        };
        self.convert = Some(Convert {
            format,
            mixer,
            resampler,
        });
        true
    }

    /// Feeds `frames` frames of silence at the rate of the source.
    fn silence(&mut self, frames: u64) {
        let Some(convert) = &mut self.convert else {
            return;
        };
        self.fed += frames;
        let mut left = usize::try_from(frames).unwrap_or(usize::MAX);
        self.mixed.fill(0.0);
        while left > 0 {
            let step = left.min(STEP_FRAMES);
            let mut input = &self.mixed[..step * self.channels];
            while !input.is_empty() {
                let (used, made) = convert.resampler.process(input, &mut self.out);
                input = &input[used * self.channels..];
                Self::stage(
                    &mut self.staged,
                    &mut self.late,
                    &mut self.stats,
                    &self.out[..made * self.channels],
                    self.channels,
                );
                if used == 0 && made == 0 {
                    break;
                }
            }
            left -= step;
        }
    }

    /// Converts `samples` of the source (or, without them, what the converter
    /// still holds) and stages the result.
    fn convert(&mut self, samples: Option<&[f32]>) {
        let Some(convert) = &mut self.convert else {
            return;
        };
        let Some(mut samples) = samples else {
            while !convert.resampler.is_drained() {
                let made = convert.resampler.drain(&mut self.out);
                Self::stage(
                    &mut self.staged,
                    &mut self.late,
                    &mut self.stats,
                    &self.out[..made * self.channels],
                    self.channels,
                );
                if made == 0 {
                    break;
                }
            }
            return;
        };
        let ins = convert.mixer.in_channels();
        while samples.len() >= ins {
            let frames = convert.mixer.mix(samples, &mut self.mixed);
            samples = &samples[frames * ins..];
            let mut input = &self.mixed[..frames * self.channels];
            while !input.is_empty() {
                let (used, made) = convert.resampler.process(input, &mut self.out);
                input = &input[used * self.channels..];
                Self::stage(
                    &mut self.staged,
                    &mut self.late,
                    &mut self.stats,
                    &self.out[..made * self.channels],
                    self.channels,
                );
                if used == 0 && made == 0 {
                    break;
                }
            }
            if frames == 0 {
                break;
            }
        }
    }

    /// Puts converted frames in the queue for the ring, less the ones whose
    /// place has passed.
    fn stage(
        staged: &mut VecDeque<f32>,
        late: &mut u64,
        stats: &mut FeedStats,
        frames: &[f32],
        channels: usize,
    ) {
        let have = (frames.len() / channels) as u64;
        let cut = have.min(*late);
        *late -= cut;
        stats.dropped_frames += cut;
        let cut = usize::try_from(cut).unwrap_or(usize::MAX);
        staged.extend(&frames[cut * channels..]);
    }

    /// Moves staged frames into the ring, as many as it takes, and keeps
    /// them for a resume.
    fn write(&mut self) {
        let free = self.tx.free_frames() * self.channels;
        let mut left = free.min(self.staged.len());
        while left > 0 {
            let step = left.min(self.out.len());
            for (slot, sample) in self.out.iter_mut().zip(self.staged.drain(..step)) {
                *slot = sample;
            }
            let pushed = self.tx.push(&self.out[..step]) * self.channels;
            self.history.extend(&self.out[..pushed]);
            self.written += (pushed / self.channels) as u64;
            if pushed < step {
                // The ring took less than it said it would: back in front, in order.
                for sample in self.out[pushed..step].iter().rev() {
                    self.staged.push_front(*sample);
                }
                break;
            }
            left -= step;
        }
        let keep = HISTORY_FRAMES * self.channels;
        if self.history.len() > keep {
            let over = self.history.len() - keep;
            self.history.drain(..over);
        }
    }

    /// Moves the sound on and says what the caller has to know. To be called
    /// every few milliseconds.
    pub fn tick(&mut self, now: Instant) -> Tick {
        match self.state {
            State::Stopped | State::Paused => Tick::Idle,
            State::Flushing(since) => {
                if self.gate.is_flushed() {
                    self.state = State::Filling(now);
                    return self.tick(now);
                }
                self.wait(since, now)
            }
            State::Filling(since) => {
                self.write();
                let waited = now.saturating_duration_since(since);
                let enough = self.written >= PREROLL_FRAMES
                    || (self.ended && self.staged.is_empty())
                    || waited >= PREROLL_WAIT;
                let pictured = !self.pictureless || waited >= PICTURE_WAIT;
                if enough && pictured && self.gate.open() {
                    self.state = State::Opening(now);
                }
                Tick::Waiting
            }
            State::Opening(since) => {
                self.write();
                if let Some(start) = self.gate.started_at() {
                    self.state = State::Playing;
                    return Tick::Started(start);
                }
                self.wait(since, now)
            }
            State::Playing => {
                self.write();
                if self.ended
                    && self.staged.is_empty()
                    && self.tx.free_frames() == self.tx.capacity_frames()
                {
                    self.gate.close();
                    self.state = State::Stopped;
                }
                Tick::Idle
            }
        }
    }

    /// A start that waits for the callback: on, or given up.
    fn wait(&mut self, since: Instant, now: Instant) -> Tick {
        if now.saturating_duration_since(since) < GATE_WAIT {
            return Tick::Waiting;
        }
        self.stop();
        Tick::Stalled
    }

    /// The user pauses: the sound stops at once.
    pub fn pause(&mut self) {
        if self.state == State::Stopped {
            return;
        }
        self.gate.close();
        self.state = State::Paused;
    }

    /// The user resumes at the media time `at`, where the clock stands: the
    /// sound from there on is written again and started as after
    /// [`begin`](Self::begin). `false` when the feed does not have that sound
    /// any more (or was not paused): the caller jumps to `at` instead.
    pub fn resume(&mut self, at: Timestamp, now: Instant) -> bool {
        if self.state != State::Paused {
            return false;
        }
        let at = nanos_of(at);
        let frame = frames_in(at.saturating_sub(self.origin), self.rate);
        let kept = (self.history.len() / self.channels) as u64;
        let Some(back) = self.written.checked_sub(frame) else {
            // The clock is past everything written (the ring had run dry): what comes
            // next is late by that much.
            self.late += frame - self.written;
            let cut = usize::try_from(self.late)
                .unwrap_or(usize::MAX)
                .min(self.staged.len() / self.channels);
            self.staged.drain(..cut * self.channels);
            self.late -= cut as u64;
            self.stats.dropped_frames += cut as u64;
            self.restart(at, now);
            return true;
        };
        if back > kept {
            return false;
        }
        // `back` frames of the history are to be played again, in front of what waits.
        let back = usize::try_from(back).unwrap_or(usize::MAX) * self.channels;
        let from = self.history.len() - back;
        for sample in self.history.drain(from..).rev() {
            self.staged.push_front(sample);
        }
        self.restart(at, now);
        true
    }

    /// A new frame 0 at `at`, with what is staged.
    fn restart(&mut self, at: i64, now: Instant) {
        self.history.clear();
        self.written = 0;
        self.origin = at;
        self.state = State::Flushing(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use takt_audio::{OutputCallback, ring};
    use takt_clock::{AudioMasterClock, MonotonicSource, SystemMonotonic};

    const RATE: u32 = 48_000;
    const RING: usize = 9_600;
    /// Frames of one callback.
    const PERIOD: usize = 480;

    /// A feed and the callback of its device, run by hand.
    struct Rig {
        feed: Feed,
        callback: OutputCallback,
        // Kept: the callback reports to it.
        _clock: AudioMasterClock,
        now: Instant,
        /// Everything the device got, interleaved stereo.
        heard: Vec<f32>,
    }

    impl Rig {
        fn new() -> Self {
            let source = Arc::new(SystemMonotonic::new());
            let clock = AudioMasterClock::new(
                RATE,
                Arc::clone(&source) as Arc<dyn MonotonicSource>,
                20_000_000,
            );
            let (tx, rx) = ring(2, RING);
            let mut callback = OutputCallback::new(
                rx,
                clock.writer().unwrap(),
                source as Arc<dyn MonotonicSource>,
            );
            let gate = callback.gate();
            Self {
                feed: Feed::new(tx, gate, RATE),
                callback,
                _clock: clock,
                now: Instant::now(),
                heard: Vec::new(),
            }
        }

        /// One period of the device.
        fn device(&mut self) {
            let mut out = [0.0_f32; PERIOD * 2];
            self.callback.fill(&mut out);
            self.heard.extend_from_slice(&out);
        }

        /// 10 ms pass: the feed, then the device.
        fn step(&mut self) -> Tick {
            self.now += Duration::from_millis(10);
            let tick = self.feed.tick(self.now);
            self.device();
            tick
        }

        /// Steps until the feed says where the sound started.
        fn started(&mut self) -> u64 {
            for _ in 0..100 {
                match self.step() {
                    Tick::Started(at) => return at,
                    Tick::Stalled => panic!("stalled"),
                    Tick::Idle | Tick::Waiting => {}
                }
            }
            panic!("no start in a second");
        }

        /// The left channel of the frame the device got at `position`.
        fn left(&self, position: u64) -> f32 {
            self.heard[usize::try_from(position).unwrap() * 2]
        }
    }

    /// Frame `n` of a test track: a value that tells it from every other.
    #[expect(clippy::cast_precision_loss, reason = "test markers, far below 2^24")]
    fn mark(n: u64) -> f32 {
        (n + 1) as f32 / 1_048_576.0
    }

    /// A stereo block at 48 kHz of `frames` frames from frame `first` of the
    /// track on, at the time `millis` (or right after the block before it).
    fn block(first: u64, frames: u64, millis: Option<i64>) -> AudioBlock {
        AudioBlock {
            pts: millis.map(Timestamp::from_millis),
            rate: RATE,
            channels: 2,
            channel_mask: 0x3,
            corrupt: false,
            samples: (first..first + frames)
                .flat_map(|n| [mark(n), -mark(n)])
                .collect(),
        }
    }

    #[test]
    fn a_start_plays_the_first_frame_where_the_feed_says() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        assert!(rig.feed.is_starting() && rig.feed.wants());
        // The callback has not run: the ring is not emptied yet, nothing is written.
        assert_eq!(rig.feed.tick(rig.now), Tick::Waiting);
        rig.feed.push(&block(0, 4_800, Some(0)));
        let at = rig.started();
        assert!(!rig.feed.is_starting());
        for _ in 0..20 {
            rig.step();
        }
        for n in [0, 1, 479, 480, 4_799] {
            assert_eq!(rig.left(at + n), mark(n), "frame {n}");
        }
        assert_eq!(rig.left(at - 1), 0.0, "silence before the start");
        assert_eq!(rig.feed.stats(), FeedStats::default());
    }

    #[test]
    fn a_start_waits_for_the_first_picture_but_not_for_ever() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        rig.feed.wait_for_picture();
        rig.feed.push(&block(0, 4_800, Some(0)));
        // Half a second: far longer than a start without a picture to wait for takes.
        for _ in 0..50 {
            assert_eq!(rig.step(), Tick::Waiting);
        }
        assert!(rig.heard.iter().all(|&sample| sample == 0.0));
        rig.feed.picture_ready();
        let at = rig.started();
        for _ in 0..20 {
            rig.step();
        }
        // Nothing of the sound was lost in the wait.
        assert_eq!(rig.left(at), mark(0));
        assert_eq!(rig.left(at + 4_799), mark(4_799));

        // A picture that does not come: the sound plays without it.
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        rig.feed.wait_for_picture();
        rig.feed.push(&block(0, 4_800, Some(0)));
        let asked = rig.now;
        while !matches!(rig.step(), Tick::Started(_)) {
            assert!(rig.now - asked < PICTURE_WAIT + Duration::from_millis(100));
        }
        assert!(rig.now - asked >= PICTURE_WAIT);

        // The next start knows nothing of that wait.
        rig.feed.wait_for_picture();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        rig.feed.push(&block(0, 4_800, Some(0)));
        let asked = rig.now;
        rig.started();
        assert!(rig.now - asked < Duration::from_millis(200));
    }

    #[test]
    fn a_first_block_is_put_exactly_where_it_belongs() {
        // The track begins 5 ms after the target: 240 frames of silence in front.
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(1_000), rig.now);
        rig.feed.push(&block(0, 4_800, Some(1_005)));
        let at = rig.started();
        for _ in 0..20 {
            rig.step();
        }
        assert_eq!(rig.left(at + 239), 0.0);
        assert_eq!(rig.left(at + 240), mark(0));
        assert_eq!(rig.feed.stats().gap_frames, 240);

        // The block begins 5 ms before the target: its first 240 frames are not played.
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(1_000), rig.now);
        rig.feed.push(&block(0, 4_800, Some(995)));
        let at = rig.started();
        for _ in 0..20 {
            rig.step();
        }
        assert_eq!(rig.left(at), mark(240));
        assert_eq!(rig.feed.stats().dropped_frames, 240);
    }

    #[test]
    fn a_hole_in_the_track_moves_nothing_after_it() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        rig.feed.push(&block(0, 480, Some(0)));
        // A millisecond off is the rounding of the container, not a hole.
        rig.feed.push(&block(480, 480, Some(11)));
        // 50 ms are missing: the next block comes at 70 ms instead of 20.
        rig.feed.push(&block(3_360, 480, Some(70)));
        // And one that overlaps the last by 20 ms loses them.
        rig.feed.push(&block(2_880, 1_440, Some(60)));
        rig.feed.end();
        let at = rig.started();
        for _ in 0..30 {
            rig.step();
        }
        assert_eq!(rig.left(at + 959), mark(959));
        assert_eq!(rig.left(at + 960), 0.0, "the hole is silence");
        assert_eq!(rig.left(at + 3_359), 0.0);
        assert_eq!(rig.left(at + 3_360), mark(3_360), "70 ms is frame 3 360");
        assert_eq!(rig.left(at + 3_840), mark(3_840), "the overlap is cut");
        let stats = rig.feed.stats();
        assert_eq!((stats.gap_frames, stats.dropped_frames), (2_400, 960));
    }

    #[test]
    fn mono_at_another_rate_arrives_on_both_sides_in_its_time() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        // Half a second of a constant at 44.1 kHz, mono.
        let block = AudioBlock {
            pts: Some(Timestamp::from_millis(0)),
            rate: 44_100,
            channels: 1,
            channel_mask: 0x4,
            corrupt: false,
            samples: vec![0.25; 22_050],
        };
        assert!(rig.feed.wants());
        rig.feed.push(&block);
        assert!(!rig.feed.wants(), "half a second waits for the ring");
        rig.feed.end();
        let at = rig.started();
        for _ in 0..80 {
            rig.step();
        }
        let at = usize::try_from(at).unwrap();
        // In the middle of it: the constant, on both sides.
        let frame = &rig.heard[(at + 12_000) * 2..(at + 12_000) * 2 + 2];
        assert!((frame[0] - 0.25).abs() < 1e-3 && (frame[1] - 0.25).abs() < 1e-3);
        // Half a second at 48 kHz are 24 000 frames, then silence.
        assert!(rig.heard[(at + 23_900) * 2].abs() > 0.2);
        assert_eq!(rig.heard[(at + 24_100) * 2], 0.0);
        assert_eq!(rig.feed.stats().unconverted_blocks, 0);
    }

    #[test]
    fn a_resume_plays_on_from_the_paused_position_without_new_blocks() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(2_000), rig.now);
        rig.feed.push(&block(0, 9_600, Some(2_000)));
        let at = rig.started();
        for _ in 0..5 {
            rig.step();
        }
        rig.feed.pause();
        assert!(!rig.feed.wants());
        for _ in 0..10 {
            assert_eq!(rig.step(), Tick::Idle);
        }
        let silent = rig.heard.len() / 2;
        assert_eq!(rig.left(silent as u64 - 1), 0.0, "a pause is silence");
        // The clock stood 30 ms after the start: frame 1 440 is next.
        let _ = at;
        assert!(rig.feed.resume(Timestamp::from_millis(2_030), rig.now));
        assert!(rig.feed.is_starting());
        let again = rig.started();
        for _ in 0..30 {
            rig.step();
        }
        assert_eq!(rig.left(again), mark(1_440));
        assert_eq!(
            rig.left(again + 8_159),
            mark(9_599),
            "to the end of what was pushed"
        );
        // A second pause, and a position the feed has nothing of any more.
        rig.feed.pause();
        assert!(!rig.feed.resume(Timestamp::from_millis(0), rig.now) || rig.feed.is_starting());
    }

    #[test]
    fn a_resume_before_the_kept_sound_is_refused() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        // Three seconds, more than the feed keeps.
        let mut next = 0;
        let mut started = false;
        for _ in 0..400 {
            while rig.feed.wants() && next < 144_000 {
                rig.feed.push(&block(next, 960, None));
                next += 960;
            }
            started |= matches!(rig.step(), Tick::Started(_));
        }
        assert!(started);
        rig.feed.pause();
        assert!(!rig.feed.resume(Timestamp::from_millis(100), rig.now));
        // Not paused: there is nothing to resume.
        let mut rig = Rig::new();
        assert!(!rig.feed.resume(Timestamp::from_millis(0), rig.now));
    }

    #[test]
    fn the_end_of_the_track_closes_the_gate_when_the_ring_has_played_out() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        rig.feed.push(&block(0, 960, Some(0)));
        rig.feed.end();
        assert!(!rig.feed.wants());
        // A short track starts though it never fills the stock.
        let at = rig.started();
        let stats = rig.callback.stats();
        for _ in 0..10 {
            rig.step();
        }
        assert_eq!(rig.left(at + 959), mark(959));
        let xruns = stats.xruns();
        for _ in 0..50 {
            rig.step();
        }
        assert_eq!(stats.xruns(), xruns, "silence after the end is no underrun");
        // A block after the end is not played.
        rig.feed.push(&block(0, 960, None));
        for _ in 0..10 {
            rig.step();
        }
        assert!(
            rig.heard[(usize::try_from(at).unwrap() + 960) * 2..]
                .iter()
                .all(|s| *s == 0.0)
        );
    }

    #[test]
    fn a_device_that_does_not_answer_is_given_up() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        // The callback has run once (the gate is flushed), then never again.
        rig.device();
        rig.feed.push(&block(0, 4_800, Some(0)));
        let mut last = Tick::Idle;
        for _ in 0..70 {
            rig.now += Duration::from_millis(10);
            last = rig.feed.tick(rig.now);
            if last == Tick::Stalled {
                break;
            }
            assert_eq!(last, Tick::Waiting);
        }
        assert_eq!(last, Tick::Stalled);
        assert!(!rig.feed.is_starting() && !rig.feed.wants());
        assert_eq!(rig.feed.tick(rig.now), Tick::Idle);
    }

    #[test]
    fn a_stream_that_changes_its_format_with_every_block_falls_silent() {
        let mut rig = Rig::new();
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        for n in 0..20_u32 {
            let mut one = block(0, 48, None);
            one.channel_mask = if n % 2 == 0 { 0x3 } else { 0x600 };
            rig.feed.push(&one);
        }
        assert_eq!(rig.feed.stats().unconverted_blocks, 12);
        // The next start may build again.
        rig.feed.begin(Timestamp::from_millis(0), rig.now);
        rig.feed.push(&block(0, 48, None));
        assert_eq!(rig.feed.stats().unconverted_blocks, 12);
    }
}
