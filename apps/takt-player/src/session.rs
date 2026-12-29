// SPDX-License-Identifier: GPL-3.0-or-later
//! What plays, and the one clock it plays on.
//!
//! A [`Session`] is either the test picture or a file:
//!
//! * **The test picture** ([`NullBackend`]): the sound path of the player
//!   (`takt-audio`, cpal) plays silence on the output device, and that device
//!   drives the audio master clock, wrapped in a [`SeekableClock`].
//! * **A file** (`MpvBackend`, in a build that links libmpv): mpv plays the
//!   sound on its own device, and the audio master clock follows the sound
//!   position of mpv.
//! * **A file through the own pipeline** (`takt_decode::SoftwareBackend`):
//!   `takt-demux` and `takt-decode` in their helper processes deliver the
//!   picture and the sound of one track. The sound goes to the device of
//!   the player through a [`Feed`], and the clock starts with it after an
//!   open, a jump and a resume; a file without sound plays on the silent
//!   sound path, as the test picture does.
//!
//! Which of the two plays files is the [`Pipeline`], and it can be changed
//! while a file plays ([`Session::switch_pipeline`]): the file is opened
//! again by the other one at the position it was at. libmpv stays the
//! reference the own pipeline is compared with.
//!
//! Invariant 3 of `docs/THREADS-UND-UHREN.md` (exactly one clock is active)
//! is the shape of this type: the two cases are the variants of one enum, so
//! a session holds one clock and one sound path, never both. Going from one
//! to the other replaces the variant; the old clock and its device stop when
//! it is dropped. Everything else in the player reads the clock through
//! [`Session::clock`] and cannot keep the old one.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use takt_audio::OutputStats;
use takt_backend::{BackendStats, NullBackend, Pattern, SeekMode, VideoBackend};
use takt_clock::{AudioMasterClock, Clock, SeekableClock, SystemMonotonic};
use takt_core::{
    ColorPrimaries, ColorRange, FrameMeta, PixelFormat, PooledFrame, Rational, Source, Timestamp,
    TransferFunction,
};

use takt_decode::{
    AudioEvent, AudioTap, AudioTrack, BackendOptions, Layout, PictureWatch, SoftwareBackend,
};

use crate::audio::{self, AudioPath};
#[cfg(takt_libmpv)]
use crate::mpv::{Config, Early, MpvBackend, Sound, Sources, Track};
use crate::sound::{Feed, Tick};

/// What plays files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pipeline {
    /// libmpv (`MpvBackend`): picture, sound and subtitles. In a build
    /// without libmpv no file plays through it.
    Mpv,
    /// The own pipeline (`takt-demux`, `takt-decode`): the picture, decoded
    /// in software by helper processes. No subtitles yet.
    Own,
}

impl Pipeline {
    /// The pipeline a session starts with: libmpv, or the own one when the
    /// environment says `TAKT_PIPELINE=own`.
    fn from_env() -> Self {
        match std::env::var("TAKT_PIPELINE") {
            Ok(name) if name.eq_ignore_ascii_case("own") => Self::Own,
            _ => Self::Mpv,
        }
    }

    /// The other one.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Mpv => Self::Own,
            Self::Own => Self::Mpv,
        }
    }
}

/// Where the helper programs of the own pipeline lie: `TAKT_HELPER_DIR`,
/// else next to the player, which is where an install puts them.
///
/// A debug build also looks in the directories above its own, a few levels
/// up: cargo puts a test program below the directory the helpers are built
/// into (`target/debug/deps`, or `target/debug/build/<package>/<hash>/out`
/// with a newer cargo). A release build never does: what it starts lies next
/// to it or where the person said.
fn helper_dir() -> Result<PathBuf, String> {
    helper_dir_of(takt_decode::HELPER_NAME)
}

/// As [`helper_dir`], for the helper program `name` (without the suffix of the system).
pub fn helper_dir_of(name: &str) -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("TAKT_HELPER_DIR").filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().map_err(|e| format!("helper programs: {e}"))?;
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let helper = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let levels = if cfg!(debug_assertions) { 5 } else { 1 };
    Ok(dir
        .ancestors()
        .take(levels)
        .find(|dir| dir.join(&helper).is_file())
        .unwrap_or(dir)
        .to_path_buf())
}

/// How the own pipeline plays in this window: the helpers of `helpers` or,
/// without one, of [`helper_dir`]; frames as NV12 and P010 (what the texture
/// paths and a hardware decoder use).
/// Says once per run, on stderr, when the helper programs are held to less by the operating
/// system than this build knows how to ask for: a layer that is missing (an older kernel, a
/// container, a system without a way yet) is never missing silently. Nothing is said when all
/// of it holds.
fn say_confinement(stats: &takt_decode::PipelineStats) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(line) = confinement_line(stats) else {
        return;
    };
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("takt-player: helpers: {line}");
    }
}

/// What [`say_confinement`] says of these helpers; `None` when all of it holds. A film without a
/// sound that plays has no helper for it, which is no layer that is missing.
fn confinement_line(stats: &takt_decode::PipelineStats) -> Option<String> {
    let [demuxer, decoder, sound] = stats.confined;
    let whole = |held: Option<takt_decode::Confinement>| held.is_some_and(|held| held.is_whole());
    if whole(demuxer) && whole(decoder) && (sound.is_none() || whole(sound)) {
        return None;
    }
    let name = |at: usize, none: &str| {
        let held = stats.confined[at].map_or_else(|| none.to_owned(), |held| held.to_string());
        match &stats.confinement_refused[at] {
            Some(why) => format!("{held} ({why})"),
            None => held,
        }
    };
    Some(format!(
        "the operating system holds them to less than asked: demuxer {}, decoder {}, sound {}",
        name(0, "not asked"),
        name(1, "not asked"),
        name(2, "none")
    ))
}

fn own_options(helpers: Option<&Path>) -> Result<BackendOptions, String> {
    let dir = match helpers {
        Some(dir) => dir.to_path_buf(),
        None => helper_dir()?,
    };
    let mut options = BackendOptions::in_dir(&dir);
    options.decode.layout = Layout::SemiPlanar;
    #[cfg(test)]
    if let Some(held) =
        std::num::NonZeroUsize::new(HELD_PICTURES.load(std::sync::atomic::Ordering::Relaxed))
    {
        options.held_pictures = held.get();
    }
    // The session fetches the sound (`Own::pump_sound`).
    options.sound = true;
    if pump_is_raised(std::env::var("TAKT_PUMP_PRIORITY").ok().as_deref()) {
        options.pump_around = Some(raised_pump);
    }
    Ok(options)
}

/// Whether the pump of the own pipeline asks for real-time priority: always, unless the
/// environment says `TAKT_PUMP_PRIORITY=normal` (for a measurement of the difference).
///
/// The thread hands the pictures to the render thread, which has that priority: next to
/// twelve busy processes a 4K60 AV1 film had 244 passes a minute without a new picture with
/// it and 462 without; a film the decoder is too slow for gains nothing
/// (`docs/reviews/phase-1.md`, „Timing und CPU-Last der eigenen Pipeline“).
fn pump_is_raised(asked: Option<&str>) -> bool {
    !asked.is_some_and(|value| value.eq_ignore_ascii_case("normal"))
}

/// Runs the pump of the own pipeline with real-time priority and gives the priority back
/// when its work has ended. Only Windows grants it (`crate::ui::raise_priority` says why);
/// elsewhere the work runs as it is.
fn raised_pump(work: &mut dyn FnMut()) {
    #[cfg(test)]
    std::thread::sleep(std::time::Duration::from_millis(
        PUMP_DELAY_MILLIS.load(std::sync::atomic::Ordering::Relaxed),
    ));
    let raised = crate::ui::raise_priority(std::env::consts::OS);
    work();
    if let Ok(handle) = raised {
        // The thread ends here; a failed demotion changes nothing for it.
        let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
    }
}

/// Packets of pictures the own pipeline may keep in a test (`BackendOptions::held_pictures`);
/// zero for what it keeps by itself.
#[cfg(test)]
static HELD_PICTURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How much later the pump of the own pipeline starts in a test: pictures that take long.
#[cfg(test)]
static PUMP_DELAY_MILLIS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Length of the test picture.
const TEST_MILLIS: i64 = 3_600_000;
/// The most subtitle files kept for a film that is still being opened.
#[cfg(takt_libmpv)]
const WANTED_SUBTITLES: usize = 8;

/// Frames of the pool of the test picture: the one the renderer holds, the
/// one being painted, and room.
const TEST_POOL_FRAMES: usize = 6;

/// A track the person can step through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    /// The sound track.
    Audio,
    /// The subtitle track.
    Subtitle,
}

/// A track of what plays, for a list to choose from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackChoice {
    /// What [`Session::select_track`] takes.
    pub id: i64,
    /// Its number, language and title, as far as the file names them.
    pub label: String,
    /// It is the one that plays.
    pub selected: bool,
}

/// The test picture: the moving block of `NullBackend`, 1920x1080 NV12 at
/// the NTSC rate, one hour long.
fn test_source() -> NullBackend {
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
    let mut backend = NullBackend::new(
        meta,
        Rational::lit(24_000, 1_001),
        Timestamp::from_millis(TEST_MILLIS),
        Pattern::Motion,
        TEST_POOL_FRAMES,
    );
    // NullBackend opens any name.
    let _ = backend.open(&Source::named("null://motion"));
    backend
}

struct Test {
    clock: SeekableClock<AudioMasterClock>,
    // Kept for its life; dropping it stops the sound.
    audio: AudioPath,
    audio_line: String,
    source: NullBackend,
}

#[cfg(takt_libmpv)]
struct File {
    source: MpvBackend,
    clock: Arc<AudioMasterClock>,
    duration_millis: i64,
    /// Size of the picture, for the diagnostics.
    size: Option<(u32, u32)>,
    /// What the file says about its colour, for the diagnostics. Read when
    /// the file opens, and again with its first frame when mpv did not
    /// know it by then.
    color: Option<takt_core::ColorDescription>,
    /// [`Session::take_limit_note`] has said what there is to say.
    limit_told: bool,
}

/// A file played by the own pipeline, on the sound path of the player.
struct Own {
    clock: SeekableClock<AudioMasterClock>,
    // Kept for its life; dropping it stops the sound.
    audio: AudioPath,
    audio_line: String,
    source: SoftwareBackend,
    info: takt_backend::MediaInfo,
    /// Fills the ring of the device with the sound of the track that plays;
    /// shared with the thread that does so while the interface makes no pass.
    fed: Arc<Mutex<Fed>>,
    /// Where the sound comes from, for that thread and for this one.
    tap: Option<AudioTap>,
    /// That thread; it ends with the file.
    feeder: Option<Feeder>,
    /// What a new sound path is built with, after the device was lost.
    time: Arc<SystemMonotonic>,
    silent: bool,
    volume: f32,
    /// When the sound path was last built anew.
    rebuilt: Option<std::time::Instant>,
    /// [`Session::take_limit_note`] has said what there is to say.
    limit_told: bool,
    /// [`Session::take_missing_picture`] has said it.
    missing_told: bool,
}

/// The feed of the sound and what it has to tell the session. A window that
/// is minimized gets no pass of the interface (on Windows no redraw comes),
/// and a ring filled once a picture would run dry in half a second while the
/// person only listens. So a thread fills it as well, every few milliseconds,
/// and both hold this lock: around a pass, and around a jump together with
/// the new start, so that no sound of the place before reaches the new
/// timeline. What only the session can act on (the clock, a new sound path)
/// is kept in `told` until its next pass.
struct Fed {
    feed: Feed,
    /// A start has reached the device, or gave up: not acted on yet.
    told: Option<Tick>,
    /// The first picture the start of the sound waits for.
    picture: Option<PictureWatch>,
}

impl Fed {
    /// Hands the feed the sound that is decoded and moves it on.
    fn pump(&mut self, tap: Option<&AudioTap>) {
        while let Some(tap) = tap
            && self.feed.wants()
        {
            match tap.next_audio() {
                Some(AudioEvent::Block(block)) => {
                    self.feed.push(&block);
                    tap.recycle_audio(block);
                }
                Some(AudioEvent::End) => self.feed.end(),
                Some(AudioEvent::Failed(why)) => {
                    eprintln!("takt-player: sound: {why}");
                    self.feed.end();
                }
                None => break,
            }
        }
        if self.picture.as_ref().is_some_and(PictureWatch::is_ready) {
            self.picture = None;
            self.feed.picture_ready();
        }
        match self.feed.tick(std::time::Instant::now()) {
            told @ (Tick::Started(_) | Tick::Stalled) => self.told = Some(told),
            Tick::Idle | Tick::Waiting => {}
        }
    }
}

fn locked(fed: &Mutex<Fed>) -> std::sync::MutexGuard<'_, Fed> {
    fed.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How often the thread of the sound makes a pass: the ring holds half a
/// second, a pass moves what is decoded.
const FEEDER_PERIOD: std::time::Duration = std::time::Duration::from_millis(5);

/// The thread that feeds the sound of a file; dropping it ends it.
struct Feeder {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Feeder {
    /// `None` when the system gives no thread: the sound is then fed once a
    /// pass of the interface only.
    fn start(fed: Arc<Mutex<Fed>>, tap: AudioTap) -> Option<Self> {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("takt-sound-feed".to_owned())
            .spawn(move || {
                while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                    locked(&fed).pump(Some(&tap));
                    std::thread::sleep(FEEDER_PERIOD);
                }
            });
        match thread {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(e) => {
                eprintln!("takt-player: sound: no thread to feed it ({e})");
                None
            }
        }
    }
}

