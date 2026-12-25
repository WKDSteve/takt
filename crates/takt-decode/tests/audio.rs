// SPDX-License-Identifier: GPL-3.0-or-later
//! The audio decoder against real files: every decoded sample compared bit for bit with what the
//! `ffmpeg` program of the same FFmpeg decodes from the file.
//!
//! The files are made by that `ffmpeg` program when the test runs (tones from its own sources,
//! nothing from a film), into the temporary folder of the build: every codec of the list has an
//! encoder in the LGPL build the helper is made for. The Opus clip is `side-skip.mkv` of the
//! repository (`scripts/make-side-data-clips.py`), whose lead-in and padding the container wants
//! thrown away.
//!
//! The tests that decode need both helpers built with FFmpeg (`FFMPEG_DIR`, `docs/BUILD.md`):
//! `cargo test -p takt-demux -p takt-decode` builds the demux helper next to the decode helpers.
//! Without FFmpeg they say SKIP and one test checks that the helper says so too.

use takt_core::Rational;
use takt_decode::{AudioDecoder, AudioOptions, DecodeError};
use takt_demux::{AudioParams, StreamInfo, StreamKind};

fn options() -> AudioOptions {
    let mut options = AudioOptions::new(env!("CARGO_BIN_EXE_takt-audio-decode-helper"));
    // A machine that runs every test at once may take longer than a second to end a process;
    // the tests ask for the exit code of a helper that left by itself.
    options.limits.exit_grace = std::time::Duration::from_secs(20);
    // Nor is it to matter how long such a machine takes to start one.
    options.limits.handshake = std::time::Duration::from_secs(60);
    options.open_timeout = std::time::Duration::from_secs(60);
    options
}

/// An audio stream as a demuxer would describe it, for the tests that need no file.
fn stream(codec: &str) -> StreamInfo {
    StreamInfo {
        index: 0,
        kind: StreamKind::Audio,
        codec: codec.to_owned(),
        codec_tag: 0,
        time_base: Rational::lit(1, 1000),
        start: None,
        duration: None,
        frames: None,
        disposition: 0,
        profile: -99,
        level: -99,
        bit_rate: None,
        extradata: Vec::new(),
        language: String::new(),
        title: String::new(),
        video: None,
        audio: Some(AudioParams {
            sample_rate: 48_000,
            channels: 2,
            channel_mask: 3,
            ..AudioParams::default()
        }),
    }
}

#[test]
fn a_stream_the_helper_does_not_decode_starts_no_helper() {
    // Refused before any process is started: the path of the helper leads nowhere.
    let nowhere = AudioOptions::new("no-such-helper");
    let err = AudioDecoder::open(&stream("mp3"), &nowhere).unwrap_err();
    assert_eq!(err, DecodeError::Unsupported("codec mp3".to_owned()));
    let mut picture = stream("aac");
    picture.kind = StreamKind::Video;
    assert!(matches!(
        AudioDecoder::open(&picture, &nowhere),
        Err(DecodeError::Unsupported(_))
    ));
    let mut bare = stream("aac");
    bare.audio = None;
    assert!(matches!(
        AudioDecoder::open(&bare, &nowhere),
        Err(DecodeError::Unsupported(_))
    ));
    // A time base the protocol does not carry.
    let mut odd = stream("aac");
    odd.time_base = Rational::lit(1, i64::from(u32::MAX));
    assert!(matches!(
        AudioDecoder::open(&odd, &nowhere),
        Err(DecodeError::Unsupported(_))
    ));
    // A codec on the list gets as far as the helper that is not there.
    assert!(matches!(
        AudioDecoder::open(&stream("aac"), &nowhere),
        Err(DecodeError::Helper(_))
    ));
}

#[test]
fn a_helper_started_by_hand_says_what_it_is() {
    let helper = env!("CARGO_BIN_EXE_takt-audio-decode-helper");
    let out = std::process::Command::new(helper).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("started by Takt"), "{text}");
    let about = std::process::Command::new(helper)
        .arg("--about")
        .output()
        .unwrap();
    assert!(about.status.success());
    let text = String::from_utf8_lossy(&about.stdout);
    assert!(text.starts_with("takt-audio-decode-helper "), "{text}");
    if cfg!(takt_ffmpeg) {
        for codec in ["aac", "opus", "ac3", "flac", "pcm_s24le"] {
            let line = format!("{codec}: decoder {codec}\n");
            assert!(format!("{text}\n").contains(&line), "{codec} in {text}");
        }
    } else {
        assert!(text.contains("built without FFmpeg"), "{text}");
    }
}

/// A picture helper is no audio helper: the handshake names the application, and the parent
/// refuses the other one before a byte of a stream is sent.
#[test]
fn the_helper_for_pictures_is_refused_as_an_audio_helper() {
    let mut wrong = options();
    wrong.helper = env!("CARGO_BIN_EXE_takt-decode-helper").into();
    assert!(matches!(
        AudioDecoder::open(&stream("aac"), &wrong),
        Err(DecodeError::Helper(_))
    ));
}

#[cfg(not(takt_ffmpeg))]
mod without_ffmpeg {
    use super::*;
    use takt_decode::audio_proto;

    #[test]
    fn a_helper_without_ffmpeg_says_so_instead_of_decoding() {
        let err = AudioDecoder::open(&stream("aac"), &options()).unwrap_err();
        let DecodeError::Refused { code, text } = err else {
            panic!("{err:?}");
        };
        assert_eq!(code, audio_proto::fault::NO_FFMPEG);
        assert!(text.contains("FFMPEG_DIR"), "{text}");
    }

    #[test]
    #[ignore = "SKIP: FFmpeg not linked, no sound is decoded; set FFMPEG_DIR (docs/BUILD.md)"]
    fn every_codec_of_the_list_decodes_to_the_samples_ffmpeg_decodes() {}
}

#[cfg(takt_ffmpeg)]
mod with_ffmpeg {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use takt_backend::VideoBackend;
    use takt_core::{Source, Timestamp};
    use takt_decode::{
        AudioBlock, AudioEvent, AudioNext, BackendOptions, Sent, SoftwareBackend, audio_proto,
    };
    use takt_demux::{Demuxer, Event};

    const WAIT: Duration = Duration::from_secs(30);

    /// Two tones a channel can be told by, for `channels` channels at `rate`, 1.5 s long: the
    /// source of every clip made here.
    fn tones(channels: usize, rate: u32) -> String {
        let voices: Vec<String> = (0..channels)
            .map(|n| format!("0.4*sin({}*2*PI*t)", 220 * (n + 1)))
            .collect();
        let layout = match channels {
            1 => "mono",
            2 => "stereo",
            6 => "5.1",
            _ => panic!("no layout for {channels} channels"),
        };
        format!("aevalsrc={}:c={layout}:s={rate}:d=1.5", voices.join("|"))
    }

