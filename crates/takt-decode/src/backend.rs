// SPDX-License-Identifier: GPL-3.0-or-later
//! The software path behind [`VideoBackend`]: a demuxer, a decoder and the thread between them.
//!
//! [`SoftwareBackend`] is the second backend of the player next to libmpv, and the reference the
//! hardware path will be checked against. It plays the first video stream of a file; subtitles
//! are not its business yet (the clock it is asked with is the caller's).
//!
//! # Sound
//!
//! The backend lists the audio streams of the file ([`SoftwareBackend::audio_tracks`]) and
//! decodes none until the caller picks one ([`SoftwareBackend::select_audio`]): a caller that
//! does not fetch the sound would stall the pictures behind it. A caller that plays sound asks
//! for the default track with the file ([`BackendOptions::sound`]): a track picked after the
//! open has lost the sound the thread read before, until the next jump. The blocks come out of
//! [`SoftwareBackend::next_audio`] on the same timeline as the pictures (from zero at the start
//! of the file) and in the stream's own rate and channels; what plays them, and when, is the
//! caller's. A jump lands in both at the same place: sound before the target is cut as the
//! pictures before it are. An audio decoder that fails ends the sound and not the film.
//!
//! Packets are read as the pictures need them, the sound of the same stretch of the file comes
//! along. Where the sound of a stretch lies behind its pictures in the file (many MP4 files
//! keep half a second or more of one stream together), the thread reads on for the sound while
//! none of it waits to be fetched, and keeps the packets of the pictures it passes: up to 512
//! of them and 32 MiB. Sound that lies farther away than that comes late, a gap for the caller
//! to fill.
//!
//! A caller may fetch the sound and no pictures: its window is minimized, somebody only
//! listens. The pictures then wait in the decoder and in the thread, and the sound must not
//! wait with them. When as many packets of pictures wait as may and nobody has asked for a
//! picture for half a second, the thread leaves pictures out
//! ([`PipelineStats::unfetched`]): whole groups, so that the pictures can go on from the last
//! keyframe it passed once somebody asks again. What was decoded before comes out first, late;
//! a caller with a clock skips it. The decoder starts anew at that keyframe: where the groups
//! are open (HEVC with CRA pictures, H.264 with recovery points), the pictures that lead it
//! refer to pictures that were left out, and a decoder that starts there does not show them.
//! In a file whose keyframes are rarer than what may wait,
//! nothing can go on by itself: [`SoftwareBackend::waits_for_keyframe`] says so, and a jump to
//! where the caller is brings the pictures back.
//!
//! # Threads
//!
//! [`VideoBackend::next_frame`] must not block, and copying a picture out of the shared memory
//! takes time that grows with the picture. So one thread per open file (`takt-decode-pump`) does
//! all of it: it moves packets from the demuxer to the decoder, fetches the pictures and hands
//! them on through a channel of a few frames. `next_frame` only looks into that channel and at
//! the clock. The thread is the single owner of both helper processes; ending the backend ends
//! the thread, and the thread ends the helpers. That takes a moment, unless a helper just then
//! closed its output and does not exit: whoever closes the file, the interface, does not wait for
//! that longer than a tenth of a second. The program does before it ends ([`end_closed`]).
//!
//! The pool is larger than the channel, so a consumer that returns its frames never sees the pool
//! empty; one that holds them makes the decoder wait, and the wait is counted
//! ([`PipelineStats::decode`]).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use takt_backend::{BackendStats, MediaInfo, SeekMode, VideoBackend};
use takt_clock::Clock;
use takt_core::{ColorDescription, FrameMeta, PooledFrame, Rational, Source, Timestamp};
use takt_demux::{Demuxer, Event, Packet, StreamInfo, StreamKind};
use takt_ipc::ring::pause;

use crate::audio_client::{AudioDecoder, AudioNext, AudioOptions};
use crate::audio_intake::{AudioBlock, AudioStats};
use crate::audio_proto;
use crate::client::{Decoder, Next, Options, Sent};
use crate::intake::{DecodeStats, Decoded};
use crate::proto::{self, WireFormat};

/// FFmpeg's disposition bit of a stream that is a cover picture, not the film.
const DISPOSITION_ATTACHED_PIC: u32 = 0x400;

/// FFmpeg's disposition bit of the stream a file names as its default.
const DISPOSITION_DEFAULT: u32 = 0x1;

/// Packets the thread moves in one pass before it looks for pictures again.
const PACKETS_PER_PASS: usize = 16;

/// Packets of sound that wait for room in the window of the audio decoder. When they are that
/// many, nothing more is read from the file until the sound is fetched.
const AUDIO_HELD: usize = 32;

/// Packets of pictures kept while the thread reads on for sound that lies behind them in the
/// file.
const VIDEO_HELD: usize = 512;

/// And their size in bytes together: a second of a film at 250 Mbit/s.
const VIDEO_HELD_BYTES: usize = 32 << 20;
/// How long nobody has asked for a picture before the thread leaves pictures out for the sound.
const UNFETCHED_AFTER: Duration = Duration::from_millis(500);

/// Blocks of sound decoded ahead and waiting to be fetched.
const AUDIO_QUEUE: usize = 8;

/// How a file is played by the software path.
#[derive(Debug, Clone)]
pub struct BackendOptions {
    /// How the file is demuxed.
    pub demux: takt_demux::Options,
    /// How its picture is decoded.
    pub decode: Options,
    /// How its sound is decoded, once a track is picked.
    pub audio: AudioOptions,
    /// Decode the sound of the default track ([`SoftwareBackend::default_audio`]) from the
    /// first packet of the file on. For a caller that fetches it
    /// ([`SoftwareBackend::next_audio`]); off unless asked for.
    pub sound: bool,
    /// Packets of pictures the thread keeps while it reads on for the sound (see the module
    /// text); 512 unless a test asks for fewer. Their size together stays below 32 MiB.
    pub held_pictures: usize,
    /// Pictures decoded ahead of the clock and waiting to be shown, at least 1. The pool
    /// ([`Options::pool_frames`]) must hold these and the frames the caller keeps.
    pub queue: usize,
    /// Runs the thread that moves packets and pictures (`takt-decode-pump`): it is called once
    /// on that thread with the work of the thread, and has to call it once. Where a caller
    /// raises the priority of the thread before the work and gives it back after it. `None`
    /// leaves the thread as the system starts it.
    pub pump_around: Option<fn(&mut dyn FnMut())>,
}

impl BackendOptions {
    /// The defaults for the two helper programs in the directory `dir`.
    #[must_use]
    pub fn in_dir(dir: &Path) -> Self {
        let exe = |name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        Self {
            demux: takt_demux::Options::new(exe(takt_demux::HELPER_NAME)),
            decode: Options::new(exe(crate::HELPER_NAME)),
            audio: AudioOptions::new(exe(crate::AUDIO_HELPER_NAME)),
            sound: false,
            held_pictures: VIDEO_HELD,
            queue: 3,
            pump_around: None,
        }
    }

    /// The defaults for the helpers that lie next to the running program, which is where an
    /// install puts them.
    ///
    /// # Errors
    /// When the path of the running program is not known.
    pub fn beside_current_exe() -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        Ok(Self::in_dir(exe.parent().unwrap_or_else(|| Path::new("."))))
    }
}