impl Drop for Feeder {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Own {
    /// Starts the sound of the track that plays at `at`, after an open, a
    /// jump or a change of track: the clock is held there until the first
    /// frame of the sound is on its way out (`pump_sound`), and the sound
    /// waits for the first picture: a decoder takes a third of a second for
    /// the first one of a 4K film, and a clock that runs meanwhile is past
    /// the pictures that follow. Paused, nothing starts before the resume.
    /// Without a track the clock is held until the first picture is handed
    /// out (`next_frame`).
    /// The caller holds the lock of the feed since before the jump.
    fn start_sound(&mut self, fed: &mut Fed, at: Timestamp, paused: bool) {
        fed.told = None;
        fed.picture = None;
        if self.source.selected_audio().is_none() {
            fed.feed.stop();
            self.clock.hold(at);
            return;
        }
        fed.feed.begin(at, std::time::Instant::now());
        fed.picture = self.source.picture_watch();
        if fed.picture.is_some() {
            fed.feed.wait_for_picture();
        }
        if paused {
            fed.feed.pause();
        } else {
            self.clock.hold(at);
        }
    }

    /// The device is gone or hangs (`why`): a new sound path, on the device
    /// the system has now or, when that was lost a moment ago too, on a
    /// thread in its place; a new clock that stands where the old one stood,
    /// and the sound from there as after a jump. The film plays on either
    /// way, and nothing waits for the dead device again.
    fn rebuild_sound(&mut self, why: &str) {
        let at = self.clock.now();
        let paused = self.clock.is_paused();
        let waits = self.clock.is_holding();
        let now = std::time::Instant::now();
        let again = self
            .rebuilt
            .is_some_and(|before| now.saturating_duration_since(before) < REBUILD_APART);
        self.rebuilt = Some(now);
        let silent = if self.silent {
            Some("no device asked for")
        } else if again {
            Some("the device was lost twice in a row")
        } else {
            None
        };
        let (clock, audio, feed) = audio::start_file(&self.time, silent);
        self.clock = SeekableClock::new(clock);
        self.clock.seek(at);
        self.clock.set_paused(paused);
        self.audio_line = audio.describe();
        // The old device may hang in its driver: closing it must not hold this thread.
        std::mem::replace(&mut self.audio, audio).retire();
        let shared = Arc::clone(&self.fed);
        let mut fed = locked(&shared);
        fed.feed = feed;
        self.audio.set_volume(self.volume);
        eprintln!(
            "takt-player: sound: {why}; playing on with {}",
            self.audio_line
        );
        if self.source.selected_audio().is_some() {
            // The sound from where the clock stands, decoded again.
            if let Err(e) = self.source.seek(at, SeekMode::Exact) {
                eprintln!("takt-player: sound: {e}");
            }
        } else if !waits {
            // Without a track the pictures play on where they are. No first picture is to come
            // that would release a clock held here.
            fed.told = None;
            return;
        }
        self.start_sound(&mut fed, at, paused);
    }

    /// Hands the feed the sound that is decoded, once a pass, and releases
    /// the clock when a start of the sound has reached the device.
    fn pump_sound(&mut self) {
        if let Some(why) = self.audio.lost() {
            self.rebuild_sound(&why);
        }
        let told = {
            let mut fed = locked(&self.fed);
            fed.pump(self.tap.as_ref());
            fed.told.take()
        };
        match told {
            Some(Tick::Started(at)) => {
                // The device position of the first frame, the latency taken off: the
                // audio master clock is there when that frame is heard.
                let at = i64::try_from(at)
                    .ok()
                    .and_then(|at| Timestamp::from_samples(at, audio::SAMPLE_RATE));
                let at = at.unwrap_or_else(|| self.clock.inner().now());
                self.clock.release_at(at);
                // The helper of a track that was chosen after the open is there now.
                say_confinement(&self.source.pipeline_stats());
            }
            // A device that does not call back sets no clock either: waiting for it
            // again at every start would hold the film each time.
            Some(Tick::Stalled) => self.rebuild_sound("the device does not answer"),
            Some(Tick::Idle | Tick::Waiting) | None => {}
        }
    }

    /// The picture that is due. The first one after an open or a jump starts
    /// the clock where no sound does (`start_sound`).
    fn next_frame(&mut self) -> takt_core::Result<Option<PooledFrame>> {
        let frame = self.source.next_frame(&self.clock)?;
        if frame.is_some() && self.clock.is_holding() && self.source.selected_audio().is_none() {
            let now = self.clock.inner().now();
            self.clock.release_at(now);
        }
        Ok(frame)
    }

    /// Holds or releases the position, and the sound with it.
    fn set_paused(&mut self, paused: bool) {
        if paused == self.clock.is_paused() {
            return;
        }
        if self.source.selected_audio().is_none() {
            self.clock.set_paused(paused);
        } else if paused {
            self.clock.set_paused(true);
            locked(&self.fed).feed.pause();
        } else {
            // The clock starts with the sound again, from where it stands.
            let at = self.clock.now();
            self.clock.hold(at);
            self.clock.set_paused(false);
            let now = std::time::Instant::now();
            let shared = Arc::clone(&self.fed);
            let mut fed = locked(&shared);
            fed.told = None;
            if !fed.feed.resume(at, now) {
                // The feed has that sound no more: decode it again.
                if let Err(e) = self.source.seek(at, SeekMode::Exact) {
                    eprintln!("takt-player: resume: {e}");
                }
                // The pictures are decoded again as well: the sound waits for the first.
                self.start_sound(&mut fed, at, false);
            }
        }
    }

    /// Plays the audio stream `index` of the file, or none, from where the
    /// clock stands.
    fn select_audio(&mut self, index: Option<u32>, paused: bool) -> Result<(), String> {
        let shared = Arc::clone(&self.fed);
        let mut fed = locked(&shared);
        self.source.select_audio(index).map_err(|e| e.to_string())?;
        // The thread is ahead of what is shown: back to where the clock is.
        let at = self.clock.now();
        self.source
            .seek(at, SeekMode::Exact)
            .map_err(|e| e.to_string())?;
        if index.is_none() && self.clock.is_holding() {
            // It waited for a sound that does not come any more.
            let now = self.clock.inner().now();
            self.clock.release_at(now);
        }
        self.start_sound(&mut fed, at, paused);
        Ok(())
    }

    /// The track that plays, in a line.
    fn sound_line(&self) -> String {
        let playing = self.source.selected_audio();
        self.source
            .audio_tracks()
            .iter()
            .find(|track| Some(track.index) == playing)
            .map_or_else(
                || "audio: off".to_owned(),
                |track| format!("audio: {}", own_track_label(track)),
            )
    }
}

/// An audio track of the own pipeline for a list: its number, language and
/// title as far as the file names them, and what it is.
fn own_track_label(track: &AudioTrack) -> String {
    let mut label = format!("#{}", track.index);
    for part in [&track.language, &track.title] {
        if !part.is_empty() {
            label.push(' ');
            label.push_str(part);
        }
    }
    let what = if track.decodable {
        format!(
            " ({}, {} Hz, {} ch)",
            track.codec, track.sample_rate, track.channels
        )
    } else {
        format!(" ({}, not supported)", track.codec)
    };
    label + &what
}

enum Kind {
    Test(Box<Test>),
    #[cfg(takt_libmpv)]
    File(Box<File>),
    Own(Box<Own>),
}

/// A file the own pipeline is opening on a thread of its own: both helper
/// processes start and the container is read before the first picture.
type OwnOpening = Receiver<Result<(SoftwareBackend, takt_backend::MediaInfo), String>>;

/// A file mpv has not opened yet.
#[cfg(takt_libmpv)]
enum Pending {
    /// By a backend of its own, while the test picture plays on its clock:
    /// the clocks are swapped when the file is open, not before.
    Fresh(Box<MpvBackend>),
    /// By the backend of the file that played; its clock stays.
    Same,
}

/// What plays now, with its clock.
pub struct Session {
    time: Arc<SystemMonotonic>,
    kind: Kind,
    #[cfg(takt_libmpv)]
    pending: Option<Pending>,
    /// Subtitle files asked for while their film was still being opened:
    /// shown once it is open, forgotten when it does not open.
    #[cfg(takt_libmpv)]
    wanted_subtitles: Vec<std::path::PathBuf>,
    /// How the last open ended, where it ends at once (a build without
    /// libmpv), until [`Session::poll_open`] takes it.
    #[cfg(not(takt_libmpv))]
    finished: Option<Result<(), String>>,
    /// What plays files.
    pipeline: Pipeline,
    /// The file asked for last: it plays or is being opened.
    current: Option<PathBuf>,
    /// The file that plays.
    playing: Option<PathBuf>,
    /// A file the own pipeline has not opened yet.
    own_pending: Option<OwnOpening>,
    /// Where the file that is being opened goes on: the position of the
    /// file the other pipeline played ([`Session::switch_pipeline`]).
    resume_millis: Option<i64>,
    /// Where the helpers of the own pipeline are looked for instead of
    /// [`helper_dir`]; set by tests.
    helpers: Option<PathBuf>,
    /// No output device, neither of the player nor of mpv (tests).
    silent: bool,
    paused: bool,
    volume: f32,
}

impl Session {
    /// The test picture on the sound path of the player.
    #[must_use]
    pub fn test(time: Arc<SystemMonotonic>) -> Self {
        Self::start(time, false)
    }

    /// The same without any output device: the sound path is simulated and
    /// a file plays silently. For tests.
    #[cfg(test)]
    #[must_use]
    pub fn silent(time: Arc<SystemMonotonic>) -> Self {
        Self::start(time, true)
    }

    /// A session of the own pipeline without any output device, whatever the environment
    /// says: the measuring run (`--headless --own`). The sound of a file is decoded and
    /// paced by the simulated sound path, and nothing is heard.
    #[must_use]
    pub fn measuring(time: Arc<SystemMonotonic>) -> Self {
        let mut session = Self::start(time, true);
        session.pipeline = Pipeline::Own;
        session
    }

    fn start(time: Arc<SystemMonotonic>, silent: bool) -> Self {
        let kind = Self::test_kind(&time, silent);
        Self {
            time,
            kind,
            #[cfg(takt_libmpv)]
            pending: None,
            #[cfg(takt_libmpv)]
            wanted_subtitles: Vec::new(),
            #[cfg(not(takt_libmpv))]
            finished: None,
            pipeline: Pipeline::from_env(),
            current: None,
            playing: None,
            own_pending: None,
            resume_millis: None,
            helpers: None,
            silent,
            paused: false,
            volume: 1.0,
        }
    }

    /// Whether what plays has tracks to choose from: a file libmpv plays,
    /// or one of the own pipeline with sound (it shows no subtitles yet).
    #[must_use]
    pub fn has_tracks(&self) -> bool {
        match &self.kind {
            Kind::Test(_) => false,
            Kind::Own(own) => !own.source.audio_tracks().is_empty(),
            #[cfg(takt_libmpv)]
            Kind::File(_) => true,
        }
    }

    /// What plays files.
    #[must_use]
    pub const fn pipeline(&self) -> Pipeline {
        self.pipeline
    }

    /// The file that plays or is being opened.
    #[must_use]
    pub fn current(&self) -> Option<&Path> {
        self.current.as_deref()
    }

    /// Files play through `to` from now on. A file that plays is opened
    /// again by that pipeline and goes on where it was, once it is open
    /// ([`Session::poll_open`]); until then it plays on as it did. A file
    /// that is still being opened is opened by that pipeline instead. Says
    /// in a line what plays files now.
    ///
    /// # Errors
    ///
    /// A text for the user when `to` cannot play here (a build without
    /// libmpv, helpers that are not found) or the file is refused; the
    /// pipeline stays the one it was.
    pub fn switch_pipeline(&mut self, to: Pipeline) -> Result<String, String> {
        if to == Pipeline::Mpv && !cfg!(takt_libmpv) {
            return Err("this build has no libmpv: files play through the own pipeline".to_owned());
        }
        let line = match to {
            Pipeline::Mpv => "pipeline: libmpv",
            Pipeline::Own => "pipeline: own (takt-demux, takt-decode): no subtitles yet",
        };
        if to == self.pipeline {
            return Ok(line.to_owned());
        }
        let before = self.pipeline;
        self.pipeline = to;
        // The file on its way has no position yet; the one that plays goes
        // on where it is.
        let again = if self.opening() {
            self.current.clone().map(|path| (path, None))
        } else if self.is_file() {
            let position = self.now_millis();
            self.playing.clone().map(|path| (path, Some(position)))
        } else {
            None
        };
        if let Some((path, position)) = again {
            if let Err(e) = self.open_file(&path) {
                self.pipeline = before;
                return Err(e);
            }
            self.resume_millis = position;
        }
        Ok(line.to_owned())
    }

    /// Begins to open `path` with the own pipeline, on a thread.
    fn open_own(&mut self, path: &Path) -> Result<(), String> {
        if !path.is_file() {
            return Err("no such file".to_owned());
        }
        let options = own_options(self.helpers.as_deref())?;
        let source = Source::file(path);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("takt-open".to_owned())
            .spawn(move || {
                let mut backend = SoftwareBackend::new(options);
                let opened = backend
                    .open(&source)
                    .map(|info| (backend, info))
                    .map_err(|e| e.to_string());
                if let Ok((backend, _)) = &opened {
                    say_confinement(&backend.pipeline_stats());
                }
                // Nobody waits any more: the backend ends here, and its helpers with it.
                let _ = tx.send(opened);
            })
            .map_err(|e| format!("own pipeline: {e}"))?;
        self.own_pending = Some(rx);
        // A file libmpv was opening is given up for this one.
        #[cfg(takt_libmpv)]
        {
            self.pending = None;
            self.wanted_subtitles.clear();
        }
        Ok(())
    }

