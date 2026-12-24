// SPDX-License-Identifier: GPL-3.0-or-later
//! The sound path of the player: the default output device, or a thread that
//! stands in for its callback.
//!
//! The test source has no sound, so a feeder keeps the ring full of silence
//! and the device drives the audio master clock at its own pace. Without a
//! device, or with `TAKT_AUDIO=sim`, a thread reports a position every 10 ms
//! instead, and the player says so. `TAKT_AUDIO_DEVICE` names another output
//! device by a part of its name (a measuring run on a silent virtual device);
//! a name that fits none is simulated too, never the default device.
//!
//! A file with sound of its own ([`start_file`]) has no such feeder: its ring
//! is a timeline behind a gate (`takt_audio::Gate`), filled by the session
//! and by a thread of its own (a minimized window makes no pass)
//! through a [`Feed`] with what the file sounds like, and silent where the
//! file is. The simulated path of a file runs the same callback on a thread,
//! every 10 ms into a buffer nobody hears, so that the sound takes the same
//! way with and without a device.
//!
//! The feeder asks for real-time priority, as the callback does: at normal
//! priority it waited up to 165 ms for its time slice under load and the
//! ring ran dry (`docs/reviews/phase-0.md`, "Xruns unter Nebenlast").
//! [`FeederStats`] says what became of that request, how low the ring ran
//! before a fill and the longest time between two fills, for the overlay
//! and the measuring run.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use takt_audio::{
    Gain, Output, OutputCallback, OutputConfig, OutputStats, Priority, Producer, ring,
};
use takt_clock::{AudioMasterClock, MonotonicSource, SystemMonotonic};

use crate::sound::Feed;

/// Frames per second of the clock and the device.
pub const SAMPLE_RATE: u32 = 48_000;
/// Extrapolation limit of the clock: twice the 10 ms callback period.
const MAX_EXTRAPOLATION_NANOS: u64 = 20_000_000;
/// Stock of the ring: 100 ms of stereo.
const RING_FRAMES: usize = 4_800;
/// Stock of the ring of a file's sound: half a second of stereo. A thread
/// fills it every few milliseconds; this is how long it may be late.
const FILE_RING_FRAMES: usize = 24_000;
/// Frames per period of the simulated callback (10 ms).
const PERIOD_FRAMES: u64 = 480;
/// Frames the feeder pushes at most per fill, every 2 ms.
const FEED_FRAMES: usize = 480;

enum Kind {
    Device {
        // The wish of `TAKT_AUDIO_DEVICE`, `None` for the default device.
        wanted: Option<String>,
        // Keeps the stream alive. A stream may change threads (`cpal` 0.18
        // asserts `Send` for every host): a lost one is closed on another.
        output: Output,
        stats: Arc<OutputStats>,
        gain: Arc<Gain>,
        feeder: Arc<FeederStats>,
    },
    Simulated {
        reason: String,
    },
}

/// What the feeder saw of the ring since the last [`FeederStats::take`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingReading {
    /// The lowest stock of the ring found before a fill, in frames.
    pub lowest_frames: usize,
    /// The longest time between two fills, in nanoseconds.
    pub longest_gap_nanos: u64,
}

/// The ring as the feeder sees it: written by the feeder, taken by the
/// overlay and the measuring run. Nothing here is touched by the callback.
#[derive(Debug)]
pub struct FeederStats {
    // usize::MAX: no fill since the last take.
    lowest: AtomicUsize,
    longest_gap: AtomicU64,
    // Set once by the feeder before its first fill: `Err` holds the refusal.
    priority: OnceLock<Result<(), String>>,
}

impl Default for FeederStats {
    fn default() -> Self {
        Self {
            lowest: AtomicUsize::new(usize::MAX),
            longest_gap: AtomicU64::new(0),
            priority: OnceLock::new(),
        }
    }
}

impl FeederStats {
    /// One fill: the stock found before it, and the time since the fill
    /// before.
    fn record(&self, stock_frames: usize, gap_nanos: u64) {
        self.lowest.fetch_min(stock_frames, Ordering::Relaxed);
        self.longest_gap.fetch_max(gap_nanos, Ordering::Relaxed);
    }

    /// What became of the feeder's request for real-time priority, `None`
    /// before it asked.
    pub fn priority(&self) -> Option<String> {
        self.priority.get().map(|asked| match asked {
            Ok(()) => "real time".to_owned(),
            Err(why) => format!("normal, real time refused: {why}"),
        })
    }