/// The counters of the software path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineStats {
    /// The counters of the decoder, [`DecodeStats::pool_exhausted`] among them.
    pub decode: DecodeStats,
    /// Packets left out because they are larger than the demuxer or the decoder allows.
    pub oversized: u64,
    /// Pictures the stream gave no timestamp; they follow the one before at the frame rate.
    pub untimed: u64,
    /// libavcodec's name of the decoder.
    pub decoder: String,
    /// What the operating system holds the three helpers to, as each reported it at its start:
    /// demuxer, picture decoder, sound decoder (`None` while there is none, or when a helper was
    /// not asked). A layer that is missing is to be said, not assumed.
    pub confined: [Option<takt_ipc::message::Confinement>; 3],
    /// Why less holds than was asked for, per helper as in `confined`, in the words of its system;
    /// `None` when it gave no reason.
    pub confinement_refused: [Option<String>; 3],
    /// Matrix coefficients (ITU-T H.273) of the last picture, 2 for unspecified.
    pub matrix: u8,
    /// What the last picture handed out says about its colour; `None` before the first.
    pub shown: Option<(takt_core::ColorDescription, takt_core::ColorDetail)>,
    /// How the file ended when it did not end at its end: the read error of the demuxer.
    pub read_error: Option<String>,
    /// FFmpeg's name of the pixel format of the pictures when it is one that is not carried: the
    /// file then plays without a picture.
    pub uncarried_format: Option<String>,
    /// libavcodec's name of the audio decoder, empty while no sound is decoded.
    pub audio_decoder: String,
    /// The counters of the audio decoder of the track that plays.
    pub audio: AudioStats,
    /// Why the sound ended when it did not end at its end, or could not start.
    pub audio_error: Option<String>,
    /// Packets of pictures left out because nobody fetched pictures while the sound played on
    /// (see the module text).
    pub unfetched: u64,
}

/// An audio stream of the open file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrack {
    /// The number of the stream in the file: what [`SoftwareBackend::select_audio`] takes.
    pub index: u32,
    /// FFmpeg's name of the codec.
    pub codec: String,
    /// The language as the file names it (often ISO 639-2), empty when it does not.
    pub language: String,
    /// The title as the file names it, empty when it does not.
    pub title: String,
    /// Samples per second, 0 when the file does not say.
    pub sample_rate: u32,
    /// Channels, 0 when the file does not say.
    pub channels: u32,
    /// Which speakers, 0 when the file does not say.
    pub channel_mask: u64,
    /// The file names this stream as its default.
    pub default: bool,
    /// The codec is one the audio helper decodes.
    pub decodable: bool,
}

/// What [`SoftwareBackend::next_audio`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// The next block of the track, its time on the timeline of the pictures.
    Block(AudioBlock),
    /// No more sound until the next jump.
    End,
    /// The sound is over for a reason that is not the end of the file; the pictures go on.
    Failed(String),
}

/// What the thread tells the backend about the sound. The number is the tag of the jump or the
/// choice of track it belongs to.
enum AudioMessage {
    Block(u64, AudioBlock),
    End(u64),
    Failed(u64, String),
}

/// What the thread tells the backend.
enum Message {
    /// A picture of the jump `generation`.
    Frame(u64, Decoded),
    /// No more pictures until the next jump.
    End(u64),
    /// The pipeline is gone.
    Failed(String),
}

/// What the backend tells the thread.
enum Command {
    /// Go to `to` (a time of the file, microseconds) and hand out no picture before `first`
    /// (stream ticks); pictures from here on belong to `generation`.
    Seek {
        to: Timestamp,
        first: Option<Timestamp>,
        generation: u64,
        audio_tag: u64,
    },
    /// Decode the sound of this stream from here on, or of none; sound from here on carries
    /// `tag`.
    Audio {
        stream: Option<Box<StreamInfo>>,
        tag: u64,
    },
    /// A block of sound the caller is done with: its memory for the blocks to come.
    Recycle(AudioBlock),
}

/// The audio decoder of the track that plays, and its packets.
struct Sound {
    decoder: AudioDecoder,
    stream: u32,
    time_base: Rational,
    /// Packets the window of the decoder had no room for, oldest first.
    held: VecDeque<Packet>,
    /// The end of the file was passed on to the decoder.
    drained: bool,
}

