// SPDX-License-Identifier: GPL-3.0-or-later
//! Reads where a file can be cut and writes the parts that are kept into a new file.
//!
//! The picture is copied, never encoded. ffmpeg does the work as a child process ([`super::proc`]),
//! in up to three steps:
//!
//! 1. With more than one part, each part of the picture goes into a work file of its own.
//! 2. When the loudness is to be levelled, the sound of the parts is measured (EBU R 128).
//! 3. The picture (the file itself, or the work files one after the other) and the sound go into a
//!    work file next to the source, which gets its name when it is complete. The sound is copied
//!    when there is one part and nothing to level, else decoded, cut to the sample, joined and
//!    encoded as AAC.
//!
//! Two properties of ffmpeg decide how the picture is cut ([`drop_rule`]): `-ss` may land on an
//! earlier keyframe than the one asked for, and `-t` counts in decoding order, so pictures from
//! behind the end come along. A filter on the packets drops both, by their presentation time.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::plan::Cut;
use super::proc::{self, Failure, Tool};

/// What ffmpeg may open: the containers the own demuxer opens too, from the disk and from the pipe
/// the list of the work files comes through. A file cannot make it fetch anything.
const FORMATS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,concat";

/// The loudness of a levelled export, in LUFS (EBU R 128).
const TARGET_LUFS: f64 = -23.0;

/// The highest true peak levelling may lead to, in dBTP (EBU R 128).
const MAX_PEAK_DB: f64 = -1.0;

/// Bits per second and channel of the encoded sound.
const AAC_BITS_PER_CHANNEL: u32 = 96_000;

/// How far a time may be off when it has been through the time base of a container, in microseconds
/// (Matroska counts milliseconds): less than half of any picture.
const SLACK: i64 = 600;

/// The container of an export: the family of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// MP4 and its relatives.
    Mp4,
    /// `QuickTime`, which holds codecs MP4 has no name for.
    Mov,
    /// Matroska, also for `WebM`: that would allow no AAC.
    Matroska,
}

impl Container {
    const fn format(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Matroska => "matroska",
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Matroska => "mkv",
        }
    }
}

/// A sound track of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sound {
    /// The number of its stream.
    stream: u32,
    channels: u32,
}

/// Where a file can be cut. Times are microseconds since its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// The times of the keyframes, sorted.
    pub keyframes: Vec<i64>,
    /// Where it ends.
    pub end: i64,
    /// Its sound tracks, in the order of the file.
    pub sounds: Vec<Sound>,
    video: u32,
    container: Container,
}

#[cfg(test)]
impl Index {
    /// Of a file without sound.
    pub fn of_keyframes(keyframes: Vec<i64>, end: i64) -> Self {
        Self {
            keyframes,
            end,
            sounds: Vec::new(),
            video: 0,
            container: Container::Matroska,
        }
    }
}

/// What is to be written.
#[derive(Debug, Clone)]
pub struct Order {
    /// The file.
    pub source: PathBuf,
    /// Where it can be cut.
    pub index: Arc<Index>,
    /// The parts to keep ([`super::plan::cuts`]).
    pub cuts: Vec<Cut>,
    /// The place of the sound track among those of the file; none: no sound.
    pub sound: Option<usize>,
    /// Bring the sound to [`TARGET_LUFS`].
    pub level: bool,
}

/// How far a work is, in thousandths.
#[derive(Debug, Default)]
pub struct Progress(AtomicU32);