    /// What came since the last take, and starts anew; `None` without a
    /// fill in between.
    pub fn take(&self) -> Option<RingReading> {
        let lowest = self.lowest.swap(usize::MAX, Ordering::Relaxed);
        let gap = self.longest_gap.swap(0, Ordering::Relaxed);
        (lowest != usize::MAX).then_some(RingReading {
            lowest_frames: lowest,
            longest_gap_nanos: gap,
        })
    }
}

/// What a device path measured, read when it stops.
pub struct DeviceSummary {
    /// The counters of the callback.
    pub stats: Arc<OutputStats>,
    /// What became of the real-time priority.
    pub priority: Priority,
    /// The ring over the whole run.
    pub ring: Option<RingReading>,
    /// What became of the feeder's real-time priority.
    pub feeder_priority: Option<String>,
}

/// A running sound path. Dropping it stops it too.
pub struct AudioPath {
    kind: Option<Kind>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// What the simulated device of a file was handed, left channel, from
    /// its first frame on: for the measurement of the A/V offset.
    #[cfg(all(test, takt_ffmpeg))]
    heard: Arc<std::sync::Mutex<Vec<f32>>>,
    /// The counters of the callback of that simulated device.
    #[cfg(all(test, takt_ffmpeg))]
    simulated: Option<Arc<OutputStats>>,
    /// What a test did to the simulated device of a file.
    #[cfg(all(test, takt_ffmpeg))]
    fault: Arc<Fault>,
}

/// The faults of a device, for the simulated one of a file.
#[cfg(all(test, takt_ffmpeg))]
#[derive(Default)]
struct Fault {
    /// The callback is called no more.
    dead: AtomicBool,
    /// And the device said why.
    lost: std::sync::Mutex<Option<String>>,
    /// Its driver hangs: closing it takes this many milliseconds.
    stuck_millis: std::sync::atomic::AtomicU64,
}

fn new_clock(source: &Arc<SystemMonotonic>) -> AudioMasterClock {
    AudioMasterClock::new(
        SAMPLE_RATE,
        Arc::clone(source) as Arc<dyn MonotonicSource>,
        MAX_EXTRAPOLATION_NANOS,
    )
}

/// Opens the output device; without one (or with `TAKT_AUDIO=sim`) a new
/// clock with a simulated callback thread. A clock hands out its writer once,
/// and after a failed open it is gone with the dropped callback, so the
/// simulation gets a clock of its own.
pub fn start(source: &Arc<SystemMonotonic>) -> (AudioMasterClock, AudioPath) {
    let stop = Arc::new(AtomicBool::new(false));
    let reason = if std::env::var("TAKT_AUDIO").as_deref() == Ok("sim") {
        "TAKT_AUDIO=sim".to_owned()
    } else {
        let clock = new_clock(source);
        let writer = clock.writer().expect("the writer of a new clock is free");
        let (mut tx, rx) = ring(2, RING_FRAMES);
        let callback =
            OutputCallback::new(rx, writer, Arc::clone(source) as Arc<dyn MonotonicSource>);
        let stats = callback.stats();
        let gain = callback.gain();
        // A stock before the first callback, or the stream starts with an xrun.
        tx.push(&vec![0.0_f32; RING_FRAMES * 2]);
        let config = OutputConfig {
            // Cargo.toml turns on the feature realtime of cpal.
            realtime: true,
            ..OutputConfig::default()
        };
        let wanted = std::env::var("TAKT_AUDIO_DEVICE").ok();
        match Output::open_on(config, callback, wanted.as_deref()) {
            Ok(output) => {
                let stats_of_feeder = Arc::new(FeederStats::default());
                let feeder = {
                    let stop = Arc::clone(&stop);
                    let seen = Arc::clone(&stats_of_feeder);
                    std::thread::spawn(move || feed(tx, &stop, &seen))
                };
                let path = AudioPath {
                    #[cfg(all(test, takt_ffmpeg))]
                    heard: Arc::default(),
                    #[cfg(all(test, takt_ffmpeg))]
                    simulated: None,
                    #[cfg(all(test, takt_ffmpeg))]
                    fault: Arc::default(),
                    kind: Some(Kind::Device {
                        wanted,
                        output,
                        stats,
                        gain,
                        feeder: stats_of_feeder,
                    }),
                    stop,
                    thread: Some(feeder),
                };
                return (clock, path);
            }
            Err(e) => e.to_string(),
        }
    };
    simulated_with(source, reason, stop)
}

