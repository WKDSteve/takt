// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What the audio callback does, without a device.
//!
//! [`OutputCallback::fill`] is the whole body of the device callback: take
//! frames from the [`Consumer`], pad with silence when the ring runs dry (and
//! count that as an xrun), report the position to the audio master clock. The
//! device layer ([`crate::output`], feature `cpal`) only hands it the buffer of
//! the device; everything that can go wrong in real time is here and is
//! tested without a sound card.
//!
//! # The position
//!
//! The clock is told every frame handed to the device, silence after an
//! underrun included: the device plays on through a dropout, and the clock
//! must stay monotonic. Reporting only the frames from the ring would hold the
//! anchor still while the clock extrapolates up to its limit between two
//! callbacks, so the position would step back at every callback of a dropout.
//! How much was silence is in [`OutputStats`].
//!
//! The time of a report is the monotonic clock at the start of the callback.
//! Without a known device latency the position is the write head: all frames
//! handed over so far, this buffer included.
//!
//! # The device latency
//!
//! The device layer tells [`OutputCallback::set_latency`] before each fill how
//! many frames lie between the callback and the moment the first frame of
//! this buffer reaches the output (`cpal`: `playback - callback` of the
//! `OutputCallbackInfo`). The clock is then told the frame at the output
//! instead: the frames handed over before this buffer, minus that latency.
//! Video follows that position, so the picture waits for the sound.
//!
//! Until the first frame reached the output no position is reported (the
//! clock stays at zero), and a latency that grows holds the position instead
//! of stepping it back: the clock stays monotonic.
//!
//! # The ring as a timeline
//!
//! A callback that just plays what the ring holds drifts against the clock:
//! every frame of silence it had to invent moves all later sound back by one
//! frame, while the clock (and with it the picture) runs on. With a [`Gate`]
//! ([`OutputCallback::gate`]) the ring is a timeline instead. The callback
//! says at which device position the first frame of the ring played
//! ([`Gate::started_at`]); from then on frame `n` of the ring belongs to
//! device position `start + n`. After an underrun the frames whose position
//! has passed are dropped unplayed ([`OutputStats::late_frames`]), so the
//! sound that follows is in its place again.
//!
//! The gate is also how sound stops and starts at a known place. Closed, the
//! callback hands out silence and leaves the ring alone; the close itself
//! empties the ring once, so nothing of the old position is played later.
//! The thread that feeds the ring waits for that ([`Gate::is_flushed`]),
//! writes the sound of the new position and opens the gate. The device
//! position the callback then reports is what ties the media clock to the
//! sound (`SeekableClock::release_at` in `takt-clock`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use takt_clock::{AudioClockWriter, MonotonicSource};

use crate::histogram::{DurationHistogram, DurationSnapshot};
use crate::ring::Consumer;
use crate::sample::{DeviceSample, Dither};

/// Samples of the stack buffer [`OutputCallback::fill_as`] converts through:
/// 4 KiB, a device buffer larger than that is converted in parts.
const SCRATCH_SAMPLES: usize = 1_024;

/// Counters of an output, readable from any thread while it runs.
#[derive(Debug, Default)]
pub struct OutputStats {
    callbacks: AtomicU64,
    frames: AtomicU64,
    xruns: AtomicU64,
    silent_frames: AtomicU64,
    late_frames: AtomicU64,
    /// Monotonic time of the last xrun plus one; 0 = never.
    last_xrun: AtomicU64,
    /// Device latency of the last callback in frames plus one; 0 = unknown.
    latency: AtomicU64,
    runtime: DurationHistogram,
}