    /// The clips made at run time: file name, decoder, channels, rate, and how ffmpeg encodes it.
    const MADE: [(&str, &str, usize, u32, &[&str]); 12] = [
        ("aac.mp4", "aac", 2, 44_100, &["-c:a", "aac", "-b:a", "96k"]),
        ("aac.mkv", "aac", 2, 48_000, &["-c:a", "aac", "-b:a", "96k"]),
        ("aac-mono.mkv", "aac", 1, 48_000, &["-c:a", "aac"]),
        ("ac3-51.mkv", "ac3", 6, 48_000, &["-c:a", "ac3"]),
        (
            "flac-16.mkv",
            "flac",
            2,
            44_100,
            &["-c:a", "flac", "-sample_fmt", "s16"],
        ),
        (
            "flac-24.mkv",
            "flac",
            2,
            96_000,
            &[
                "-c:a",
                "flac",
                "-sample_fmt",
                "s32",
                "-bits_per_raw_sample",
                "24",
            ],
        ),
        (
            "pcm-s16le.mkv",
            "pcm_s16le",
            2,
            48_000,
            &["-c:a", "pcm_s16le"],
        ),
        (
            "pcm-s24le.mkv",
            "pcm_s24le",
            6,
            48_000,
            &["-c:a", "pcm_s24le"],
        ),
        (
            "pcm-s32le.mkv",
            "pcm_s32le",
            1,
            8_000,
            &["-c:a", "pcm_s32le"],
        ),
        (
            "pcm-f32le.mkv",
            "pcm_f32le",
            2,
            192_000,
            &["-c:a", "pcm_f32le"],
        ),
        (
            "pcm-s16be.mkv",
            "pcm_s16be",
            2,
            48_000,
            &["-c:a", "pcm_s16be"],
        ),
        (
            "pcm-s24be.mkv",
            "pcm_s24be",
            2,
            48_000,
            &["-c:a", "pcm_s24be"],
        ),
    ];

    fn ffmpeg() -> PathBuf {
        std::env::var_os("FFMPEG_DIR")
            .map(|root| {
                PathBuf::from(root)
                    .join("bin")
                    .join(format!("ffmpeg{}", std::env::consts::EXE_SUFFIX))
            })
            .filter(|path| path.is_file())
            .unwrap_or_else(|| PathBuf::from("ffmpeg"))
    }

    fn run_ffmpeg(args: &[&std::ffi::OsStr]) -> Vec<u8> {
        let program = ffmpeg();
        let out = Command::new(&program)
            .args(["-v", "error", "-nostdin"])
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{} does not run: {e}", program.display()));
        assert!(
            out.status.success(),
            "ffmpeg {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    /// Makes the clip `name` in a folder of its own for the test `test` (tests run side by side)
    /// and returns its path.
    fn make(test: &str, name: &str, channels: usize, rate: u32, encode: &[&str]) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("audio-clips")
            .join(test);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(name);
        let source = tones(channels, rate);
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "-y".as_ref(),
            "-f".as_ref(),
            "lavfi".as_ref(),
            "-i".as_ref(),
            source.as_ref(),
        ];
        args.extend(encode.iter().map(AsRef::<std::ffi::OsStr>::as_ref));
        // The same bytes on every run: no time of creation, no name of the program version.
        args.extend(["-bitexact", "-map_metadata", "-1"].map(AsRef::<std::ffi::OsStr>::as_ref));
        args.push(file.as_os_str());
        run_ffmpeg(&args);
        file
    }

    fn repository_clip(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/takt-player/tests/data")
            .join(name)
    }

    /// The first audio stream of `file` as the `ffmpeg` program of the helper's FFmpeg decodes
    /// it: interleaved `f32`.
    fn reference(file: &Path) -> Vec<f32> {
        let raw = run_ffmpeg(&[
            "-i".as_ref(),
            file.as_os_str(),
            "-map".as_ref(),
            "0:a:0".as_ref(),
            "-f".as_ref(),
            "f32le".as_ref(),
            "-".as_ref(),
        ]);
        let (samples, rest) = raw.as_chunks::<4>();
        assert!(rest.is_empty(), "whole samples");
        samples.iter().map(|b| f32::from_le_bytes(*b)).collect()
    }

    /// The demux helper, which cargo puts next to the decode helpers when `takt-demux` is built
    /// in the same run.
    fn demux_options() -> takt_demux::Options {
        let helper =
            Path::new(env!("CARGO_BIN_EXE_takt-audio-decode-helper")).with_file_name(format!(
                "{}{}",
                takt_demux::HELPER_NAME,
                std::env::consts::EXE_SUFFIX
            ));
        assert!(
            helper.is_file(),
            "{} is missing: build it in the same run (cargo test -p takt-demux -p takt-decode)",
            helper.display()
        );
        let mut options = takt_demux::Options::new(helper);
        options.limits.exit_grace = Duration::from_secs(20);
        options.limits.handshake = Duration::from_secs(60);
        options
    }

    /// A file being decoded: the demuxer, the decoder and the loop between them, by hand.
    struct Run {
        demuxer: Demuxer,
        decoder: AudioDecoder,
        stream: StreamInfo,
        held: Option<takt_demux::Packet>,
        ended: bool,
    }

    impl Run {
        fn open(file: &Path, options: &AudioOptions) -> Self {
            let demuxer = Demuxer::open_path(file, &demux_options()).unwrap();
            let stream = demuxer
                .info()
                .streams
                .iter()
                .find(|stream| stream.kind == StreamKind::Audio)
                .unwrap()
                .clone();
            let decoder = AudioDecoder::open(&stream, options).unwrap();
            Self {
                demuxer,
                decoder,
                stream,
                held: None,
                ended: false,
            }
        }

        /// Moves packets to the decoder as far as its window allows.
        fn feed(&mut self) {
            while !self.ended && self.decoder.can_send() {
                if self.held.is_none() {
                    match self.demuxer.try_next().unwrap() {
                        Some(Event::Packet(packet)) if packet.stream == self.stream.index => {
                            self.held = Some(packet);
                        }
                        Some(Event::Packet(packet)) => self.demuxer.recycle(packet),
                        Some(Event::End { error }) => {
                            assert_eq!(error, None);
                            self.ended = true;
                            self.decoder.drain().unwrap();
                        }
                        Some(Event::Dropped { .. }) => panic!("a packet too large"),
                        None => return,
                    }
                }
                if let Some(packet) = self.held.take() {
                    match self.decoder.send(&packet).unwrap() {
                        Sent::Taken => self.demuxer.recycle(packet),
                        Sent::WindowFull => {
                            self.held = Some(packet);
                            return;
                        }
                        Sent::TooLarge => panic!("a packet too large"),
                    }
                }
            }
        }