/// The sound path of a file: the output device, or a thread in its place
/// (`silent` with the reason, `TAKT_AUDIO=sim`, no device), and the [`Feed`]
/// that fills its ring. Nothing plays until the feed is told to begin.
pub fn start_file(
    source: &Arc<SystemMonotonic>,
    silent: Option<&str>,
) -> (AudioMasterClock, AudioPath, Feed) {
    let stop = Arc::new(AtomicBool::new(false));
    let reason = if let Some(why) = silent {
        why.to_owned()
    } else if std::env::var("TAKT_AUDIO").as_deref() == Ok("sim") {
        "TAKT_AUDIO=sim".to_owned()
    } else {
        let clock = new_clock(source);
        let writer = clock.writer().expect("the writer of a new clock is free");
        let (tx, rx) = ring(2, FILE_RING_FRAMES);
        let mut callback =
            OutputCallback::new(rx, writer, Arc::clone(source) as Arc<dyn MonotonicSource>);
        let gate = callback.gate();
        let stats = callback.stats();
        let gain = callback.gain();
        let config = OutputConfig {
            realtime: true,
            ..OutputConfig::default()
        };
        let wanted = std::env::var("TAKT_AUDIO_DEVICE").ok();
        match Output::open_on(config, callback, wanted.as_deref()) {
            Ok(output) => {
                let path = AudioPath {
                    #[cfg(all(test, takt_ffmpeg))]
                    heard: Arc::default(),
                    #[cfg(all(test, takt_ffmpeg))]
                    simulated: None,
                    #[cfg(all(test, takt_ffmpeg))]
                    fault: Arc::default(),
                    kind: Some(Kind::Device {
                        wanted,
                        output,
                        stats,
                        gain,
                        // Nobody feeds silence: nothing is recorded in it.
                        feeder: Arc::new(FeederStats::default()),
                    }),
                    stop,
                    thread: None,
                };
                return (clock, path, Feed::new(tx, gate, SAMPLE_RATE));
            }
            Err(e) => e.to_string(),
        }
    };
    // A clock of its own, as in `start`.
    let clock = new_clock(source);
    let writer = clock.writer().expect("the writer of a new clock is free");
    let (tx, rx) = ring(2, FILE_RING_FRAMES);
    let mut callback =
        OutputCallback::new(rx, writer, Arc::clone(source) as Arc<dyn MonotonicSource>);
    let gate = callback.gate();
    #[cfg(all(test, takt_ffmpeg))]
    let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    #[cfg(all(test, takt_ffmpeg))]
    let simulated = callback.stats();
    #[cfg(all(test, takt_ffmpeg))]
    let fault = Arc::new(Fault::default());
    let thread = {
        let stop = Arc::clone(&stop);
        #[cfg(all(test, takt_ffmpeg))]
        let heard = Arc::clone(&heard);
        #[cfg(all(test, takt_ffmpeg))]
        let fault = Arc::clone(&fault);
        std::thread::spawn(move || {
            // What a device would be handed every 10 ms, at the pace of the wall clock.
            let mut buffer = [0.0_f32; FEED_FRAMES * 2];
            let started = Instant::now();
            let mut period = 0_u32;
            while !stop.load(Ordering::Relaxed) {
                #[cfg(all(test, takt_ffmpeg))]
                if fault.dead.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                callback.fill(&mut buffer);
                #[cfg(all(test, takt_ffmpeg))]
                heard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(buffer.iter().step_by(2));
                period = period.wrapping_add(1);
                let due = started + Duration::from_millis(10) * period;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
            #[cfg(all(test, takt_ffmpeg))]
            std::thread::sleep(Duration::from_millis(
                fault.stuck_millis.load(Ordering::Relaxed),
            ));
        })
    };
    let path = AudioPath {
        #[cfg(all(test, takt_ffmpeg))]
        heard,
        #[cfg(all(test, takt_ffmpeg))]
        simulated: Some(simulated),
        #[cfg(all(test, takt_ffmpeg))]
        fault,
        kind: Some(Kind::Simulated { reason }),
        stop,
        thread: Some(thread),
    };
    (clock, path, Feed::new(tx, gate, SAMPLE_RATE))
}

/// The feeder: asks for real-time priority, then keeps the ring full of
/// silence, a fill every 2 ms, until `stop`.
fn feed(mut tx: Producer, stop: &AtomicBool, seen: &FeederStats) {
    let raised = audio_thread_priority::promote_current_thread_to_real_time(
        u32::try_from(FEED_FRAMES).unwrap_or(u32::MAX),
        SAMPLE_RATE,
    );
    let _ = seen
        .priority
        .set(raised.as_ref().map(|_| ()).map_err(ToString::to_string));
    let silence = vec![0.0_f32; FEED_FRAMES * 2];
    let mut last = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let free = tx.free_frames();
        let now = Instant::now();
        let gap = u64::try_from((now - last).as_nanos()).unwrap_or(u64::MAX);
        seen.record(tx.capacity_frames().saturating_sub(free), gap);
        last = now;
        tx.push(&silence[..free.min(FEED_FRAMES) * 2]);
        std::thread::sleep(Duration::from_millis(2));
    }
    if let Ok(handle) = raised {
        // The thread ends anyway; a failed demotion changes nothing.
        let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
    }
}