impl OutputStats {
    /// Callbacks so far.
    #[must_use]
    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Relaxed)
    }

    /// Frames taken from the ring and handed to the device so far (without
    /// the silence of [`silent_frames`](Self::silent_frames)).
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Callbacks that found too little in the ring and padded with silence.
    #[must_use]
    pub fn xruns(&self) -> u64 {
        self.xruns.load(Ordering::Relaxed)
    }

    /// Monotonic time (of the source the callback was given) of the start of
    /// the last callback with an xrun, or `None` before the first.
    #[must_use]
    pub fn last_xrun_nanos(&self) -> Option<u64> {
        self.last_xrun.load(Ordering::Relaxed).checked_sub(1)
    }

    /// The runtime of the callbacks so far, from the start of the callback to
    /// the end of its work (`KONZEPT.md`: the 99.99th percentile decides).
    #[must_use]
    pub fn runtime(&self) -> DurationSnapshot {
        self.runtime.snapshot()
    }

    /// The device latency of the last callback in frames, as the device layer
    /// reported it, or `None` if it reports none.
    #[must_use]
    pub fn latency_frames(&self) -> Option<u64> {
        self.latency.load(Ordering::Relaxed).checked_sub(1)
    }

    /// Frames of silence handed out because the ring was empty.
    #[must_use]
    pub fn silent_frames(&self) -> u64 {
        self.silent_frames.load(Ordering::Relaxed)
    }

    /// Frames dropped unplayed because they came after their place on the
    /// timeline had passed (only with a [`Gate`]): what an underrun costs in
    /// sound, so that the sound after it is in sync again.
    #[must_use]
    pub fn late_frames(&self) -> u64 {
        self.late_frames.load(Ordering::Relaxed)
    }
}

fn to_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// Bit 0 of a gate command: open. The bits above count the closes.
const GATE_OPEN: u64 = 1;

/// Stops and starts the sound of an [`OutputCallback`] at known device
/// positions (see the module text). One side is the callback, the other the
/// thread that feeds the ring; every call here is a few atomic operations.
///
/// A gate starts closed and flushed: fill the ring, then [`open`](Self::open).
#[derive(Debug, Default)]
pub struct Gate {
    /// What the feeder wants: the number of closes so far and `GATE_OPEN`.
    command: AtomicU64,
    /// The last command the callback acted on.
    seen: AtomicU64,
    /// The device position of the first frame after the last open.
    start: AtomicU64,
}

impl Gate {
    /// Closes the gate: from its next run on the callback hands out silence,
    /// and it drops what the ring holds at that moment. Frames written before
    /// [`is_flushed`](Self::is_flushed) says so may be dropped with them.
    pub fn close(&self) {
        // The next close count, closed. A loop instead of `fetch_update`: an
        // `open` may come in between.
        let mut command = self.command.load(Ordering::Acquire);
        loop {
            let closed = ((command >> 1) + 1) << 1;
            match self.command.compare_exchange_weak(
                command,
                closed,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(now) => command = now,
            }
        }
    }

    /// Whether the gate is closed and the callback has dropped the old sound:
    /// what is written to the ring from now on is played after the next
    /// [`open`](Self::open), from its first frame.
    #[must_use]
    pub fn is_flushed(&self) -> bool {
        let command = self.command.load(Ordering::Acquire);
        command & GATE_OPEN == 0 && self.seen.load(Ordering::Acquire) == command
    }

    /// Opens a closed and flushed gate: the callback plays the ring from its
    /// next run on. Returns `false` and changes nothing while the gate is not
    /// flushed yet (or was closed again in between); `true` also if it is
    /// open already.
    pub fn open(&self) -> bool {
        let command = self.command.load(Ordering::Acquire);
        if command & GATE_OPEN != 0 {
            return true;
        }
        self.seen.load(Ordering::Acquire) == command
            && self
                .command
                .compare_exchange(
                    command,
                    command | GATE_OPEN,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
    }

    /// Whether the gate is open (the callback may not have seen it yet).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.command.load(Ordering::Acquire) & GATE_OPEN != 0
    }

    /// The device position (frames handed to the device since the stream
    /// started) of the first frame the callback took from the ring after the
    /// last [`open`](Self::open); `None` while the gate is closed or the
    /// callback has not run since.
    #[must_use]
    pub fn started_at(&self) -> Option<u64> {
        let command = self.command.load(Ordering::Acquire);
        if command & GATE_OPEN == 0 || self.seen.load(Ordering::Acquire) != command {
            return None;
        }
        // Written before `seen`; still the start of this open if no close
        // came in between.
        let start = self.start.load(Ordering::Acquire);
        (self.command.load(Ordering::Acquire) == command).then_some(start)
    }
}

/// The volume of an output: a factor for every sample, set from any thread
/// and read by the callback without a lock (the bits of an `f32` in an
/// atomic).
#[derive(Debug)]
pub struct Gain(AtomicU32);

impl Default for Gain {
    /// Unchanged (1.0).
    fn default() -> Self {
        Self(AtomicU32::new(1.0_f32.to_bits()))
    }
}