        /// The next block, `None` at the end.
        fn next(&mut self) -> Option<AudioBlock> {
            let deadline = Instant::now() + WAIT;
            loop {
                self.feed();
                match self.decoder.try_next().unwrap() {
                    AudioNext::Block(block) => return Some(block),
                    AudioNext::End => return None,
                    AudioNext::Idle => {}
                }
                assert!(Instant::now() < deadline, "no sound in {WAIT:?}");
                std::thread::sleep(Duration::from_micros(200));
            }
        }

        /// Jumps to `to`: the demuxer to the packet before it, the decoder to the target.
        fn seek(&mut self, to: Timestamp) {
            self.demuxer.seek(to).unwrap();
            self.held = None;
            self.ended = false;
            self.decoder.flush().unwrap();
            self.decoder.skip_before(Some(to));
        }

        /// Everything up to the end: the samples, and the time of the first frame.
        fn rest(
            &mut self,
            channels: usize,
            rate: u32,
            what: &str,
        ) -> (Vec<f32>, Option<Timestamp>) {
            let mut samples = Vec::new();
            let mut first = None;
            let mut expected: Option<i64> = None;
            let base = self.stream.time_base;
            while let Some(block) = self.next() {
                assert_eq!(usize::from(block.channels), channels, "{what}");
                assert_eq!(block.rate, rate, "{what}");
                assert!(block.frames() >= 1 && block.frames() <= 16_384, "{what}");
                assert!(!block.corrupt, "{what}");
                let pts = block
                    .pts
                    .unwrap_or_else(|| panic!("{what}: a block without a time"));
                assert_eq!(pts.base(), base, "{what}");
                // The blocks follow each other without a gap: at most the rounding of a tick.
                if let Some(expected) = expected {
                    assert!(
                        (pts.ticks() - expected).abs() <= 1,
                        "{what}: a block at {} where {expected} was due",
                        pts.ticks()
                    );
                }
                let frames = samples.len() / channels + block.frames();
                let start = first.get_or_insert(pts).ticks();
                // ticks = frames / rate / (num / den), on from the first block.
                let ticks = i128::from(u32::try_from(frames).unwrap()) * i128::from(base.den())
                    / (i128::from(rate) * i128::from(base.num()));
                expected = Some(start + i64::try_from(ticks).unwrap());
                samples.extend_from_slice(&block.samples);
                self.decoder.recycle(block);
            }
            (samples, first)
        }
    }

    /// Where two rows of samples differ first, for a message a person can use.
    fn same(got: &[f32], wanted: &[f32], what: &str) {
        assert_eq!(got.len(), wanted.len(), "{what}: number of samples");
        let differs = got
            .iter()
            .zip(wanted)
            .position(|(a, b)| a.to_bits() != b.to_bits());
        if let Some(at) = differs {
            panic!(
                "{what}: sample {at} is {} where ffmpeg decodes {}",
                got[at], wanted[at]
            );
        }
    }

    #[test]
    fn every_codec_of_the_list_decodes_to_the_samples_ffmpeg_decodes() {
        for (name, decoder, channels, rate, encode) in MADE {
            let file = make("whole", name, channels, rate, encode);
            let wanted = reference(&file);
            // A second and a half, give or take what a codec pads.
            assert!(wanted.len() >= channels * rate as usize, "{name}");
            let mut run = Run::open(&file, &options());
            assert_eq!(run.decoder.decoder_name(), decoder, "{name}");
            let (got, first) = run.rest(channels, rate, name);
            same(&got, &wanted, name);
            // The sound starts where the file starts: no lead-in of a codec is left in front.
            let first = first.unwrap();
            assert_eq!(first.ticks(), 0, "{name}");
            let stats = run.decoder.stats();
            assert_eq!(stats.frames, (wanted.len() / channels) as u64, "{name}");
            assert_eq!((stats.errors, stats.stale), (0, 0), "{name}");
            assert!(stats.blocks >= 1 && stats.packets >= 1, "{name}");
            assert_eq!(run.decoder.last_error(), None, "{name}");
            // Both helpers leave in good order.
            assert_eq!(run.decoder.close(), Some(0), "{name}");
            assert_eq!(run.demuxer.close(), Some(0), "{name}");
        }
    }

    /// Opus in Matroska: the decoder puts out a lead-in the container wants thrown away, and a
    /// last packet that is longer than the sound. What comes out is the 24 500 samples the clip
    /// was made of, not one more.
    #[test]
    fn the_lead_in_and_the_padding_of_opus_are_thrown_away() {
        let file = repository_clip("side-skip.mkv");
        let wanted = reference(&file);
        assert_eq!(wanted.len(), 24_500, "one channel, 24 500 samples");
        let mut run = Run::open(&file, &options());
        assert_eq!(run.decoder.decoder_name(), "opus");
        let (got, first) = run.rest(1, 48_000, "side-skip.mkv");
        same(&got, &wanted, "side-skip.mkv");
        assert_eq!(
            first.unwrap().ticks(),
            0,
            "the time of the first sample kept"
        );
        assert_eq!(run.decoder.close(), Some(0));
    }

    /// Frames one tick of the stream's time base holds, rounded up: how far the time of a block
    /// can be from where its first frame really lies, and with it the cut of a jump. Matroska
    /// counts in milliseconds (48 frames at 48 kHz), MP4 in samples (the cut is exact).
    fn tick_frames(run: &Run, rate: u32) -> usize {
        let base = run.stream.time_base;
        let frames = u64::from(rate) * u64::try_from(base.num()).unwrap();
        usize::try_from(frames.div_ceil(u64::try_from(base.den()).unwrap())).unwrap()
    }

    /// The frame of `wanted` at which `got` starts when `got` is its end, checked to be within
    /// `slack` frames of `frame`.
    fn landed(got: &[f32], wanted: &[f32], channels: usize, frame: usize, slack: usize) -> usize {
        assert!(got.len() <= wanted.len() && got.len().is_multiple_of(channels));
        let at = (wanted.len() - got.len()) / channels;
        assert!(
            at.abs_diff(frame) <= slack,
            "landed on frame {at}, the target is {frame} (within {slack})"
        );
        at
    }