impl Progress {
    /// From 0 to 1000.
    #[must_use]
    pub fn permille(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Something that runs on a thread of its own. Dropping it cancels it and waits for its end, so no
/// child and no work file is left behind.
#[derive(Debug)]
pub struct Work<T> {
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    result: Arc<Mutex<Option<Result<T, Failure>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl<T: Send + 'static> Work<T> {
    /// Starts `work`.
    ///
    /// # Errors
    ///
    /// A text for the user when there is no thread to be had.
    pub fn start(
        work: impl FnOnce(&AtomicBool, &Arc<Progress>) -> Result<T, Failure> + Send + 'static,
    ) -> Result<Self, String> {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Progress::default());
        let result = Arc::new(Mutex::new(None));
        let (c, p, r) = (
            Arc::clone(&cancel),
            Arc::clone(&progress),
            Arc::clone(&result),
        );
        let thread = std::thread::Builder::new()
            .name("takt-cut".to_owned())
            .spawn(move || {
                let done = work(&c, &p);
                *r.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
            })
            .map_err(|e| format!("no thread for the export: {e}"))?;
        Ok(Self {
            cancel,
            progress,
            result,
            thread: Some(thread),
        })
    }

    /// How far it is, in thousandths.
    #[must_use]
    pub fn permille(&self) -> u32 {
        self.progress.permille()
    }

    /// Asks it to stop; [`Work::poll`] says when it has.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// The result, once.
    #[must_use]
    pub fn poll(&self) -> Option<Result<T, Failure>> {
        let done = self
            .result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // A work that panicked leaves no result.
        if done.is_none() && self.thread.as_ref().is_some_and(|t| t.is_finished()) {
            return self
                .result
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .or_else(|| Some(Err(Failure::Said("the export broke off".to_owned()))));
        }
        done
    }
}

impl<T> Drop for Work<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads where `source` can be cut: the whole file goes through ffprobe once.
///
/// # Errors
///
/// [`Failure`]: cancelled, no ffprobe, or no picture that could be cut.
pub fn index(source: &Path, cancel: &AtomicBool) -> Result<Index, Failure> {
    let source = checked(source)?;
    let mut args = quiet();
    push(
        &mut args,
        &[
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            FORMATS,
            "-show_entries",
            "stream=index,codec_type,time_base,channels:stream_disposition=attached_pic:\
             format=format_name,start_time,duration",
            "-of",
            "default",
            "-i",
        ],
    );
    args.push(source.clone().into_os_string());
    let about = proc::run(Tool::Ffprobe, &args, Vec::new(), cancel, |_| {})?;
    let about = About::parse(&String::from_utf8_lossy(&about.stdout), &source)?;

    let mut args = quiet();
    push(
        &mut args,
        &["-protocol_whitelist", "file", "-format_whitelist", FORMATS],
    );
    push(&mut args, &["-select_streams", &about.video.to_string()]);
    push(
        &mut args,
        &["-show_entries", "packet=pts,flags", "-of", "csv=p=0", "-i"],
    );
    args.push(source.into_os_string());
    let packets = proc::run(Tool::Ffprobe, &args, Vec::new(), cancel, |_| {})?;
    about.index(&String::from_utf8_lossy(&packets.stdout))
}

/// What ffprobe says about a file besides its packets.
#[derive(Debug, PartialEq, Eq)]
struct About {
    video: u32,
    /// The time base of the picture.
    base: (i64, i64),
    sounds: Vec<Sound>,
    start: i64,
    duration: Option<i64>,
    container: Container,
}

impl About {
    fn parse(text: &str, source: &Path) -> Result<Self, Failure> {
        let mut video = None;
        let mut sounds = Vec::new();
        let (mut start, mut duration, mut matroska) = (0, None, false);
        let (mut index, mut kind, mut base, mut channels, mut cover) = (None, "", None, 0, false);
        for line in text.lines().map(str::trim) {
            match line.split_once('=') {
                None if line == "[STREAM]" => {
                    (index, kind, base, channels, cover) = (None, "", None, 0, false);
                }
                None if line == "[/STREAM]" => match (kind, index, base) {
                    ("video", Some(index), Some(base)) if !cover && video.is_none() => {
                        video = Some((index, base));
                    }
                    ("audio", Some(stream), _) => sounds.push(Sound { stream, channels }),
                    _ => {}
                },
                Some(("index", value)) => index = value.parse().ok(),
                Some(("codec_type", value)) => kind = value,
                Some(("time_base", value)) => base = fraction(value),
                Some(("channels", value)) => channels = value.parse().unwrap_or(0),
                Some(("DISPOSITION:attached_pic", value)) => cover = value == "1",
                Some(("format_name", value)) => matroska = value.contains("matroska"),
                Some(("start_time", value)) => start = micros(value).unwrap_or(0),
                Some(("duration", value)) => duration = micros(value),
                _ => {}
            }
        }
        let (video, base) =
            video.ok_or_else(|| Failure::Said("no picture that could be cut".to_owned()))?;
        let container = if matroska {
            Container::Matroska
        } else if source
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mov"))
        {
            Container::Mov
        } else {
            Container::Mp4
        };
        Ok(Self {
            video,
            base,
            sounds,
            start,
            duration,
            container,
        })
    }

    /// The index, from the lines `pts,flags` of the packets of the picture.
    fn index(self, packets: &str) -> Result<Index, Failure> {
        let mut keyframes = Vec::new();
        let mut last = 0;
        for line in packets.lines() {
            let Some((pts, flags)) = line.trim().split_once(',') else {
                continue;
            };
            let Some(time) = pts.parse().ok().and_then(|pts| self.time(pts)) else {
                continue;
            };
            last = last.max(time);
            if flags.starts_with('K') {
                keyframes.push(time);
            }
        }
        keyframes.sort_unstable();
        keyframes.dedup();
        if keyframes.is_empty() {
            return Err(Failure::Said("no keyframe to cut at".to_owned()));
        }
        Ok(Index {
            keyframes,
            // A file that names no duration ends after its last picture; how long that one stands
            // nobody says.
            end: self.duration.unwrap_or(0).max(last.saturating_add(40_000)),
            sounds: self.sounds,
            video: self.video,
            container: self.container,
        })
    }

