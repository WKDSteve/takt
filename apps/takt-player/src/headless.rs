// SPDX-License-Identifier: GPL-3.0-or-later
//! The headless run of Phase 0: the playback loop over [`NullBackend`] for a
//! few seconds, then the measurements of the scheduler and the audio path.
//! It stays as `--headless`: the numbers of `docs/PHASE-0.md` are measured
//! with it, on all three platforms and without a window.
//!
//! `--fps`, `--hz` and `--seconds` set the rate of the source, the refresh
//! rate of the simulated display and the length of the run; the A/B protocol
//! of `docs/reviews/phase-0.md` (`scripts/ab-measure.py`) reads the last
//! line, `takt-ab key=value ...`. `--mpv SOURCE` measures libmpv on a file
//! instead (`crate::mpv`), in a build that links it, and `--own FILE` the own
//! pipeline (demux and decode helpers, the session of the window) on a file,
//! without a window and without sound.

// Dieses Modul formatiert ausschliesslich Messwerte fuer die Ausgabe. Zeit
// wird hier nie gerechnet, nur angezeigt — deshalb ist Gleitkomma erlaubt.
#![allow(clippy::cast_precision_loss)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use takt_backend::{NullBackend, Pattern, Presentation, Scheduler, VideoBackend};
use takt_clock::{Clock, SystemMonotonic};
use takt_core::{
    ColorPrimaries, ColorRange, FrameMeta, PixelFormat, Rational, Source, Timestamp,
    TransferFunction,
};

use crate::audio::{self, DeviceSummary};

/// The longest `--mpv-early`: a tenth of a second (`crate::mpv` has the same bound).
const MAX_EARLY_MICROS: u32 = 100_000;
/// The longest run `--seconds` takes: a day.
const MAX_SECONDS: i64 = 86_400;

/// What a headless run measures with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// Frame rate of the test source. Default 24000/1001: the NTSC rate
    /// shows rounding errors first.
    pub fps: Rational,
    /// Refresh rate of the simulated display. Default 60.
    pub hz: Rational,
    /// Length of the source in seconds. Default 3.
    pub seconds: i64,
    /// `--mpv SOURCE`: measure libmpv on this file or URL of mpv instead of
    /// the test source; `--fps` is then the rate of the file.
    pub mpv: Option<String>,
    /// `--mpv-early MICROS`: how long before its time mpv hands a frame out
    /// (`video-timing-offset`), at most a tenth of a second. Without the
    /// option the backend takes half the display period.
    pub mpv_early_micros: Option<u32>,
    /// `--own FILE`: measure the own pipeline on this file instead of the
    /// test source; `--fps` is then the rate of the file.
    pub own: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            fps: Rational::lit(24_000, 1_001),
            hz: Rational::lit(60, 1),
            seconds: 3,
            mpv: None,
            mpv_early_micros: None,
            own: None,
        }
    }
}

impl Options {
    /// Reads `--fps N[/D]`, `--hz N[/D]`, `--seconds N` and `--mpv SOURCE`
    /// from the arguments of the program; everything else is left to `main`.
    ///
    /// # Errors
    ///
    /// A text for the user when a value is missing, not a number, or out of
    /// range (rates from 1 to 1000 per second, 1 to 86400 seconds).
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{arg} needs a value"))
                    .map(String::as_str)
            };
            match arg.as_str() {
                "--fps" => options.fps = rate(arg, value()?)?,
                "--hz" => options.hz = rate(arg, value()?)?,
                "--mpv" => options.mpv = Some(value()?.to_owned()),
                "--own" => options.own = Some(value()?.to_owned()),
                "--mpv-early" => {
                    let text = value()?;
                    let micros = text
                        .parse()
                        .ok()
                        .filter(|&us: &u32| us <= MAX_EARLY_MICROS)
                        .ok_or_else(|| {
                            format!("{arg} {text}: 0 to {MAX_EARLY_MICROS} microseconds")
                        })?;
                    options.mpv_early_micros = Some(micros);
                }
                "--seconds" => {
                    let text = value()?;
                    options.seconds = text
                        .parse()
                        .ok()
                        .filter(|s| (1..=MAX_SECONDS).contains(s))
                        .ok_or_else(|| format!("{arg} {text}: 1 to {MAX_SECONDS} seconds"))?;
                }
                _ => {}
            }
        }
        Ok(options)
    }

    /// The period of the simulated display in nanoseconds, rounded down.
    fn display_period_nanos(&self) -> u64 {
        // Both parts are positive and the rate is at most 1000 (see `rate`).
        let nanos = 1_000_000_000_i128 * i128::from(self.hz.den()) / i128::from(self.hz.num());
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }
}