/// What both sides read without asking each other.
struct Shared {
    decoded: AtomicU64,
    pool_out: AtomicUsize,
    stats: Mutex<PipelineStats>,
    /// When a picture was last asked for, in nanoseconds since `since`.
    asked: AtomicU64,
    since: Instant,
    /// The thread leaves out the packets of pictures until a keyframe comes.
    skipping: AtomicBool,
    /// One more than the last jump whose first picture is decoded, or of which none comes.
    pictured: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            decoded: AtomicU64::new(0),
            pool_out: AtomicUsize::new(0),
            stats: Mutex::new(PipelineStats::default()),
            asked: AtomicU64::new(0),
            since: Instant::now(),
            skipping: AtomicBool::new(false),
            pictured: AtomicU64::new(0),
        }
    }

    /// The first picture of the jump `generation` is there, or none will come.
    fn picture_known(&self, generation: u64) {
        self.pictured
            .store(generation.saturating_add(1), Ordering::Release);
    }

    /// Somebody is there for the pictures: asked for one, or jumped.
    fn asked_now(&self) {
        self.asked.store(self.now_nanos(), Ordering::Relaxed);
    }

    fn now_nanos(&self) -> u64 {
        u64::try_from(self.since.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

/// The thread's side: both helpers and the state of the hand-over.
struct Pump {
    demuxer: Demuxer,
    decoder: Decoder,
    stream: u32,
    commands: Receiver<Command>,
    out: SyncSender<Message>,
    shared: Arc<Shared>,
    generation: u64,
    /// Packets of pictures the window of the decoder had no room for, oldest first: one, or
    /// more while the thread reads on for the sound.
    held: VecDeque<Packet>,
    /// Their size in bytes together.
    held_bytes: usize,
    /// How many of them at most ([`BackendOptions::held_pictures`]).
    held_limit: usize,
    /// The end of the file was passed on to the decoder of the pictures.
    drained: bool,
    /// A message the channel had no room for.
    pending: Option<Message>,
    /// The demuxer said that no more packets come.
    ended: bool,
    oversized: u64,
    /// Packets of pictures left out because nobody fetched pictures.
    unfetched: u64,
    /// Packets of pictures are left out until a keyframe comes.
    skipping: bool,
    /// Packets were left out since the last one the decoder got: the next one is a keyframe
    /// whose group may be open, so the decoder is drained before it and starts anew with it.
    gap: bool,
    /// Ends the decoder still answers such drains with; they are not the end of the film.
    restarts: u32,
    read_error: Option<String>,
    audio_options: AudioOptions,
    sound: Option<Sound>,
    audio_out: SyncSender<AudioMessage>,
    audio_tag: u64,
    /// A message about the sound the channel had no room for.
    audio_pending: Option<AudioMessage>,
    audio_error: Option<String>,
}

impl Pump {
    fn run(mut self) {
        let mut attempt = 0u32;
        loop {
            let progress = match self.pass() {
                Ok(Some(progress)) => progress,
                // The backend is gone.
                Ok(None) => return,
                Err(why) => {
                    self.shared.picture_known(u64::MAX);
                    // A full channel holds pictures of a pipeline that is gone anyway.
                    let _ = self.out.send(Message::Failed(why));
                    return;
                }
            };
            self.publish();
            if progress {
                attempt = 0;
            } else {
                pause(attempt);
                attempt = attempt.saturating_add(1);
            }
        }
    }

    /// One round: commands, packets in, a picture out. `Ok(None)` when the backend is gone,
    /// otherwise whether anything moved.
    fn pass(&mut self) -> Result<Option<bool>, String> {
        let mut progress = false;
        // The last of several jumps is the one that counts; a choice of track is acted on as it
        // comes, the jump after all of them.
        let mut seek = None;
        loop {
            match self.commands.try_recv() {
                Ok(Command::Seek {
                    to,
                    first,
                    generation,
                    audio_tag,
                }) => seek = Some((to, first, generation, audio_tag)),
                Ok(Command::Audio { stream, tag }) => {
                    self.select(stream, tag);
                    progress = true;
                }
                Ok(Command::Recycle(block)) => {
                    if let Some(sound) = &mut self.sound {
                        sound.decoder.recycle(block);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(None),
            }
        }
        if let Some((to, first, generation, audio_tag)) = seek {
            self.seek(to, first, generation, audio_tag)?;
            progress = true;
        }

        for _ in 0..PACKETS_PER_PASS {
            let mut moved = false;
            let audio_room = self
                .sound
                .as_ref()
                .is_none_or(|sound| sound.held.len() < AUDIO_HELD);
            // The sound has nothing to hand out and nothing to decode: its packets lie behind
            // the pictures that wait here.
            let hungry = self.audio_pending.is_none()
                && self
                    .sound
                    .as_ref()
                    .is_some_and(|sound| sound.held.is_empty() && !sound.drained);
            let room = self.held.is_empty()
                || (hungry
                    && self.held.len() < self.held_limit
                    && self.held_bytes < VIDEO_HELD_BYTES);
            if !room && hungry && audio_room && !self.ended && self.nobody_fetches() {
                // Somebody only listens: the sound goes on, the pictures nobody fetched do not.
                self.shed();
                moved = true;
            } else if room && audio_room && !self.ended {
                match self.demuxer.try_next().map_err(|e| e.to_string())? {
                    Some(Event::Packet(packet))
                        if packet.stream == self.stream && self.skipping =>
                    {
                        if packet.key {
                            self.set_skipping(false);
                            self.held_bytes += packet.data.len();
                            self.held.push_back(packet);
                        } else {
                            self.unfetched += 1;
                            self.demuxer.recycle(packet);
                        }
                        moved = true;
                    }
                    Some(Event::Packet(packet)) if packet.stream == self.stream => {
                        self.held_bytes += packet.data.len();
                        self.held.push_back(packet);
                        // Read for the sound, it is not a packet the decoder got.
                        moved = self.held.len() > 1;
                    }
                    Some(Event::Packet(packet)) => {
                        match &mut self.sound {
                            Some(sound) if sound.stream == packet.stream => {
                                sound.held.push_back(packet);
                            }
                            _ => self.demuxer.recycle(packet),
                        }
                        moved = true;
                    }
                    Some(Event::End { error }) => {
                        self.ended = true;
                        // No keyframe comes any more: the film ends without its last pictures.
                        self.set_skipping(false);
                        self.read_error = error.map(|(code, text)| format!("{text} ({code})"));
                        moved = true;
                    }
                    Some(Event::Dropped { stream, .. }) => {
                        if stream == self.stream {
                            self.oversized += 1;
                        }
                        moved = true;
                    }
                    None => {}
                }
            }
            if let Some(packet) = self.held.pop_front() {
                if self.gap {
                    // The pictures that lead this keyframe refer to pictures that were left
                    // out. A decoder that goes on shows them built from whatever it still
                    // holds; one that starts anew knows that they cannot be decoded and keeps
                    // them. What it decoded before the gap still comes out.
                    self.gap = false;
                    self.decoder.drain().map_err(|e| e.to_string())?;
                    self.restarts = self.restarts.saturating_add(1);
                }
                match self.decoder.send(&packet).map_err(|e| e.to_string())? {
                    Sent::WindowFull => self.held.push_front(packet),
                    sent => {
                        if sent == Sent::TooLarge {
                            self.oversized += 1;
                        }
                        self.held_bytes = self.held_bytes.saturating_sub(packet.data.len());
                        self.demuxer.recycle(packet);
                        moved = true;
                    }
                }
            }
            // The file is at its end and the last packet of the pictures is with the decoder.
            if self.ended && self.held.is_empty() && !self.drained {
                self.drained = true;
                self.decoder.drain().map_err(|e| e.to_string())?;
                moved = true;
            }
            moved |= self.feed_sound();
            if !moved {
                break;
            }
            progress = true;
        }

        if self.pending.is_none() {
            match self.decoder.try_next().map_err(|e| e.to_string())? {
                Next::Frame(decoded) => {
                    self.shared.picture_known(self.generation);
                    self.pending = Some(Message::Frame(self.generation, decoded));
                }
                Next::End if self.restarts > 0 => {
                    self.restarts -= 1;
                    progress = true;
                }
                Next::End => {
                    self.shared.picture_known(self.generation);
                    // Whoever sees the end also sees why no picture came before it.
                    self.publish();
                    self.pending = Some(Message::End(self.generation));
                }
                Next::Idle | Next::PoolExhausted => {}
            }
            // No picture will come: nothing waits for the first one.
            if self.decoder.uncarried_format().is_some() {
                self.shared.picture_known(self.generation);
            }
        }
        if let Some(message) = self.pending.take() {
            match self.out.try_send(message) {
                Ok(()) => progress = true,
                Err(TrySendError::Full(message)) => self.pending = Some(message),
                Err(TrySendError::Disconnected(_)) => return Ok(None),
            }
        }

        if self.audio_pending.is_none()
            && let Some(sound) = &mut self.sound
        {
            match sound.decoder.try_next() {
                Ok(AudioNext::Block(block)) => {
                    self.audio_pending = Some(AudioMessage::Block(self.audio_tag, block));
                }
                Ok(AudioNext::End) => self.audio_pending = Some(AudioMessage::End(self.audio_tag)),
                Ok(AudioNext::Idle) => {}
                Err(err) => self.fail_sound(err.to_string()),
            }
        }
        if let Some(message) = self.audio_pending.take() {
            match self.audio_out.try_send(message) {
                Ok(()) => progress = true,
                Err(TrySendError::Full(message)) => self.audio_pending = Some(message),
                Err(TrySendError::Disconnected(_)) => return Ok(None),
            }
        }
        Ok(Some(progress))
    }

    /// Hands the waiting packets of sound to the audio decoder, as many as its window takes.
    /// Whether anything moved.
    fn feed_sound(&mut self) -> bool {
        let Some(sound) = &mut self.sound else {
            return false;
        };
        let mut moved = false;
        while let Some(packet) = sound.held.pop_front() {
            match sound.decoder.send(&packet) {
                Ok(Sent::WindowFull) => {
                    sound.held.push_front(packet);
                    break;
                }
                // A packet the helper does not take is a gap in the sound, counted by nobody
                // but the decoder's own error count when it hears the hole.
                Ok(Sent::TooLarge | Sent::Taken) => {
                    self.demuxer.recycle(packet);
                    moved = true;
                }
                Err(err) => {
                    self.demuxer.recycle(packet);
                    self.fail_sound(err.to_string());
                    return true;
                }
            }
        }
        // The file is at its end and the last packet of sound is with the decoder: its end.
        if self.ended
            && let Some(sound) = &mut self.sound
            && sound.held.is_empty()
            && !sound.drained
        {
            sound.drained = true;
            if let Err(err) = sound.decoder.drain() {
                self.fail_sound(err.to_string());
            }
            moved = true;
        }
        moved
    }

    /// Ends the sound for a reason and says so; the pictures go on.
    fn fail_sound(&mut self, why: String) {
        self.drop_sound();
        self.audio_error = Some(why.clone());
        self.audio_pending = Some(AudioMessage::Failed(self.audio_tag, why));
    }

    /// Ends the audio decoder, if there is one, and gives its packets back.
    fn drop_sound(&mut self) {
        if let Some(sound) = self.sound.take() {
            for packet in sound.held {
                self.demuxer.recycle(packet);
            }
            // Its exit code says nothing the backend needs.
            let _ = sound.decoder.close();
        }
    }

    /// Changes the track whose sound is decoded. Opening a decoder takes as long as its helper
    fn set_skipping(&mut self, skipping: bool) {
        self.skipping = skipping;
        self.shared.skipping.store(skipping, Ordering::Relaxed);
    }

    /// Whether nobody has asked for a picture for [`UNFETCHED_AFTER`]: the window is minimized
    /// or covered, the interface makes no pass.
    fn nobody_fetches(&self) -> bool {
        let asked = self.shared.asked.load(Ordering::Relaxed);
        let idle = self.shared.now_nanos().saturating_sub(asked);
        u128::from(idle) >= UNFETCHED_AFTER.as_nanos()
    }

    /// Makes room in the packets of pictures that wait: whole groups of pictures go, the last
    /// keyframe that waits and what follows it stays, so that the pictures can go on from it.
    /// Without one (the group is longer than what may wait) all of them go, and so does what
    /// comes until the next keyframe.
    fn shed(&mut self) {
        let keep_from = match self.held.iter().rposition(|packet| packet.key) {
            Some(at) if at > 0 => at,
            _ => {
                self.set_skipping(true);
                self.held.len()
            }
        };
        self.gap = true;
        for packet in self.held.drain(..keep_from) {
            self.held_bytes = self.held_bytes.saturating_sub(packet.data.len());
            self.unfetched += 1;
            self.demuxer.recycle(packet);
        }
    }

    /// needs to start; the pictures on their way are not held up by it for longer than that.
    fn select(&mut self, stream: Option<Box<StreamInfo>>, tag: u64) {
        self.drop_sound();
        self.audio_tag = tag;
        self.audio_pending = None;
        self.audio_error = None;
        let Some(stream) = stream else {
            return;
        };
        match AudioDecoder::open(&stream, &self.audio_options) {
            Ok(decoder) => {
                {
                    let mut stats = self
                        .shared
                        .stats
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    stats.confined[2] = decoder.confinement();
                    stats.confinement_refused[2] = decoder.confinement_refused().map(str::to_owned);
                }
                self.sound = Some(Sound {
                    decoder,
                    stream: stream.index,
                    time_base: stream.time_base,
                    held: VecDeque::new(),
                    drained: false,
                });
            }
            Err(err) => self.fail_sound(err.to_string()),
        }
    }

    fn seek(
        &mut self,
        to: Timestamp,
        first: Option<Timestamp>,
        generation: u64,
        audio_tag: u64,
    ) -> Result<(), String> {
        // Whatever was on its way belongs to the position before.
        self.pending = None;
        self.set_skipping(false);
        for packet in self.held.drain(..) {
            self.demuxer.recycle(packet);
        }
        self.held_bytes = 0;
        self.generation = generation;
        // The same for the sound; that it failed stays to be said, under the new tag.
        // A choice of track made after this jump was acted on before it (`pass`): its tag is the
        // newer one and stays.
        let audio_tag = self.audio_tag.max(audio_tag);
        self.audio_pending = match self.audio_pending.take() {
            Some(AudioMessage::Failed(_, why)) => Some(AudioMessage::Failed(audio_tag, why)),
            _ => None,
        };
        self.audio_tag = audio_tag;
        if let Some(sound) = &mut self.sound {
            for packet in sound.held.drain(..) {
                self.demuxer.recycle(packet);
            }
        }
        match self.demuxer.seek(to) {
            Ok(()) => {}
            // The container cannot go there: the demuxer reads on where it was, and so does the
            // decoder. The pictures simply go on.
            Err(takt_demux::DemuxError::Refused { .. } | takt_demux::DemuxError::Time) => {
                return Ok(());
            }
            Err(err) => return Err(err.to_string()),
        }
        self.decoder.flush().map_err(|e| e.to_string())?;
        self.decoder.skip_before(first);
        // The flush made the answers to earlier drains stale: none of them comes any more.
        self.gap = false;
        self.restarts = 0;
        self.ended = false;
        self.drained = false;
        self.read_error = None;
        if let Some(sound) = &mut self.sound {
            sound.drained = false;
            // The same target for the sound, in the unit of its stream.
            let first = first.and_then(|first| first.rescale(sound.time_base));
            match sound.decoder.flush() {
                Ok(()) => sound.decoder.skip_before(first),
                Err(err) => self.fail_sound(err.to_string()),
            }
        }
        Ok(())
    }

    fn publish(&self) {
        let stats = self.decoder.stats();
        self.shared.decoded.store(stats.frames, Ordering::Relaxed);
        self.shared
            .pool_out
            .store(self.decoder.pool().0, Ordering::Relaxed);
        let mut shared = self
            .shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        shared.decode = stats;
        shared.oversized = self.oversized;
        shared.unfetched = self.unfetched;
        match &self.sound {
            Some(sound) => {
                shared.audio = sound.decoder.stats();
                if shared.audio_decoder != sound.decoder.decoder_name() {
                    sound
                        .decoder
                        .decoder_name()
                        .clone_into(&mut shared.audio_decoder);
                }
            }
            None => shared.audio_decoder.clear(),
        }
        if shared.audio_error != self.audio_error {
            shared.audio_error.clone_from(&self.audio_error);
        }
        if shared.uncarried_format.is_none()
            && let Some(name) = self.decoder.uncarried_format()
        {
            shared.uncarried_format = Some(name.to_owned());
        }
        if shared.read_error != self.read_error {
            shared.read_error.clone_from(&self.read_error);
        }
    }
}

/// An open file: the thread and what it has handed over.
struct Playing {
    info: MediaInfo,
    messages: Receiver<Message>,
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    /// Pictures fetched from the channel, in the order of presentation.
    ready: VecDeque<Decoded>,
    /// The jump the pictures must belong to.
    generation: u64,
    /// The thread said that no more pictures come.
    ended: bool,
    failed: Option<String>,
    /// The next picture is the first after the file opened or after a jump: it is shown at once.
    first: bool,
    /// The unit of the timestamps the decoder hands out.
    time_base: Rational,
    /// Ticks of the stream's time base the file starts at: the pictures are shown from zero.
    start_ticks: i64,
    /// Ticks one picture lasts, for pictures without a timestamp.
    frame_ticks: i64,
    /// The timestamp of the picture handed over last, in ticks of the stream.
    last_ticks: Option<i64>,
    untimed: u64,
    matrix: u8,
    shown: Option<(takt_core::ColorDescription, takt_core::ColorDetail)>,
    /// The audio streams of the file, as the demuxer listed them.
    audio_streams: Vec<StreamInfo>,
    tracks: Vec<AudioTrack>,
    /// The sound of the file as it is handed out, shared with the taps.
    sound: Arc<Mutex<AudioOut>>,
}

/// The sound the thread decoded, and what of it is handed out.
struct AudioOut {
    /// The stream whose sound is decoded.
    selected: Option<u32>,
    rx: Receiver<AudioMessage>,
    commands: Sender<Command>,
    /// The tag sound must carry to be handed out: a new one with every jump and every choice.
    tag: u64,
    /// The start of the file in the unit of the selected stream: the sound counts from zero too.
    start: Option<Timestamp>,
}

impl AudioOut {
    fn next(&mut self) -> Option<AudioEvent> {
        self.selected?;
        loop {
            match self.rx.try_recv().ok()? {
                AudioMessage::Block(tag, mut block) if tag == self.tag => {
                    // From zero at the start of the file, as the pictures.
                    if let (Some(pts), Some(start)) = (block.pts, self.start) {
                        block.pts = Some(pts.offset(start.ticks().saturating_neg()).unwrap_or(pts));
                    }
                    return Some(AudioEvent::Block(block));
                }
                AudioMessage::End(tag) if tag == self.tag => return Some(AudioEvent::End),
                AudioMessage::Failed(tag, why) if tag == self.tag => {
                    self.selected = None;
                    return Some(AudioEvent::Failed(why));
                }
                // From before the last jump or of the track before.
                AudioMessage::Block(_, block) => {
                    let _ = self.commands.send(Command::Recycle(block));
                }
                AudioMessage::End(_) | AudioMessage::Failed(..) => {}
            }
        }
    }
}

/// The sound of the file that is open, for a thread of its own: what
/// [`SoftwareBackend::next_audio`] hands out, without the backend. A caller that fills the
/// device from a thread other than the one that shows the pictures holds one of these; it
/// ends with the file (nothing comes any more).
///
/// A jump and a choice of track are made at the backend. Whoever must not hand sound of the
/// place before to the device after one holds its own lock around the jump and the fetching.
#[derive(Clone)]
pub struct AudioTap(Arc<Mutex<AudioOut>>);

impl std::fmt::Debug for AudioTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioTap").finish_non_exhaustive()
    }
}

impl AudioTap {
    /// As [`SoftwareBackend::next_audio`].
    #[must_use]
    pub fn next_audio(&self) -> Option<AudioEvent> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).next()
    }

    /// As [`SoftwareBackend::recycle_audio`].
    pub fn recycle_audio(&self, block: AudioBlock) {
        let out = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Without a thread there is nobody to keep it for.
        let _ = out.commands.send(Command::Recycle(block));
    }
}