    /// `ticks` of the picture in microseconds since the start of the file, to the nearest.
    fn time(&self, ticks: i64) -> Option<i64> {
        let (num, den) = (i128::from(self.base.0), i128::from(self.base.1));
        let scaled = i128::from(ticks) * num * 1_000_000;
        let micros = (scaled + den / 2).div_euclid(den);
        i64::try_from(micros).ok()?.checked_sub(self.start)
    }
}

/// `1/12800`, both positive.
fn fraction(text: &str) -> Option<(i64, i64)> {
    let (num, den) = text.split_once('/')?;
    let (num, den): (i64, i64) = (num.parse().ok()?, den.parse().ok()?);
    (num > 0 && den > 0).then_some((num, den))
}

/// Seconds with up to six decimals as microseconds, without a detour through a float.
fn micros(text: &str) -> Option<i64> {
    let (negative, digits) = text
        .strip_prefix('-')
        .map_or((false, text), |rest| (true, rest));
    let (whole, part) = digits.split_once('.').unwrap_or((digits, ""));
    if part.len() > 6 || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: u32 = whole.parse().ok()?;
    let part: i64 = format!("{part:0<6}").parse().ok()?;
    let micros = i64::from(whole) * 1_000_000 + part;
    Some(if negative { -micros } else { micros })
}

/// The file as ffmpeg may be told it: absolute, so that no name is taken for an option or a
/// protocol, and without control characters, which would break a line of the list of parts.
fn checked(path: &Path) -> Result<PathBuf, Failure> {
    let path = std::path::absolute(path).map_err(|e| Failure::Said(e.to_string()))?;
    if path.to_string_lossy().chars().any(char::is_control) {
        return Err(Failure::Said(
            "the name of the file has a control character".to_owned(),
        ));
    }
    Ok(path)
}

fn quiet() -> Vec<OsString> {
    ["-hide_banner", "-loglevel", "error"]
        .map(Into::into)
        .into()
}

fn push(args: &mut Vec<OsString>, more: &[&str]) {
    args.extend(more.iter().map(Into::into));
}

/// The packets of one part of the picture that are not wanted, as an expression of the bitstream
/// filter `noise`: those before its keyframe (time 0), and from the first keyframe at `length` on
/// all that follow in decoding order.
///
/// In a stream with open groups the pictures around a keyframe need the one before it too. Those
/// before the first keyframe go with the first rule; the last few of a part, which need the keyframe
/// that is not part of it, with the second: at most the length of a run of B-frames is missing there,
/// and no broken picture is shown.
fn drop_rule(length: i64) -> String {
    let (before, end) = (seconds(-SLACK), seconds(length - SLACK));
    format!(
        "noise=drop='st(0\\,ld(0)+key*gte(pts*tb\\,{end}))*0+gt(ld(0)\\,0)+lt(pts*tb\\,{before})'"
    )
}

/// Microseconds as seconds with six decimals.
fn seconds(micros: i64) -> String {
    let sign = if micros < 0 { "-" } else { "" };
    let micros = micros.unsigned_abs();
    format!("{sign}{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

/// The filters that make one sound of the parts: part `i` is the input `first + i`, cut to the
/// sample. Each begins at 0 (filled with silence when its sound starts later) and is as long as its
/// picture, so the sound stays with the picture across the joins.
fn sound_graph(cuts: &[Cut], first: usize, sound: Sound, last: &str) -> String {
    let mut graph = String::new();
    for (i, cut) in cuts.iter().enumerate() {
        graph.push_str(&format!(
            "[{}:{}]aresample=async=1:first_pts=0,apad=whole_dur={}us[p{i}];",
            first + i,
            sound.stream,
            cut.length()
        ));
    }
    for i in 0..cuts.len() {
        graph.push_str(&format!("[p{i}]"));
    }
    if cuts.len() > 1 {
        graph.push_str(&format!("concat=n={}:v=0:a=1,", cuts.len()));
    }
    graph.push_str(last);
    graph.push_str("[sound]");
    graph
}

/// The gain that brings a sound of `loudness` (LUFS) and `peak` (dBTP) to the target, in dB: never
/// so much that the peak gets above its limit. Silence stays silence.
fn gain(loudness: f64, peak: f64) -> f64 {
    // -70 LUFS is the gate of the measurement: nothing was louder.
    if !loudness.is_finite() || loudness <= -70.0 {
        return 0.0;
    }
    let wanted = TARGET_LUFS - loudness;
    if peak.is_finite() {
        wanted.min(MAX_PEAK_DB - peak)
    } else {
        wanted
    }
}

/// Integrated loudness and true peak from the summary of the filter `ebur128`.
fn measured(stderr: &str) -> Option<(f64, f64)> {
    let summary = &stderr[stderr.rfind("Summary:")?..];
    let value = |name: &str, unit: &str| -> Option<f64> {
        summary
            .lines()
            .find_map(|line| line.trim().strip_prefix(name)?.trim().strip_suffix(unit))?
            .trim()
            .parse()
            .ok()
    };
    Some((value("I:", "LUFS")?, value("Peak:", "dBFS")?))
}

/// Files that go when this does, unless one was given its name before.
struct WorkFiles {
    dir: PathBuf,
    tag: String,
    extension: &'static str,
    made: Vec<PathBuf>,
}

impl WorkFiles {
    fn beside(source: &Path, container: Container) -> Result<Self, Failure> {
        /// Two exports of one player at the same time do not meet.
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let dir = source
            .parent()
            .ok_or_else(|| Failure::Said("the file is in no directory".to_owned()))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            tag: format!(
                "takt-cut-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ),
            extension: container.extension(),
            made: Vec::new(),
        })
    }

    /// A new empty file; ffmpeg writes over it.
    fn make(&mut self) -> Result<PathBuf, Failure> {
        let name = format!("{}-{}.{}", self.tag, self.made.len(), self.extension);
        let path = self.dir.join(name);
        std::fs::File::create_new(&path)
            .map_err(|e| Failure::Said(format!("cannot write in {}: {e}", self.dir.display())))?;
        self.made.push(path.clone());
        Ok(path)
    }

    /// Gives `file` the first free name after `source`: `film (cut).mkv`, `film (cut 2).mkv`.
    fn name(&self, file: &Path, source: &Path) -> Result<PathBuf, Failure> {
        let stem = source.file_stem().unwrap_or_default().to_string_lossy();
        for n in 1..1000 {
            let tag = if n == 1 {
                "cut".to_owned()
            } else {
                format!("cut {n}")
            };
            let to = self.dir.join(format!("{stem} ({tag}).{}", self.extension));
            // The name is taken first and then replaced: a rename alone would write over a file
            // that is there.
            match std::fs::File::create_new(&to) {
                Ok(_) => {
                    return match std::fs::rename(file, &to) {
                        Ok(()) => Ok(to),
                        Err(e) => {
                            let _ = std::fs::remove_file(&to);
                            Err(Failure::Said(format!("cannot name the export: {e}")))
                        }
                    };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Failure::Said(format!("cannot name the export: {e}"))),
            }
        }
        Err(Failure::Said("no free name for the export".to_owned()))
    }
}

impl Drop for WorkFiles {
    fn drop(&mut self) {
        for file in &self.made {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// The runs of ffmpeg one export takes, with how far they are together.
struct Runs<'a> {
    cancel: &'a AtomicBool,
    progress: Arc<Progress>,
    /// Microseconds of media all runs write.
    total: i64,
    done: i64,
}

impl Runs<'_> {
    /// One run that writes `length` microseconds; with `pictures` it must have written some.
    fn ffmpeg(
        &mut self,
        args: Vec<OsString>,
        stdin: Vec<u8>,
        length: i64,
        pictures: bool,
    ) -> Result<proc::Output, Failure> {
        // What holds for the whole run goes first: behind the output nothing is read any more.
        // Nobody presses a key: the pipe holds the list of the parts, or nothing.
        let mut whole: Vec<OsString> = [
            "-nostdin",
            "-nostats",
            "-progress",
            "pipe:1",
            "-stats_period",
            "0.25",
        ]
        .map(Into::into)
        .into();
        whole.extend(args);
        let (done, total) = (self.done, self.total.max(1));
        let progress = Arc::clone(&self.progress);
        let frames = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&frames);
        let output = proc::run(Tool::Ffmpeg, &whole, stdin, self.cancel, move |line| {
            if let Some(time) = line.strip_prefix("out_time_us=") {
                let now = done.saturating_add(time.parse::<i64>().unwrap_or(0).clamp(0, length));
                let permille = now.saturating_mul(1000) / total;
                let permille = u32::try_from(permille.clamp(0, 1000)).unwrap_or(1000);
                progress.0.fetch_max(permille, Ordering::Relaxed);
            } else if let Some(count) = line.strip_prefix("frame=") {
                seen.fetch_max(count.trim().parse().unwrap_or(0), Ordering::Relaxed);
            }
        })?;
        self.done = self.done.saturating_add(length);
        if pictures && frames.load(Ordering::Relaxed) == 0 {
            return Err(Failure::Said("ffmpeg wrote no picture".to_owned()));
        }
        Ok(output)
    }
}

/// Writes what `order` keeps into a new file beside the source and gives its name.
///
/// # Errors
///
/// [`Failure`]: cancelled, or why there is no export. Nothing of it stays on the disk then.
pub fn export(
    order: &Order,
    cancel: &AtomicBool,
    progress: &Arc<Progress>,
) -> Result<PathBuf, Failure> {
    let source = checked(&order.source)?;
    let index = &*order.index;
    let Some((only, rest)) = order.cuts.split_first() else {
        return Err(Failure::Said("nothing is marked".to_owned()));
    };
    let sound =
        match order.sound {
            None => None,
            Some(place) => Some(*index.sounds.get(place).ok_or_else(|| {
                Failure::Said("that sound track is not one of the file".to_owned())
            })?),
        };
    let level = order.level && sound.is_some();
    let length: i64 = order.cuts.iter().map(|cut| cut.length()).sum();
    let mut runs = Runs {
        cancel,
        progress: Arc::clone(progress),
        total: length * (1 + i64::from(!rest.is_empty()) + i64::from(level)),
        done: 0,
    };
    let mut files = WorkFiles::beside(&source, index.container)?;

    // The picture: the file itself, or the parts one after the other.
    let mut args = writing();
    let mut list = Vec::new();
    let picture = if rest.is_empty() {
        input(&mut args, &source, *only, false);
        format!("0:{}", index.video)
    } else {
        let mut text = String::from("ffconcat version 1.0\n");
        for cut in &order.cuts {
            let file = files.make()?;
            let mut args = writing();
            input(&mut args, &source, *cut, false);
            push(
                &mut args,
                &["-map", &format!("0:{}", index.video), "-c", "copy"],
            );
            push(&mut args, &["-map_chapters", "-1"]);
            push(&mut args, &["-bsf:v", &drop_rule(cut.length())]);
            output(&mut args, &file, index.container, cut.length());
            runs.ffmpeg(args, Vec::new(), cut.length(), true)?;
            let name = file
                .to_str()
                .ok_or_else(|| Failure::Said("the name of the directory is no text".to_owned()))?;
            // The list has no place on the disk (it comes through the pipe): without the protocol
            // ffmpeg takes the path of a Unix system for one within the pipe.
            text.push_str(&format!(
                "file 'file:{}'\nduration {}us\n",
                name.replace('\'', "'\\''"),
                cut.length()
            ));
        }
        list = text.into_bytes();
        push(&mut args, &["-protocol_whitelist", "file,pipe"]);
        push(&mut args, &["-format_whitelist", FORMATS]);
        push(&mut args, &["-f", "concat", "-safe", "0", "-i", "pipe:0"]);
        "0:v:0".to_owned()
    };

    // The sound: every part of it is an input of its own.
    if let Some(sound) = sound {
        for cut in &order.cuts {
            input(&mut args, &source, *cut, true);
        }
        push(&mut args, &["-map", &picture]);
        if rest.is_empty() && !level {
            push(&mut args, &["-map", &format!("1:{}", sound.stream)]);
            push(&mut args, &["-c:a", "copy"]);
        } else {
            let last = if level {
                let gain = measure(&mut runs, &source, &order.cuts, sound, length)?;
                format!("volume={gain:.2}dB")
            } else {
                "anull".to_owned()
            };
            let graph = sound_graph(&order.cuts, 1, sound, &last);
            push(&mut args, &["-filter_complex", &graph, "-map", "[sound]"]);
            let bits = AAC_BITS_PER_CHANNEL * sound.channels.clamp(1, 8);
            push(&mut args, &["-c:a", "aac", "-b:a", &bits.to_string()]);
        }
    } else {
        push(&mut args, &["-map", &picture]);
    }
    push(&mut args, &["-c:v", "copy", "-map_chapters", "-1"]);
    if rest.is_empty() {
        push(&mut args, &["-bsf:v", &drop_rule(only.length())]);
    }
    let whole = files.make()?;
    output(&mut args, &whole, index.container, length);
    runs.ffmpeg(args, list, length, true)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(Failure::Cancelled);
    }
    let named = files.name(&whole, &source)?;
    // What ffmpeg counts can end a little short of the length.
    progress.0.store(1000, Ordering::Relaxed);
    Ok(named)
}

/// How an argument list that writes a file begins: over the empty work file.
fn writing() -> Vec<OsString> {
    let mut args = quiet();
    push(&mut args, &["-y"]);
    args
}

/// The input `source` from `cut` on, for the sound also up to its end.
fn input(args: &mut Vec<OsString>, source: &Path, cut: Cut, to_its_end: bool) {
    push(
        args,
        &["-protocol_whitelist", "file", "-format_whitelist", FORMATS],
    );
    push(args, &["-ss", &seconds(cut.start)]);
    if to_its_end {
        push(args, &["-t", &seconds(cut.length())]);
    }
    push(args, &["-i"]);
    args.push(source.as_os_str().to_owned());
}

fn output(args: &mut Vec<OsString>, file: &Path, container: Container, length: i64) {
    push(args, &["-t", &seconds(length), "-f", container.format()]);
    args.push(file.as_os_str().to_owned());
}

/// Measures the sound of the parts and gives the gain that levels it, in dB.
fn measure(
    runs: &mut Runs<'_>,
    source: &Path,
    cuts: &[Cut],
    sound: Sound,
    length: i64,
) -> Result<f64, Failure> {
    let mut args: Vec<OsString> = ["-hide_banner", "-loglevel", "info"].map(Into::into).into();
    for cut in cuts {
        input(&mut args, source, *cut, true);
    }
    let graph = sound_graph(cuts, 0, sound, "ebur128=peak=true:framelog=quiet");
    push(&mut args, &["-filter_complex", &graph, "-map", "[sound]"]);
    push(&mut args, &["-f", "null", "-"]);
    let output = runs.ffmpeg(args, Vec::new(), length, false)?;
    measured(&String::from_utf8_lossy(&output.stderr))
        .map(|(loudness, peak)| gain(loudness, peak))
        .ok_or_else(|| Failure::Said("ffmpeg did not say how loud the sound is".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cut::plan::{Part, cuts};

    const ABOUT: &str = "[STREAM]\nindex=0\ncodec_type=video\ntime_base=1/90000\n\
        DISPOSITION:attached_pic=1\n[/STREAM]\n\
        [STREAM]\nindex=1\ncodec_type=video\ntime_base=1001/24000\nDISPOSITION:attached_pic=0\n[/STREAM]\n\
        [STREAM]\nindex=2\ncodec_type=audio\ntime_base=1/48000\nchannels=2\nDISPOSITION:attached_pic=0\n[/STREAM]\n\
        [STREAM]\nindex=4\ncodec_type=audio\ntime_base=1/48000\nchannels=6\nDISPOSITION:attached_pic=0\n[/STREAM]\n\
        [FORMAT]\nformat_name=mov,mp4,m4a,3gp,3g2,mj2\nstart_time=0.500000\nduration=9.250000\n[/FORMAT]\n";

    #[test]
    fn the_answer_of_ffprobe_becomes_an_index() {
        let about = About::parse(ABOUT, Path::new("film.mp4")).unwrap();
        assert_eq!(about.video, 1, "a cover is no picture to cut");
        assert_eq!(about.container, Container::Mp4);
        assert_eq!(
            About::parse(ABOUT, Path::new("film.MOV"))
                .unwrap()
                .container,
            Container::Mov
        );
        let index = about
            .index("12,K__\nN/A,K__\n14,___\n13,___\n60,K_\nnonsense\n")
            .unwrap();
        // 12 * 1001/24000 s is 500 500 us, and the file starts at half a second.
        assert_eq!(index.keyframes, [500, 2_002_500]);
        assert_eq!(index.end, 9_250_000);
        assert_eq!(
            index.sounds,
            [
                Sound {
                    stream: 2,
                    channels: 2
                },
                Sound {
                    stream: 4,
                    channels: 6
                }
            ]
        );
    }

    #[test]
    fn a_file_without_a_picture_or_a_keyframe_is_refused() {
        let sound = "[STREAM]\nindex=0\ncodec_type=audio\ntime_base=1/48000\n[/STREAM]\n";
        assert!(About::parse(sound, Path::new("a.mka")).is_err());
        let about = About::parse(ABOUT, Path::new("film.mp4")).unwrap();
        assert!(about.index("12,___\n").is_err());
        // A time base of 0 is no time base.
        assert_eq!(fraction("1/0"), None);
        assert_eq!(fraction("0/1"), None);
    }

    #[test]
    fn seconds_go_to_microseconds_and_back() {
        for (text, value) in [
            ("0.000000", 0),
            ("12.345678", 12_345_678),
            ("-0.021333", -21_333),
        ] {
            assert_eq!(micros(text), Some(value));
            assert_eq!(seconds(value), text);
        }
        assert_eq!(micros("7"), Some(7_000_000));
        assert_eq!(micros("0.5"), Some(500_000));
        for wrong in ["N/A", "", "1.2.3", "1.-5", "1e9", "99999999999.0"] {
            assert_eq!(micros(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn levelling_goes_to_the_target_and_not_above_the_peak() {
        assert!((gain(-30.0, -20.0) - 7.0).abs() < 1e-9);
        assert!((gain(-10.0, -0.1) + 13.0).abs() < 1e-9);
        assert!(
            (gain(-30.0, -3.0) - 2.0).abs() < 1e-9,
            "the peak ends at -1"
        );
        assert!(gain(-70.0, f64::NEG_INFINITY).abs() < 1e-9, "silence");
        assert!(gain(f64::NAN, 0.0).abs() < 1e-9);
        let summary = "I: 1 LUFS\n[Parsed @ 0] Summary:\n\n  Integrated loudness:\n    I:         -21.8 LUFS\n    \
            Threshold: -31.8 LUFS\n\n  True peak:\n    Peak:      -17.7 dBFS\n";
        assert_eq!(measured(summary), Some((-21.8, -17.7)));
        assert_eq!(
            measured(&summary.replace("-17.7", "-inf")),
            Some((-21.8, f64::NEG_INFINITY))
        );
        assert_eq!(measured("nothing"), None);
    }

    #[test]
    fn a_name_that_would_break_the_list_is_refused() {
        assert!(checked(Path::new("a\nfile 'b'.mkv")).is_err());
        assert!(checked(Path::new("-y.mkv")).unwrap().is_absolute());
    }

    #[test]
    fn a_work_gives_its_result_once_and_stops_when_it_is_dropped() {
        let work = Work::start(|_, _| Ok(7)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let result = loop {
            if let Some(result) = work.poll() {
                break result;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(result, Ok(7));

        let stopped = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&stopped);
        let work = Work::<()>::start(move |cancel, _| {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            seen.store(true, Ordering::Relaxed);
            Err(Failure::Cancelled)
        })
        .unwrap();
        drop(work);
        assert!(stopped.load(Ordering::Relaxed));
    }

    // From here on with the real programs.

    /// A directory of a test, gone at its end.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("takt-cut-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn go() -> AtomicBool {
        AtomicBool::new(false)
    }

    /// Whether both programs are there; the CI says with `TAKT_CUT_TESTS=1` that they must be.
    fn have_ffmpeg(test: &str) -> bool {
        let there = [Tool::Ffmpeg, Tool::Ffprobe]
            .iter()
            .all(|tool| proc::run(*tool, &["-version".into()], Vec::new(), &go(), |_| {}).is_ok());
        assert!(
            there || std::env::var_os("TAKT_CUT_TESTS").is_none(),
            "ffmpeg and ffprobe are not in PATH"
        );
        if !there {
            println!("SKIP {test}: ffmpeg and ffprobe are not in PATH");
        }
        there
    }

    /// Runs ffmpeg with the words of `args`, `FILE` standing for `path`.
    fn ffmpeg(args: &str, path: &Path) -> Vec<u8> {
        let args: Vec<OsString> = std::iter::once("-nostdin")
            .chain(args.split_whitespace())
            .map(|word| match word {
                "FILE" => path.as_os_str().to_owned(),
                _ => word.into(),
            })
            .collect();
        proc::run(Tool::Ffmpeg, &args, Vec::new(), &go(), |_| {})
            .unwrap()
            .stdout
    }

    /// No picture needs one behind the next keyframe.
    const CLOSED: &str = "+cgop";

    /// The pictures right before a keyframe need it too.
    const OPEN: &str = "-cgop";

    /// Ten seconds: 25 pictures a second, a keyframe about every two seconds, B-frames, and two
    /// sound tracks: a quiet tone that is silent for the first five seconds, and noise that begins
    /// only at three. `flags` are those of the encoder of the picture. Where exactly the keyframes
    /// are differs between versions of ffmpeg ([`keys`]).
    fn clip(dir: &Dir, name: &str, flags: &str) -> PathBuf {
        let path = dir.0.join(name);
        let args = "-v error -y -f lavfi -i testsrc2=s=160x90:r=25:d=10 \
             -f lavfi -i sine=f=440:r=48000:d=10,volume=0.1,volume=0:enable='lt(t,5)' \
             -itsoffset 3 -f lavfi -i anoisesrc=r=48000:d=10:a=0.5:seed=1 -map 0 -map 1 -map 2 -t 10 \
             -c:v mpeg4 -q:v 5 -g 50 -bf 2 \
             -sc_threshold 1000000000 -flags:v FLAGS -c:a aac FILE";
        ffmpeg(&args.replace("FLAGS", flags), &path);
        path
    }

    /// The times of the keyframes in milliseconds: five at least, the second before the noise
    /// begins and the fourth behind the start of the tone. The first is not always at 0: some versions
    /// of ffmpeg let the picture start after the priming of the sound, and all times move with it.
    fn keys(source: &Path) -> Vec<i64> {
        let keys: Vec<i64> = index(source, &go())
            .unwrap()
            .keyframes
            .iter()
            .map(|key| key / 1000)
            .collect();
        assert!(
            keys.len() >= 5 && keys[0] < 60 && keys[1] < 3_000 && keys[2] > 3_000,
            "{keys:?}"
        );
        assert!(keys[2] < 5_000 && keys[3] > 5_000, "{keys:?}");
        keys
    }

    /// The number of the picture at the keyframe `key`.
    fn at(keys: &[i64], key: usize) -> usize {
        usize::try_from((keys[key] - keys[0] + 20) / 40).unwrap()
    }

    /// Milliseconds as samples.
    fn sample(ms: i64) -> usize {
        usize::try_from(ms * 48).unwrap()
    }

    /// The hash of every picture as it is decoded.
    fn pictures(path: &Path) -> Vec<String> {
        let out = ffmpeg("-v error -i FILE -map 0:v -f framemd5 -", path);
        String::from_utf8(out)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| line.rsplit(',').next().unwrap().trim().to_owned())
            .collect()
    }

    /// The sound as samples of 16 bit, one channel.
    fn samples(path: &Path) -> Vec<i16> {
        let out = ffmpeg("-v error -i FILE -map 0:a:0 -ac 1 -f s16le -", path);
        let (samples, _) = out.as_chunks::<2>();
        samples.iter().map(|s| i16::from_le_bytes(*s)).collect()
    }

    fn order(source: &Path, parts: &[Part], sound: Option<usize>, level: bool) -> Order {
        let index = Arc::new(index(source, &go()).unwrap());
        let cuts = cuts(parts, &index.keyframes, index.end);
        Order {
            source: source.to_path_buf(),
            index,
            cuts,
            sound,
            level,
        }
    }

    fn part(start: i64, end: i64) -> Part {
        Part { start, end }
    }

    #[test]
    fn the_parts_come_out_picture_by_picture_as_they_were() {
        if !have_ffmpeg("the_parts_come_out_picture_by_picture_as_they_were") {
            return;
        }
        // The quote is one that would end the name in the list of parts.
        let dir = Dir::new("pictures it's");
        for name in ["a.mp4", "a.mkv"] {
            let source = clip(&dir, name, CLOSED);
            let whole = pictures(&source);
            assert!(whole.len() >= 249);
            let keys = keys(&source);
            // The first slides to the keyframes around it, the second to the end of the file.
            let parts = [part(keys[1] + 500, keys[1] + 1_000), part(keys[3], 9_990)];
            let progress = Arc::new(Progress::default());
            let two = export(&order(&source, &parts, Some(0), false), &go(), &progress).unwrap();
            let first = &whole[at(&keys, 1)..at(&keys, 2)];
            let mut want = first.to_vec();
            want.extend_from_slice(&whole[at(&keys, 3)..]);
            assert_eq!(pictures(&two), want, "{name}: two parts");
            assert_eq!(progress.permille(), 1000);

            let one = order(&source, &parts[..1], Some(1), false);
            let one = export(&one, &go(), &Arc::new(Progress::default())).unwrap();
            assert_eq!(pictures(&one), first, "{name}: one part");
            assert!(one.to_string_lossy().contains("a (cut 2)."), "{one:?}");
        }
        assert_eq!(
            dir.files(),
            [
                "a (cut 2).mkv",
                "a (cut 2).mp4",
                "a (cut).mkv",
                "a (cut).mp4",
                "a.mkv",
                "a.mp4"
            ],
            "no work file stays"
        );
    }

    #[test]
    fn open_groups_lose_the_pictures_that_need_the_next_keyframe_and_show_no_broken_one() {
        if !have_ffmpeg("open_groups_lose_the_pictures_that_need_the_next_keyframe") {
            return;
        }
        let dir = Dir::new("open");
        let source = clip(&dir, "a.mkv", OPEN);
        let whole = pictures(&source);
        let keys = keys(&source);
        let parts = [part(keys[1], keys[2]), part(keys[3], keys[4])];
        let order = order(&source, &parts, None, false);
        let done = pictures(&export(&order, &go(), &Arc::new(Progress::default())).unwrap());
        // The B-frames right before the keyframe behind each part are not there: one or two, as the
        // encoder set them. All others are, and nothing else is.
        let without = |lost: [usize; 2]| {
            let mut want = whole[at(&keys, 1)..at(&keys, 2) - lost[0]].to_vec();
            want.extend_from_slice(&whole[at(&keys, 3)..at(&keys, 4) - lost[1]]);
            want
        };
        assert!(
            [[1, 1], [1, 2], [2, 1], [2, 2]]
                .iter()
                .any(|lost| done == without(*lost)),
            "{} pictures, keyframes at {keys:?}",
            done.len()
        );
    }

    #[test]
    fn a_sound_that_begins_later_begins_later_in_the_export() {
        if !have_ffmpeg("a_sound_that_begins_later_begins_later_in_the_export") {
            return;
        }
        let dir = Dir::new("later");
        let source = clip(&dir, "a.mkv", CLOSED);
        let keys = keys(&source);
        // The noise starts at 3 s of the file, within the first part.
        let parts = [part(keys[1], keys[2]), part(keys[3], keys[4])];
        let done = order(&source, &parts, Some(1), false);
        let done = export(&done, &go(), &Arc::new(Progress::default())).unwrap();
        let sound = samples(&done);
        let starts = sound.iter().position(|s| s.unsigned_abs() > 2000).unwrap();
        assert!(
            starts.abs_diff(sample(3_000 + keys[0] - keys[1])) < 48 * 30,
            "{starts}"
        );
        let length = sample(keys[2] - keys[1] + keys[4] - keys[3]);
        assert!(sound.len().abs_diff(length) < 48 * 50, "{}", sound.len());
    }

    #[test]
    fn the_sound_stays_with_the_picture_across_a_join() {
        if !have_ffmpeg("the_sound_stays_with_the_picture_across_a_join") {
            return;
        }
        let dir = Dir::new("sound");
        let source = clip(&dir, "a.mkv", CLOSED);
        let keys = keys(&source);
        // The tone starts at 5 s of the file, within the second part.
        let parts = [part(0, keys[1]), part(keys[2], keys[4])];
        let done = order(&source, &parts, Some(0), false);
        let done = export(&done, &go(), &Arc::new(Progress::default())).unwrap();
        let sound = samples(&done);
        let starts = sound.iter().position(|s| s.unsigned_abs() > 200).unwrap();
        // One picture (40 ms) is what would be seen; the encoder smears the start by less.
        assert!(
            starts.abs_diff(sample(keys[1] + 5_000 + keys[0] - keys[2])) < 48 * 30,
            "{starts}"
        );
        let length = sample(keys[1] + keys[4] - keys[2]);
        assert!(sound.len().abs_diff(length) < 48 * 50, "{}", sound.len());
    }

    #[test]
    fn a_levelled_export_is_as_loud_as_the_target() {
        if !have_ffmpeg("a_levelled_export_is_as_loud_as_the_target") {
            return;
        }
        let dir = Dir::new("level");
        let source = clip(&dir, "a.mp4", CLOSED);
        let done = order(&source, &[part(0, 4_000)], Some(1), true);
        let done = export(&done, &go(), &Arc::new(Progress::default())).unwrap();
        let args = "-hide_banner -nostats -i FILE -af ebur128=peak=true:framelog=quiet -f null -";
        let args: Vec<OsString> = args
            .split(' ')
            .map(|word| match word {
                "FILE" => done.clone().into_os_string(),
                _ => word.into(),
            })
            .collect();
        let out = proc::run(Tool::Ffmpeg, &args, Vec::new(), &go(), |_| {}).unwrap();
        let (loudness, _) = measured(&String::from_utf8_lossy(&out.stderr)).unwrap();
        assert!((loudness - TARGET_LUFS).abs() < 0.5, "{loudness}");
    }

    #[test]
    fn an_export_that_fails_or_is_cancelled_leaves_nothing() {
        if !have_ffmpeg("an_export_that_fails_or_is_cancelled_leaves_nothing") {
            return;
        }
        let dir = Dir::new("nothing");
        let source = clip(&dir, "a.mp4", CLOSED);
        let mut order = order(
            &source,
            &[part(0, 2_000), part(4_000, 6_000)],
            Some(0),
            true,
        );
        let progress = Arc::new(Progress::default());
        // Cancelled once the first work file is there.
        let cancel = AtomicBool::new(false);
        let cancelled = std::thread::scope(|scope| {
            let export = scope.spawn(|| export(&order, &cancel, &progress));
            while dir.files().len() == 1 && !export.is_finished() {
                std::thread::yield_now();
            }
            cancel.store(true, Ordering::Relaxed);
            export.join().unwrap()
        });
        assert_eq!(cancelled, Err(Failure::Cancelled));
        assert_eq!(dir.files(), ["a.mp4"]);
        // A stream that is not there: the last step fails, after the parts are written.
        let mut index = (*order.index).clone();
        index.sounds[0].stream = 9;
        order.index = Arc::new(index);
        let failed = export(&order, &go(), &progress);
        assert!(matches!(failed, Err(Failure::Said(_))), "{failed:?}");
        assert_eq!(dir.files(), ["a.mp4"]);
    }

    #[test]
    fn a_file_that_points_elsewhere_is_not_followed() {
        if !have_ffmpeg("a_file_that_points_elsewhere_is_not_followed") {
            return;
        }
        let dir = Dir::new("elsewhere");
        let real = clip(&dir, "a.mp4", CLOSED);
        // A playlist of HLS under the name of a film.
        let list = dir.0.join("list.mp4");
        std::fs::write(
            &list,
            format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\n{}\n#EXT-X-ENDLIST\n",
                real.display()
            ),
        )
        .unwrap();
        assert!(index(&list, &go()).is_err());
    }
}