/// How long to sleep until the next refresh of a display that started at
/// zero and refreshes every `period_nanos`, `elapsed` after its start.
///
/// The refreshes lie on a fixed grid. A pass that took longer than a period
/// misses the refreshes in between, as on a real display: they are not made
/// up for in a burst of passes afterwards, which would count as repeats that
/// no screen ever showed.
pub fn until_next_refresh(elapsed: Duration, period_nanos: u64) -> Duration {
    let period = u128::from(period_nanos.max(1));
    let elapsed = elapsed.as_nanos();
    let next = (elapsed / period + 1) * period;
    Duration::from_nanos(u64::try_from(next - elapsed).unwrap_or(u64::MAX))
}

/// Where the time of the passes goes: the work of a pass, how late the loop
/// wakes after the refresh it slept towards, and the refreshes it missed.
///
/// A pass aims at a refresh of the grid (`target`, the first at zero), wakes
/// at `started` and is done at `ended`, all measured from the start of the
/// run. Long work points at the pass itself; a late wake-up with short work
/// points at a thread that is not given the processor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassTimes {
    /// Longest time between the starts of two passes.
    pub longest_gap: Duration,
    /// Longest work of one pass (`started` to `ended`).
    pub longest_work: Duration,
    /// Latest wake-up after the refresh a pass aimed at.
    pub latest_wake: Duration,
    /// Refreshes of the grid that no pass aimed at.
    pub missed: u64,
    previous: Option<(Duration, Duration)>,
}

impl PassTimes {
    /// Records one pass on a grid of `period_nanos`.
    pub fn record(
        &mut self,
        target: Duration,
        started: Duration,
        ended: Duration,
        period_nanos: u64,
    ) {
        self.longest_work = self.longest_work.max(ended.saturating_sub(started));
        self.latest_wake = self.latest_wake.max(started.saturating_sub(target));
        if let Some((previous_target, previous_started)) = self.previous {
            self.longest_gap = self
                .longest_gap
                .max(started.saturating_sub(previous_started));
            let span = target.saturating_sub(previous_target).as_nanos();
            let refreshes = span / u128::from(period_nanos.max(1));
            let skipped = u64::try_from(refreshes.saturating_sub(1)).unwrap_or(u64::MAX);
            self.missed = self.missed.saturating_add(skipped);
        }
        self.previous = Some((target, started));
    }
}

/// A rate as `N` or `N/D`, from 1 to 1000 per second.
fn rate(option: &str, text: &str) -> Result<Rational, String> {
    let (num, den) = text.split_once('/').unwrap_or((text, "1"));
    let parsed = num
        .parse::<i64>()
        .ok()
        .zip(den.parse::<i64>().ok())
        .filter(|&(num, den)| den > 0 && num >= den && num / den <= 1_000)
        .and_then(|(num, den)| Rational::new(num, den));
    parsed.ok_or_else(|| format!("{option} {text}: a rate from 1 to 1000, as N or N/D"))
}

/// The measuring run without a window (`takt-player --headless`).
///
/// # Errors
///
/// A text for the user when `--mpv` cannot be measured: a build without
/// libmpv, or a source mpv does not play.
pub fn run(options: &Options) -> Result<(), String> {
    match (&options.own, &options.mpv) {
        (Some(_), Some(_)) => Err("--own and --mpv: one run measures one path".to_owned()),
        (Some(source), None) => run_own(source, options),
        (None, Some(source)) => run_mpv(source, options),
        (None, None) => {
            run_null(options);
            Ok(())
        }
    }
}