/// Says when the first picture after the open or the last jump is decoded, from any thread
/// ([`SoftwareBackend::picture_watch`]).
#[derive(Clone)]
pub struct PictureWatch {
    shared: Arc<Shared>,
    generation: u64,
}

impl std::fmt::Debug for PictureWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PictureWatch")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl PictureWatch {
    /// Whether that picture is decoded, or it is known that none comes (the file is at its
    /// end, the pipeline has failed). Stays `true` from then on.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.shared.pictured.load(Ordering::Acquire) > self.generation
    }
}

impl Playing {
    fn sound(&self) -> std::sync::MutexGuard<'_, AudioOut> {
        self.sound.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Playing {
    /// Fetches pictures from the channel until `want` of them are ready or the channel is empty.
    fn fill(&mut self, want: usize) {
        while self.ready.len() < want && !self.ended && self.failed.is_none() {
            match self.messages.try_recv() {
                Ok(Message::Frame(generation, decoded)) if generation == self.generation => {
                    self.ready.push_back(decoded);
                }
                Ok(Message::End(generation)) if generation == self.generation => self.ended = true,
                // From before the last jump.
                Ok(Message::Frame(..) | Message::End(_)) => {}
                Ok(Message::Failed(why)) => self.failed = Some(why),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.failed = Some("the decoder thread ended".to_owned());
                }
            }
        }
    }