impl Gain {
    /// Sets the factor, kept to `0..=1` (a value that is no number is 0).
    pub fn set(&self, factor: f32) {
        let factor = if factor.is_nan() {
            0.0
        } else {
            factor.clamp(0.0, 1.0)
        };
        self.0.store(factor.to_bits(), Ordering::Relaxed);
    }

    /// The factor.
    #[must_use]
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// What the gate says about one callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// The ring is played.
    Play,
    /// The gate is closed: silence that is meant.
    Closed,
    /// The gate is open, but frames of the ring are still late and the ring
    /// did not hold them all: silence, counted as an underrun.
    Late,
}

/// The body of the audio callback.
#[derive(Debug)]
pub struct OutputCallback {
    ring: Consumer,
    clock: AudioClockWriter,
    time: Arc<dyn MonotonicSource>,
    stats: Arc<OutputStats>,
    played: u64,
    dither: Dither,
    latency: Option<u64>,
    /// The last position reported with a latency, so it never steps back.
    heard: u64,
    gain: Arc<Gain>,
    gate: Option<Arc<Gate>>,
    /// The last gate command acted on.
    gate_seen: u64,
    /// Frames of silence played in place of ring frames since the gate
    /// opened: that many frames of the ring are late and get dropped.
    owed: u64,
}

impl OutputCallback {
    /// A callback that plays from `ring` and reports to `clock`, with the
    /// times of `time` (the source the clock itself reads).
    #[must_use]
    pub fn new(ring: Consumer, clock: AudioClockWriter, time: Arc<dyn MonotonicSource>) -> Self {
        Self {
            ring,
            clock,
            time,
            stats: Arc::new(OutputStats::default()),
            played: 0,
            dither: Dither::default(),
            latency: None,
            heard: 0,
            gain: Arc::new(Gain::default()),
            gate: None,
            gate_seen: 0,
            owed: 0,
        }
    }

    /// Makes the ring a timeline (see the module text) and returns its gate.
    /// The gate starts closed: the callback plays silence until it is opened.
    /// To be called before the callback goes to the device; every call
    /// returns the same gate.
    pub fn gate(&mut self) -> Arc<Gate> {
        Arc::clone(self.gate.get_or_insert_with(Arc::default))
    }

    /// The counters, to be read while the callback runs elsewhere.
    #[must_use]
    pub fn stats(&self) -> Arc<OutputStats> {
        Arc::clone(&self.stats)
    }

    /// The device latency for the next fill, in frames from the start of the
    /// callback to the output of the first frame of its buffer.
    ///
    /// **Callable from the audio thread**: a plain store.
    pub fn set_latency(&mut self, frames: u64) {
        self.latency = Some(frames);
    }

    /// The volume, to be set while the callback runs elsewhere.
    #[must_use]
    pub fn gain(&self) -> Arc<Gain> {
        Arc::clone(&self.gain)
    }