    /// How the open of the own pipeline ended, if it has.
    fn poll_own(&mut self) -> Option<Result<(), String>> {
        let opened = match self.own_pending.as_ref()?.try_recv() {
            Ok(opened) => opened,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("own pipeline: the open ended".to_owned()),
        };
        self.own_pending = None;
        Some(opened.map(|(source, info)| {
            let (clock, audio, feed) =
                audio::start_file(&self.time, self.silent.then_some("no device asked for"));
            let mut own = Box::new(Own {
                clock: SeekableClock::new(clock),
                audio_line: audio.describe(),
                audio,
                source,
                info,
                fed: Arc::new(Mutex::new(Fed {
                    feed,
                    told: None,
                    picture: None,
                })),
                tap: None,
                feeder: None,
                time: Arc::clone(&self.time),
                silent: self.silent,
                volume: self.volume,
                rebuilt: None,
                limit_told: false,
                missing_told: false,
            });
            // The default track of the file plays: the backend was asked for it with
            // the file (`own_options`), so its sound is there from the first packet on.
            // The file starts at its start, paused if the person paused before it was
            // open: the device has run for a moment by now, and a clock that is held
            // only later (`apply`) stands past the first pictures on a loaded machine.
            let (start, paused) = (Timestamp::from_millis(0), self.paused);
            own.clock.seek(start);
            own.clock.set_paused(paused);
            let shared = Arc::clone(&own.fed);
            own.start_sound(&mut locked(&shared), start, paused);
            own.tap = own.source.audio_tap();
            own.feeder = own
                .tap
                .clone()
                .and_then(|tap| Feeder::start(Arc::clone(&own.fed), tap));
            self.kind = Kind::Own(own);
        }))
    }

    fn test_kind(time: &Arc<SystemMonotonic>, silent: bool) -> Kind {
        let (clock, audio) = if silent {
            audio::simulated(time, "no device asked for")
        } else {
            audio::start(time)
        };
        Kind::Test(Box::new(Test {
            clock: SeekableClock::new(clock),
            audio_line: audio.describe(),
            audio,
            source: test_source(),
        }))
    }

    /// Whether a file plays (and not the test picture).
    #[must_use]
    pub fn is_file(&self) -> bool {
        !matches!(self.kind, Kind::Test(_))
    }

    /// Begins to open the file `path` and returns at once: the window stays
    /// in use while mpv opens it, and [`Session::poll_open`] says how it
    /// ended. A file that is still being opened is given up for this one. In
    /// a build without libmpv the test picture starts again in its place:
    /// the file is not read.
    ///
    /// While the test picture plays it plays on, on its clock, until the
    /// file is open. A file that plays is gone at once: mpv replaces it.
    ///
    /// # Errors
    ///
    /// A text for the user when the file is refused before mpv is asked
    /// (it does not exist); what played or was being opened goes on then.
    pub fn open_file(&mut self, path: &Path) -> Result<(), String> {
        if self.pipeline == Pipeline::Own {
            self.open_own(path)?;
            self.current = Some(path.to_path_buf());
            self.resume_millis = None;
            return Ok(());
        }
        // A file the own pipeline was opening is given up for this one.
        self.own_pending = None;
        self.resume_millis = None;
        #[cfg(takt_libmpv)]
        {
            let asked = Source::file(path);
            // Subtitles that waited belong to the file asked for before.
            self.wanted_subtitles.clear();
            match (&mut self.kind, &mut self.pending) {
                (Kind::File(file), _) => {
                    file.source.begin_open(&asked).map_err(|e| e.to_string())?;
                    file.duration_millis = 0;
                    file.size = None;
                    file.color = None;
                    file.limit_told = false;
                    self.pending = Some(Pending::Same);
                }
                // The backend that is opening already takes the new file: it
                // is not dropped while mpv may still be busy with the old one.
                (Kind::Test(_) | Kind::Own(_), Some(Pending::Fresh(source))) => {
                    source.begin_open(&asked).map_err(|e| e.to_string())?;
                }
                (Kind::Test(_) | Kind::Own(_), _) => {
                    let config = Config {
                        sources: Sources::Files,
                        sound: if self.silent {
                            Sound::Silent
                        } else {
                            Sound::from_env(Sound::Default)
                        },
                        early: Early::HalfDisplayPeriod,
                    };
                    let time = Arc::clone(&self.time) as Arc<dyn takt_clock::MonotonicSource>;
                    let mut source = MpvBackend::new(config, time).map_err(|e| e.to_string())?;
                    source.begin_open(&asked).map_err(|e| e.to_string())?;
                    self.pending = Some(Pending::Fresh(Box::new(source)));
                }
            }
            self.current = Some(path.to_path_buf());
            Ok(())
        }
        #[cfg(not(takt_libmpv))]
        {
            // Without libmpv this pipeline plays no file: the test picture
            // starts again in its place.
            if matches!(self.kind, Kind::Own(_)) {
                self.kind = Self::test_kind(&self.time, self.silent);
                self.apply();
            }
            self.current = None;
            let Kind::Test(test) = &mut self.kind else {
                return Err("no test picture".to_owned());
            };
            test.source
                .open(&Source::file(path))
                .map_err(|e| e.to_string())?;
            self.seek_to(0);
            self.finished = Some(Ok(()));
            Ok(())
        }
    }

    /// How the open of [`Session::open_file`] ended; asked once a pass.
    /// `None` while it is on its way (or nothing was asked), then once
    /// `Ok` when the file plays, or the text of why it does not. Never
    /// waits.
    ///
    /// On `Ok` after the test picture the clock has been swapped: the test
    /// picture, its clock and its device are dropped, and the clock of mpv
    /// is the one. On an error the test picture plays on; a file that
    /// played before is gone (mpv let it go when it was asked).
    pub fn poll_open(&mut self) -> Option<Result<(), String>> {
        let ended = self.poll_opened()?;
        match (&ended, self.resume_millis.take()) {
            // The file the other pipeline played goes on where it was, to the
            // frame: a jump to the keyframe before would set a long GOP back
            // by seconds.
            (Ok(()), Some(position)) => self.seek_with(position, SeekMode::Exact),
            (Ok(()), None) => {}
            (Err(_), _) => {}
        }
        if ended.is_ok() {
            self.playing.clone_from(&self.current);
        } else {
            // What was asked for does not play: the file is the one that
            // plays on, if one does.
            if !self.is_file() {
                self.playing = None;
            }
            self.current.clone_from(&self.playing);
        }
        Some(ended)
    }

    fn poll_opened(&mut self) -> Option<Result<(), String>> {
        if self.own_pending.is_some() {
            let ended = self.poll_own()?;
            if ended.is_ok() {
                self.apply();
            }
            return Some(ended);
        }
        #[cfg(takt_libmpv)]
        {
            let ended = match (self.pending.take()?, &mut self.kind) {
                (Pending::Same, Kind::File(file)) => match file.source.poll_open() {
                    None => {
                        self.pending = Some(Pending::Same);
                        return None;
                    }
                    Some(Ok(info)) => {
                        file.duration_millis = duration_millis(&info);
                        file.size = info.video.map(|v| (v.width, v.height));
                        file.color = info.source_color;
                        Ok(())
                    }
                    Some(Err(e)) => Err(e.to_string()),
                },
                (Pending::Fresh(mut source), _) => match source.poll_open() {
                    None => {
                        self.pending = Some(Pending::Fresh(source));
                        return None;
                    }
                    Some(Ok(info)) => {
                        self.kind = Kind::File(Box::new(File {
                            clock: source.clock(),
                            duration_millis: duration_millis(&info),
                            size: info.video.map(|v| (v.width, v.height)),
                            color: info.source_color,
                            limit_told: false,
                            source: *source,
                        }));
                        Ok(())
                    }
                    Some(Err(e)) => Err(e.to_string()),
                },
                // Nothing of a file is left to wait for.
                (Pending::Same, Kind::Test(_) | Kind::Own(_)) => return None,
            };
            let wanted = std::mem::take(&mut self.wanted_subtitles);
            if ended.is_ok() {
                self.apply();
                for file in wanted {
                    if let Err(e) = self.add_subtitles(&file) {
                        eprintln!("takt-player: subtitles {}: {e}", file.display());
                    }
                }
            }
            Some(ended)
        }
        #[cfg(not(takt_libmpv))]
        {
            self.finished.take()
        }
    }

    /// Whether a file is being opened.
    #[must_use]
    pub const fn opening(&self) -> bool {
        if self.own_pending.is_some() {
            return true;
        }
        #[cfg(takt_libmpv)]
        {
            self.pending.is_some()
        }
        #[cfg(not(takt_libmpv))]
        {
            self.finished.is_some()
        }
    }

    /// Back to the test picture (the playlist is empty). Nothing happens
    /// when it plays already.
    pub fn show_test_picture(&mut self) {
        #[cfg(takt_libmpv)]
        {
            // A file that was on its way is given up, with its subtitles.
            self.pending = None;
            self.wanted_subtitles.clear();
        }
        self.own_pending = None;
        self.resume_millis = None;
        self.current = None;
        self.playing = None;
        if self.is_file() {
            self.kind = Self::test_kind(&self.time, self.silent);
            self.apply();
        }
    }

    /// Pause and volume, as the person set them, on what plays now.
    fn apply(&mut self) {
        let (paused, volume) = (self.paused, self.volume);
        self.set_paused(paused);
        self.set_volume(volume);
    }

    /// The clock everything is timed on.
    #[must_use]
    pub fn clock(&self) -> &dyn Clock {
        match &self.kind {
            Kind::Test(test) => &test.clock,
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.clock.as_ref(),
            Kind::Own(own) => &own.clock,
        }
    }

    /// The audio master clock underneath, for the diagnostics.
    #[must_use]
    pub fn master(&self) -> &AudioMasterClock {
        match &self.kind {
            Kind::Test(test) => test.clock.inner(),
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.clock.as_ref(),
            Kind::Own(own) => own.clock.inner(),
        }
    }

    fn source(&self) -> &dyn VideoBackend {
        match &self.kind {
            Kind::Test(test) => &test.source,
            #[cfg(takt_libmpv)]
            Kind::File(file) => &file.source,
            Kind::Own(own) => &own.source,
        }
    }

    /// The frame that is due on the clock, if one is.
    ///
    /// # Errors
    ///
    /// What the backend reports.
    pub fn next_frame(&mut self) -> takt_core::Result<Option<PooledFrame>> {
        // Nobody asked for pictures for a while (the window was minimized) and the sound
        // played on without them; the file has no keyframe near to go on from. A jump to
        // where the clock is brings the picture back at once.
        if let Kind::Own(own) = &self.kind
            && own.source.waits_for_keyframe()
        {
            let now = self.now_millis();
            self.seek_with(now, SeekMode::Exact);
        }
        match &mut self.kind {
            Kind::Test(test) => test.source.next_frame(&test.clock),
            #[cfg(takt_libmpv)]
            Kind::File(file) => {
                let frame = file.source.next_frame(file.clock.as_ref())?;
                // mpv may name the colour of a file only once it has
                // decoded a frame of it.
                if file.color.is_none() {
                    file.color = file.source.named_color(frame.is_some());
                }
                Ok(frame)
            }
            Kind::Own(own) => {
                own.pump_sound();
                own.next_frame()
            }
        }
    }

    /// Whether the source is at its end.
    #[must_use]
    pub fn is_eof(&self) -> bool {
        self.source().is_eof()
    }

    /// The counters of the source.
    #[must_use]
    pub fn stats(&self) -> BackendStats {
        self.source().stats()
    }

    /// Tells the source the measured display period.
    pub fn set_display_period(&mut self, nanos: Option<i64>) {
        match &mut self.kind {
            Kind::Test(test) => test.source.set_display_period(nanos),
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.source.set_display_period(nanos),
            Kind::Own(own) => own.source.set_display_period(nanos),
        }
    }

    /// The latest position a jump may go to, in milliseconds: the length,
    /// or no limit when what plays does not say how long it is.
    #[must_use]
    pub fn seek_limit(&self) -> i64 {
        match self.duration_millis() {
            known if known > 0 => known,
            _ => i64::MAX,
        }
    }

    /// Jumps to `millis`.
    pub fn seek_to(&mut self, millis: i64) {
        self.seek_with(millis, SeekMode::Keyframe);
    }

    /// Jumps to `millis` to the frame, in libmpv too: a named place (the start of a chapter, a start time),
    /// where the keyframe before it would be the wrong picture.
    pub fn seek_exactly(&mut self, millis: i64) {
        self.seek_with(millis, SeekMode::Exact);
    }

    /// Jumps to `millis`; `mode` is how libmpv gets there (the test picture
    /// and the own pipeline are exact in either).
    fn seek_with(&mut self, millis: i64, mode: SeekMode) {
        // Only libmpv has two ways to get there.
        #[cfg(not(takt_libmpv))]
        let _ = mode;
        let to = Timestamp::from_millis(millis.clamp(0, self.seek_limit()));
        let paused = self.paused;
        let done = match &mut self.kind {
            Kind::Test(test) => {
                test.clock.seek(to);
                test.source.seek(to, SeekMode::Keyframe)
            }
            // The clock follows mpv to the new position by itself.
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.source.seek(to, mode),
            // The clock stands at the target, and the pipeline hands out
            // no picture and no sound from before it. With a sound track
            // the clock waits there until the sound of the target plays.
            Kind::Own(own) => {
                own.clock.seek(to);
                let shared = Arc::clone(&own.fed);
                let mut fed = locked(&shared);
                let done = own.source.seek(to, SeekMode::Exact);
                own.start_sound(&mut fed, to, paused);
                done
            }
        };
        if let Err(e) = done {
            eprintln!("takt-player: seek: {e}");
        }
    }