    /// A jump lands on the target: the demuxer goes to a packet at or before it, the decoder cuts
    /// what lies in front of it, as exactly as the container tells the time (to the sample in
    /// MP4, to the millisecond in Matroska). For codecs without memory the rest is bit for bit
    /// the rest of the whole file.
    #[test]
    fn a_jump_lands_on_the_target() {
        for (name, channels, rate, encode) in [
            (
                "pcm-s16le.mkv",
                2,
                48_000,
                &["-c:a", "pcm_s16le"] as &[&str],
            ),
            (
                "flac-16.mkv",
                2,
                48_000,
                &["-c:a", "flac", "-sample_fmt", "s16"],
            ),
            (
                "flac-16.mp4",
                2,
                48_000,
                &["-c:a", "flac", "-sample_fmt", "s16"],
            ),
        ] {
            let file = make("jump", name, channels, rate, encode);
            let wanted = reference(&file);
            let mut run = Run::open(&file, &options());
            let tick = tick_frames(&run, rate);
            // A tick of one frame or less tells the time of every frame: no slack.
            let slack = if tick <= 1 { 0 } else { tick };
            assert_eq!(
                slack == 0,
                name.ends_with(".mp4"),
                "{name}: {tick} frames a tick"
            );
            // Some sound first, so that the decoder and the ring hold something old.
            let block = run.next().unwrap();
            run.decoder.recycle(block);
            for millis in [700_i64, 100, 1_250] {
                let to = Timestamp::from_millis(millis)
                    .rescale(run.stream.time_base)
                    .unwrap();
                run.seek(to);
                let (got, first) = run.rest(channels, rate, name);
                assert_eq!(first.unwrap(), to, "{name}: the first frame is the target");
                let frame = usize::try_from(millis).unwrap() * rate as usize / 1000;
                let at = landed(&got, &wanted, channels, frame, slack);
                same(
                    &got,
                    &wanted[at * channels..],
                    &format!("{name} from {millis} ms"),
                );
            }
            let stats = run.decoder.stats();
            assert!(stats.skipped_frames > 0, "{name}: something was cut");
            assert_eq!(stats.errors, 0, "{name}");
            assert_eq!(run.decoder.close(), Some(0), "{name}");
        }
    }

    /// After a jump in a codec with memory (AAC) the sound is not bit for bit the same at once,
    /// but it starts at the target and is the same sound: close to the reference once the decoder
    /// has run in.
    #[test]
    fn a_jump_in_aac_starts_at_the_target() {
        let file = make(
            "jump-aac",
            "aac.mkv",
            2,
            48_000,
            &["-c:a", "aac", "-b:a", "96k"],
        );
        let wanted = reference(&file);
        let mut run = Run::open(&file, &options());
        let to = Timestamp::from_millis(500)
            .rescale(run.stream.time_base)
            .unwrap();
        run.seek(to);
        let (got, first) = run.rest(2, 48_000, "aac.mkv");
        assert_eq!(first.unwrap(), to);
        let at = landed(&got, &wanted, 2, 24_000, tick_frames(&run, 48_000));
        let rest = &wanted[at * 2..];
        // Half a second in, the two agree closely but not bit for bit (the decoder has state that
        // a jump does not restore, such as its noise substitution). The bound tells that apart from
        // a wrong place: one frame off would differ by more than 0.02 on the 440 Hz channel.
        let worst = got[48_000..]
            .iter()
            .zip(&rest[48_000..])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(worst < 8e-3, "differs by {worst}");
        assert_eq!(run.decoder.close(), Some(0));
    }

    // -----------------------------------------------------------------------------------------
    // The software backend: the pump feeds the sound along with the pictures.

    /// A clock for which every picture is due and none is dropped: the film runs through.
    struct Late;

    impl takt_clock::Clock for Late {
        fn kind(&self) -> takt_clock::ClockKind {
            takt_clock::ClockKind::Timeline
        }
        fn now(&self) -> Timestamp {
            Timestamp::from_millis(3_600_000)
        }
        fn until_nanos(&self, pts: Timestamp) -> i64 {
            pts.rescale(Rational::NANOS).map_or(0, Timestamp::ticks) - 3_600_000_000_000
        }
        fn may_drop(&self) -> bool {
            false
        }
    }

    /// Pictures of the film every test here plays: `decode-h264.mp4`, 2 s at 25 Hz.
    const PICTURES: usize = 50;

    /// The film of these tests: the pictures of a clip of the repository, copied, with two
    /// tracks of the tones made here (1.5 s): FLAC in stereo (German, with a title) and AAC
    /// (English, the default of the file).
    fn film(test: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("audio-clips")
            .join(test);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("film.mkv");
        let pictures = repository_clip("decode-h264.mp4");
        let source = tones(2, 48_000);
        let mut args: Vec<&std::ffi::OsStr> = vec!["-y".as_ref(), "-i".as_ref()];
        args.push(pictures.as_os_str());
        args.extend(["-f", "lavfi", "-i"].map(AsRef::<std::ffi::OsStr>::as_ref));
        args.push(source.as_ref());
        args.extend(
            [
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "1:a",
                "-c:v",
                "copy",
                "-c:a:0",
                "flac",
                "-sample_fmt:a:0",
                "s16",
                "-c:a:1",
                "aac",
                "-b:a:1",
                "96k",
                "-metadata:s:a:0",
                "language=deu",
                "-metadata:s:a:0",
                "title=Stereo",
                "-metadata:s:a:1",
                "language=eng",
                "-disposition:a:0",
                "0",
                "-disposition:a:1",
                "default",
                "-bitexact",
            ]
            .map(AsRef::<std::ffi::OsStr>::as_ref),
        );
        args.push(file.as_os_str());
        run_ffmpeg(&args);
        file
    }

    fn backend_options() -> BackendOptions {
        let helpers = Path::new(env!("CARGO_BIN_EXE_takt-audio-decode-helper"))
            .parent()
            .unwrap();
        let mut backend = BackendOptions::in_dir(helpers);
        backend.demux = demux_options();
        backend.audio = options();
        backend.decode.limits.handshake = Duration::from_secs(60);
        backend.decode.open_timeout = Duration::from_secs(60);
        backend
    }

    /// What a backend handed out until the end of the film and of its sound.
    struct Played {
        samples: Vec<f32>,
        /// The time of the first block of sound.
        sound_from: Option<Timestamp>,
        pictures: usize,
        /// The time of the first picture.
        picture_from: Option<Timestamp>,
        failed: Option<String>,
    }