    /// Samples per frame, as the ring carries them.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.ring.channels()
    }

    /// Fills the interleaved device buffer `out`.
    ///
    /// **The audio callback.** Runs under `assert_no_alloc`: an allocation
    /// in here aborts the process when the program installs
    /// `assert_no_alloc::AllocDisabler` as its global allocator (takt-player
    /// does, in debug and in release). Does not lock or wait.
    pub fn fill(&mut self, out: &mut [f32]) {
        assert_no_alloc::assert_no_alloc(|| self.fill_inner(out));
    }

    /// Fills the interleaved device buffer `out` of a device that takes no
    /// `f32`: the frames of the ring are converted (`i16` with dither, see
    /// [`crate::sample`]) through a buffer on the stack.
    ///
    /// **The audio callback**, under `assert_no_alloc` like [`fill`](Self::fill).
    pub fn fill_as<S: DeviceSample>(&mut self, out: &mut [S]) {
        assert_no_alloc::assert_no_alloc(|| self.fill_as_inner(out));
    }

    /// The gate, once per callback, before the ring is read: whether the
    /// ring is to be played. Acts on a new command and drops late frames.
    fn pass_gate(&mut self) -> Pass {
        let Some(gate) = &self.gate else {
            return Pass::Play;
        };
        let command = gate.command.load(Ordering::Acquire);
        if command != self.gate_seen {
            if command >> 1 != self.gate_seen >> 1 {
                // Closed since: the sound of the old position goes.
                self.ring.skip(usize::MAX);
            }
            if command & GATE_OPEN != 0 {
                // The first frame of this buffer is the first of the ring.
                gate.start.store(self.played, Ordering::Release);
            }
            self.owed = 0;
            self.gate_seen = command;
            gate.seen.store(command, Ordering::Release);
        }
        if command & GATE_OPEN == 0 {
            return Pass::Closed;
        }
        if self.owed > 0 {
            let late = self
                .ring
                .skip(usize::try_from(self.owed).unwrap_or(usize::MAX));
            self.owed -= to_u64(late);
            self.stats
                .late_frames
                .fetch_add(to_u64(late), Ordering::Relaxed);
        }
        if self.owed > 0 {
            // The ring held fewer frames than are late. What the feeder
            // writes from this moment on is late too (the first of it by
            // what is still owed), so nothing of the ring is played in this
            // buffer: its silence is owed on top, and the next callback
            // drops the frames whose place has passed.
            return Pass::Late;
        }
        Pass::Play
    }

    fn fill_inner(&mut self, out: &mut [f32]) {
        let now = self.time.now_nanos();
        let pass = self.pass_gate();
        self.play(out, pass, now);
    }

    /// The part of [`fill`](Self::fill) after the gate.
    fn play(&mut self, out: &mut [f32], pass: Pass, now: u64) {
        let channels = self.ring.channels();
        let frames = if pass == Pass::Play {
            self.ring.pop(out)
        } else {
            0
        };
        let wanted = out.len() / channels;
        let gain = self.gain.get();
        // Within full scale whatever the ring holds: a sample-rate converter
        // overshoots on a signal at full scale, and the integer formats are
        // bounded by their conversion already.
        for x in &mut out[..frames * channels] {
            *x = (*x * gain).clamp(-1.0, 1.0);
        }
        out[frames * channels..].fill(0.0);
        self.finish(now, frames, wanted, pass != Pass::Closed);
    }

    fn fill_as_inner<S: DeviceSample>(&mut self, out: &mut [S]) {
        let now = self.time.now_nanos();
        let pass = self.pass_gate();
        self.play_as(out, pass, now);
    }

    /// The part of [`fill_as`](Self::fill_as) after the gate.
    fn play_as<S: DeviceSample>(&mut self, out: &mut [S], pass: Pass, now: u64) {
        let channels = self.ring.channels();
        let wanted = out.len() / channels;
        // Whole frames per part; a frame wider than the stack buffer gets silence.
        let part = SCRATCH_SAMPLES / channels * channels;
        let mut frames = 0;
        let gain = self.gain.get();
        let open = pass != Pass::Closed;
        if part > 0 && pass == Pass::Play {
            let mut scratch = [0.0_f32; SCRATCH_SAMPLES];
            for chunk in out[..wanted * channels].chunks_mut(part) {
                let got = self.ring.pop(&mut scratch[..chunk.len()]) * channels;
                for (o, &x) in chunk.iter_mut().zip(&scratch[..got]) {
                    *o = S::from_f32(x * gain, &mut self.dither);
                }
                frames += got / channels;
                if got < chunk.len() {
                    break;
                }
            }
        }
        out[frames * channels..].fill(S::SILENCE);
        self.finish(now, frames, wanted, open);
    }

    /// The clock and the counters, once per callback: `frames` came from the
    /// ring, `wanted` were handed to the device; behind a closed gate
    /// (`open` false) the silence is meant and no xrun.
    fn finish(&mut self, now: u64, frames: usize, wanted: usize, open: bool) {
        let before = self.played;
        self.played += to_u64(wanted);
        let stats = &*self.stats;
        match self.latency {
            None => self.clock.report(self.played, now),
            Some(latency) => {
                stats
                    .latency
                    .store(latency.saturating_add(1), Ordering::Relaxed);
                if let Some(heard) = before.checked_sub(latency) {
                    self.heard = self.heard.max(heard);
                    self.clock.report(self.heard, now);
                }
            }
        }

        stats.callbacks.fetch_add(1, Ordering::Relaxed);
        stats.frames.fetch_add(to_u64(frames), Ordering::Relaxed);
        if frames < wanted && open {
            if self.gate.is_some() {
                self.owed += to_u64(wanted - frames);
            }
            stats.xruns.fetch_add(1, Ordering::Relaxed);
            stats
                .last_xrun
                .store(now.saturating_add(1), Ordering::Relaxed);
            stats
                .silent_frames
                .fetch_add(to_u64(wanted - frames), Ordering::Relaxed);
        }
        stats
            .runtime
            .record(self.time.now_nanos().saturating_sub(now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring;
    use takt_clock::{AudioMasterClock, ManualMonotonic};

    fn setup(
        capacity: usize,
    ) -> (
        ring::Producer,
        OutputCallback,
        AudioMasterClock,
        Arc<ManualMonotonic>,
    ) {
        let time = Arc::new(ManualMonotonic::new());
        let clock = AudioMasterClock::new(
            48_000,
            Arc::clone(&time) as Arc<dyn MonotonicSource>,
            20_000_000,
        );
        let (tx, rx) = ring::ring(2, capacity);
        let cb = OutputCallback::new(
            rx,
            clock.writer().unwrap(),
            Arc::clone(&time) as Arc<dyn MonotonicSource>,
        );
        (tx, cb, clock, time)
    }

    #[test]
    fn a_full_ring_plays_and_moves_the_clock() {
        let (mut tx, mut cb, clock, time) = setup(960);
        tx.push(&[0.5; 960 * 2]);
        let mut out = [9.0_f32; 480 * 2];
        time.set(10_000_000);
        cb.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.5));
        assert_eq!(clock.anchored_position().unwrap().ticks(), 480);
        let stats = cb.stats();
        assert_eq!(
            (stats.callbacks(), stats.frames(), stats.xruns()),
            (1, 480, 0)
        );
        time.set(20_000_000);
        cb.fill(&mut out);
        assert_eq!(clock.anchored_position().unwrap().ticks(), 960);
        assert_eq!(stats.last_xrun_nanos(), None, "a full ring has no xrun");
        assert_eq!(stats.runtime().total(), 2, "every callback is timed");
    }

    #[test]
    fn an_empty_ring_gives_silence_counts_an_xrun_and_the_clock_runs_on() {
        let (mut tx, mut cb, clock, time) = setup(960);
        tx.push(&[0.5; 100 * 2]);
        let mut out = [9.0_f32; 480 * 2];
        cb.fill(&mut out);
        assert!(out[..200].iter().all(|&s| s == 0.5));
        assert!(out[200..].iter().all(|&s| s == 0.0), "the rest is silence");
        let stats = cb.stats();
        assert_eq!((stats.xruns(), stats.silent_frames()), (1, 380));

        time.set(10_000_000);
        cb.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!((stats.xruns(), stats.silent_frames()), (2, 860));
        assert_eq!(stats.last_xrun_nanos(), Some(10_000_000));
        // The device played two buffers, 100 frames of content and 860 of
        // silence: the clock follows the device and never steps back.
        assert_eq!(clock.anchored_position().unwrap().ticks(), 960);
        assert_eq!(stats.frames(), 100);
    }

    #[test]
    fn an_i16_device_gets_converted_frames_in_parts_then_silence() {
        // 1500 frames in the ring, a buffer of 2048: three parts of 512, the
        // third short; the rest silence.
        let (mut tx, mut cb, clock, _) = setup(4_096);
        tx.push(&[0.5; 1_500 * 2]);
        let mut out = [7_i16; 2_048 * 2];
        cb.fill_as(&mut out);
        let half = i16::MAX / 2;
        assert!(
            out[..3_000]
                .iter()
                .all(|&s| (half - 1..=half + 1).contains(&s)),
            "converted with at most one LSB of dither"
        );
        assert!(out[3_000..].iter().all(|&s| s == 0), "the rest is silence");
        let stats = cb.stats();
        assert_eq!(
            (stats.frames(), stats.xruns(), stats.silent_frames()),
            (1_500, 1, 548)
        );
        assert_eq!(clock.anchored_position().unwrap().ticks(), 2_048);
    }

    #[test]
    fn an_i32_device_gets_the_full_buffer() {
        let (mut tx, mut cb, _, _) = setup(960);
        tx.push(&[-1.0; 480 * 2]);
        let mut out = [7_i32; 480 * 2];
        cb.fill_as(&mut out);
        assert!(out.iter().all(|&s| s == -i32::MAX));
        assert_eq!(cb.stats().xruns(), 0);
    }

    #[test]
    fn with_a_latency_the_clock_reports_the_frame_at_the_output() {
        let (mut tx, mut cb, clock, time) = setup(9_600);
        tx.push(&[0.5; 4_800 * 2]);
        let mut out = [0.0_f32; 480 * 2];
        // 960 frames (20 ms) between the callback and the output: the first
        // two buffers are not heard yet, the clock has no position.
        for step in 1..=2 {
            cb.set_latency(960);
            time.set(step * 10_000_000);
            cb.fill(&mut out);
            assert_eq!(clock.anchored_position(), None, "callback {step}");
        }
        cb.set_latency(960);
        time.set(30_000_000);
        cb.fill(&mut out);
        assert_eq!(clock.anchored_position().unwrap().ticks(), 0);
        cb.set_latency(960);
        cb.fill(&mut out);
        assert_eq!(clock.anchored_position().unwrap().ticks(), 480);
        assert_eq!(cb.stats().latency_frames(), Some(960));
        // A latency that grows holds the position instead of stepping back.
        cb.set_latency(2_000);
        cb.fill(&mut out);
        assert_eq!(clock.anchored_position().unwrap().ticks(), 480);
        cb.set_latency(2_000);
        cb.fill_as(&mut [0_i16; 480 * 2]);
        assert_eq!(clock.anchored_position().unwrap().ticks(), 480);
        cb.set_latency(960);
        cb.fill(&mut out);
        // 6 buffers handed over before this one, 2880 frames, minus 960.
        assert_eq!(clock.anchored_position().unwrap().ticks(), 1_920);
    }

    /// The sample that marks frame `n` of a ramp: exact in `f32` and within
    /// full scale, which the callback keeps to.
    fn at(n: u16) -> f32 {
        f32::from(n) / 65_536.0
    }

    /// Frames `from..to` of a ramp: both samples of frame `n` are `at(n)`.
    fn ramp(from: u16, to: u16) -> Vec<f32> {
        (from..to).flat_map(|n| [at(n); 2]).collect()
    }

    #[test]
    fn a_closed_gate_plays_silence_keeps_the_ring_and_counts_no_xrun() {
        let (mut tx, mut cb, clock, _) = setup(4_800);
        let gate = cb.gate();
        assert!(gate.is_flushed() && !gate.is_open(), "starts closed");
        assert_eq!(gate.started_at(), None);
        tx.push(&ramp(0, 960));
        let mut out = [9.0_f32; 480 * 2];
        cb.fill(&mut out);
        cb.fill_as(&mut [7_i16; 480 * 2]);
        assert!(out.iter().all(|&s| s == 0.0));
        let stats = cb.stats();
        assert_eq!(
            (stats.xruns(), stats.silent_frames(), stats.frames()),
            (0, 0, 0)
        );
        // The device plays on and the clock with it.
        assert_eq!(clock.anchored_position().unwrap().ticks(), 960);

        assert!(gate.open());
        assert_eq!(gate.started_at(), None, "the callback has not run yet");
        cb.fill(&mut out);
        assert_eq!(
            gate.started_at(),
            Some(960),
            "two buffers of silence before"
        );
        assert_eq!(
            out[..4],
            [at(0), at(0), at(1), at(1)],
            "from the first frame"
        );
        assert_eq!(out[958..], [at(479), at(479)]);
        assert!(gate.open(), "open again is fine");
        cb.fill(&mut out);
        assert_eq!(gate.started_at(), Some(960), "one start per open");
        assert_eq!(out[..2], [at(480), at(480)]);
    }

    #[test]
    fn after_an_underrun_late_frames_are_dropped_and_the_rest_is_in_place() {
        let (mut tx, mut cb, _, _) = setup(4_800);
        let gate = cb.gate();
        tx.push(&ramp(0, 100));
        assert!(gate.open());
        let mut out = [9.0_f32; 480 * 2];
        // 100 frames, then 380 of silence: ring frames 100..480 are late.
        cb.fill(&mut out);
        assert_eq!(gate.started_at(), Some(0));
        assert_eq!(out[198..202], [at(99), at(99), at(0), at(0)]);
        // The feeder catches up with frames 100..1000, in two parts; a whole
        // buffer of silence passes in between.
        tx.push(&ramp(100, 300));
        cb.fill(&mut out);
        // 200 arrived, all late (380 were owed): silence again, 180 + 480 owed.
        assert!(out.iter().all(|&s| s == 0.0));
        tx.push(&ramp(300, 1_500));
        cb.fill(&mut out);
        // Device position 960 gets ring frame 960: frames 300..960 dropped.
        assert_eq!(out[..2], [at(960), at(960)]);
        assert_eq!(out[958..], [at(1_439), at(1_439)]);
        let stats = cb.stats();
        assert_eq!(stats.late_frames(), 200 + 660);
        assert_eq!((stats.xruns(), stats.silent_frames()), (2, 860));
        assert_eq!(stats.frames(), 100 + 480);
    }

    /// The ring held fewer frames than were late, and the feeder writes
    /// right after the gate dropped them, before the ring is read: those
    /// frames are late too and must not be played in this buffer.
    #[test]
    fn frames_written_between_the_drop_and_the_read_are_not_played_out_of_place() {
        let (mut tx, mut cb, _, _) = setup(4_800);
        let gate = cb.gate();
        tx.push(&ramp(0, 100));
        assert!(gate.open());
        let mut out = [9.0_f32; 480 * 2];
        // 100 frames, then 380 of silence: ring frames 100..480 are late.
        cb.fill(&mut out);
        // The next callback, in its two halves: the gate finds an empty ring
        // (380 still owed), then the feeder writes, then the ring is read.
        let pass = cb.pass_gate();
        assert_eq!(pass, Pass::Late);
        tx.push(&ramp(100, 1_500));
        cb.play(&mut out, pass, 0);
        assert!(
            out.iter().all(|&s| s == 0.0),
            "device frame 480 must not get ring frame 100: {:?}",
            &out[..2]
        );
        // The same for a device that takes integers.
        let (mut tx2, mut cb2, _, _) = setup(4_800);
        let gate2 = cb2.gate();
        tx2.push(&ramp(0, 100));
        assert!(gate2.open());
        let mut deep = [7_i32; 480 * 2];
        cb2.fill_as(&mut deep);
        let pass = cb2.pass_gate();
        tx2.push(&ramp(100, 1_500));
        cb2.play_as(&mut deep, pass, 0);
        assert!(deep.iter().all(|&s| s == 0));
        // The buffer after it is in place: device frame 960 is ring frame 960.
        cb.fill(&mut out);
        assert_eq!(out[..2], [at(960), at(960)]);
        let stats = cb.stats();
        assert_eq!(stats.late_frames(), 860);
        assert_eq!((stats.xruns(), stats.silent_frames()), (2, 860));
    }

    /// What the ring holds beyond full scale (the overshoot of a sample-rate
    /// converter) is bounded for a device that takes `f32` too.
    #[test]
    fn an_f32_device_gets_nothing_beyond_full_scale() {
        let (mut tx, mut cb, _, _) = setup(960);
        tx.push(&[1.27, -1.5].repeat(480));
        let mut out = [0.0_f32; 480 * 2];
        cb.fill(&mut out);
        assert!(out.as_chunks::<2>().0.iter().all(|f| *f == [1.0, -1.0]));
        // The gain comes first: what it brings back into range is kept.
        cb.gain().set(0.5);
        tx.push(&[1.27, -1.5].repeat(480));
        cb.fill(&mut out);
        assert!(
            out.as_chunks::<2>()
                .0
                .iter()
                .all(|f| (f[0] - 0.635).abs() < 1e-6 && (f[1] + 0.75).abs() < 1e-6)
        );
    }

    #[test]
    fn a_close_drops_the_old_sound_and_the_next_open_starts_anew() {
        let (mut tx, mut cb, _, _) = setup(4_800);
        let gate = cb.gate();
        tx.push(&ramp(0, 2_000));
        assert!(gate.open());
        let mut out = [9.0_f32; 480 * 2];
        cb.fill(&mut out);
        // A seek: close, wait for the callback, write the new sound, open.
        gate.close();
        assert!(!gate.is_flushed(), "the callback has not seen it");
        assert!(!gate.open(), "not before the old sound is gone");
        assert_eq!(gate.started_at(), None);
        cb.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(gate.is_flushed());
        assert_eq!(tx.free_frames(), 4_800, "the ring is empty");
        tx.push(&ramp(5_000, 6_000));
        cb.fill(&mut out);
        assert_eq!(tx.free_frames(), 3_800, "closed: the new sound waits");
        assert!(gate.open());
        cb.fill_as(&mut [0_i32; 480 * 2]);
        assert_eq!(gate.started_at(), Some(3 * 480));
        cb.fill(&mut out);
        assert_eq!(out[..2], [at(5_480), at(5_480)]);
        let stats = cb.stats();
        assert_eq!((stats.xruns(), stats.late_frames()), (0, 0));
        // An underrun before a close is forgotten with it.
        cb.fill(&mut out);
        cb.fill(&mut out);
        assert_eq!(stats.xruns(), 2);
        gate.close();
        gate.close();
        cb.fill(&mut out);
        tx.push(&ramp(0, 480));
        assert!(gate.open());
        cb.fill(&mut out);
        assert_eq!(out[..2], [at(0), at(0)]);
        assert_eq!(out[958..], [at(479), at(479)]);
        assert_eq!(stats.late_frames(), 0);
    }

    #[test]
    fn the_media_clock_released_at_the_start_puts_every_frame_at_its_time() {
        use takt_clock::{Clock, SeekableClock};
        use takt_core::Timestamp;

        let time = Arc::new(ManualMonotonic::new());
        let clock = AudioMasterClock::new(
            48_000,
            Arc::clone(&time) as Arc<dyn MonotonicSource>,
            20_000_000,
        );
        let (mut tx, rx) = ring::ring(2, 4_800);
        let mut cb = OutputCallback::new(
            rx,
            clock.writer().unwrap(),
            Arc::clone(&time) as Arc<dyn MonotonicSource>,
        );
        let gate = cb.gate();
        let mut media = SeekableClock::new(clock);
        let mut out = [0.0_f32; 480 * 2];
        // 20 ms of device latency; three buffers of silence, then a seek to
        // 1 min whose sound is ring frame 0.
        let fill = |cb: &mut OutputCallback, out: &mut [f32]| {
            cb.set_latency(960);
            cb.fill(out);
        };
        for _ in 0..3 {
            fill(&mut cb, &mut out);
        }
        media.hold(Timestamp::from_millis(60_000));
        tx.push(&ramp(0, 2_400));
        assert!(gate.open());
        fill(&mut cb, &mut out);
        let start = gate.started_at().unwrap();
        assert_eq!(start, 1_440);
        media.release_at(Timestamp::from_samples(i64::try_from(start).unwrap(), 48_000).unwrap());
        // The clock says device frame 480 is at the output: the new sound is
        // still on its way, the picture waits at the target.
        assert_eq!(media.now().ticks(), 60 * 48_000);
        fill(&mut cb, &mut out);
        fill(&mut cb, &mut out);
        // Device frame 1 440, ring frame 0, is at the output now.
        assert_eq!(media.now().ticks(), 60 * 48_000);
        fill(&mut cb, &mut out);
        // Ring frame 480 at the output: 10 ms into the new position.
        assert_eq!(media.now().ticks(), 60 * 48_000 + 480);
    }

    #[test]
    fn without_a_latency_the_latency_is_unknown() {
        let (_, mut cb, _, _) = setup(960);
        cb.fill(&mut [0.0_f32; 480 * 2]);
        assert_eq!(cb.stats().latency_frames(), None);
    }

    #[test]
    fn the_gain_scales_every_format_and_mute_is_silence() {
        let (mut tx, mut cb, _, _) = setup(4_096);
        let gain = cb.gain();
        assert!((gain.get() - 1.0).abs() < f32::EPSILON);
        tx.push(&[0.8; 480 * 2]);
        gain.set(0.5);
        let mut out = [0.0_f32; 480 * 2];
        cb.fill(&mut out);
        assert!(out.iter().all(|&s| (s - 0.4).abs() < 1e-6));
        tx.push(&[1.0; 480 * 2]);
        let mut deep = [0_i32; 480 * 2];
        cb.fill_as(&mut deep);
        assert!(deep.iter().all(|&s| s == 1_073_741_824));
        gain.set(0.0);
        tx.push(&[1.0; 480 * 2]);
        cb.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.0), "mute");
        gain.set(7.0);
        assert!((gain.get() - 1.0).abs() < f32::EPSILON, "kept to 1");
        gain.set(f32::NAN);
        assert!(gain.get().abs() < f32::EPSILON);
    }
}