    /// Where the last jump landed, in milliseconds, once that is known;
    /// asked once a pass after a jump, with the time of the frame the pass
    /// shows, if it shows one.
    ///
    /// The test picture is there at once: the frame it shows next is where
    /// it landed. mpv jumps on its own thread, and while it is on its way
    /// its position is the target and the frames carry that
    /// (`MpvBackend::next_frame`): where it landed is its position once it
    /// has arrived, whether a frame comes in that pass or not (paused, the
    /// picture of the jump came before).
    pub fn seek_landed(&mut self, shown_millis: Option<i64>) -> Option<i64> {
        match &mut self.kind {
            Kind::Test(_) | Kind::Own(_) => shown_millis,
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.source.landed_millis(),
        }
    }

    /// Holds or releases the position (and, for a file, picture and sound).
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        match &mut self.kind {
            Kind::Test(test) => test.clock.set_paused(paused),
            #[cfg(takt_libmpv)]
            Kind::File(file) => {
                if let Err(e) = file.source.set_paused(paused) {
                    eprintln!("takt-player: pause: {e}");
                }
            }
            Kind::Own(own) => own.set_paused(paused),
        }
    }

    /// Sets the volume, 0 (silent) to 1 (unchanged).
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        match &mut self.kind {
            Kind::Test(test) => test.audio.set_volume(volume),
            #[cfg(takt_libmpv)]
            Kind::File(file) => {
                if let Err(e) = file.source.set_volume(volume) {
                    eprintln!("takt-player: volume: {e}");
                }
            }
            Kind::Own(own) => {
                own.volume = volume;
                own.audio.set_volume(volume);
            }
        }
    }

    /// Goes to the next track of `kind` and names the one that plays now;
    /// `None` when what plays has no tracks to choose (the test picture).
    pub fn cycle_track(&mut self, kind: TrackKind) -> Option<String> {
        match &mut self.kind {
            Kind::Test(_) => {
                let _ = kind;
                None
            }
            Kind::Own(own) => Some(match kind {
                TrackKind::Subtitle => NO_TRACKS.to_owned(),
                TrackKind::Audio => {
                    // The tracks the helper decodes, then none, then the first again.
                    let playing = own.source.selected_audio();
                    let mut order = own
                        .source
                        .audio_tracks()
                        .iter()
                        .filter(|track| track.decodable)
                        .map(|track| Some(track.index))
                        .chain([None]);
                    let first = order.clone().next().flatten();
                    let next = order
                        .by_ref()
                        .skip_while(|index| *index != playing)
                        .nth(1)
                        .unwrap_or(first);
                    match own.select_audio(next, self.paused) {
                        Ok(()) => own.sound_line(),
                        Err(e) => e,
                    }
                }
            }),
            #[cfg(takt_libmpv)]
            Kind::File(file) => Some(
                file.source
                    .cycle_track(track_of(kind))
                    .unwrap_or_else(|e| e.to_string()),
            ),
        }
    }

    /// The tracks of `kind` to choose from; empty for the test picture. Of
    /// libmpv the list as last read, and it is read again (`MpvBackend::tracks`).
    pub fn tracks(&mut self, kind: TrackKind) -> Vec<TrackChoice> {
        match &mut self.kind {
            Kind::Test(_) => {
                let _ = kind;
                Vec::new()
            }
            Kind::Own(own) => {
                if kind == TrackKind::Subtitle {
                    return Vec::new();
                }
                let playing = own.source.selected_audio();
                own.source
                    .audio_tracks()
                    .iter()
                    .filter(|track| track.decodable)
                    .map(|track| TrackChoice {
                        id: i64::from(track.index),
                        label: own_track_label(track),
                        selected: Some(track.index) == playing,
                    })
                    .collect()
            }
            #[cfg(takt_libmpv)]
            Kind::File(file) => file
                .source
                .tracks(track_of(kind))
                .into_iter()
                .map(|track| TrackChoice {
                    id: track.id,
                    label: track.label,
                    selected: track.selected,
                })
                .collect(),
        }
    }

    /// Plays the track `id` of `kind` (one of [`Session::tracks`]), or none
    /// of that kind, and names the one that plays now; `None` when what
    /// plays has no tracks to choose (the test picture).
    pub fn select_track(&mut self, kind: TrackKind, id: Option<i64>) -> Option<String> {
        match &mut self.kind {
            Kind::Test(_) => {
                let _ = (kind, id);
                None
            }
            Kind::Own(own) => Some(match kind {
                TrackKind::Subtitle => NO_TRACKS.to_owned(),
                TrackKind::Audio => {
                    let index = id.map(|id| u32::try_from(id).unwrap_or(u32::MAX));
                    match own.select_audio(index, self.paused) {
                        Ok(()) => own.sound_line(),
                        Err(e) => e,
                    }
                }
            }),
            #[cfg(takt_libmpv)]
            Kind::File(file) => Some(
                file.source
                    .select_track(track_of(kind), id)
                    .unwrap_or_else(|e| e.to_string()),
            ),
        }
    }

    /// Shows the subtitle file `path` with the file that plays and names
    /// the track. While a file is being opened (a film dropped together
    /// with its subtitles) the subtitle file waits and is shown once the
    /// film is open; the line says so.
    ///
    /// # Errors
    ///
    /// A text for the user: the test picture takes no subtitles, or why the
    /// file is not shown.
    pub fn add_subtitles(&mut self, path: &Path) -> Result<String, String> {
        #[cfg(takt_libmpv)]
        if self.opening() {
            if self.wanted_subtitles.len() >= WANTED_SUBTITLES {
                return Err("too many subtitle files at once".to_owned());
            }
            self.wanted_subtitles.push(path.to_path_buf());
            return Ok("subtitles: shown when the file is open".to_owned());
        }
        match &mut self.kind {
            Kind::Test(_) => {
                let _ = path;
                Err("no file plays".to_owned())
            }
            Kind::Own(_) => Err(NO_TRACKS.to_owned()),
            #[cfg(takt_libmpv)]
            Kind::File(file) => file
                .source
                .add_subtitles(&path.to_string_lossy())
                .map_err(|e| e.to_string()),
        }
    }

    /// Shows the subtitles `by_millis` later (negative: earlier) and says
    /// in a line where they stand now; `None` when what plays has no
    /// subtitles to move (the test picture).
    pub fn shift_subtitles(&mut self, by_millis: i32) -> Option<String> {
        match &mut self.kind {
            Kind::Test(_) => {
                let _ = by_millis;
                None
            }
            Kind::Own(_) => Some(NO_TRACKS.to_owned()),
            #[cfg(takt_libmpv)]
            Kind::File(file) => Some(match file.source.shift_subtitles(by_millis) {
                Ok(0) => "subtitles: as the file says".to_owned(),
                Ok(shift) if shift > 0 => format!("subtitles: {shift} ms later"),
                Ok(shift) => format!("subtitles: {} ms earlier", shift.unsigned_abs()),
                Err(e) => e.to_string(),
            }),
        }
    }

    /// Length of what plays, in milliseconds; 0 when a file does not say.
    #[must_use]
    pub fn duration_millis(&self) -> i64 {
        match &self.kind {
            Kind::Test(_) => TEST_MILLIS,
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.duration_millis,
            Kind::Own(own) => own
                .info
                .duration
                .and_then(|d| d.rescale(Rational::MILLIS))
                .map_or(0, Timestamp::ticks),
        }
    }

    /// The position of the clock in milliseconds.
    #[must_use]
    pub fn now_millis(&self) -> i64 {
        self.clock()
            .now()
            .rescale(Rational::MILLIS)
            .map_or(0, Timestamp::ticks)
    }

    /// Where the sound goes, in one line.
    #[must_use]
    pub fn audio_line(&self) -> String {
        match &self.kind {
            Kind::Test(test) => test.audio_line.clone(),
            #[cfg(takt_libmpv)]
            Kind::File(file) => {
                let follows = if file.source.has_sound() {
                    "the clock follows its sound"
                } else {
                    "no sound track, the clock follows the picture"
                };
                format!("{} ({follows})", file.source.sound_line())
            }
            Kind::Own(own) => {
                let sound = if own.source.selected_audio().is_some() {
                    "the clock follows the sound of the file".to_owned()
                } else if own.source.audio_tracks().is_empty() {
                    "silence: the file has no sound track".to_owned()
                } else {
                    "silence: no sound track plays".to_owned()
                };
                let kept = locked(&own.fed).feed.stats();
                format!(
                    "{} ({sound}; {}; holes {} frames, dropped {}, unconverted blocks {})",
                    own.audio_line,
                    own.sound_line(),
                    kept.gap_frames,
                    kept.dropped_frames,
                    kept.unconverted_blocks
                )
            }
        }
    }

    /// [`Session::limit_note`], once for each file that is opened: asked
    /// every pass, it answers as soon as the colour of the file is known
    /// (when it opens, or with its first frame) and `None` from then on.
    pub fn take_limit_note(&mut self) -> Option<&'static str> {
        let note = self.limit_note();
        match &mut self.kind {
            Kind::Test(_) => {
                let _ = note;
                None
            }
            #[cfg(takt_libmpv)]
            Kind::File(file) => {
                let note = note?;
                let news = !file.limit_told;
                file.limit_told = true;
                news.then_some(note)
            }
            Kind::Own(own) => {
                let note = note?;
                let news = !own.limit_told;
                own.limit_told = true;
                news.then_some(note)
            }
        }
    }

    /// What the person should know about how the file that plays is shown;
    /// `None` when there is nothing to say.
    ///
    /// HDR: mpv brings the picture to BT.709 on this path and does not
    /// tone-map, so what is brighter than SDR white is cut off. Decided on
    /// 2026-11-14 to be shown that way until the pipeline of Phase 1, and
    /// to be said.
    #[must_use]
    pub fn limit_note(&self) -> Option<&'static str> {
        match &self.kind {
            Kind::Test(_) => None,
            #[cfg(takt_libmpv)]
            Kind::File(file) => file
                .color
                .is_some_and(|color| color.is_hdr())
                .then_some("HDR is shown as SDR for now: bright parts are cut off at white"),
            Kind::Own(_) => Some(OWN_LIMIT),
        }
    }

    /// Why the file that plays shows no picture: its pixel format, by name.
    /// `None` when that is not so, or not known yet (the first picture tells).
    #[must_use]
    pub fn missing_picture(&self) -> Option<String> {
        match &self.kind {
            Kind::Own(own) => own
                .source
                .uncarried_format()
                .map(|name| format!("no picture: the pixel format {name} is not supported yet")),
            _ => None,
        }
    }

    /// [`Session::missing_picture`], once for each file that is opened:
    /// asked with every pass, not told for every picture.
    pub fn take_missing_picture(&mut self) -> Option<String> {
        if matches!(&self.kind, Kind::Own(own) if own.missing_told) {
            return None;
        }
        let missing = self.missing_picture()?;
        if let Kind::Own(own) = &mut self.kind {
            own.missing_told = true;
        }
        Some(missing)
    }

    /// The source in one line, for the diagnostics.
    #[must_use]
    pub fn source_line(&self) -> String {
        match &self.kind {
            Kind::Test(_) => "null (test picture), 1920x1080 NV12".to_owned(),
            #[cfg(takt_libmpv)]
            Kind::File(file) => {
                let size = file
                    .size
                    .map_or("no picture".to_owned(), |(w, h)| format!("{w}x{h} rgb0"));
                let render = file.source.render_times();
                let bound = |num, den| {
                    render
                        .quantile_micros(num, den)
                        .map_or("-".to_owned(), |us| format!("<{us} us"))
                };
                let size = match file.color {
                    Some(color) => format!("{size}, {}", color_note(color)),
                    None => size,
                };
                format!(
                    "{}, {size}, lead {} us, render p50 {} p99 {}",
                    file.source.name(),
                    file.source.early_micros(),
                    bound(1, 2),
                    bound(99, 100)
                )
            }
            Kind::Own(own) => {
                let stats = own.source.pipeline_stats();
                let size = own.info.video.map_or("no picture".to_owned(), |video| {
                    format!("{}x{} {:?}", video.width, video.height, video.format)
                });
                // The copy of a picture in this process: out of the shared
                // memory into its frame.
                let copy = stats
                    .decode
                    .copy_nanos
                    .checked_div(stats.decode.frames)
                    .map_or("-".to_owned(), |nanos| format!("{} us", nanos / 1_000));
                let colour = stats.shown.map_or(String::new(), |(color, detail)| {
                    format!(", {}", own_colour_note(color, detail))
                });
                let missing = stats
                    .uncarried_format
                    .map_or(String::new(), |name| format!(", {name} not shown"));
                format!(
                    "{} ({}), {size}, copy {copy}, pool empty {}x, decode errors {}{missing}{colour}",
                    own.source.name(),
                    stats.decoder,
                    stats.decode.pool_exhausted,
                    stats.decode.errors
                )
            }
        }
    }

    /// Short name of the backend.
    #[must_use]
    pub fn backend_name(&self) -> &'static str {
        self.source().name()
    }

    /// The counters of the device callback of the player; `None` when
    /// simulated, and for a file (mpv has the device).
    #[must_use]
    pub fn device_stats(&self) -> Option<Arc<OutputStats>> {
        match &self.kind {
            Kind::Test(test) => test.audio.device_stats(),
            #[cfg(takt_libmpv)]
            Kind::File(_) => None,
            Kind::Own(own) => own.audio.device_stats(),
        }
    }

    /// What the feeder of the test picture saw of its ring; `None` when
    /// simulated, and for a file.
    #[must_use]
    pub fn feeder_stats(&self) -> Option<Arc<crate::audio::FeederStats>> {
        match &self.kind {
            Kind::Test(test) => test.audio.feeder_stats(),
            #[cfg(takt_libmpv)]
            Kind::File(_) => None,
            Kind::Own(own) => own.audio.feeder_stats(),
        }
    }

    /// Frames of the pool that are out, and its size.
    #[must_use]
    pub fn pool(&self) -> (usize, usize) {
        let size = match &self.kind {
            Kind::Test(_) => TEST_POOL_FRAMES,
            #[cfg(takt_libmpv)]
            Kind::File(file) => file.source.pool_frames(),
            Kind::Own(own) => own.source.pool().1,
        };
        (self.stats().queued, size)
    }
}