    /// Plays to the end: every picture as soon as it is there, every block of sound. `sound`
    /// says whether an end of the sound is waited for.
    fn play(backend: &mut SoftwareBackend, sound: bool) -> Played {
        let mut played = Played {
            samples: Vec::new(),
            sound_from: None,
            pictures: 0,
            picture_from: None,
            failed: None,
        };
        let mut sound_over = !sound;
        let deadline = Instant::now() + WAIT;
        loop {
            let mut idle = true;
            if let Some(frame) = backend.next_frame(&Late).unwrap() {
                played.pictures += 1;
                played.picture_from.get_or_insert(frame.get().meta().pts);
                idle = false;
            }
            match backend.next_audio() {
                Some(AudioEvent::Block(block)) => {
                    assert!(!sound_over, "sound after its end");
                    if played.sound_from.is_none() {
                        played.sound_from = block.pts;
                    }
                    played.samples.extend_from_slice(&block.samples);
                    backend.recycle_audio(block);
                    idle = false;
                }
                Some(AudioEvent::End) => sound_over = true,
                Some(AudioEvent::Failed(why)) => {
                    played.failed = Some(why);
                    sound_over = true;
                }
                None => {}
            }
            if sound_over && backend.is_eof() {
                return played;
            }
            assert!(
                Instant::now() < deadline,
                "the film did not end in {WAIT:?}"
            );
            if idle {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }

    /// The backend lists the tracks of a file, decodes none by itself, and hands out the sound
    /// of the one picked on the timeline of the pictures, bit for bit what ffmpeg decodes.
    #[test]
    fn the_backend_lists_the_tracks_and_plays_the_one_picked() {
        let file = film("backend");
        let wanted = reference(&file);
        let mut backend = SoftwareBackend::new(backend_options());
        assert!(backend.audio_tracks().is_empty() && backend.default_audio().is_none());
        assert!(backend.select_audio(None).is_err(), "no file is open");
        backend.open(&Source::file(&file)).unwrap();
        let tracks = backend.audio_tracks().to_vec();
        assert_eq!(tracks.len(), 2);
        let (flac, aac) = (&tracks[0], &tracks[1]);
        assert_eq!(
            (
                flac.codec.as_str(),
                flac.language.as_str(),
                flac.title.as_str()
            ),
            ("flac", "deu", "Stereo")
        );
        assert_eq!((flac.sample_rate, flac.channels), (48_000, 2));
        assert!(flac.decodable && !flac.default);
        assert_eq!((aac.codec.as_str(), aac.language.as_str()), ("aac", "eng"));
        assert!(aac.decodable && aac.default);
        assert_eq!(backend.default_audio(), Some(aac.index));
        // Nothing is decoded before a track is picked.
        assert_eq!(backend.selected_audio(), None);
        assert!(backend.next_audio().is_none());
        assert!(
            backend.select_audio(Some(0)).is_err(),
            "the pictures are no track"
        );
        assert!(backend.select_audio(Some(99)).is_err());

        backend.select_audio(Some(flac.index)).unwrap();
        assert_eq!(backend.selected_audio(), Some(flac.index));
        // The thread has read ahead since the open, and a track picked afterwards has lost that
        // (`select_audio`): the jump brings both back to the start.
        backend
            .seek(Timestamp::from_millis(0), takt_backend::SeekMode::Exact)
            .unwrap();
        let played = play(&mut backend, true);
        assert_eq!(played.failed, None);
        assert_eq!(played.pictures, PICTURES);
        same(&played.samples, &wanted, "the sound of the film");
        assert_eq!(played.sound_from.unwrap().ticks(), 0, "from zero");
        assert_eq!(played.picture_from.unwrap().ticks(), 0);
        let stats = backend.pipeline_stats();
        assert_eq!(stats.audio_decoder, "flac");
        assert_eq!(stats.audio.frames, (wanted.len() / 2) as u64);
        assert_eq!((stats.audio.errors, stats.audio_error), (0, None));
        assert_eq!(stats.decode.errors, 0);
    }

    /// A jump lands in the sound where it lands in the pictures; another track and no track are
    /// picked in the middle of a file.
    #[test]
    fn a_jump_of_the_backend_lands_in_sound_and_picture_at_the_same_place() {
        let file = film("backend-jump");
        let wanted = reference(&file);
        let mut backend = SoftwareBackend::new(backend_options());
        backend.open(&Source::file(&file)).unwrap();
        let tracks = backend.audio_tracks().to_vec();
        backend.select_audio(Some(tracks[0].index)).unwrap();
        // Some of the film first, so that both decoders hold something old.
        let deadline = Instant::now() + WAIT;
        while backend.next_audio().is_none() {
            let _ = backend.next_frame(&Late).unwrap();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_micros(200));
        }
        let to = Timestamp::from_millis(800);
        backend.seek(to, takt_backend::SeekMode::Exact).unwrap();
        let played = play(&mut backend, true);
        assert_eq!(
            played.picture_from.unwrap(),
            to.rescale(played.picture_from.unwrap().base()).unwrap()
        );
        assert_eq!(
            played.pictures,
            PICTURES - 20,
            "the pictures from 800 ms on"
        );
        // The same place in the sound: 800 ms is frame 38 400, told to the millisecond (Matroska).
        let from = played.sound_from.unwrap();
        assert_eq!(from, to.rescale(from.base()).unwrap());
        let at = landed(&played.samples, &wanted, 2, 38_400, 48);
        same(
            &played.samples,
            &wanted[at * 2..],
            "the sound from 800 ms on",
        );

        // The other track, from the start: its decoder, its sound, as long as the first.
        backend.select_audio(Some(tracks[1].index)).unwrap();
        backend
            .seek(Timestamp::from_millis(0), takt_backend::SeekMode::Exact)
            .unwrap();
        let played = play(&mut backend, true);
        assert_eq!(played.failed, None);
        assert_eq!(played.pictures, PICTURES);
        assert_eq!(backend.pipeline_stats().audio_decoder, "aac");
        assert_eq!(played.sound_from.unwrap().ticks(), 0);
        let frames = played.samples.len() / 2;
        assert!(
            frames.abs_diff(wanted.len() / 2) <= 2_048,
            "{frames} frames of AAC for 1.5 s"
        );

        // A track picked right after a jump. When the thread has not acted on the jump yet, both
        // reach it together, and the sound of the track comes from the target of the jump. On a
        // busy machine it may have: then the track has lost what the thread read since
        // (`select_audio`), and what comes is the rest of the sound without a gap.
        let mut together = false;
        for attempt in 0..20 {
            backend
                .seek(Timestamp::from_millis(800), takt_backend::SeekMode::Exact)
                .unwrap();
            backend
                .seek(Timestamp::from_millis(0), takt_backend::SeekMode::Exact)
                .unwrap();
            backend.select_audio(Some(tracks[0].index)).unwrap();
            let played = play(&mut backend, true);
            assert_eq!(played.failed, None);
            assert_eq!(played.pictures, PICTURES);
            let lost = wanted
                .len()
                .checked_sub(played.samples.len())
                .expect("more sound than the track has");
            same(
                &played.samples,
                &wanted[lost..],
                "the sound of a track picked after a jump",
            );
            if lost == 0 {
                together = true;
                break;
            }
            println!("attempt {attempt}: the thread was {lost} samples ahead");
        }
        assert!(together, "the track never reached the thread with the jump");

        // No track: the film plays, nothing is decoded.
        backend.select_audio(None).unwrap();
        backend
            .seek(Timestamp::from_millis(0), takt_backend::SeekMode::Exact)
            .unwrap();
        let played = play(&mut backend, false);
        assert_eq!(played.pictures, PICTURES);
        assert!(played.samples.is_empty() && backend.next_audio().is_none());
        assert_eq!(backend.pipeline_stats().audio_decoder, "");
    }

    /// All three helpers of a film with sound say what holds them, and where this workspace has
    /// a whole way (Windows: the restricted token, low integrity, the job; macOS: the profile) all of it holds while
    /// the film still plays: FFmpeg loads nothing late that the token would refuse.
    #[test]
    fn the_helpers_of_a_film_with_sound_are_confined() {
        let file = film("backend-confined");
        let mut options = backend_options();
        options.sound = true;
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        let played = play(&mut backend, true);
        assert_eq!(played.failed, None);
        assert_eq!(played.pictures, PICTURES);
        for (name, held) in ["demuxer", "decoder", "sound"]
            .into_iter()
            .zip(backend.pipeline_stats().confined)
        {
            let held = held.unwrap_or_else(|| panic!("the {name} was not asked"));
            if cfg!(any(windows, target_os = "macos")) {
                assert!(held.is_whole(), "the {name}: {held}");
            }
        }
    }

    /// The first picture after the open and after a jump is told to whoever waits for it,
    /// without anybody fetching it; a watch from before a jump stays answered.
    #[test]
    fn the_first_picture_is_told_without_being_fetched() {
        fn told(watch: &takt_decode::PictureWatch) {
            let asked = Instant::now();
            while !watch.is_ready() {
                assert!(asked.elapsed() < WAIT, "no picture was told");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        // The pump starts late: the picture cannot be there before.
        fn late(work: &mut dyn FnMut()) {
            std::thread::sleep(Duration::from_millis(300));
            work();
        }
        let file = film("backend-watch");
        let mut options = backend_options();
        options.pump_around = Some(late);
        let mut backend = SoftwareBackend::new(options);
        assert!(backend.picture_watch().is_none(), "no file is open");
        backend.open(&Source::file(&file)).unwrap();
        let opened = backend.picture_watch().unwrap();
        assert!(!opened.is_ready());
        told(&opened);
        backend
            .seek(Timestamp::from_millis(500), takt_backend::SeekMode::Exact)
            .unwrap();
        told(&backend.picture_watch().unwrap());
        assert!(opened.is_ready());
        // Past the end no picture comes, and that is told as well.
        backend
            .seek(
                Timestamp::from_millis(60_000),
                takt_backend::SeekMode::Exact,
            )
            .unwrap();
        told(&backend.picture_watch().unwrap());
    }

    /// The caller's function runs the thread that moves packets and pictures: once, on that
    /// thread, around all of its work. Where the player raises the priority of the thread and
    /// gives it back.
    #[test]
    fn the_work_of_the_pump_thread_runs_inside_the_function_of_its_caller() {
        static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn note(what: &str) {
            let name = std::thread::current().name().unwrap_or("").to_owned();
            SEEN.lock().unwrap().push(format!("{what} {name}"));
        }
        fn around(work: &mut dyn FnMut()) {
            note("before");
            work();
            note("after");
        }
        let file = film("backend-around");
        let mut options = backend_options();
        options.pump_around = Some(around);
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        let played = play(&mut backend, false);
        assert_eq!(played.failed, None);
        assert_eq!(played.pictures, PICTURES);
        // The thread works as long as the file is open.
        assert_eq!(*SEEN.lock().unwrap(), ["before takt-decode-pump"]);
        drop(backend);
        assert!(takt_decode::end_closed(WAIT));
        assert_eq!(
            *SEEN.lock().unwrap(),
            ["before takt-decode-pump", "after takt-decode-pump"]
        );
    }

    /// A thread that is held up, as by a helper that does not exit, holds up neither the end of
    /// its file nor the next one; the end of the program waits for it.
    #[test]
    fn a_file_closes_at_once_while_its_thread_hangs() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static HANGS: AtomicBool = AtomicBool::new(true);
        static ENDED: AtomicBool = AtomicBool::new(false);
        fn hang(work: &mut dyn FnMut()) {
            work();
            let asked = Instant::now();
            while HANGS.load(Ordering::Acquire) && asked.elapsed() < 4 * WAIT {
                std::thread::sleep(Duration::from_millis(5));
            }
            ENDED.store(true, Ordering::Release);
        }
        let file = film("backend-hang");
        let mut options = backend_options();
        options.pump_around = Some(hang);
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        drop(backend);
        assert!(!ENDED.load(Ordering::Acquire), "closing waited");
        let mut next = SoftwareBackend::new(backend_options());
        next.open(&Source::file(&file)).unwrap();
        assert_eq!(play(&mut next, false).pictures, PICTURES);
        drop(next);
        HANGS.store(false, Ordering::Release);
        assert!(takt_decode::end_closed(WAIT));
        assert!(
            ENDED.load(Ordering::Acquire),
            "the thread was not waited for"
        );
    }

    /// A track asked for with the file is there from the first packet on; one picked after
    /// the open has lost what the thread read before (the caller jumps to get it).
    #[test]
    fn sound_asked_for_with_the_file_is_whole() {
        let file = film("backend-with");
        let wanted = reference(&file);
        let mut options = backend_options();
        options.sound = true;
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        // The default of the file: the AAC track, which starts with the file.
        assert_eq!(backend.selected_audio(), backend.default_audio());
        assert_eq!(
            backend.audio_tracks()[1].index,
            backend.selected_audio().unwrap()
        );
        // Time for the thread to read far into the file before anything is fetched.
        std::thread::sleep(Duration::from_millis(300));
        let played = play(&mut backend, true);
        assert_eq!(played.failed, None);
        assert_eq!(played.pictures, PICTURES);
        assert_eq!(
            played.sound_from.unwrap().ticks(),
            0,
            "from the start of the file"
        );
        let frames = played.samples.len() / 2;
        assert!(
            frames.abs_diff(wanted.len() / 2) <= 2_048,
            "{frames} frames of AAC for 1.5 s"
        );
        assert_eq!(backend.pipeline_stats().audio_decoder, "aac");

        // A helper that does not start: said by `next_audio`, the film plays.
        let mut options = backend_options();
        options.sound = true;
        options.audio.helper = options.audio.helper.with_file_name("no-such-audio-helper");
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        let played = play(&mut backend, true);
        assert!(played.failed.is_some());
        assert_eq!(played.pictures, PICTURES);
    }

    /// The sound of a film to its end, fetched through a tap, while nobody asks for a picture.
    fn listened(backend: &SoftwareBackend) -> Vec<f32> {
        let tap = backend.audio_tap().unwrap();
        let mut samples = Vec::new();
        let deadline = Instant::now() + WAIT;
        loop {
            match tap.next_audio() {
                Some(AudioEvent::Block(block)) => {
                    samples.extend_from_slice(&block.samples);
                    tap.recycle_audio(block);
                }
                Some(AudioEvent::End) => return samples,
                Some(AudioEvent::Failed(why)) => panic!("{why}"),
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "{} samples came and no more: nobody fetches a picture",
                        samples.len()
                    );
                    std::thread::sleep(Duration::from_micros(500));
                }
            }
        }
    }