    /// Gives the next ready picture its place on the caller's timeline, once.
    fn stamp(&mut self, index: usize) -> Option<Timestamp> {
        // The picture before: the one in front of it in the queue, or the one handed over last.
        let before = match index.checked_sub(1) {
            Some(front) => Some(self.ready.get(front)?.frame.get().meta().pts.ticks()),
            None => self.last_ticks,
        };
        let decoded = self.ready.get_mut(index)?;
        if !decoded.timed {
            // Follows the picture before; the first one stands at the start.
            let ticks = before.map_or(self.start_ticks, |last| {
                last.saturating_add(self.frame_ticks)
            });
            decoded
                .frame
                .get_mut()
                .set_pts(Timestamp::new(ticks, self.time_base));
            decoded.timed = true;
            self.untimed += 1;
        }
        Some(decoded.frame.get().meta().pts)
    }

    /// The time of a picture as the caller sees it: from zero at the start of the file.
    fn shown(&self, pts: Timestamp) -> Timestamp {
        pts.offset(self.start_ticks.saturating_neg()).unwrap_or(pts)
    }

    fn take(&mut self) -> Option<PooledFrame> {
        let mut decoded = self.ready.pop_front()?;
        let pts = decoded.frame.get().meta().pts;
        self.last_ticks = Some(pts.ticks());
        self.matrix = decoded.matrix;
        let meta = decoded.frame.get().meta();
        self.shown = Some((meta.color(), meta.detail));
        let shown = self.shown(pts);
        decoded.frame.get_mut().set_pts(shown);
        Some(decoded.frame)
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        // Without its two channels the thread ends at its next pass, also when it is about to
        // report why it failed. The pictures still on their way go back to their pool.
        let (commands, _) = std::sync::mpsc::channel();
        self.commands = commands;
        let (_, messages) = std::sync::mpsc::sync_channel(1);
        self.messages = messages;
        // A tap may outlive the file: it holds the two ends of the sound no longer either.
        {
            let (commands, _) = std::sync::mpsc::channel();
            let (_, audio) = std::sync::mpsc::sync_channel(1);
            let mut out = self.sound();
            out.selected = None;
            out.commands = commands;
            out.rx = audio;
        }
        if let Some(thread) = self.thread.take() {
            leave(thread);
        }
    }
}

/// How long closing a file waits for its thread. A thread whose helpers are well ends within
/// milliseconds, and the file is free again when the caller goes on.
const CLOSE_GRACE: Duration = Duration::from_millis(100);

/// The threads of closed files that still wait for a helper.
static CLOSING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn closing() -> std::sync::MutexGuard<'static, Vec<JoinHandle<()>>> {
    CLOSING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits for the thread of a closed file, but not for long; [`end_closed`] waits for the rest.
fn leave(thread: JoinHandle<()>) {
    if ended_within(&thread, CLOSE_GRACE) {
        let _ = thread.join();
        return;
    }
    let mut closing = closing();
    closing.retain(|thread| !thread.is_finished());
    closing.push(thread);
}