/// A device lost again within this of the last new sound path is not opened a
/// third time: the film plays on a thread in its place.
const REBUILD_APART: std::time::Duration = std::time::Duration::from_secs(10);

/// What the person should know about a file the own pipeline plays.
const OWN_LIMIT: &str = "own pipeline: no subtitles yet";

/// Held by every test that plays through the own pipeline: one at a time. Each starts two helper
/// processes with a decoder thread per core, and the tests of the `MpvBackend` next to them
/// measure real time.
#[cfg(all(test, takt_ffmpeg))]
pub static OWN_PIPELINE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What the own pipeline says to a wish for a track or for subtitles.
const NO_TRACKS: &str = "own pipeline: no subtitles yet";

#[cfg(takt_libmpv)]
const fn track_of(kind: TrackKind) -> Track {
    match kind {
        TrackKind::Audio => Track::Audio,
        TrackKind::Subtitle => Track::Subtitle,
    }
}

/// What the file says about its colour, and what that means on this
/// path, for the diagnostics: mpv converts every picture to BT.709, and it
/// does not tone-map, so HDR is cut off at white.
#[cfg(takt_libmpv)]
fn color_note(color: takt_core::ColorDescription) -> String {
    use takt_core::{ColorPrimaries, TransferFunction};
    let primaries = match color.primaries {
        ColorPrimaries::Bt709 => "bt.709",
        ColorPrimaries::Bt601Ntsc => "bt.601-525",
        ColorPrimaries::Bt601Pal => "bt.601-625",
        ColorPrimaries::Bt2020 => "bt.2020",
        ColorPrimaries::DciP3 => "dci-p3",
        ColorPrimaries::DisplayP3 => "display-p3",
        _ => "unknown primaries",
    };
    let transfer = match color.transfer {
        TransferFunction::Bt709 => "bt.1886",
        TransferFunction::Srgb => "srgb",
        TransferFunction::Pq => "pq",
        TransferFunction::Hlg => "hlg",
        TransferFunction::Linear => "linear",
        _ => "unknown transfer",
    };
    let shown = if color.is_hdr() {
        "shown as bt.709, hdr cut off at white"
    } else {
        "shown as bt.709"
    };
    format!("file {primaries}/{transfer}, {shown}")
}

#[cfg(takt_libmpv)]
fn duration_millis(info: &takt_backend::MediaInfo) -> i64 {
    info.duration
        .and_then(|d| d.rescale(Rational::MILLIS))
        .map_or(0, Timestamp::ticks)
}