    /// Somebody only listens (the window is minimized, nothing asks for pictures): the sound
    /// plays to its end although far more packets of pictures pass than the thread may keep.
    /// It leaves out the pictures nobody fetched. Here four packets may wait and the film has
    /// two keyframes: nothing can follow until the next one comes, the film ends without the
    /// pictures left out, and a jump brings them back. (That the backend says it waits is
    /// seen where the sound is fetched as it plays: the session tests of the player.)
    #[test]
    fn the_sound_plays_on_when_nobody_fetches_pictures() {
        let file = film("backend-listen");
        let wanted = reference(&file);
        let mut options = backend_options();
        options.sound = true;
        options.held_pictures = 4;
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        assert!(!backend.waits_for_keyframe());
        let samples = listened(&backend);
        let frames = samples.len() / 2;
        assert!(
            frames.abs_diff(wanted.len() / 2) <= 2_048,
            "{frames} frames of AAC for 1.5 s"
        );
        let unfetched = backend.pipeline_stats().unfetched;
        assert!(unfetched > 0);
        assert!(!backend.waits_for_keyframe(), "the file is at its end");

        // Back at the window: the film ends, with the pictures that were not left out.
        let rest = play(&mut backend, false);
        assert_eq!(rest.failed, None);
        assert_eq!(rest.pictures as u64 + unfetched, PICTURES as u64);
        // A jump, and every picture from there is shown.
        backend
            .seek(Timestamp::from_millis(0), takt_backend::SeekMode::Exact)
            .unwrap();
        assert!(!backend.waits_for_keyframe());
        assert_eq!(play(&mut backend, true).pictures, PICTURES);
    }