/// How long the own pipeline has to open a file in a measuring run.
const OWN_OPEN: Duration = Duration::from_secs(30);
/// The start of a run that is left out of the errors: the clock and the
/// first frames settle (`crate::mpv` leaves out the same).
const OWN_SETTLE: Duration = Duration::from_secs(1);

/// What a run of the own pipeline measured.
#[derive(Debug, Default)]
struct OwnReport {
    /// Passes of the simulated display.
    passes: u64,
    /// Passes with a new frame.
    shown: u64,
    /// Passes without a new frame.
    repeated: u64,
    /// The clock of the session minus the timestamp of each frame handed out
    /// after the first second, in microseconds: positive when the frame is
    /// behind the clock.
    errors_micros: Vec<i64>,
    /// Wall time of the run.
    elapsed: Duration,
}

impl OwnReport {
    /// The magnitudes of the errors, sorted.
    fn magnitudes(&self) -> Vec<u64> {
        let mut all: Vec<u64> = self
            .errors_micros
            .iter()
            .map(|e| e.unsigned_abs())
            .collect();
        all.sort_unstable();
        all
    }

    /// Mean of the error magnitudes in microseconds, `None` without a frame.
    fn mean_abs_micros(&self) -> Option<u64> {
        let all = self.magnitudes();
        let count = u64::try_from(all.len()).ok().filter(|&n| n > 0)?;
        let sum: u128 = all.iter().map(|&e| u128::from(e)).sum();
        u64::try_from(sum / u128::from(count)).ok()
    }

    /// The error magnitude that `num / den` of the frames stay at or below.
    fn quantile_abs_micros(&self, num: usize, den: usize) -> Option<u64> {
        let all = self.magnitudes();
        let last = all.len().checked_sub(1)?;
        // The smallest rank that covers the share, counted from one.
        let rank = (all.len() * num).div_ceil(den.max(1)).max(1);
        all.get((rank - 1).min(last)).copied()
    }

    /// The latest and the earliest frame, both as magnitudes.
    fn worst_micros(&self) -> (i64, i64) {
        let late = self.errors_micros.iter().copied().max().unwrap_or(0).max(0);
        let early = self.errors_micros.iter().copied().min().unwrap_or(0).min(0);
        (late, early.saturating_neg())
    }
}