/// A clock with a simulated callback thread and no device at all, whatever
/// the environment says: for tests, which must never open an output device.
pub fn simulated(source: &Arc<SystemMonotonic>, reason: &str) -> (AudioMasterClock, AudioPath) {
    simulated_with(source, reason.to_owned(), Arc::new(AtomicBool::new(false)))
}

fn simulated_with(
    source: &Arc<SystemMonotonic>,
    reason: String,
    stop: Arc<AtomicBool>,
) -> (AudioMasterClock, AudioPath) {
    let clock = new_clock(source);
    let writer = clock.writer().expect("the writer of a new clock is free");
    let thread = {
        let stop = Arc::clone(&stop);
        let source = Arc::clone(source);
        // Reports every 10 ms, as a WASAPI or PipeWire callback would, with
        // the times of the source the clock reads.
        std::thread::spawn(move || {
            let mut period = 0_u64;
            while !stop.load(Ordering::Relaxed) {
                writer.report(period * PERIOD_FRAMES, source.now_nanos());
                period += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };
    let path = AudioPath {
        #[cfg(all(test, takt_ffmpeg))]
        heard: Arc::default(),
        #[cfg(all(test, takt_ffmpeg))]
        simulated: None,
        #[cfg(all(test, takt_ffmpeg))]
        fault: Arc::default(),
        kind: Some(Kind::Simulated { reason }),
        stop,
        thread: Some(thread),
    };
    (clock, path)
}

impl AudioPath {
    /// One line for the start of the player.
    pub fn describe(&self) -> String {
        match &self.kind {
            Some(Kind::Device { wanted, output, .. }) => {
                let device = wanted
                    .as_ref()
                    .map_or("default device".to_owned(), |w| format!("device {w:?}"));
                format!(
                    "{device}, {:?}, buffer {:?}",
                    output.format(),
                    output.buffer()
                )
            }
            Some(Kind::Simulated { reason }) => {
                format!("SIMULATED ({reason}): no sound, a thread sets the clock")
            }
            None => "stopped".to_owned(),
        }
    }

    /// Sets the volume of the device (0 mutes); the simulated path has no
    /// sound and keeps nothing.
    pub fn set_volume(&self, volume: f32) {
        if let Some(Kind::Device { gain, .. }) = &self.kind {
            gain.set(volume);
        }
    }

    /// The counters of the device callback, `None` when simulated.
    pub fn device_stats(&self) -> Option<Arc<OutputStats>> {
        match &self.kind {
            Some(Kind::Device { stats, .. }) => Some(Arc::clone(stats)),
            _ => None,
        }
    }

    /// What the feeder saw of the ring, `None` when simulated.
    pub fn feeder_stats(&self) -> Option<Arc<FeederStats>> {
        match &self.kind {
            Some(Kind::Device { feeder, .. }) => Some(Arc::clone(feeder)),
            _ => None,
        }
    }

    /// Why the device plays no more, once it said that it is gone
    /// (`takt_audio::Output::lost`): the path is to be dropped and built
    /// anew. `None` while it plays, and for a thread in its place.
    pub fn lost(&self) -> Option<String> {
        match &self.kind {
            Some(Kind::Device { output, .. }) => output.lost(),
            #[cfg(all(test, takt_ffmpeg))]
            Some(Kind::Simulated { .. }) => self
                .fault
                .lost
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            _ => None,
        }
    }

    /// The simulated device of a file is gone and says `why`: its callback
    /// is called no more.
    #[cfg(all(test, takt_ffmpeg))]
    pub fn lose(&self, why: &str) {
        self.freeze();
        *self
            .fault
            .lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(why.to_owned());
    }

    /// Ends this path on a thread of its own (`takt-sound-retire`) and does
    /// not wait for it: for a path whose device is lost or does not answer.
    /// Closing a stream waits for the thread of the device (`cpal` joins it
    /// under WASAPI), and a driver that hangs would hold whoever closes it,
    /// here the interface. Dropping a path that plays stays as it is.
    pub fn retire(self) {
        let retired = std::thread::Builder::new()
            .name("takt-sound-retire".to_owned())
            .spawn(move || drop(self));
        // Without a thread the path was ended here, with the closure.
        if let Err(e) = retired {
            eprintln!("takt-player: sound: no thread to close the old device on: {e}");
        }
    }

    /// The driver of the simulated device of a file hangs: closing it takes
    /// `millis`.
    #[cfg(all(test, takt_ffmpeg))]
    pub fn stick(&self, millis: u64) {
        self.fault.stuck_millis.store(millis, Ordering::Relaxed);
    }

    /// The simulated device of a file hangs without a word: its callback is
    /// called no more.
    #[cfg(all(test, takt_ffmpeg))]
    pub fn freeze(&self) {
        self.fault.dead.store(true, Ordering::Relaxed);
    }

    /// What the simulated device of a file was handed so far, left channel.
    #[cfg(all(test, takt_ffmpeg))]
    pub fn heard(&self) -> Vec<f32> {
        self.heard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The counters of the callback of the simulated device of a file.
    #[cfg(all(test, takt_ffmpeg))]
    pub fn simulated_stats(&self) -> Option<Arc<OutputStats>> {
        self.simulated.clone()
    }

    /// Stops the path; for a device, what it measured.
    pub fn stop(mut self) -> Option<DeviceSummary> {
        self.halt()
    }

    fn halt(&mut self) -> Option<DeviceSummary> {
        let summary = match self.kind.take() {
            Some(Kind::Device {
                output,
                stats,
                feeder,
                ..
            }) => {
                // Read after the callbacks ran: a refusal comes before the first.
                let priority = output.priority();
                drop(output);
                Some(DeviceSummary {
                    stats,
                    priority,
                    ring: feeder.take(),
                    feeder_priority: feeder.priority(),
                })
            }
            _ => None,
        };
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        summary
    }
}

impl Drop for AudioPath {
    fn drop(&mut self) {
        let _ = self.halt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feeder_keeps_the_lowest_stock_and_the_longest_gap_until_taken() {
        let stats = FeederStats::default();
        assert_eq!(stats.take(), None, "no fill yet");
        stats.record(4_000, 2_000_000);
        stats.record(1_200, 45_000_000);
        stats.record(4_700, 2_100_000);
        assert_eq!(
            stats.take(),
            Some(RingReading {
                lowest_frames: 1_200,
                longest_gap_nanos: 45_000_000,
            })
        );
        assert_eq!(stats.take(), None, "taken: it starts anew");
        stats.record(4_800, 1_000_000);
        assert_eq!(stats.take().map(|r| r.lowest_frames), Some(4_800));
    }

    #[test]
    fn the_feeder_asks_for_real_time_priority_before_it_fills() {
        let (tx, _rx) = ring(2, RING_FRAMES);
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(FeederStats::default());
        assert_eq!(seen.priority(), None, "not asked yet");
        let thread = {
            let stop = Arc::clone(&stop);
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || feed(tx, &stop, &seen))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.take().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        let priority = seen.priority();
        assert!(priority.is_some(), "the feeder filled without asking");
        // Windows grants it to every process (MMCSS); Linux only with rtkit
        // or an rtprio limit, which a CI runner need not have.
        #[cfg(windows)]
        assert_eq!(priority.as_deref(), Some("real time"));
    }
}