    /// The same with a film that has a keyframe every 30 pictures, more often than what may
    /// wait: the pictures go on from the last keyframe the thread passed, without a jump.
    #[test]
    fn pictures_go_on_from_a_keyframe_after_nobody_fetched_them() {
        // 180 pictures in six seconds, FLAC next to them.
        let file = repository_clip("sync-flash-click.mkv");
        let mut options = backend_options();
        options.sound = true;
        options.held_pictures = 40;
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        let samples = listened(&backend);
        assert_eq!(samples.len() / 2, 288_000, "six seconds of sound");
        assert!(
            !backend.waits_for_keyframe(),
            "a keyframe is among the 40 that wait"
        );
        let unfetched = backend.pipeline_stats().unfetched;
        assert!(unfetched > 0);

        // Back at the window: what was decoded before, then the pictures from a keyframe on,
        // to the end; fewer than the film has, and no jump was needed.
        let played = play(&mut backend, false);
        assert_eq!(played.failed, None);
        assert!(played.pictures > 0, "no picture after the wait");
        assert_eq!(
            played.pictures as u64 + backend.pipeline_stats().unfetched,
            180,
            "every picture was shown or left out"
        );
        assert_eq!(backend.pipeline_stats().unfetched, unfetched);
    }

    /// Films with open groups of pictures (HEVC: every keyframe but the first is a CRA picture;
    /// H.264: an I picture with a recovery point), where the pictures that follow a keyframe
    /// in the file but come before it in time refer to the group before. After groups were
    /// left out, those pictures have nothing to refer to: none of them may be shown wrong. The
    /// grey of a picture of these clips is its number modulo 23 (scripts/make-open-gop-clips.py),
    /// which a picture built from another group does not have.
    #[test]
    fn pictures_after_groups_left_out_are_whole_with_open_groups() {
        for name in ["open-gop-hevc.mkv", "open-gop-h264.mkv"] {
            // 180 pictures in six seconds, a keyframe every 30, silence next to them.
            let file = repository_clip(name);
            let mut options = backend_options();
            options.sound = true;
            options.held_pictures = 40;
            let mut backend = SoftwareBackend::new(options);
            backend.open(&Source::file(&file)).unwrap();
            let samples = listened(&backend);
            assert_eq!(samples.len() / 2, 288_000, "{name}: six seconds of sound");
            let unfetched = backend.pipeline_stats().unfetched;
            assert!(unfetched > 30, "{name}: no group was left out");

            // (number of the picture, its largest distance from the grey it was written with)
            let mut seen = Vec::new();
            let deadline = Instant::now() + WAIT;
            while !backend.is_eof() {
                assert!(Instant::now() < deadline, "{name}: no end in {WAIT:?}");
                let Some(frame) = backend.next_frame(&Late).unwrap() else {
                    std::thread::sleep(Duration::from_micros(200));
                    continue;
                };
                let picture = frame.get();
                let millis = picture
                    .meta()
                    .pts
                    .rescale(Rational::MILLIS)
                    .unwrap()
                    .ticks();
                let number = (millis * 30 + 500) / 1000;
                // Written as full-range grey, kept as limited-range luma.
                let wanted = 16 + ((16 + (number % 23) * 9) * 219 + 127) / 255;
                let luma = picture.plane(0).unwrap();
                let row = picture.row_bytes(0).unwrap();
                let stride = picture.stride(0).unwrap();
                let worst = luma
                    .chunks(stride)
                    .flat_map(|line| &line[..row])
                    .map(|&value| (i64::from(value) - wanted).abs())
                    .max()
                    .unwrap();
                seen.push((number, worst));
            }
            let stats = backend.pipeline_stats();
            assert_eq!(stats.unfetched, unfetched, "{name}");
            assert!(
                seen.iter().any(|(number, _)| *number >= 60),
                "{name}: no picture from a later group: {seen:?}"
            );
            assert!(
                seen.windows(2).all(|pair| pair[0].0 < pair[1].0),
                "{name}: the pictures are not in their order: {seen:?}"
            );
            let wrong: Vec<_> = seen.iter().filter(|(_, worst)| *worst > 3).collect();
            assert!(
                wrong.is_empty(),
                "{name}: pictures that are not what the file holds (number, distance in grey): \
                 {wrong:?} of {seen:?}; {} packets, {} frames",
                stats.decode.packets,
                stats.decode.frames
            );
            println!(
                "{name}: {} packets to the decoder, {} frames from it, {} errors, shown {:?}",
                stats.decode.packets,
                stats.decode.frames,
                stats.decode.errors,
                seen.iter().map(|(number, _)| *number).collect::<Vec<_>>()
            );
        }
    }