/// The own pipeline on a file: the session of the window, one pass per
/// refresh of the simulated display, no window and no output device.
fn run_own(source: &str, options: &Options) -> Result<(), String> {
    let mut session = crate::session::Session::measuring(Arc::new(SystemMonotonic::new()));
    session
        .open_file(std::path::Path::new(source))
        .map_err(|why| format!("{source}: {why}"))?;
    let asked = Instant::now();
    loop {
        match session.poll_open() {
            Some(Ok(())) => break,
            Some(Err(why)) => return Err(format!("{source}: {why}")),
            None if asked.elapsed() > OWN_OPEN => {
                return Err(format!("{source}: not open after {} s", OWN_OPEN.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    let opened = asked.elapsed();
    let period_nanos = options.display_period_nanos();
    session.set_display_period(i64::try_from(period_nanos).ok());

    // As the render thread of the window does (`crate::ui`): a loop at normal priority misses
    // refreshes on a busy machine, and every missed one is a frame the pipeline had ready.
    let raised = crate::ui::raise_priority(std::env::consts::OS);
    let priority = crate::ui::priority_label(&raised);

    let mut report = OwnReport::default();
    let length = Duration::from_secs(u64::try_from(options.seconds).unwrap_or(0));
    let started = Instant::now();
    while started.elapsed() < length {
        let frame = session.next_frame().map_err(|e| format!("{source}: {e}"))?;
        match frame {
            Some(frame) => {
                report.shown += 1;
                // Positive: the frame comes after its time on the clock.
                let error = -session.clock().until_nanos(frame.get().meta().pts) / 1_000;
                if started.elapsed() >= OWN_SETTLE {
                    report.errors_micros.push(error);
                }
            }
            None if session.is_eof() => break,
            None => report.repeated += 1,
        }
        report.passes += 1;
        std::thread::sleep(until_next_refresh(started.elapsed(), period_nanos));
    }
    report.elapsed = started.elapsed();
    if let Ok(handle) = raised {
        // The report needs no priority; a failed demotion changes nothing for it.
        let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
    }
    let stats = session.stats();

    let number = |n: Option<u64>| n.map_or("-".to_owned(), |n| n.to_string());
    let (late, early) = report.worst_micros();
    let (fps, hz, seconds) = (options.fps, options.hz, options.seconds);
    println!("Takt Player — eigene Pipeline (kopflos)");
    println!("  Quelle       {source}");
    println!("  Bild         {}", session.source_line());
    println!("  Anzeige      {hz} Hz simuliert");
    println!("  Audio        {}", session.audio_line());
    println!("  geoeffnet    nach {} ms", opened.as_millis());
    println!("  Prioritaet   {priority} (Schleife der Anzeige)");
    println!();
    println!("Messwerte");
    println!("  dargestellt     {}", report.shown);
    println!("  wiederholt      {}", report.repeated);
    println!("  verworfen       {}", stats.dropped);
    println!("  dekodiert       {}", stats.decoded);
    println!(
        "  Fehler Mittel   {} us (Uhr der Session - Zeitstempel des Frames)",
        number(report.mean_abs_micros())
    );
    println!(
        "  Fehler p99      {} us",
        number(report.quantile_abs_micros(99, 100))
    );
    println!("  Fehler max spaet {late} us, frueh {early} us");
    println!();
    println!(
        "takt-ab backend=own fps={fps} hz={hz} seconds={seconds} elapsed_ms={} passes={} shown={} \
         repeated={} dropped={} decoded={} mean_us={} p99_us={} late_us={late} early_us={early} \
         audio=sim xruns=- open_ms={} priority={}",
        report.elapsed.as_millis(),
        report.passes,
        report.shown,
        report.repeated,
        stats.dropped,
        stats.decoded,
        number(report.mean_abs_micros()),
        number(report.quantile_abs_micros(99, 100)),
        opened.as_millis(),
        if priority == "real time" {
            "rt"
        } else {
            "normal"
        },
    );
    Ok(())
}

#[cfg(takt_libmpv)]
fn run_mpv(source: &str, options: &Options) -> Result<(), String> {
    let early = options.mpv_early_micros;
    let report = crate::mpv::measure(source, options.hz, options.seconds, early)?;
    crate::mpv::print(source, options.hz, options.seconds, &report);
    Ok(())
}

#[cfg(not(takt_libmpv))]
fn run_mpv(_source: &str, _options: &Options) -> Result<(), String> {
    Err("--mpv: this build has no libmpv (TAKT_LIBMPV_DIR, docs/BUILD.md)".to_owned())
}

/// What the presentation loop did.
struct Presented {
    /// Passes made, one per refresh it did not miss.
    passes: u64,
    /// Where the time of the passes went.
    times: PassTimes,
    /// From the first pass to the end of the source.
    elapsed: Duration,
    /// What became of its request for real-time priority.
    priority: Result<(), String>,
}

/// The presentation loop: one pass per refresh of the simulated display, as
/// a renderer would be called, until the end of the source.
///
/// The loop asks for real-time priority first, as the feeder of the audio
/// ring does: under load at normal priority it woke up to 323 ms after its
/// refresh (`docs/reviews/phase-0.md`, „Präsentation unter Nebenlast“).
/// It sleeps after every pass, so the priority never holds the processor.
fn present(
    backend: &mut NullBackend,
    scheduler: &mut Scheduler,
    clock: &takt_clock::AudioMasterClock,
    period_ns: u64,
) -> Presented {
    // The frames of one refresh at the rate of the audio clock: what the
    // request is sized by (rtkit under Linux; Windows ignores it).
    let frames = u64::from(audio::SAMPLE_RATE) * period_ns / 1_000_000_000;
    let raised = audio_thread_priority::promote_current_thread_to_real_time(
        u32::try_from(frames.max(1)).unwrap_or(u32::MAX),
        audio::SAMPLE_RATE,
    );
    let priority = raised.as_ref().map(|_| ()).map_err(ToString::to_string);

    // The passes follow a fixed grid from the start: sleeping one period
    // after each pass would add the work of the pass to every period and
    // let the display run slow.
    backend.set_display_period(i64::try_from(period_ns).ok());
    let started = Instant::now();
    let mut passes = 0_u64;
    let mut times = PassTimes::default();
    let mut target = Duration::ZERO;
    loop {
        let pass_started = started.elapsed();
        let frame = match backend.next_frame(clock) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("Dekodierfehler: {e}");
                break;
            }
        };
        match scheduler.accept(clock, frame.as_ref(), backend.is_eof()) {
            Presentation::Eof => break,
            Presentation::Shown { .. } | Presentation::Repeated => {}
        }
        drop(frame); // Frame zurueck in den Pool
        passes += 1;
        let pass_ended = started.elapsed();
        times.record(target, pass_started, pass_ended, period_ns);
        let wait = until_next_refresh(pass_ended, period_ns);
        target = pass_ended + wait;
        std::thread::sleep(wait);
    }
    let elapsed = started.elapsed();
    if let Ok(handle) = raised {
        // The report that follows needs no priority; a failed demotion
        // changes nothing for it.
        let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
    }
    Presented {
        passes,
        times,
        elapsed,
        priority,
    }
}

/// The scheduler of takt on [`NullBackend`].
fn run_null(options: &Options) {
    let fps = options.fps;
    let duration = Timestamp::from_millis(options.seconds * 1_000);

    let meta = FrameMeta {
        width: 1920,
        height: 1080,
        format: PixelFormat::Nv12,
        primaries: ColorPrimaries::Bt709,
        transfer: TransferFunction::Bt709,
        range: ColorRange::Limited,
        detail: takt_core::ColorDetail::default(),
        pts: Timestamp::from_millis(0),
    };

    let source = Arc::new(SystemMonotonic::new());
    let (clock, audio) = audio::start(&source);

    let mut backend = NullBackend::new(meta, fps, duration, Pattern::Motion, 6);
    let info = match backend.open(&Source::named("null://motion")) {
        Ok(info) => info,
        Err(e) => {
            eprintln!("Quelle konnte nicht geoeffnet werden: {e}");
            std::process::exit(1);
        }
    };

    let period_ns = options.display_period_nanos();
    println!("Takt Player — Phase 0 (kopflos)");
    println!("  Backend      {}", backend.name());
    println!(
        "  Geometrie    {}x{} {:?}",
        meta.width, meta.height, meta.format
    );
    println!("  Rate         {fps} fps");
    println!(
        "  Framedauer   {:.3} ms",
        info.frame_duration_nanos().unwrap_or(0) as f64 / 1e6
    );
    println!(
        "  Anzeige      {} Hz ({:.3} ms je Durchlauf)",
        options.hz,
        period_ns as f64 / 1e6
    );
    println!("  Frames       {}", backend.total_frames());
    println!("  Audio        {}", audio.describe());
    println!();

    let mut scheduler = Scheduler::new();
    let frame_ns = info.frame_duration_nanos().unwrap_or(16_666_667);

    let Presented {
        passes: pass,
        times,
        elapsed,
        priority: loop_priority,
    } = present(&mut backend, &mut scheduler, &clock, period_ns);

    let simulated = audio.device_stats().is_none();
    let device = audio.stop();

    let s = scheduler.stats();
    let b = backend.stats();
    let p99 = s.quantile_upper_micros(99, 100);
    println!("Messwerte");
    println!("  dargestellt     {}", s.shown);
    println!(
        "  wiederholt      {} ({:.1} %)",
        s.repeated,
        s.repeat_ratio()
    );
    println!("  verworfen       {}", b.dropped);
    println!(
        "  Fehler Mittel   {:.3} ms",
        s.mean_abs_error_nanos() as f64 / 1e6
    );
    println!(
        "  Fehler p99      {}",
        p99.map_or("-".to_owned(), |us| format!("<{:.3} ms", us as f64 / 1e3))
    );
    println!(
        "  Fehler max spaet {:.3} ms",
        s.worst_late_nanos as f64 / 1e6
    );
    println!(
        "  Fehler max frueh {:.3} ms",
        s.worst_early_nanos as f64 / 1e6
    );
    println!(
        "  Durchlaeufe     laengste Luecke {:.1} ms, Arbeit max {:.1} ms, Aufwachen max {:.1} ms spaet, {} Refreshes ausgefallen",
        times.longest_gap.as_micros() as f64 / 1e3,
        times.longest_work.as_micros() as f64 / 1e3,
        times.latest_wake.as_micros() as f64 / 1e3,
        times.missed
    );
    match &loop_priority {
        Ok(()) => println!("  Hauptschleife   real time"),
        Err(why) => println!("  Hauptschleife   normal, real time refused: {why}"),
    }
    println!("  Endposition     {}", clock.now());
    println!("  Framedauer      {:.3} ms", frame_ns as f64 / 1e6);
    let mut xruns = None;
    let mut ring = None;
    let mut feeder_rt = None;
    if let Some(DeviceSummary {
        stats: a,
        priority,
        ring: fed,
        feeder_priority,
    }) = device
    {
        xruns = Some(a.xruns());
        ring = fed;
        if let Some(r) = fed {
            println!(
                "  Ring            tiefster Stand {} Frames ({:.1} ms), laengste Luecke zwischen zwei Fuellungen {:.1} ms",
                r.lowest_frames,
                r.lowest_frames as f64 * 1e3 / f64::from(crate::audio::SAMPLE_RATE),
                r.longest_gap_nanos as f64 / 1e6
            );
        }
        println!("  Prioritaet      {priority}");
        if let Some(p) = &feeder_priority {
            println!("  Fuell-Thread    {p}");
        }
        feeder_rt = feeder_priority.map(|p| u64::from(p == "real time"));
        println!(
            "  Audio           {} Callbacks, {} Xruns, {} Frames Stille",
            a.callbacks(),
            a.xruns(),
            a.silent_frames()
        );
        match a.latency_frames() {
            Some(frames) => println!(
                "  Geraetelatenz   {frames} Frames ({:.1} ms), von der Uhr abgezogen",
                frames as f64 * 1e3 / f64::from(crate::audio::SAMPLE_RATE)
            ),
            None => println!("  Geraetelatenz   unbekannt, nicht abgezogen"),
        }
        if let Some(at) = a.last_xrun_nanos() {
            println!("  letzter Xrun    bei {:.3} s", at as f64 / 1e9);
        }
        // Obergrenzen der Klassen: nie zu niedrig, hoechstens 25 % zu hoch.
        let r = a.runtime();
        let q = |num, den| {
            r.quantile_micros(num, den)
                .map_or("-".to_owned(), |us| format!("<{us} us"))
        };
        println!(
            "  Callback-Zeit   p50 {}  p99 {}  p99.99 {}  max {:.1} us",
            q(1, 2),
            q(99, 100),
            q(9_999, 10_000),
            r.max_nanos() as f64 / 1e3
        );
    }
    println!();
    println!("Histogramm der Fehlerbetraege");
    for (i, count) in s.histogram.iter().enumerate() {
        if *count == 0 {
            continue;
        }
        let lo = if i == 0 { 0 } else { 1_u32 << i };
        let hi = 1_u32 << (i + 1);
        println!(
            "  {lo:>6}..{hi:<6} us  {:>5}  {}",
            count,
            "#".repeat((*count as usize).min(40))
        );
    }
    println!();
    // The line scripts/ab-measure.py reads; a missing number is `-`.
    let number = |n: Option<u64>| n.map_or("-".to_owned(), |n| n.to_string());
    println!(
        "takt-ab backend={} fps={fps} hz={} seconds={} elapsed_ms={} passes={pass} shown={} \
         repeated={} dropped={} mean_us={} p99_us={} late_us={} early_us={} audio={} xruns={} \
         ring_low_frames={} fill_gap_us={} feeder_rt={} pass_gap_us={} work_max_us={} \
         wake_late_us={} missed={} loop_rt={}",
        backend.name(),
        options.hz,
        options.seconds,
        elapsed.as_millis(),
        s.shown,
        s.repeated,
        b.dropped,
        s.mean_abs_error_nanos() / 1_000,
        number(p99),
        s.worst_late_nanos / 1_000,
        s.worst_early_nanos.saturating_abs() / 1_000,
        if simulated { "simulated" } else { "device" },
        number(xruns),
        number(ring.map(|r| r.lowest_frames as u64)),
        number(ring.map(|r| r.longest_gap_nanos / 1_000)),
        number(feeder_rt),
        times.longest_gap.as_micros(),
        times.longest_work.as_micros(),
        times.latest_wake.as_micros(),
        times.missed,
        u8::from(loop_priority.is_ok()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&a| a.to_owned()).collect()
    }

    #[test]
    fn the_own_pipeline_is_measured_on_a_file_and_never_together_with_mpv() {
        let options =
            Options::parse(&args(&["takt-player", "--headless", "--own", "a.mkv"])).unwrap();
        assert_eq!(options.own.as_deref(), Some("a.mkv"));
        assert_eq!(options.mpv, None);
        let both = Options::parse(&args(&["--own", "a.mkv", "--mpv", "b.mkv"])).unwrap();
        assert_eq!(
            run(&both),
            Err("--own and --mpv: one run measures one path".to_owned())
        );
        assert!(Options::parse(&args(&["--own"])).is_err());
        // A file that is not there ends the run with its name, not with a panic or a wait.
        let missing = Options::parse(&args(&["--own", "no-such-file.mkv"])).unwrap();
        assert_eq!(
            run(&missing),
            Err("no-such-file.mkv: no such file".to_owned())
        );
    }

    #[test]
    fn the_errors_of_a_run_are_summed_up_without_rounding_a_frame_away() {
        let report = OwnReport {
            errors_micros: vec![-300, 100, 200, 4_000],
            ..OwnReport::default()
        };
        assert_eq!(report.mean_abs_micros(), Some(1_150));
        assert_eq!(report.quantile_abs_micros(1, 2), Some(200));
        assert_eq!(report.quantile_abs_micros(99, 100), Some(4_000));
        assert_eq!(report.worst_micros(), (4_000, 300));
        let empty = OwnReport::default();
        assert_eq!(empty.mean_abs_micros(), None);
        assert_eq!(empty.quantile_abs_micros(99, 100), None);
        assert_eq!(empty.worst_micros(), (0, 0));
    }

    #[test]
    fn without_options_the_run_of_phase_0() {
        let options = Options::parse(&args(&["takt-player", "--headless"])).unwrap();
        assert_eq!(options, Options::default());
        assert_eq!(options.fps, Rational::lit(24_000, 1_001));
        assert_eq!(options.display_period_nanos(), 16_666_666);
    }

    #[test]
    fn rates_as_a_number_or_a_fraction() {
        let options = Options::parse(&args(&[
            "--headless",
            "--fps",
            "50",
            "--hz",
            "120000/1001",
            "--seconds",
            "300",
        ]))
        .unwrap();
        assert_eq!(options.fps, Rational::lit(50, 1));
        assert_eq!(options.hz, Rational::lit(120_000, 1_001));
        assert_eq!(options.seconds, 300);
        assert_eq!(options.display_period_nanos(), 8_341_666);
        assert_eq!(options.mpv, None);
        let options = Options::parse(&args(&["--headless", "--mpv", "a b.mkv"])).unwrap();
        assert_eq!(options.mpv.as_deref(), Some("a b.mkv"));
        assert_eq!(options.mpv_early_micros, None, "the backend decides");
        let options = Options::parse(&args(&["--headless", "--mpv-early", "0"])).unwrap();
        assert_eq!(options.mpv_early_micros, Some(0));
    }

    #[test]
    fn a_late_pass_waits_for_the_next_refresh_and_makes_up_for_none() {
        let period = 16_666_666;
        let after = |nanos| until_next_refresh(Duration::from_nanos(nanos), period).as_nanos();
        assert_eq!(after(0), 16_666_666);
        assert_eq!(after(1_000_000), 15_666_666);
        // Exactly on a refresh: the next one, not this one again.
        assert_eq!(after(16_666_666), 16_666_666);
        // A pass of 50 ms missed two refreshes; the wait is to the fourth, never zero.
        assert_eq!(after(50_000_000), 4 * 16_666_666 - 50_000_000);
        assert_eq!(until_next_refresh(Duration::from_secs(1), 0).as_nanos(), 1);
    }

    #[test]
    fn a_pass_that_wakes_late_is_told_apart_from_one_that_works_long() {
        let period = 16_666_666;
        let ms = Duration::from_millis;
        let refresh = |n: u32| Duration::from_nanos(period) * n;
        let mut times = PassTimes::default();
        // On time: the first pass at zero, the next one refresh later.
        times.record(ms(0), ms(0), ms(1), period);
        times.record(refresh(1), refresh(1), refresh(1) + ms(1), period);
        assert_eq!(times.missed, 0);
        assert_eq!(times.latest_wake, Duration::ZERO);
        assert_eq!(times.longest_work, ms(1));
        assert_eq!(times.longest_gap, refresh(1));
        // Woken 50 ms late for refresh 2: three refreshes ahead, two missed.
        times.record(refresh(2), refresh(2) + ms(50), refresh(2) + ms(51), period);
        times.record(refresh(5), refresh(5), refresh(5) + ms(1), period);
        assert_eq!(times.latest_wake, ms(50));
        assert_eq!(times.longest_work, ms(1), "the work stayed short");
        assert_eq!(times.missed, 2);
        assert_eq!(times.longest_gap, refresh(1) + ms(50));
        // A pass of 40 ms on time misses the two refreshes during its work.
        times.record(refresh(6), refresh(6), refresh(6) + ms(40), period);
        times.record(refresh(9), refresh(9), refresh(9) + ms(1), period);
        assert_eq!(times.longest_work, ms(40));
        assert_eq!(times.latest_wake, ms(50));
        assert_eq!(times.missed, 4);
    }

    #[test]
    fn the_presentation_loop_asks_for_real_time_priority_and_plays_to_the_end() {
        let meta = FrameMeta {
            width: 64,
            height: 36,
            format: PixelFormat::Nv12,
            primaries: ColorPrimaries::Bt709,
            transfer: TransferFunction::Bt709,
            range: ColorRange::Limited,
            detail: takt_core::ColorDetail::default(),
            pts: Timestamp::from_millis(0),
        };
        let fps = Rational::lit(25, 1);
        let duration = Timestamp::from_millis(200);
        let source = Arc::new(SystemMonotonic::new());
        let (clock, audio) = audio::simulated(&source, "test");
        let mut backend = NullBackend::new(meta, fps, duration, Pattern::Motion, 6);
        backend.open(&Source::named("null://motion")).unwrap();
        let mut scheduler = Scheduler::new();
        let presented = present(&mut backend, &mut scheduler, &clock, 16_666_666);
        audio.stop();
        assert!(presented.passes > 0, "the loop made no pass");
        assert!(presented.elapsed >= Duration::from_millis(150));
        // Windows grants it to every process (MMCSS); Linux only with rtkit
        // or an rtprio limit, which a CI runner need not have.
        #[cfg(windows)]
        assert_eq!(presented.priority, Ok(()));
        #[cfg(not(windows))]
        let _ = presented.priority;
    }

    #[test]
    fn a_value_out_of_range_is_named() {
        for bad in [
            &["--fps"][..],
            &["--fps", "0"],
            &["--fps", "-24"],
            &["--fps", "24/0"],
            &["--fps", "1/2"],
            &["--fps", "1001"],
            &["--hz", "sixty"],
            &["--hz", "60/"],
            &["--mpv"],
            &["--mpv-early", "100001"],
            &["--mpv-early", "-1"],
            &["--seconds", "0"],
            &["--seconds", "86401"],
            &["--seconds", "1.5"],
        ] {
            let err = Options::parse(&args(bad)).unwrap_err();
            assert!(err.starts_with(bad[0]), "{bad:?}: {err}");
        }
    }
}