/// The colour of the last picture of the own pipeline and the way `takt-gpu` takes it to the screen, for the
/// diagnostics: what the picture says (the file, as the decoder read it), and what is done to it. A sheet reads this
/// line where a screenshot does not show the video area.
fn own_colour_note(color: takt_core::ColorDescription, detail: takt_core::ColorDetail) -> String {
    use takt_core::{
        ChromaLocation, ColorPrimaries, ColorRange, MatrixCoefficients, TransferFunction,
    };
    let primaries = match color.primaries {
        ColorPrimaries::Bt709 => "bt.709",
        ColorPrimaries::Bt601Ntsc => "bt.601-525",
        ColorPrimaries::Bt601Pal => "bt.601-625",
        ColorPrimaries::Bt2020 => "bt.2020",
        ColorPrimaries::DciP3 => "dci-p3",
        ColorPrimaries::DisplayP3 => "display-p3",
        _ => "unknown primaries",
    };
    let transfer = match color.transfer {
        TransferFunction::Bt709 => "bt.1886",
        TransferFunction::Srgb => "srgb",
        TransferFunction::Pq => "pq",
        TransferFunction::Hlg => "hlg",
        TransferFunction::Linear => "linear",
        _ => "unknown transfer",
    };
    let range = match color.range {
        ColorRange::Full => "full",
        _ => "limited",
    };
    let matrix = match detail.matrix {
        Some(MatrixCoefficients::Bt709) => "bt.709",
        Some(MatrixCoefficients::Bt601) => "bt.601",
        Some(MatrixCoefficients::Bt2020Ncl) => "bt.2020-ncl",
        _ => "by primaries",
    };
    let chroma = match detail.chroma {
        ChromaLocation::Left => "left",
        ChromaLocation::Center => "center",
        ChromaLocation::TopLeft => "topleft",
        ChromaLocation::Top => "top",
        ChromaLocation::BottomLeft => "bottomleft",
        ChromaLocation::Bottom => "bottom",
    };
    let mut path = Vec::new();
    if color.transfer == TransferFunction::Hlg {
        // The peak of HLG belongs to its OOTF, whatever the stream says (docs/GPU.md, Tonemapping).
        path.push("tone mapped (hlg)".to_owned());
    } else if color.is_hdr() {
        path.push(detail.hdr.peak_nits().map_or_else(
            || "tone mapped from 1000 nits (not stated)".to_owned(),
            |nits| format!("tone mapped from {nits} nits"),
        ));
    }
    if color.primaries != ColorPrimaries::Bt709 {
        path.push(format!("gamut {primaries} to bt.709"));
    }
    if path.is_empty() {
        path.push("shown as it is".to_owned());
    }
    format!(
        "colour {primaries}/{transfer} {range}, matrix {matrix}, chroma {chroma}, {}",
        path.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_that_is_held_to_less_is_named_the_one_of_the_sound_too() {
        use takt_decode::Confinement;
        let whole = if cfg!(target_os = "linux") {
            Confinement::NO_NEW_PRIVS
                .with(Confinement::LANDLOCK)
                .with(Confinement::SECCOMP)
        } else if cfg!(windows) {
            Confinement::RESTRICTED_TOKEN
                .with(Confinement::LOW_INTEGRITY)
                .with(Confinement::JOB_UI)
        } else {
            Confinement::SANDBOX_PROFILE
        };
        let mut stats = takt_decode::PipelineStats {
            confined: [Some(whole), Some(whole), None],
            ..Default::default()
        };
        assert_eq!(confinement_line(&stats), None, "a film without sound");
        stats.confined[2] = Some(whole);
        assert_eq!(confinement_line(&stats), None);
        stats.confined[2] = Some(Confinement::NONE);
        stats.confinement_refused[2] = Some("sandbox_init: no".to_owned());
        assert_eq!(
            confinement_line(&stats),
            Some(format!(
                "the operating system holds them to less than asked: demuxer {whole}, decoder {whole}, sound not confined (sandbox_init: no)"
            ))
        );
    }

    #[test]
    fn the_pump_asks_for_real_time_priority_unless_told_not_to() {
        assert!(pump_is_raised(None));
        assert!(pump_is_raised(Some("")));
        assert!(pump_is_raised(Some("rt")));
        assert!(!pump_is_raised(Some("normal")));
        assert!(!pump_is_raised(Some("NORMAL")));
        // What the session asks the backend for follows it.
        let asked = std::env::var("TAKT_PUMP_PRIORITY").ok();
        let options = own_options(Some(Path::new("nowhere"))).unwrap();
        assert_eq!(
            options.pump_around.is_some(),
            pump_is_raised(asked.as_deref())
        );
    }

    /// A session that opens no output device.
    fn session() -> Session {
        Session::silent(Arc::new(SystemMonotonic::new()))
    }

    /// How long a test waits for something that stands still before it calls it hung. Far
    /// above what a loaded machine needs, and above the helper's own limit for an open, so
    /// that the helper's word is the one a failure shows.
    const HUNG: std::time::Duration = std::time::Duration::from_secs(60);

    /// Passes of 4 ms, as the window makes them, until the open has ended.
    fn opened(session: &mut Session) -> Result<(), String> {
        let asked = std::time::Instant::now();
        loop {
            if let Some(ended) = session.poll_open() {
                return ended;
            }
            assert!(asked.elapsed() < HUNG, "the open never ended");
            let _ = session.next_frame();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }

    #[cfg(not(takt_libmpv))]
    #[test]
    fn without_libmpv_an_entry_is_the_test_picture_again_and_ends_at_once() {
        let mut session = session();
        assert!(session.poll_open().is_none(), "nothing was asked");
        session.seek_to(90_000);
        session.open_file(Path::new("film.mkv")).unwrap();
        assert!(session.opening());
        assert_eq!(session.poll_open(), Some(Ok(())));
        assert!(!session.opening() && session.poll_open().is_none());
        assert!(!session.is_file());
        assert!(session.now_millis() < 1_000, "from the start");
    }

    /// The own pipeline, whatever the environment of the test run says.
    fn own(session: &mut Session) {
        if session.pipeline() != Pipeline::Own {
            session.switch_pipeline(Pipeline::Own).unwrap();
        }
    }

    /// Passes of 4 ms until a frame comes, at most five seconds.
    #[cfg(takt_ffmpeg)]
    fn frame(session: &mut Session) -> PooledFrame {
        let asked = std::time::Instant::now();
        loop {
            if let Some(frame) = session.next_frame().unwrap() {
                return frame;
            }
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(5),
                "no frame"
            );
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }

    #[test]
    fn the_pipeline_is_chosen_while_nothing_plays_and_says_what_it_is() {
        let mut session = session();
        let line = session.switch_pipeline(Pipeline::Own).unwrap();
        assert!(
            line.contains("own") && line.contains("no subtitles"),
            "{line}"
        );
        assert_eq!(session.pipeline(), Pipeline::Own);
        assert!(!session.opening(), "nothing plays, nothing is opened again");
        assert_eq!(session.current(), None);
        assert_eq!(Pipeline::Own.other(), Pipeline::Mpv);
        assert_eq!(Pipeline::Mpv.other(), Pipeline::Own);
        let back = session.switch_pipeline(Pipeline::Mpv);
        if cfg!(takt_libmpv) {
            assert_eq!(back, Ok("pipeline: libmpv".to_owned()));
            assert_eq!(session.pipeline(), Pipeline::Mpv);
        } else {
            assert!(back.unwrap_err().contains("no libmpv"));
            assert_eq!(session.pipeline(), Pipeline::Own, "it stays the one it was");
        }
        // What is no file is refused before a helper starts.
        own(&mut session);
        assert_eq!(
            session.open_file(Path::new("takt-no-such-file.mkv")),
            Err("no such file".to_owned())
        );
        assert!(!session.opening() && !session.is_file());
    }

    /// Without its helper programs (an install that does not carry them) the open ends with
    /// the reason, and the test picture plays on.
    #[test]
    fn the_own_pipeline_without_its_helpers_says_why_and_the_test_picture_plays_on() {
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/decode-h264.mp4");
        let mut session = session();
        own(&mut session);
        // A directory that holds no helper, whatever was built next to this test.
        session.helpers = Some(std::env::temp_dir().join("takt-no-helpers-here"));
        let clock = std::ptr::from_ref(session.master());
        session.open_file(Path::new(clip)).unwrap();
        assert!(session.opening());
        let why = opened(&mut session).unwrap_err();
        assert!(why.contains("helper not started"), "{why}");
        assert!(!session.opening() && !session.is_file());
        assert_eq!(session.backend_name(), "null");
        assert_eq!(std::ptr::from_ref(session.master()), clock);
        assert_eq!(session.current(), None);
        assert_eq!(session.pipeline(), Pipeline::Own);
    }

    /// The second backend behind `VideoBackend`: a file plays through `takt-demux` and
    /// `takt-decode`, on the clock of the player.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_file_plays_through_the_own_pipeline_on_the_clock_of_the_player() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/decode-hevc.mp4");
        let mut session = session();
        own(&mut session);
        session.set_paused(true);
        session.open_file(Path::new(clip)).unwrap();
        assert!(session.opening() && !session.is_file());
        assert_eq!(session.backend_name(), "null", "the test picture plays on");
        assert_eq!(opened(&mut session), Ok(()));
        assert!(session.is_file() && !session.opening());
        assert_eq!(session.backend_name(), "takt-sw");
        assert_eq!(session.current(), Some(Path::new(clip)));
        assert_eq!(session.duration_millis(), 2_000);
        let held = session.now_millis();
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(session.now_millis(), held, "the pause went along");
        assert!(session.audio_line().contains("the file has no sound track"));
        assert_eq!(session.take_limit_note(), Some(OWN_LIMIT));
        assert_eq!(session.take_limit_note(), None, "said once");
        assert!(session.tracks(TrackKind::Audio).is_empty());
        assert!(!session.has_tracks(), "no menus of tracks on the bar");
        assert_eq!(
            session.cycle_track(TrackKind::Subtitle),
            Some(NO_TRACKS.to_owned())
        );
        assert_eq!(
            session.add_subtitles(Path::new("film.srt")),
            Err(NO_TRACKS.to_owned())
        );

        // The first picture comes although the clock stands, as NV12 for the texture path.
        let first = frame(&mut session);
        assert_eq!(first.get().meta().format, PixelFormat::Nv12);
        assert_eq!(first.get().meta().pts, Timestamp::from_millis(0));
        assert_eq!(
            (first.get().meta().width, first.get().meta().height),
            (160, 90)
        );
        assert!(crate::render::Picture::from_frame(first).is_ok());

        // A jump shows the picture of the target, exactly, and the clock stands there.
        session.seek_to(1_210);
        assert_eq!(session.now_millis(), 1_210);
        let jumped = frame(&mut session);
        assert_eq!(jumped.get().meta().pts, Timestamp::from_millis(1_240));
        assert_eq!(session.seek_landed(Some(1_240)), Some(1_240));
        drop(jumped);

        // Released, the file plays to its end on the clock.
        session.set_paused(false);
        let started = std::time::Instant::now();
        let mut frames = 0;
        while !session.is_eof() {
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            if session.next_frame().unwrap().is_some() {
                frames += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert!(frames >= 10, "{frames} frames from 1.24 s to the end");
        let line = session.source_line();
        assert!(line.starts_with("takt-sw (hevc), 160x90 Nv12"), "{line}");
        assert!(line.contains("pool empty 0x"), "{line}");
        assert_eq!(session.pool().1, 8);

        // A file the pipeline cannot play is refused with the reason, and the file that
        // plays is still the one F6 would open again.
        let junk = junk("own");
        session.open_file(&junk).unwrap();
        assert_eq!(session.current(), Some(junk.as_path()));
        let why = opened(&mut session).unwrap_err();
        let _ = std::fs::remove_file(&junk);
        assert!(why.contains("demuxer refused"), "{why}");
        assert!(session.is_file());
        assert_eq!(session.backend_name(), "takt-sw");
        assert_eq!(session.current(), Some(Path::new(clip)));

        // Back to the test picture: the helpers end with the file.
        session.show_test_picture();
        assert!(!session.is_file());
        assert_eq!(session.backend_name(), "null");
        assert_eq!(session.current(), None);
    }

    /// A decoder takes a while for the first picture. A clock that runs meanwhile is past the
    /// pictures that follow, and they are dropped at every start and after every jump.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_clock_starts_with_the_first_picture_and_not_before_it() {
        const DELAY: u64 = 400;
        struct Delayed;
        impl Drop for Delayed {
            fn drop(&mut self) {
                PUMP_DELAY_MILLIS.store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PUMP_DELAY_MILLIS.store(DELAY, std::sync::atomic::Ordering::Relaxed);
        let _delayed = Delayed;

        // Without a sound track the picture starts the clock.
        let silent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/decode-hevc.mp4");
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(silent)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        let asked = std::time::Instant::now();
        let first = frame(&mut session);
        let (waited, clock) = (asked.elapsed(), session.now_millis());
        assert_eq!(first.get().meta().pts, Timestamp::from_millis(0));
        assert!(
            waited.as_millis() > 200,
            "the picture came late: {waited:?}"
        );
        assert!(clock < 200, "the clock ran to {clock} ms without a picture");
        drop(first);
        played_to(&mut session, 200);

        // With one the sound waits for the picture, and both start then.
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        let waits = |session: &Session| {
            let Kind::Own(own) = &session.kind else {
                panic!("the own pipeline plays");
            };
            locked(&own.fed).picture.is_some()
        };
        assert!(waits(&session), "the sound does not wait for the picture");
        assert_eq!(session.now_millis(), 0);
        played_to(&mut session, 200);
        assert!(!waits(&session));
    }

    /// Passes of 4 ms until the clock has reached `millis`. It does not run backwards on the
    /// way, but for what the thread in the place of a device is late with a callback on a
    /// loaded machine: the clock reckons on for up to 20 ms and is set to where the device is
    /// when the callback comes. There is no limit for the whole wait, only for a clock that
    /// does not move: how far a loaded machine gets in a given time says nothing. A failure
    /// names the line of the call and the state of the sound.
    #[cfg(takt_ffmpeg)]
    #[track_caller]
    fn played_to(session: &mut Session, millis: i64) {
        let mut moved = std::time::Instant::now();
        let mut last = session.now_millis();
        while last < millis {
            assert!(
                moved.elapsed() < HUNG,
                "the clock stands at {last} ms, waiting for {millis}; {}",
                session.audio_line()
            );
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
            let now = session.now_millis();
            assert!(now + 20 >= last, "the clock went back from {last} to {now}");
            if now > last {
                (moved, last) = (std::time::Instant::now(), now);
            }
        }
    }

    /// A wait that takes longer than any fixed limit of a few seconds is no failure while
    /// the clock moves.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn waiting_for_the_clock_fails_only_when_it_stands_still() {
        let mut session = session();
        let from = session.now_millis();
        played_to(&mut session, from + 5_500);
    }

    /// A file with sound: its default track plays through the sound path of the player (here
    /// the callback of a device on a thread, nobody hears it), and the clock starts with it
    /// after the open, a jump, a resume and a change of track.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_sound_of_a_file_starts_the_clock_and_goes_along_with_pause_jump_and_tracks() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // H.264 with a track of AAC, 1.4 s.
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/side-extradata.mp4");
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert!(session.has_tracks());
        let tracks = session.tracks(TrackKind::Audio);
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].selected && tracks[0].label.contains("(aac, 48000 Hz, 1 ch)"));
        assert!(session.tracks(TrackKind::Subtitle).is_empty());
        let line = session.audio_line();
        assert!(
            line.contains("the clock follows the sound of the file"),
            "{line}"
        );
        assert_eq!(session.take_limit_note(), Some(OWN_LIMIT));

        // The clock runs once the sound has started.
        played_to(&mut session, 200);

        // A pause holds it, a resume starts it with the sound again, from where it stood.
        session.set_paused(true);
        let held = session.now_millis();
        for _ in 0..12 {
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert_eq!(session.now_millis(), held);
        session.set_paused(false);
        assert_eq!(session.now_millis(), held, "it waits for the sound");
        played_to(&mut session, held + 100);

        // A jump: the clock stands at the target and goes on from there.
        session.seek_to(700);
        assert_eq!(session.now_millis(), 700);
        played_to(&mut session, 800);

        // Without a track the clock runs on by itself.
        assert_eq!(
            session.select_track(TrackKind::Audio, None),
            Some("audio: off".to_owned())
        );
        assert!(!session.tracks(TrackKind::Audio)[0].selected);
        let line = session.audio_line();
        assert!(line.contains("no sound track plays"), "{line}");
        let off = session.now_millis();
        played_to(&mut session, off + 50);

        // The next track after none is the first again, from where the clock is.
        let line = session.cycle_track(TrackKind::Audio).unwrap();
        assert!(line.starts_with("audio: #1"), "{line}");
        assert!(session.tracks(TrackKind::Audio)[0].selected);
        assert_eq!(
            session.cycle_track(TrackKind::Subtitle),
            Some(NO_TRACKS.to_owned())
        );
        let started = std::time::Instant::now();
        while !session.is_eof() {
            assert!(started.elapsed() < HUNG, "the end never came");
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert!(
            session.now_millis() >= 1_300,
            "played to the end on the clock"
        );
    }

    /// The device of the sound is lost while a file plays: with a word (the stream reports
    /// it) the session builds a new sound path at once; without one (the callback just stops)
    /// the clock stands until the next start of the sound finds it out, and after that no
    /// start waits for the dead device again.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_lost_device_gets_a_new_sound_path_and_the_film_plays_on() {
        fn own_of(session: &mut Session) -> &mut Own {
            match &mut session.kind {
                Kind::Own(own) => own,
                _ => panic!("the own pipeline plays"),
            }
        }
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        session.set_volume(0.5);
        played_to(&mut session, 200);
        assert!(own_of(&mut session).rebuilt.is_none());

        // Unplugged, and the stream says so: the film plays on, the clock never goes back.
        own_of(&mut session).audio.lose("unplugged");
        played_to(&mut session, 600);
        let own = own_of(&mut session);
        let first = own.rebuilt.expect("a new sound path");
        assert_eq!(own.audio.lost(), None, "the new path is not the lost one");
        assert!((own.volume - 0.5).abs() < f32::EPSILON);
        let line = session.audio_line();
        assert!(
            line.contains("the clock follows the sound of the file"),
            "{line}"
        );

        // Unplugged again, and this time the driver hangs when it is closed: the pass that
        // finds it out does not wait for that. (The second loss within ten seconds plays on
        // without a device, which is the same path here.)
        own_of(&mut session).audio.stick(3_000);
        own_of(&mut session)
            .audio
            .lose("unplugged, and the driver hangs");
        let asked = std::time::Instant::now();
        let _ = session.next_frame().unwrap();
        let took = asked.elapsed();
        assert!(
            took < std::time::Duration::from_millis(1_500),
            "the pass waited {took:?} for the old device"
        );
        assert_ne!(
            own_of(&mut session).rebuilt,
            Some(first),
            "a new path again"
        );
        let first = own_of(&mut session).rebuilt.expect("a new sound path");
        let here = session.now_millis();
        played_to(&mut session, here + 200);

        // It hangs without a word: nothing sets the clock, the film stands.
        own_of(&mut session).audio.freeze();
        for _ in 0..25 {
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        let stood = session.now_millis();
        for _ in 0..25 {
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert_eq!(session.now_millis(), stood, "no callback, no clock");
        assert_eq!(own_of(&mut session).rebuilt, Some(first));

        // The next start of the sound finds it out and plays on a new path.
        session.seek_to(2_000);
        played_to(&mut session, 2_100);
        let second = own_of(&mut session).rebuilt.expect("a new sound path");
        assert!(second > first);

        // And no start after that waits for the dead device again: a resume and a jump
        // start on the path that is there.
        session.set_paused(true);
        session.set_paused(false);
        let held = session.now_millis();
        played_to(&mut session, held + 100);
        session.seek_to(3_000);
        played_to(&mut session, 3_100);
        assert_eq!(own_of(&mut session).rebuilt, Some(second));

        // Lost while paused: the new path keeps the pause and the place.
        session.set_paused(true);
        let held = session.now_millis();
        own_of(&mut session).audio.lose("unplugged again");
        for _ in 0..12 {
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert!(own_of(&mut session).rebuilt.unwrap() > second);
        assert_eq!(session.now_millis(), held);
        session.set_paused(false);
        played_to(&mut session, held + 100);
    }

    /// Without a sound track the first picture of a jump starts the clock. A lost device is no
    /// jump: the pictures play on, and a clock held there would wait for ever.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_device_lost_without_a_sound_track_does_not_stop_the_film() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        session.select_track(TrackKind::Audio, None).unwrap();
        played_to(&mut session, 200);

        let Kind::Own(own) = &mut session.kind else {
            panic!("the own pipeline plays");
        };
        own.audio.lose("unplugged");
        own.pump_sound();
        assert!(own.rebuilt.is_some(), "a new sound path");
        assert!(!own.clock.is_holding(), "the clock waits for no picture");
        let here = session.now_millis();
        played_to(&mut session, here + 200);
    }

    /// The sound of a track that is shorter than the film has ended: a resume jumps to where
    /// the clock stands, and the sound waits for the first picture there as after any jump.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_resume_that_decodes_again_waits_for_the_first_picture() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        played_to(&mut session, 200);

        let Kind::Own(own) = &mut session.kind else {
            panic!("the own pipeline plays");
        };
        // Without its thread nothing but a pass of this test feeds the sound: what the resume
        // leaves behind can be looked at.
        own.feeder = None;
        locked(&own.fed).feed.stop();
        session.set_paused(true);
        session.set_paused(false);
        let held = session.now_millis();
        let Kind::Own(own) = &session.kind else {
            panic!("the own pipeline plays");
        };
        assert!(own.clock.is_holding());
        assert!(
            locked(&own.fed).picture.is_some(),
            "the sound does not wait for the picture"
        );
        played_to(&mut session, held + 200);
    }

    /// The first frame of every click in what a device was handed: sound after at least
    /// 100 ms of silence.
    #[cfg(takt_ffmpeg)]
    fn clicks_in(heard: &[f32]) -> Vec<usize> {
        let mut clicks = Vec::new();
        let mut quiet = 4_800;
        for (position, sample) in heard.iter().enumerate() {
            if sample.abs() > 0.01 {
                if quiet >= 4_800 {
                    clicks.push(position);
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        clicks
    }

    /// A minimized window gets no pass of the interface, and the person goes on listening:
    /// the sound is fed without one. The ring holds half a second; here nothing asks the
    /// session for 2.2 s, and the clicks of the seconds in between reach the device.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_sound_is_fed_while_nobody_asks_for_a_picture() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        played_to(&mut session, 300);
        let before = session.now_millis();

        std::thread::sleep(std::time::Duration::from_millis(2_200));

        let Kind::Own(own) = &session.kind else {
            panic!("the own pipeline plays");
        };
        let clicks = clicks_in(&own.audio.heard());
        assert!(
            clicks.len() >= 3,
            "the clicks of 0, 1 and 2 s were to be heard, {} came",
            clicks.len()
        );
        // A second of the file apart, on the device: no hole in between.
        assert_eq!(clicks[2] - clicks[1], 48_000);
        assert!(session.now_millis() >= before + 2_000, "the clock went on");
        // And the session finds the film where the sound is.
        played_to(&mut session, before + 2_300);
    }

    /// Somebody listens for longer than the pipeline keeps pictures (here four packets, by
    /// itself 512: eight seconds of a film at 60 Hz). The sound plays on, the pictures nobody
    /// fetched are left out, and at the first pass after it the picture is where the clock
    /// is: the session jumps there, the file has no keyframe to go on from. Then a jump and
    /// nobody asks until the film is over: its sound was played, the clock is where the sound
    /// was although nobody released it in time, and the film ends at the next passes.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_picture_is_back_and_the_film_ends_after_nobody_asked_for_long() {
        struct Held;
        impl Drop for Held {
            fn drop(&mut self) {
                HELD_PICTURES.store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        HELD_PICTURES.store(4, std::sync::atomic::Ordering::Relaxed);
        let _held = Held;
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        played_to(&mut session, 300);

        // Nobody asks, until the pictures wait for a keyframe and the sound has played on. Both
        // at once: the next keyframe of the file ends the waiting, the next picture left out
        // begins it again, and how far the clock is by then depends on how fast the machine
        // reads ahead.
        let asked = std::time::Instant::now();
        let mut left_out = false;
        let before = loop {
            let Kind::Own(own) = &session.kind else {
                panic!("the own pipeline plays");
            };
            let waits = own.source.waits_for_keyframe();
            left_out |= waits;
            let now = session.now_millis();
            if waits && now >= 800 {
                break now;
            }
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(10),
                "the clock stands at {now} ms while nobody asks, pictures left out: {left_out}"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        // Back: the first picture is the one of now, not one that was decoded while nobody
        // asked. (Not held against the clock after the pass: on a loaded machine the sound
        // of the jump may start before its picture is there.)
        let shown = frame(&mut session);
        let at = shown.get().meta().pts.rescale(Rational::MILLIS).unwrap();
        let now = session.now_millis();
        assert!(
            at.ticks() >= before - 100,
            "a picture of {} ms came, the clock was at {before} ms",
            at.ticks()
        );
        drop(shown);
        played_to(&mut session, now + 300);

        // A jump, and nobody asks until the film (six seconds) is over.
        session.seek_to(3_800);
        std::thread::sleep(std::time::Duration::from_millis(2_800));
        let Kind::Own(own) = &session.kind else {
            panic!("the own pipeline plays");
        };
        let clicks = clicks_in(&own.audio.heard());
        let last = clicks.len() - 1;
        assert!(last >= 1, "the clicks of 4 and 5 s were to be heard");
        assert_eq!(clicks[last] - clicks[last - 1], 48_000);
        // The start of the sound is told at the first pass, long after it was: the clock is
        // where the sound is, not where it started.
        let _ = session.next_frame().unwrap();
        let now = session.now_millis();
        assert!(now >= 3_800 + 2_200, "the clock is at {now} ms");
        let asked = std::time::Instant::now();
        while !session.is_eof() {
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(5),
                "the film did not end"
            );
            let _ = session.next_frame().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }

    /// The A/V offset of the own pipeline, measured without a device and without a screen:
    /// `tests/data/sync-flash-click.mkv` shows a white picture and plays a click at the start
    /// of every second (160x90 at 30 Hz, FLAC; `scripts/make-sync-clip.py` describes the
    /// pattern). The thread that stands in for the device keeps what it is handed, so the
    /// device position of every click is known, and with it the media time the clock shows
    /// when that frame of sound is at the output. The pictures are handed out against the
    /// same clock.
    ///
    /// What a screen and a loudspeaker add is not in these numbers. The line it prints
    /// (`--nocapture`) is what `docs/reviews/phase-1.md` quotes.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_click_is_at_the_output_when_the_clock_shows_its_time() {
        const NANOS_PER_FRAME: f64 = 1e9 / 48_000.0;
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/sync-flash-click.mkv"
        );
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));

        // Play to the end; for every flash (the first picture of a second), the time the
        // clock showed when the picture was handed out.
        let mut flashes = Vec::new();
        let started = std::time::Instant::now();
        while !session.is_eof() {
            assert!(started.elapsed() < std::time::Duration::from_secs(20));
            if let Some(frame) = session.next_frame().unwrap() {
                let shown = session
                    .clock()
                    .now()
                    .rescale(Rational::NANOS)
                    .unwrap()
                    .ticks();
                let pts = frame
                    .get()
                    .meta()
                    .pts
                    .rescale(Rational::NANOS)
                    .unwrap()
                    .ticks();
                if pts % 1_000_000_000 == 0 {
                    let luma = frame.get().plane(0).unwrap()[0];
                    assert!(luma > 200, "the picture at {pts} ns is the flash ({luma})");
                    flashes.push(shown - pts);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let Kind::Own(own) = &session.kind else {
            panic!("the own pipeline plays");
        };
        let offset = own.clock.offset_nanos();
        let heard = own.audio.heard();
        let decoded = own.source.pipeline_stats();
        let device = (
            locked(&own.fed).feed.stats(),
            decoded.audio,
            decoded.audio_error.clone(),
        );
        let callback = own.audio.simulated_stats().unwrap();
        // Nothing was put in place by force and every packet was decoded.
        assert_eq!(device.0.gap_frames, 0, "{device:?}");
        assert_eq!((device.1.packets, device.1.errors), (282, 0), "{device:?}");

        let clicks = clicks_in(&heard);
        // On a machine under load a picture that is late is left out, and sound whose place
        // has passed is dropped: what is measured is what came, and some of it must have.
        assert!(clicks.len() >= 2, "{} of 6 clicks", clicks.len());
        assert!(!flashes.is_empty(), "none of 6 flashes");

        // The media time of the clock at the device position of a click, less the second it
        // belongs to: how late the sound is. The tone starts at zero, so its first frame is
        // silent and the first one heard is the second.
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "a measurement for a report: positions of a few seconds, far below 2^52"
        )]
        let sound: Vec<i64> = clicks
            .iter()
            .map(|position| {
                let at_output = ((*position as f64 - 1.0) * NANOS_PER_FRAME).round() as i64;
                let media = at_output + offset;
                let second = (media + 500_000_000).div_euclid(1_000_000_000);
                media - second * 1_000_000_000
            })
            .collect();
        let micros = |nanos: &[i64]| -> Vec<i64> { nanos.iter().map(|n| n / 1_000).collect() };
        println!(
            "takt-av-sync machine={} sound_late_us={:?} picture_handed_out_us={:?} underruns={}",
            std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_owned()),
            micros(&sound),
            micros(&flashes),
            callback.xruns(),
        );
        // The sound: within a millisecond, the unit Matroska tells its times in.
        for late in &sound {
            assert!(late.abs() <= 1_000_000, "the sound is {late} ns late");
        }
        // The pictures: none is handed out before its time by more than the lead the backend
        // takes. How late one comes is the pace of this loop on the machine it runs on, and
        // no property of the pipeline: printed above, not judged here.
        for early in &flashes {
            assert!(
                *early >= -25_000_000,
                "the flashes were handed out {flashes:?} ns after their time"
            );
        }
    }

    /// 10-bit material comes as P010, which the layer of `takt-gpu` takes.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn ten_bits_come_as_p010_frames_the_window_takes() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/decode-av1-10bit.mkv"
        );
        let mut session = session();
        own(&mut session);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.limit_note(), Some(OWN_LIMIT));
        let first = frame(&mut session);
        assert_eq!(first.get().meta().format, PixelFormat::P010);
        assert_eq!(
            (first.get().meta().width, first.get().meta().height),
            (130, 74)
        );
        assert!(session.source_line().contains("(libdav1d)"));
        assert!(crate::render::Picture::from_frame(first).is_ok());
    }

    /// A format without a path to the screen is said once, not as an error for every picture, and
    /// the file still ends; the next file has a picture and nothing to say.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_file_in_a_format_that_is_not_carried_says_so_once() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let mut session = session();
        own(&mut session);
        session
            .open_file(&data.join("decode-hevc-gray.mp4"))
            .unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        let asked = std::time::Instant::now();
        while !session.is_eof() {
            assert!(session.next_frame().unwrap().is_none(), "a picture");
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(10),
                "no end"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // Known by the time the end is: the playlist goes on right then.
        let missing = session.missing_picture().expect("the reason");
        assert!(missing.contains("pixel format gray "), "{missing}");
        assert_eq!(session.take_missing_picture(), Some(missing));
        assert_eq!(session.take_missing_picture(), None, "said once");
        let line = session.source_line();
        assert!(line.contains("decode errors 0, gray not shown"), "{line}");

        session
            .open_file(&data.join("decode-hevc-422-12bit.mp4"))
            .unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        let first = frame(&mut session);
        assert_eq!(first.get().meta().format, PixelFormat::Yuv422P12);
        assert!(crate::render::Picture::from_frame(first).is_ok());
        assert_eq!(session.take_missing_picture(), None);
    }

    /// A file that is still being opened when the pipeline changes is opened by the other one.
    #[cfg(all(takt_libmpv, takt_ffmpeg))]
    #[test]
    fn a_switch_while_a_file_is_being_opened_opens_it_with_the_other_pipeline() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/decode-h264.mp4");
        let mut session = session();
        if session.pipeline() != Pipeline::Mpv {
            session.switch_pipeline(Pipeline::Mpv).unwrap();
        }
        session.open_file(Path::new(clip)).unwrap();
        assert!(session.opening());
        session.switch_pipeline(Pipeline::Own).unwrap();
        assert!(session.opening());
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.backend_name(), "takt-sw");
        assert_eq!(session.current(), Some(Path::new(clip)));
        assert!(session.now_millis() < 1_000, "from its start");
        // And the other way round.
        session.show_test_picture();
        session.open_file(Path::new(clip)).unwrap();
        session.switch_pipeline(Pipeline::Mpv).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.backend_name(), "mpv-sw");
    }

    /// The acceptance point of `takt-decode`: the two backends are swapped while a file plays,
    /// and it goes on where it was.
    #[cfg(all(takt_libmpv, takt_ffmpeg))]
    #[test]
    fn the_pipelines_are_swapped_while_a_file_plays_and_it_goes_on_where_it_was() {
        let _one_at_a_time = OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/long-gop-12s.mkv");
        let mut session = session();
        if session.pipeline() != Pipeline::Mpv {
            session.switch_pipeline(Pipeline::Mpv).unwrap();
        }
        session.set_paused(true);
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.backend_name(), "mpv-sw");
        assert!(session.has_tracks());
        session.seek_to(7_000);
        let arrived = std::time::Instant::now();
        while session.seek_landed(None).is_none() {
            assert!(arrived.elapsed() < std::time::Duration::from_secs(10));
            let _ = session.next_frame();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }

        // A jump of libmpv goes to a keyframe: the file has one at 4 s and at 8 s.
        let before = session.now_millis();
        assert!((3_900..=8_100).contains(&before), "libmpv at {before} ms");

        // To the own pipeline: libmpv plays on until the other one has the file open.
        let line = session.switch_pipeline(Pipeline::Own).unwrap();
        assert!(line.starts_with("pipeline: own"), "{line}");
        assert!(session.opening());
        assert_eq!(session.backend_name(), "mpv-sw");
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.backend_name(), "takt-sw");
        assert_eq!(session.pipeline(), Pipeline::Own);
        let position = session.now_millis();
        assert_eq!(position, before, "where libmpv was");
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(session.now_millis(), position, "the pause went along");
        let shown = frame(&mut session);
        let pts = shown.get().meta().pts.rescale(Rational::MILLIS).unwrap();
        assert!(
            (before..before + 40).contains(&pts.ticks()),
            "the picture of {before} ms has {pts:?}"
        );
        assert_eq!(shown.get().meta().format, PixelFormat::Nv12);
        drop(shown);

        // And back to libmpv, at the same place: between two keyframes, where a jump to a
        // keyframe would land seconds away.
        session.seek_to(3_000);
        assert_eq!(
            session.switch_pipeline(Pipeline::Mpv),
            Ok("pipeline: libmpv".to_owned())
        );
        assert_eq!(
            session.backend_name(),
            "takt-sw",
            "until libmpv has it open"
        );
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.backend_name(), "mpv-sw");
        let arrived = std::time::Instant::now();
        let landed = loop {
            assert!(arrived.elapsed() < std::time::Duration::from_secs(10));
            let _ = session.next_frame();
            if let Some(landed) = session.seek_landed(None) {
                break landed;
            }
            std::thread::sleep(std::time::Duration::from_millis(4));
        };
        assert!(
            (3_000..3_040).contains(&landed),
            "libmpv went on at {landed} ms"
        );
        assert_eq!(session.current(), Some(Path::new(clip)));
    }

    #[test]
    fn the_test_picture_plays_on_the_clock_of_the_player() {
        let mut session = session();
        assert!(!session.is_file());
        assert_eq!(session.backend_name(), "null");
        assert_eq!(session.duration_millis(), TEST_MILLIS);
        assert_eq!(session.seek_limit(), TEST_MILLIS);
        assert_eq!(session.pool().1, TEST_POOL_FRAMES);
        assert!(session.audio_line().starts_with("SIMULATED"));
        assert_eq!(session.cycle_track(TrackKind::Subtitle), None);
        assert!(session.tracks(TrackKind::Audio).is_empty());
        assert_eq!(session.limit_note(), None);
        assert_eq!(session.select_track(TrackKind::Subtitle, Some(1)), None);
        // A jump of the test picture landed where its next frame is.
        assert_eq!(session.seek_landed(None), None);
        assert_eq!(session.seek_landed(Some(90_000)), Some(90_000));
        assert_eq!(session.shift_subtitles(100), None);
        assert_eq!(
            session.add_subtitles(Path::new("film.srt")),
            Err("no file plays".to_owned())
        );
        session.set_paused(true);
        session.seek_to(90_000);
        assert_eq!(session.now_millis(), 90_000, "held at the target");
        session.seek_to(TEST_MILLIS + 5);
        assert_eq!(session.now_millis(), TEST_MILLIS, "never beyond the end");
        session.show_test_picture();
        assert!(!session.is_file());
    }

    /// Invariant 3: going from the test picture to a file and back swaps
    /// the clock; there is one before, one after, and it is another one.
    #[cfg(takt_libmpv)]
    #[test]
    fn a_file_swaps_the_clock_and_the_test_picture_swaps_it_back() {
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pattern-3s.mkv");
        let mut session = session();
        let first = std::ptr::from_ref(session.master());
        session.set_volume(0.25);
        session.set_paused(true);

        // What is no file leaves the test picture and its clock in place.
        assert!(
            session
                .open_file(Path::new("takt-no-such-file.mkv"))
                .is_err()
        );
        assert!(!session.is_file());
        assert_eq!(std::ptr::from_ref(session.master()), first);

        // Opening returns at once; until mpv has the file open, the test
        // picture plays on, on its clock.
        assert!(session.poll_open().is_none(), "nothing was asked");
        session.open_file(Path::new(clip)).unwrap();
        assert!(session.opening());
        assert!(!session.is_file());
        assert_eq!(std::ptr::from_ref(session.master()), first);
        assert_eq!(opened(&mut session), Ok(()));
        assert!(!session.opening());
        assert!(session.is_file());
        assert_eq!(session.backend_name(), "mpv-sw");
        let second = std::ptr::from_ref(session.master());
        assert_ne!(first, second, "the clock of mpv took over");
        assert!(session.audio_line().starts_with("mpv: silent"));
        assert_eq!(session.duration_millis(), 3_003);
        assert!(session.device_stats().is_none(), "mpv has the device");
        assert!(session.master().is_paused(), "the pause went along");
        assert!(session.source_line().contains("160x90 rgb0"));

        // Frames come on the new clock.
        session.set_paused(false);
        let started = std::time::Instant::now();
        let mut frames = 0;
        while frames < 3 && started.elapsed() < std::time::Duration::from_secs(2) {
            if let Some(frame) = session.next_frame().unwrap() {
                assert_eq!(frame.get().meta().format, PixelFormat::Rgb0);
                frames += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert_eq!(frames, 3);
        // The colour of the file: mpv may name it only once it has decoded
        // a frame, so it is asked for after the first ones, not at once.
        assert!(
            session
                .source_line()
                .contains("file bt.709/bt.1886, shown as bt.709, lead"),
            "{}",
            session.source_line()
        );
        assert!(session.cycle_track(TrackKind::Subtitle).is_some());
        let line = |s: &str| Some(s.to_owned());
        assert_eq!(
            session.shift_subtitles(100),
            line("subtitles: 100 ms later")
        );
        assert_eq!(
            session.shift_subtitles(-200),
            line("subtitles: 100 ms earlier")
        );
        assert_eq!(
            session.shift_subtitles(100),
            line("subtitles: as the file says")
        );
        assert!(
            session
                .add_subtitles(Path::new("takt-no-such.srt"))
                .is_err()
        );

        // The next file plays on the same backend and the same clock.
        session.open_file(Path::new(clip)).unwrap();
        assert!(session.opening());
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(std::ptr::from_ref(session.master()), second);
        assert_eq!(session.duration_millis(), 3_003);

        session.show_test_picture();
        assert!(!session.is_file());
        assert_eq!(session.backend_name(), "null");
        assert_ne!(std::ptr::from_ref(session.master()), second);
    }

    /// A file of bytes nobody can play, with the name of a film.
    #[cfg(any(takt_libmpv, takt_ffmpeg))]
    fn junk(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("takt-junk-{}-{tag}.mkv", std::process::id()));
        std::fs::write(&path, b"this is not a film\n").unwrap();
        path
    }

    #[cfg(takt_libmpv)]
    #[test]
    fn a_file_mpv_cannot_open_is_reported_once_and_the_test_picture_plays_on() {
        let junk = junk("alone");
        let mut session = session();
        let first = std::ptr::from_ref(session.master());
        // It exists, so the open begins; mpv finds out that it is no film.
        session.open_file(&junk).unwrap();
        assert!(session.opening());
        let ended = opened(&mut session);
        let _ = std::fs::remove_file(&junk);
        assert_eq!(
            ended,
            Err("Quelle nicht verfuegbar: mpv cannot open it".to_owned())
        );
        assert!(!session.opening());
        assert!(session.poll_open().is_none(), "reported once");
        assert!(!session.is_file());
        assert_eq!(std::ptr::from_ref(session.master()), first);
        assert!(session.next_frame().is_ok());
    }

    /// An HDR file says once that it is shown as SDR; an SDR file and the
    /// test picture say nothing.
    #[cfg(takt_libmpv)]
    #[test]
    fn an_hdr_file_says_that_it_is_cut_off_at_white() {
        let data = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
        let mut session = session();
        // The files are a fifth of a second long: held at their first
        // picture, they are still there when they are asked about.
        session.set_paused(true);
        // Opens a file and waits until its colour is known: mpv names it
        // when the file opens or, on a busy machine, with its first frame.
        let open = |session: &mut Session, name: &str| {
            session.open_file(&Path::new(data).join(name)).unwrap();
            assert_eq!(opened(session), Ok(()), "{name}");
            let asked = std::time::Instant::now();
            while !session.source_line().contains("file ") {
                assert!(
                    asked.elapsed() < std::time::Duration::from_secs(10),
                    "{name}: {}",
                    session.source_line()
                );
                let _ = session.next_frame().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        };
        for (name, says) in [
            ("colour-hdr10.mkv", true),
            ("colour-bt709.mkv", false),
            ("colour-hlg.mkv", true),
            ("colour-ntsc.mkv", false),
        ] {
            open(&mut session, name);
            assert_eq!(
                session.limit_note().is_some(),
                says,
                "{name}: {:?}",
                session.limit_note()
            );
        }
        assert!(session.source_line().contains("shown as bt.709"));
        // Said once for a file: HLG was the last HDR file opened, NTSC came
        // after it and has nothing to say.
        assert_eq!(session.take_limit_note(), None);
        open(&mut session, "colour-hdr10.mkv");
        assert!(session.take_limit_note().is_some());
        assert_eq!(session.take_limit_note(), None, "once");
        assert!(session.limit_note().is_some(), "still true");

        // mpv did not know the colour when the file opened: it is read
        // again with the first frame, and the note comes then.
        session
            .open_file(&Path::new(data).join("colour-hlg.mkv"))
            .unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        match &mut session.kind {
            Kind::File(file) => {
                file.color = None;
                file.limit_told = false;
            }
            Kind::Test(_) | Kind::Own(_) => panic!("libmpv plays a file"),
        }
        assert_eq!(session.take_limit_note(), None, "not known yet");
        // Held at its first picture, the file shows another one for a jump.
        session.seek_to(0);
        let started = std::time::Instant::now();
        let mut note = None;
        while note.is_none() && started.elapsed() < std::time::Duration::from_secs(5) {
            let _ = session.next_frame().unwrap();
            note = session.take_limit_note();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert!(note.is_some(), "said with the first frame");
        assert_eq!(session.take_limit_note(), None);

        session.show_test_picture();
        assert_eq!(session.limit_note(), None);
        assert_eq!(session.take_limit_note(), None);
    }

    /// A jump in a file landed on the keyframe before its target (the test
    /// file has one every second), and the tracks are there to choose from.
    #[cfg(takt_libmpv)]
    #[test]
    fn a_jump_in_a_file_is_measured_and_its_tracks_are_listed() {
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pattern-3s.mkv");
        let mut session = session();
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));

        let labels: Vec<String> = session
            .tracks(TrackKind::Subtitle)
            .into_iter()
            .map(|track| track.label)
            .collect();
        assert_eq!(labels, ["1 (deu)", "2 (eng)"]);
        assert_eq!(
            session
                .select_track(TrackKind::Subtitle, Some(2))
                .as_deref(),
            Some("subtitles: 2 (eng)")
        );
        assert_eq!(
            session
                .select_track(TrackKind::Subtitle, Some(9))
                .as_deref(),
            Some("Quelle nicht verfuegbar: no such track")
        );

        // Held, so that the position read is where the jump landed and not
        // a frame or two further on a busy machine.
        session.set_paused(true);
        session.seek_to(2_500);
        let started = std::time::Instant::now();
        let mut landed = None;
        while landed.is_none() && started.elapsed() < std::time::Duration::from_secs(5) {
            let shown = session.next_frame().unwrap().map(|_| 0);
            // What the frame says is not asked: mpv names where it is.
            landed = session.seek_landed(shown);
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        // The keyframe at 2 s, not the target at 2.5 s. Or a little after
        // it: mpv names the position of the sound once the sound runs
        // (`time-pos` is then `audio-pts`), and after the change of the
        // subtitle track above the sound of the jump sometimes starts one or
        // two of its packets (about 21 ms each) after the keyframe, at 2039
        // or 2060 ms. Measured without load: 8 of 200 jumps with the track
        // change, none of 200 without it. The events of the jump are not
        // mistaken for those of another one: when the end of the jump was
        // taken, mpv itself already named 2060 ms and no longer seeked.
        assert!(
            landed.is_some_and(|ms| (2_000..=2_120).contains(&ms)),
            "{landed:?}"
        );
    }

    /// A film dropped together with its subtitle file: the subtitles are
    /// asked for while the film still opens, and show once it is open.
    #[cfg(takt_libmpv)]
    #[test]
    fn subtitles_that_come_with_their_film_wait_until_it_is_open() {
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pattern-3s.mkv");
        let subtitles =
            std::env::temp_dir().join(format!("takt-with-film-{}.srt", std::process::id()));
        std::fs::write(
            &subtitles,
            "1\n00:00:00,000 --> 00:00:03,000\nwith the film\n",
        )
        .unwrap();
        let shows = |session: &mut Session| match &mut session.kind {
            Kind::File(file) => file.source.shows_subtitles_of_a_file(),
            Kind::Test(_) | Kind::Own(_) => false,
        };

        let mut session = session();
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(
            session.add_subtitles(&subtitles),
            Ok("subtitles: shown when the file is open".to_owned())
        );
        assert_eq!(opened(&mut session), Ok(()));
        assert!(shows(&mut session), "shown once the film is open");

        // Asked for with a film that does not open: forgotten, and not
        // shown with the film that comes after.
        let junk = junk("with-subtitles");
        session.open_file(&junk).unwrap();
        assert!(session.add_subtitles(&subtitles).is_ok());
        assert!(opened(&mut session).is_err());
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert!(!shows(&mut session), "the film alone");

        // And another film asked for meanwhile takes over without them.
        session.open_file(Path::new(clip)).unwrap();
        assert!(session.add_subtitles(&subtitles).is_ok());
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert!(!shows(&mut session));

        // No more than a few wait.
        session.open_file(Path::new(clip)).unwrap();
        for _ in 0..WANTED_SUBTITLES {
            assert!(session.add_subtitles(&subtitles).is_ok());
        }
        assert!(session.add_subtitles(&subtitles).is_err());
        assert_eq!(opened(&mut session), Ok(()));
        assert!(shows(&mut session));
        let _ = std::fs::remove_file(&subtitles);
        let _ = std::fs::remove_file(&junk);
    }

    /// The next entry while one is still being opened: the answer is the
    /// one of the file asked for last, not the end of the one given up.
    #[cfg(takt_libmpv)]
    #[test]
    fn a_file_asked_for_while_another_opens_replaces_it() {
        let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pattern-3s.mkv");
        let junk = junk("replaced");

        // From the test picture: the backend that is opening takes the next.
        let mut session = session();
        session.open_file(&junk).unwrap();
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert!(session.is_file());
        assert_eq!(session.duration_millis(), 3_003);
        assert!(session.poll_open().is_none(), "one answer for two asks");

        // And while a file plays, both ways round.
        session.open_file(&junk).unwrap();
        session.open_file(Path::new(clip)).unwrap();
        assert_eq!(opened(&mut session), Ok(()));
        assert_eq!(session.duration_millis(), 3_003);
        session.open_file(Path::new(clip)).unwrap();
        session.open_file(&junk).unwrap();
        assert!(opened(&mut session).is_err());
        assert!(session.poll_open().is_none());

        // What is no file is refused at once; the open on its way goes on.
        session.open_file(Path::new(clip)).unwrap();
        assert!(
            session
                .open_file(Path::new("takt-no-such-file.mkv"))
                .is_err()
        );
        assert!(session.opening());
        assert_eq!(opened(&mut session), Ok(()));

        // Back to the test picture gives an open up.
        session.open_file(Path::new(clip)).unwrap();
        session.show_test_picture();
        assert!(!session.opening() && !session.is_file());
        let _ = std::fs::remove_file(&junk);
    }

    #[test]
    fn the_own_colour_note_names_what_the_picture_says_and_what_is_done_to_it() {
        use takt_core::{
            ChromaLocation, ColorDescription, ColorDetail, ColorPrimaries, ColorRange, HdrMetadata,
            MatrixCoefficients, TransferFunction,
        };
        let hdr = ColorDescription {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferFunction::Pq,
            range: ColorRange::Limited,
        };
        let detail = ColorDetail {
            matrix: Some(MatrixCoefficients::Bt2020Ncl),
            chroma: ChromaLocation::TopLeft,
            hdr: HdrMetadata {
                mastering_max: 40_000_000,
                ..HdrMetadata::default()
            },
        };
        assert_eq!(
            own_colour_note(hdr, detail),
            "colour bt.2020/pq limited, matrix bt.2020-ncl, chroma topleft, tone mapped from 4000 nits, \
             gamut bt.2020 to bt.709"
        );
        let unstated = own_colour_note(hdr, ColorDetail::default());
        assert!(
            unstated.contains("tone mapped from 1000 nits (not stated)"),
            "{unstated}"
        );
        let hlg = ColorDescription {
            transfer: TransferFunction::Hlg,
            ..hdr
        };
        let said = own_colour_note(hlg, detail);
        assert!(said.contains("tone mapped (hlg), gamut"), "{said}");
        let sd = ColorDescription {
            primaries: ColorPrimaries::Bt601Pal,
            transfer: TransferFunction::Bt709,
            range: ColorRange::Limited,
        };
        assert_eq!(
            own_colour_note(sd, ColorDetail::default()),
            "colour bt.601-625/bt.1886 limited, matrix by primaries, chroma left, gamut bt.601-625 to bt.709"
        );
        let plain = ColorDescription {
            primaries: ColorPrimaries::Bt709,
            ..sd
        };
        assert!(own_colour_note(plain, ColorDetail::default()).ends_with("shown as it is"));
    }
}