    /// A tap hands out the sound of the file on another thread, the same blocks the backend
    /// would, and nothing once the file is closed (which does not wait for the tap).
    #[test]
    fn a_tap_hands_out_the_sound_on_another_thread() {
        let file = film("backend-tap");
        let wanted = reference(&file);
        let mut options = backend_options();
        options.sound = true;
        let mut backend = SoftwareBackend::new(options);
        assert!(backend.audio_tap().is_none(), "no file, no tap");
        backend.open(&Source::file(&file)).unwrap();
        let tap = backend.audio_tap().unwrap();
        let fetch = {
            let tap = tap.clone();
            std::thread::spawn(move || {
                let mut frames = 0;
                let asked = Instant::now();
                loop {
                    match tap.next_audio() {
                        Some(takt_decode::AudioEvent::Block(block)) => {
                            frames += block.samples.len() / usize::from(block.channels);
                            tap.recycle_audio(block);
                        }
                        Some(takt_decode::AudioEvent::End) => return Ok(frames),
                        Some(takt_decode::AudioEvent::Failed(why)) => return Err(why),
                        None => std::thread::sleep(Duration::from_millis(2)),
                    }
                    if asked.elapsed() > Duration::from_secs(30) {
                        return Err("no end of the sound in 30 s".to_owned());
                    }
                }
            })
        };
        // The pictures on this thread, as a player shows them.
        let clock = Late;
        let asked = Instant::now();
        while !backend.is_eof() {
            assert!(asked.elapsed() < Duration::from_secs(30));
            if backend.next_frame(&clock).unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let frames = fetch.join().unwrap().unwrap();
        assert!(
            frames.abs_diff(wanted.len() / 2) <= 2_048,
            "{frames} frames of AAC for 1.5 s"
        );
        // Closed with the tap alive: the close returns, the tap is empty.
        drop(backend);
        assert!(tap.next_audio().is_none());
    }

    /// The sound does not wait for the pictures: with no picture fetched, the decoder of the
    /// pictures is full after a few packets, and the thread reads on for the sound.
    #[test]
    fn the_thread_reads_on_for_sound_that_lies_behind_the_pictures() {
        let file = film("backend-ahead");
        let wanted = reference(&file);
        let mut backend = SoftwareBackend::new(backend_options());
        backend.open(&Source::file(&file)).unwrap();
        let index = backend.audio_tracks()[0].index;
        backend.select_audio(Some(index)).unwrap();
        // The thread has read ahead since the open, and a track picked afterwards has lost that
        // (`select_audio`): the jump brings both back to the start.
        backend
            .seek(Timestamp::from_millis(0), takt_backend::SeekMode::Exact)
            .unwrap();
        let mut samples = Vec::new();
        let deadline = Instant::now() + WAIT;
        loop {
            match backend.next_audio() {
                Some(AudioEvent::Block(block)) => {
                    samples.extend_from_slice(&block.samples);
                    backend.recycle_audio(block);
                }
                Some(AudioEvent::End) => break,
                Some(AudioEvent::Failed(why)) => panic!("{why}"),
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "{} of {} samples without a picture fetched",
                        samples.len(),
                        wanted.len()
                    );
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        }
        same(&samples, &wanted, "the sound without its pictures");
        // The pictures it passed are all there afterwards.
        assert_eq!(play(&mut backend, false).pictures, PICTURES);
    }

    /// An audio decoder that does not start ends the sound, with its reason, and not the film.
    #[test]
    fn sound_that_fails_does_not_end_the_film() {
        let file = film("backend-fails");
        let mut options = backend_options();
        options.audio.helper = options.audio.helper.with_file_name("no-such-audio-helper");
        let mut backend = SoftwareBackend::new(options);
        backend.open(&Source::file(&file)).unwrap();
        let index = backend.default_audio().unwrap();
        backend.select_audio(Some(index)).unwrap();
        let played = play(&mut backend, true);
        assert!(played.failed.is_some(), "the reason is said");
        assert!(played.samples.is_empty());
        assert_eq!(played.pictures, PICTURES, "the film played");
        assert_eq!(backend.selected_audio(), None);
        assert!(backend.pipeline_stats().audio_error.is_some());
        assert!(backend.next_audio().is_none(), "said once");
    }

    /// Sound of packets from before a flush never comes out, and the decoder goes on after an
    /// end: drain, end, flush, the same file again.
    #[test]
    fn a_decoder_is_used_again_after_its_end() {
        let file = make("again", "pcm-s16le.mkv", 2, 48_000, &["-c:a", "pcm_s16le"]);
        let wanted = reference(&file);
        let mut run = Run::open(&file, &options());
        let (got, _) = run.rest(2, 48_000, "first pass");
        same(&got, &wanted, "first pass");
        run.seek(Timestamp::new(0, run.stream.time_base));
        let (got, first) = run.rest(2, 48_000, "second pass");
        same(&got, &wanted, "second pass");
        assert_eq!(first.unwrap().ticks(), 0);
        assert_eq!(run.decoder.close(), Some(0));
    }

    /// Bytes that are no stream of the codec: the decoder reports errors, the helper lives, and
    /// nothing that comes out is outside the bounds of a sample.
    #[test]
    fn noise_in_place_of_a_stream_is_an_error_and_no_crash() {
        let mut decoder = AudioDecoder::open(&stream("ac3"), &options()).unwrap();
        let mut state = 0x9E37_79B9_u32;
        let mut sent = 0;
        let deadline = Instant::now() + WAIT;
        let mut ended = false;
        while !ended {
            if sent < 40 && decoder.can_send() {
                let data: Vec<u8> = (0..700)
                    .map(|_| {
                        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        state.to_be_bytes()[0]
                    })
                    .collect();
                let packet = takt_demux::Packet {
                    data,
                    ..takt_demux::Packet::default()
                };
                assert_eq!(decoder.send(&packet).unwrap(), Sent::Taken);
                sent += 1;
                if sent == 40 {
                    decoder.drain().unwrap();
                }
            }
            match decoder.try_next().unwrap() {
                AudioNext::Block(block) => {
                    assert!(
                        block
                            .samples
                            .iter()
                            .all(|s| s.abs() <= audio_proto::MAX_SAMPLE)
                    );
                }
                AudioNext::End => ended = true,
                AudioNext::Idle => std::thread::sleep(Duration::from_micros(200)),
            }
            assert!(Instant::now() < deadline, "no end in {WAIT:?}");
        }
        let stats = decoder.stats();
        assert_eq!(stats.packets, 40);
        assert!(stats.errors > 0, "noise is no AC-3: {stats:?}");
        assert!(decoder.last_error().is_some());
        assert_eq!(decoder.close(), Some(0), "the helper lived through it");
    }
}