fn ended_within(thread: &JoinHandle<()>, time: Duration) -> bool {
    let asked = Instant::now();
    while !thread.is_finished() {
        if asked.elapsed() >= time {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// Waits at most `time` until the helper processes of all closed files are gone, and says whether
/// they are.
///
/// For the end of a program, after its last file is closed: a helper that closed its output and
/// does not exit is ended by the thread of its file once its grace is over, and the threads end
/// with the program. Only under Windows does the system end such a helper then.
pub fn end_closed(time: Duration) -> bool {
    let asked = Instant::now();
    loop {
        // They stay in the list until they have ended: another caller waits for the same.
        let mut closing = closing();
        closing.retain(|thread| !thread.is_finished());
        if closing.is_empty() {
            return true;
        }
        drop(closing);
        if asked.elapsed() >= time {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The software path of Takt as a [`VideoBackend`]: `takt-demux` and [`Decoder`] in their helper
/// processes, pictures in frames of the pool.
pub struct SoftwareBackend {
    options: BackendOptions,
    playing: Option<Playing>,
    display_period_ns: Option<i64>,
    dropped: u64,
}

impl std::fmt::Debug for SoftwareBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoftwareBackend")
            .field("open", &self.playing.is_some())
            .finish_non_exhaustive()
    }
}

impl SoftwareBackend {
    /// A backend that plays with `options`. Nothing is started until a file is opened.
    #[must_use]
    pub const fn new(options: BackendOptions) -> Self {
        Self {
            options,
            playing: None,
            display_period_ns: None,
            dropped: 0,
        }
    }

    /// FFmpeg's name of the pixel format of the pictures when it is one that is not carried
    /// ([`PipelineStats::uncarried_format`]). Cheap enough to ask with every pass.
    #[must_use]
    pub fn uncarried_format(&self) -> Option<String> {
        self.playing
            .as_ref()?
            .shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .uncarried_format
            .clone()
    }

    /// The counters of the pipeline; the defaults while no file is open.
    #[must_use]
    pub fn pipeline_stats(&self) -> PipelineStats {
        let Some(playing) = &self.playing else {
            return PipelineStats::default();
        };
        let mut stats = playing
            .shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        stats.untimed = playing.untimed;
        stats.matrix = playing.matrix;
        stats.shown = playing.shown;
        stats
    }

    /// Frames of the pool that are out, and its size.
    #[must_use]
    pub fn pool(&self) -> (usize, usize) {
        let out = self
            .playing
            .as_ref()
            .map_or(0, |playing| playing.shared.pool_out.load(Ordering::Relaxed));
        (out, self.options.decode.pool_frames)
    }

    /// The audio streams of the open file, in the order of the file; empty while none is open.
    #[must_use]
    pub fn audio_tracks(&self) -> &[AudioTrack] {
        self.playing
            .as_ref()
            .map_or(&[], |playing| playing.tracks.as_slice())
    }

    /// The track a player starts with: the first one the file names as its default that can be
    /// decoded, else the first that can be decoded.
    #[must_use]
    pub fn default_audio(&self) -> Option<u32> {
        default_track(self.audio_tracks())
    }

    /// The stream whose sound is decoded.
    #[must_use]
    pub fn selected_audio(&self) -> Option<u32> {
        self.playing
            .as_ref()
            .and_then(|playing| playing.sound().selected)
    }

    /// Whether the pictures stand until a keyframe comes: nobody fetched them while the sound
    /// played on, the thread left their packets out, and the file had no keyframe to go on
    /// from since. Over at the end of the file: the film then ends without its last pictures. A caller back at its window jumps to where its clock is (a jump ends the
    /// wait); in a file with keyframes the pictures go on by themselves and this stays
    /// `false`.
    #[must_use]
    pub fn waits_for_keyframe(&self) -> bool {
        self.playing
            .as_ref()
            .is_some_and(|playing| playing.shared.skipping.load(Ordering::Relaxed))
    }

    /// The first picture from where the file was opened or last jumped to; `None` without a
    /// file. Decoding it takes longer than decoding the sound beside it, so a caller that
    /// starts its clock with the sound alone is past the first pictures when they come.
    #[must_use]
    pub fn picture_watch(&self) -> Option<PictureWatch> {
        self.playing.as_ref().map(|playing| PictureWatch {
            shared: Arc::clone(&playing.shared),
            generation: playing.generation,
        })
    }

    /// The sound of the file that is open for a thread of its own (see [`AudioTap`]); `None`
    /// without a file.
    #[must_use]
    pub fn audio_tap(&self) -> Option<AudioTap> {
        self.playing
            .as_ref()
            .map(|playing| AudioTap(Arc::clone(&playing.sound)))
    }

    /// Decodes the sound of the stream `index` from here on, or of none. The sound that comes
    /// next is the sound of where the file is being read, which is ahead of what is shown: after
    /// a change in the middle of a file, jump to where the playback is.
    ///
    /// # Errors
    /// [`takt_core::Error::Backend`] without an open file or after the pipeline failed,
    /// [`takt_core::Error::Unsupported`] for a stream that is no audio stream of the file or of
    /// a codec the helper does not decode. A decoder that does not start is reported by
    /// [`next_audio`](Self::next_audio).
    pub fn select_audio(&mut self, index: Option<u32>) -> takt_core::Result<()> {
        let Some(playing) = &mut self.playing else {
            return Err(takt_core::Error::Backend(
                "sound: no file is open".to_owned(),
            ));
        };
        if let Some(why) = &playing.failed {
            return Err(takt_core::Error::Backend(why.clone()));
        }
        let stream = match index {
            None => None,
            Some(index) => {
                let known = playing
                    .tracks
                    .iter()
                    .any(|track| track.index == index && track.decodable);
                let stream = playing
                    .audio_streams
                    .iter()
                    .find(|stream| stream.index == index)
                    .filter(|_| known)
                    .ok_or(takt_core::Error::Unsupported(
                        "no audio stream of the file that can be decoded",
                    ))?;
                Some(Box::new(stream.clone()))
            }
        };
        let start = stream.as_ref().and_then(|stream| {
            Timestamp::new(playing.start_ticks, playing.time_base).rescale(stream.time_base)
        });
        let tag = {
            let mut out = playing.sound();
            out.start = start;
            out.selected = index;
            out.tag += 1;
            out.tag
        };
        playing
            .commands
            .send(Command::Audio { stream, tag })
            .map_err(|_| takt_core::Error::Backend("sound: the decoder thread ended".to_owned()))
    }

    /// The next block of the selected track if one is decoded, the end of its sound, or why it
    /// is over. Does not wait. `None` when nothing is there (yet) or no track is selected.
    pub fn next_audio(&mut self) -> Option<AudioEvent> {
        self.playing.as_ref()?.sound().next()
    }

    /// Gives the memory of a block back for the blocks to come.
    pub fn recycle_audio(&mut self, block: AudioBlock) {
        if let Some(playing) = &self.playing {
            // Without a thread there is nobody to keep it for.
            let _ = playing.commands.send(Command::Recycle(block));
        }
    }

    /// How early a picture may be handed out: half the display period when it is known, never
    /// more than half a frame duration (as `NullBackend`).
    fn due_tolerance_nanos(&self) -> i64 {
        let half_frame = self
            .playing
            .as_ref()
            .and_then(|playing| playing.info.frame_duration_nanos())
            .map_or(i64::MAX, |nanos| nanos / 2);
        self.display_period_ns
            .filter(|&period| period > 0)
            .map_or(half_frame, |period| (period / 2).min(half_frame))
    }
}

/// The track a player starts with (see [`SoftwareBackend::default_audio`]).
fn default_track(tracks: &[AudioTrack]) -> Option<u32> {
    tracks
        .iter()
        .find(|track| track.default && track.decodable)
        .or_else(|| tracks.iter().find(|track| track.decodable))
        .map(|track| track.index)
}

/// The audio streams of a file as the caller sees them.
fn audio_tracks(streams: &[StreamInfo]) -> Vec<AudioTrack> {
    streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Audio)
        .map(|stream| {
            let audio = stream.audio.as_ref();
            AudioTrack {
                index: stream.index,
                codec: stream.codec.clone(),
                language: stream.language.clone(),
                title: stream.title.clone(),
                sample_rate: audio.map_or(0, |audio| audio.sample_rate),
                channels: audio.map_or(0, |audio| audio.channels),
                channel_mask: audio.map_or(0, |audio| audio.channel_mask),
                default: stream.disposition & DISPOSITION_DEFAULT != 0,
                decodable: audio_proto::decoder_for(&stream.codec).is_some(),
            }
        })
        .collect()
}

/// The video stream the software path plays: the first one that is a film and not a cover, of a
/// codec on the list.
fn pick_stream(streams: &[StreamInfo]) -> Result<&StreamInfo, takt_core::Error> {
    let video = || {
        streams
            .iter()
            .filter(|stream| stream.kind == StreamKind::Video)
            .filter(|stream| stream.disposition & DISPOSITION_ATTACHED_PIC == 0)
    };
    if let Some(stream) = video().find(|stream| proto::decoder_for(&stream.codec).is_some()) {
        return Ok(stream);
    }
    Err(takt_core::Error::SourceUnavailable(
        video().next().map_or_else(
            || "the file has no picture".to_owned(),
            |stream| {
                format!(
                    "the software path does not decode {} (it decodes h264, hevc, av1 and vp9)",
                    stream.codec
                )
            },
        ),
    ))
}

/// What the stream table says the frames will be; the frames themselves say what they are.
fn expected_meta(
    stream: &StreamInfo,
    layout: proto::Layout,
) -> Option<(FrameMeta, ColorDescription)> {
    let video = stream.video.as_ref()?;
    let (format, full) =
        WireFormat::from_ffmpeg_name(&video.pixel_format).unwrap_or((WireFormat::Yuv420P8, false));
    let code = |value: u32| u8::try_from(value).unwrap_or(2);
    let color = ColorDescription {
        primaries: proto::primaries_of(code(video.color_primaries)),
        transfer: proto::transfer_of(code(video.color_transfer)),
        range: if full || video.color_range == 2 {
            takt_core::ColorRange::Full
        } else {
            takt_core::ColorRange::Limited
        },
    };
    let meta = FrameMeta {
        width: video.width,
        height: video.height,
        format: format.pixel_format(layout),
        primaries: color.primaries,
        transfer: color.transfer,
        range: color.range,
        detail: takt_core::ColorDetail {
            matrix: takt_core::MatrixCoefficients::from_code_point(video.color_matrix),
            chroma: takt_demux::hdr::chroma_location_of(video.chroma_location),
            hdr: video.hdr,
        },
        pts: Timestamp::zero(stream.time_base),
    };
    Some((meta, color))
}

impl VideoBackend for SoftwareBackend {
    fn name(&self) -> &'static str {
        "takt-sw"
    }

    fn open(&mut self, source: &Source) -> takt_core::Result<MediaInfo> {
        // What played goes on when the kind of source is refused.
        let Source::File(path) = source else {
            return Err(takt_core::Error::Unsupported(
                "a source that is no file, in the own pipeline",
            ));
        };
        // The file that played ends first: its thread and its two helpers.
        self.playing = None;
        self.dropped = 0;
        let demuxer = Demuxer::open_path(path, &self.options.demux)?;
        let stream = pick_stream(&demuxer.info().streams)?.clone();
        let audio_streams: Vec<StreamInfo> = demuxer
            .info()
            .streams
            .iter()
            .filter(|stream| stream.kind == StreamKind::Audio)
            .cloned()
            .collect();
        let tracks = audio_tracks(&audio_streams);
        let decoder = Decoder::open(&stream, &self.options.decode)?;
        let file = demuxer.info();
        let (meta, color) = expected_meta(&stream, self.options.decode.layout).ok_or(
            takt_core::Error::Unsupported("a video stream without a size"),
        )?;
        let frame_rate = stream.video.as_ref().and_then(|video| video.frame_rate);
        // Where the file starts, in ticks of the stream: the pictures are shown from zero.
        let start_ticks = file
            .start
            .and_then(|start| start.rescale(stream.time_base))
            .or(stream.start)
            .map_or(0, Timestamp::ticks);
        let duration = file.duration.or_else(|| {
            stream
                .duration
                .and_then(|duration| duration.rescale(Rational::MICROS))
        });
        let info = MediaInfo {
            duration,
            frame_rate,
            video: Some(meta),
            source_color: Some(color),
            sample_rate: None,
            seekable: true,
            growing: false,
            seekable_range: None,
        };
        // One tick at least: pictures without a timestamp must not stand on one spot.
        let frame_ticks = info
            .frame_duration_nanos()
            .and_then(|nanos| Timestamp::from_nanos(nanos).rescale(stream.time_base))
            .map_or(1, |duration| duration.ticks().max(1));

        let shared = Arc::new(Shared::new());
        {
            let mut stats = shared.stats.lock().unwrap_or_else(PoisonError::into_inner);
            stats.decoder = decoder.decoder_name().to_owned();
            stats.confined[0] = demuxer.confinement();
            stats.confined[1] = decoder.confinement();
            stats.confinement_refused[0] = demuxer.confinement_refused().map(str::to_owned);
            stats.confinement_refused[1] = decoder.confinement_refused().map(str::to_owned);
        }
        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let sound_commands = command_tx.clone();
        let (message_tx, message_rx) = std::sync::mpsc::sync_channel(self.options.queue.max(1));
        let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel(AUDIO_QUEUE);
        // The track asked for with the file: its decoder is there before the first packet is
        // read. One that does not start is told by `next_audio`.
        let first_sound = default_track(&tracks)
            .filter(|_| self.options.sound)
            .and_then(|index| audio_streams.iter().find(|stream| stream.index == index))
            .cloned();
        let mut pump = Pump {
            demuxer,
            decoder,
            stream: stream.index,
            commands: command_rx,
            out: message_tx,
            shared: Arc::clone(&shared),
            generation: 0,
            held: VecDeque::new(),
            held_bytes: 0,
            held_limit: self.options.held_pictures.max(1),
            drained: false,
            pending: None,
            ended: false,
            oversized: 0,
            unfetched: 0,
            skipping: false,
            gap: false,
            restarts: 0,
            read_error: None,
            audio_options: self.options.audio.clone(),
            sound: None,
            audio_out: audio_tx,
            audio_tag: 0,
            audio_pending: None,
            audio_error: None,
        };
        let selected = first_sound.as_ref().map(|stream| stream.index);
        let audio_start = first_sound.as_ref().and_then(|sound| {
            Timestamp::new(start_ticks, stream.time_base).rescale(sound.time_base)
        });
        if let Some(sound) = first_sound {
            pump.select(Some(Box::new(sound)), 0);
        }
        let pump_around = self.options.pump_around;
        let mut pump = Some(pump);
        let thread = std::thread::Builder::new()
            .name("takt-decode-pump".to_owned())
            .spawn(move || {
                let mut work = move || {
                    if let Some(pump) = pump.take() {
                        pump.run();
                    }
                };
                match pump_around {
                    Some(around) => around(&mut work),
                    None => work(),
                }
            })
            .map_err(|e| takt_core::Error::Backend(format!("decoder thread: {e}")))?;
        self.playing = Some(Playing {
            info: info.clone(),
            messages: message_rx,
            commands: command_tx,
            thread: Some(thread),
            shared,
            ready: VecDeque::new(),
            generation: 0,
            ended: false,
            failed: None,
            first: true,
            time_base: stream.time_base,
            start_ticks,
            frame_ticks,
            last_ticks: None,
            untimed: 0,
            matrix: 2,
            shown: None,
            audio_streams,
            tracks,
            sound: Arc::new(Mutex::new(AudioOut {
                selected,
                rx: audio_rx,
                commands: sound_commands,
                tag: 0,
                start: audio_start,
            })),
        });
        Ok(info)
    }

    /// Positions the file. Both modes are exact here: decoding starts at the keyframe before
    /// `to`, and pictures before `to` are not handed out, because the caller's clock stands at
    /// `to` and not at the keyframe.
    fn seek(&mut self, to: Timestamp, _mode: SeekMode) -> takt_core::Result<()> {
        let Some(playing) = &mut self.playing else {
            return Err(takt_core::Error::Backend(
                "seek: no file is open".to_owned(),
            ));
        };
        if let Some(why) = &playing.failed {
            return Err(takt_core::Error::Backend(why.clone()));
        }
        // The caller counts from zero, the file from its start.
        let first = to
            .rescale(playing.time_base)
            .and_then(|to| to.offset(playing.start_ticks))
            .ok_or(takt_core::Error::TimeOverflow)?;
        let target = first
            .rescale(Rational::MICROS)
            .ok_or(takt_core::Error::TimeOverflow)?;
        playing.generation += 1;
        playing.shared.asked_now();
        playing.shared.skipping.store(false, Ordering::Relaxed);
        playing.ready.clear();
        playing.ended = false;
        playing.first = true;
        playing.last_ticks = Some(first.ticks().saturating_sub(playing.frame_ticks));
        let audio_tag = {
            let mut out = playing.sound();
            out.tag += 1;
            out.tag
        };
        playing
            .commands
            .send(Command::Seek {
                to: target,
                first: Some(first),
                generation: playing.generation,
                audio_tag,
            })
            .map_err(|_| takt_core::Error::Backend("seek: the decoder thread ended".to_owned()))
    }

    fn next_frame(&mut self, clock: &dyn Clock) -> takt_core::Result<Option<PooledFrame>> {
        let tolerance = self.due_tolerance_nanos();
        let Some(playing) = &mut self.playing else {
            return Ok(None);
        };
        playing.shared.asked_now();
        playing.fill(1);
        let Some(pts) = playing.stamp(0) else {
            // Nothing is ready: say once why nothing will come.
            return match playing.failed.take() {
                Some(why) => {
                    playing.ended = true;
                    Err(takt_core::Error::Backend(why))
                }
                None => Ok(None),
            };
        };
        // The picture of a jump (and the first of a file) is shown when it is there, also while
        // the clock stands: it is what the person jumped to.
        if !playing.first && !clock.is_due(playing.shown(pts), tolerance) {
            return Ok(None);
        }
        playing.first = false;
        if clock.may_drop() {
            // Late: skip to the last picture whose time has come.
            loop {
                playing.fill(2);
                let Some(next) = playing.stamp(1) else {
                    break;
                };
                if clock.until_nanos(playing.shown(next)) > 0 {
                    break;
                }
                // Its frame goes back to the pool here.
                drop(playing.take());
                self.dropped += 1;
            }
        }
        Ok(playing.take())
    }

    fn set_display_period(&mut self, nanos: Option<i64>) {
        self.display_period_ns = nanos;
    }

    fn is_eof(&self) -> bool {
        self.playing
            .as_ref()
            .is_none_or(|playing| playing.ended && playing.ready.is_empty())
    }

    fn stats(&self) -> BackendStats {
        let Some(playing) = &self.playing else {
            return BackendStats::default();
        };
        BackendStats {
            decoded: playing.shared.decoded.load(Ordering::Relaxed),
            dropped: self.dropped,
            repeated: 0,
            queued: playing.shared.pool_out.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use takt_demux::VideoParams;

    fn stream(index: u32, kind: StreamKind, codec: &str, disposition: u32) -> StreamInfo {
        StreamInfo {
            index,
            kind,
            codec: codec.to_owned(),
            codec_tag: 0,
            time_base: Rational::lit(1, 1000),
            start: None,
            duration: None,
            frames: None,
            disposition,
            profile: -99,
            level: -99,
            bit_rate: None,
            extradata: Vec::new(),
            language: String::new(),
            title: String::new(),
            video: (kind == StreamKind::Video).then(|| VideoParams {
                width: 1920,
                height: 1080,
                pixel_format: "yuv420p10le".to_owned(),
                color_primaries: 9,
                color_transfer: 16,
                color_range: 1,
                ..VideoParams::default()
            }),
            audio: None,
        }
    }

    #[test]
    fn closing_does_not_wait_for_a_thread_that_hangs_but_the_end_of_the_program_does() {
        // One that ends is waited for: what it held is free when `leave` is back.
        let held = Arc::new(());
        let kept = Arc::clone(&held);
        leave(std::thread::spawn(move || drop(kept)));
        assert_eq!(Arc::strong_count(&held), 1);
        assert!(end_closed(Duration::ZERO), "nothing is left");

        // One that waits for a helper, until it is told.
        let (tell, told) = std::sync::mpsc::channel::<()>();
        let kept = Arc::clone(&held);
        let hanging = std::thread::spawn(move || {
            let _ = told.recv_timeout(Duration::from_secs(120));
            drop(kept);
        });
        let asked = Instant::now();
        leave(hanging);
        assert!(asked.elapsed() < Duration::from_secs(30), "it waited");
        assert_eq!(Arc::strong_count(&held), 2, "it still hangs");
        assert!(!end_closed(Duration::from_millis(5)), "and that is said");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(tell);
        });
        assert!(end_closed(Duration::from_secs(60)));
        assert_eq!(Arc::strong_count(&held), 1, "the end came too early");
        release.join().unwrap();
    }

    #[test]
    fn the_film_is_picked_and_not_its_cover_or_a_codec_off_the_list() {
        let streams = [
            stream(0, StreamKind::Audio, "opus", 0),
            stream(1, StreamKind::Video, "mjpeg", DISPOSITION_ATTACHED_PIC),
            stream(2, StreamKind::Video, "mpeg2video", 0),
            stream(3, StreamKind::Video, "hevc", 0),
        ];
        assert_eq!(pick_stream(&streams).unwrap().index, 3);
        let err = pick_stream(&streams[..3]).unwrap_err().to_string();
        assert!(err.contains("mpeg2video"), "{err}");
        let err = pick_stream(&streams[..2]).unwrap_err().to_string();
        assert!(err.contains("no picture"), "{err}");
    }

    #[test]
    fn the_stream_table_says_what_the_frames_will_be() {
        let hdr = stream(0, StreamKind::Video, "hevc", 0);
        let (meta, color) = expected_meta(&hdr, proto::Layout::SemiPlanar).unwrap();
        assert_eq!(meta.format, takt_core::PixelFormat::P010);
        assert_eq!((meta.width, meta.height), (1920, 1080));
        assert!(color.is_hdr());
        assert_eq!(color.primaries, takt_core::ColorPrimaries::Bt2020);
        let (meta, _) = expected_meta(&hdr, proto::Layout::Planar).unwrap();
        assert_eq!(meta.format, takt_core::PixelFormat::Yuv420P10);
        assert!(
            expected_meta(
                &stream(0, StreamKind::Audio, "opus", 0),
                proto::Layout::Planar
            )
            .is_none()
        );
    }

    #[test]
    fn the_audio_streams_are_listed_with_what_the_file_says_of_them() {
        let mut sound = stream(2, StreamKind::Audio, "ac3", DISPOSITION_DEFAULT);
        sound.language = "deu".to_owned();
        sound.title = "Kino".to_owned();
        sound.audio = Some(takt_demux::AudioParams {
            sample_rate: 48_000,
            channels: 6,
            channel_mask: 0x3f,
            ..takt_demux::AudioParams::default()
        });
        let streams = [
            stream(0, StreamKind::Video, "h264", 0),
            stream(1, StreamKind::Audio, "truehd", DISPOSITION_DEFAULT),
            sound,
            stream(3, StreamKind::Audio, "aac", 0),
            stream(4, StreamKind::Subtitle, "subrip", 0),
        ];
        let tracks = audio_tracks(&streams);
        assert_eq!(
            tracks.iter().map(|t| t.index).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        // A codec off the list is shown and cannot be picked.
        assert!(!tracks[0].decodable && tracks[0].default);
        assert_eq!((tracks[0].sample_rate, tracks[0].channels), (0, 0));
        assert_eq!(
            tracks[1],
            AudioTrack {
                index: 2,
                codec: "ac3".to_owned(),
                language: "deu".to_owned(),
                title: "Kino".to_owned(),
                sample_rate: 48_000,
                channels: 6,
                channel_mask: 0x3f,
                default: true,
                decodable: true,
            }
        );
        assert!(tracks[2].decodable && !tracks[2].default);
    }

    #[test]
    fn without_a_file_there_is_no_sound_to_pick() {
        let mut backend = SoftwareBackend::new(BackendOptions::in_dir(Path::new("nowhere")));
        assert!(backend.audio_tracks().is_empty());
        assert_eq!(
            (backend.default_audio(), backend.selected_audio()),
            (None, None)
        );
        assert!(backend.select_audio(Some(1)).is_err());
        assert!(backend.select_audio(None).is_err());
        assert!(backend.next_audio().is_none());
        assert_eq!(backend.pipeline_stats().audio, AudioStats::default());
    }

    #[test]
    fn a_backend_without_a_file_is_at_its_end_and_refuses_a_jump() {
        let mut backend = SoftwareBackend::new(BackendOptions::in_dir(Path::new("nowhere")));
        assert_eq!(backend.name(), "takt-sw");
        assert!(backend.is_eof());
        assert_eq!(backend.stats(), BackendStats::default());
        assert_eq!(backend.pool(), (0, 8));
        assert!(
            backend
                .seek(Timestamp::from_millis(0), SeekMode::Exact)
                .is_err()
        );
        // A helper that does not exist is an error, not a panic.
        assert!(backend.open(&Source::file("nothing.mkv")).is_err());
        // What is no file is refused as such, before any helper is asked.
        assert!(matches!(
            backend.open(&Source::named("null://motion")),
            Err(takt_core::Error::Unsupported(_))
        ));
    }
}
