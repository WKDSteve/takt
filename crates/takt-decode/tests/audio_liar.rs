// SPDX-License-Identifier: GPL-3.0-or-later
//! The parent's side of the audio decoder against a helper that lies.
//!
//! As in `liar.rs` for pictures, the helper of these tests is this very program: started with the
//! ring argument of `takt-ipc` it plays a compromised audio decode helper (it speaks the
//! handshake, reads the configuration, then writes what the name of the lie says: the stream's
//! codec configuration carries it); started plainly it is the test runner. That needs a `main` of
//! its own (`harness = false` in `Cargo.toml`). No FFmpeg is involved: what is tested is what the
//! main program does with bytes of a helper it cannot trust. That a helper caught lying is ended
//! as a process is the same code as for pictures and is tested there.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use takt_core::{Rational, Timestamp};
use takt_decode::audio_proto::{self, AudioConfig, AudioHead, Configured, MAX_SAMPLE};
use takt_decode::proto::{FrameHead, WireFormat, end_tail, status_record};
use takt_decode::{AudioBlock, AudioDecoder, AudioNext, AudioOptions, DecodeError, Sent};
use takt_demux::{AudioParams, Packet, SideData, StreamInfo, StreamKind};
use takt_ipc::child::{HelperContext, RingEnd, connect};
use takt_ipc::message::kind as core_kind;
use takt_ipc::ring::RingWriter;
use takt_ipc::{IpcError, ProtocolError};

fn main() -> ExitCode {
    if std::env::args().any(|arg| arg.starts_with("--takt-ipc=")) {
        return lie();
    }
    let cases: [(&str, fn()); 13] = [
        ("an_honest_stream_arrives", an_honest_stream_arrives as fn()),
        (
            "samples_that_are_no_numbers_arrive_as_silence",
            samples_that_are_no_numbers_arrive_as_silence,
        ),
        (
            "a_body_of_the_wrong_length_ends_the_helper",
            a_body_of_the_wrong_length_ends_the_helper,
        ),
        (
            "a_rate_outside_the_limits_ends_the_helper",
            a_rate_outside_the_limits_ends_the_helper,
        ),
        (
            "more_channels_than_the_protocol_has_end_the_helper",
            more_channels_than_the_protocol_has_end_the_helper,
        ),
        (
            "a_mask_that_does_not_name_the_channels_ends_the_helper",
            a_mask_that_does_not_name_the_channels_ends_the_helper,
        ),
        (
            "a_count_over_what_was_sent_ends_the_helper",
            a_count_over_what_was_sent_ends_the_helper,
        ),
        (
            "a_count_that_runs_backward_ends_the_helper",
            a_count_that_runs_backward_ends_the_helper,
        ),
        (
            "sound_after_the_end_ends_the_helper",
            sound_after_the_end_ends_the_helper,
        ),
        (
            "a_picture_in_place_of_sound_ends_the_helper",
            a_picture_in_place_of_sound_ends_the_helper,
        ),
        (
            "a_helper_that_never_opens_is_ended_at_the_deadline",
            a_helper_that_never_opens_is_ended_at_the_deadline,
        ),
        (
            "an_end_nobody_asked_for_ends_the_helper",
            an_end_nobody_asked_for_ends_the_helper,
        ),
        (
            "a_flood_of_counts_does_not_keep_the_caller",
            a_flood_of_counts_does_not_keep_the_caller,
        ),
    ];
    let filter = std::env::args().nth(1).filter(|arg| !arg.starts_with('-'));
    println!("\nrunning {} tests", cases.len());
    let mut passed = 0;
    for (name, case) in cases {
        if filter.as_ref().is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        // A failed assertion panics and ends the run with the message; that is the report.
        case();
        println!("test {name} ... ok");
        passed += 1;
    }
    println!(
        "\ntest result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
    );
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------------------------
// The lying helper.

/// Frames of every record, two channels each.
const FRAMES: u32 = 480;

/// Records of the flood: counts and nothing else, far more than one call may read.
const FLOOD: u32 = 10_000;

fn head(serial: u32, consumed: u64) -> AudioHead {
    AudioHead {
        serial,
        consumed,
        pts: Some(0),
        frames: FRAMES,
        rate: 48_000,
        channels: 2,
        channel_mask: 3,
        corrupt: false,
    }
}

/// The body of a record: `samples` times `value`.
fn body(samples: usize, value: f32) -> Vec<u8> {
    value.to_le_bytes().repeat(samples)
}

fn write(ring: &mut RingWriter, ctx: &HelperContext, parts: &[&[u8]]) {
    while !ring.try_write(parts).unwrap_or(true) {
        ctx.beat();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn sound(ring: &mut RingWriter, ctx: &HelperContext, head: &AudioHead, body: &[u8]) {
    write(ring, ctx, &[body, &head.tail()]);
}

/// Stays alive (and beating) until the parent ends it.
fn linger(mut ctx: HelperContext) -> ExitCode {
    loop {
        let _ = ctx.recv(Duration::from_millis(20));
    }
}

/// The next frame of the parent of kind `kind`, or `None` when the parent is gone.
fn wait_for(ctx: &mut HelperContext, kind: u16) -> Option<takt_ipc::frame::Frame> {
    loop {
        let frame = ctx.recv(Duration::from_millis(20))?;
        if frame.kind == kind {
            return Some(frame);
        }
        if frame.kind == core_kind::BYE {
            return None;
        }
    }
}

fn lie() -> ExitCode {
    let Ok((mut ctx, RingEnd::Writer(mut ring))) = connect(audio_proto::APP) else {
        return ExitCode::from(2);
    };
    let Some(configure) = wait_for(&mut ctx, audio_proto::kind::CONFIGURE) else {
        return ExitCode::from(2);
    };
    let Ok(config) = AudioConfig::parse(&configure.payload) else {
        return ExitCode::from(2);
    };
    let mode = String::from_utf8_lossy(&config.extradata).into_owned();
    if mode == "silent" {
        return linger(ctx);
    }
    let configured = Configured {
        decoder: "aac".to_owned(),
    }
    .encode();
    let _ = ctx.send(audio_proto::kind::CONFIGURED, configure.seq, &configured);
    // The lie follows the first packet, so that the parent has sent one.
    let Some(packet) = wait_for(&mut ctx, audio_proto::kind::PACKET) else {
        return ExitCode::from(2);
    };
    let serial = audio_proto::parse_packet(&packet.payload).map_or(0, |p| p.packet.head.serial);
    let samples = FRAMES as usize * 2;
    let good = body(samples, 0.25);
    match mode.as_str() {
        "honest" => {
            sound(&mut ring, &ctx, &head(serial, 1), &good);
            // A record without a time follows the one before.
            let next = AudioHead {
                pts: None,
                ..head(serial, 1)
            };
            sound(&mut ring, &ctx, &next, &good);
            write(&mut ring, &ctx, &[&end_tail(serial, 1)]);
        }
        "no-numbers" => {
            let mut wild = Vec::new();
            for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 0.5] {
                wild.extend_from_slice(&value.to_le_bytes().repeat(samples / 6));
            }
            sound(&mut ring, &ctx, &head(serial, 1), &wild);
            write(&mut ring, &ctx, &[&end_tail(serial, 1)]);
        }
        "wrong-length" => {
            // One sample short of what the frames and channels say.
            sound(&mut ring, &ctx, &head(serial, 1), &good[..good.len() - 4]);
        }
        "rate" => {
            let lie = AudioHead {
                rate: 1,
                ..head(serial, 1)
            };
            sound(&mut ring, &ctx, &lie, &good);
        }
        "channels" => {
            let lie = AudioHead {
                channels: 9,
                channel_mask: 0,
                ..head(serial, 1)
            };
            sound(&mut ring, &ctx, &lie, &body(FRAMES as usize * 9, 0.25));
        }
        "mask" => {
            let lie = AudioHead {
                channel_mask: 0b111,
                ..head(serial, 1)
            };
            sound(&mut ring, &ctx, &lie, &good);
        }
        "flood" => {
            // Every record is well-formed and says nothing; the end follows.
            for _ in 0..FLOOD {
                write(&mut ring, &ctx, &[&status_record(serial, 1)]);
            }
            write(&mut ring, &ctx, &[&end_tail(serial, 1)]);
        }
        "count-ahead" => {
            // Two packets taken, one sent.
            write(&mut ring, &ctx, &[&status_record(serial, 2)]);
        }
        "count-backward" => {
            sound(&mut ring, &ctx, &head(serial, 1), &good);
            write(&mut ring, &ctx, &[&status_record(serial, 0)]);
            // What follows a lie is well-formed, and must not be handed out any more.
            sound(&mut ring, &ctx, &head(serial, 1), &good);
        }
        "sound-after-end" => {
            write(&mut ring, &ctx, &[&end_tail(serial, 1)]);
            sound(&mut ring, &ctx, &head(serial, 1), &good);
        }
        "picture" => {
            // A well-formed record of the picture protocol: 16 by 16 pixels, 4:2:0.
            let picture = FrameHead {
                serial,
                consumed: 1,
                pts: Some(0),
                width: 16,
                height: 16,
                format: WireFormat::Yuv420P8,
                stride: [16, 8, 8],
                range: 1,
                primaries: 1,
                transfer: 1,
                matrix: 1,
                chroma: 0,
                hdr: takt_core::HdrMetadata::default(),
                key: true,
                corrupt: false,
            };
            write(&mut ring, &ctx, &[&[128u8; 384], &picture.tail()]);
        }
        // The handshake and then nothing.
        _ => {}
    }
    linger(ctx)
}

// ---------------------------------------------------------------------------------------------
// The cases.

const PATIENT: Duration = Duration::from_secs(30);

fn stream(mode: &str) -> StreamInfo {
    StreamInfo {
        index: 0,
        kind: StreamKind::Audio,
        codec: "aac".to_owned(),
        codec_tag: 0,
        time_base: Rational::lit(1, 48_000),
        start: None,
        duration: None,
        frames: None,
        disposition: 0,
        profile: -99,
        level: -99,
        bit_rate: None,
        // The name of the lie.
        extradata: mode.as_bytes().to_vec(),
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

fn packet() -> Packet {
    Packet {
        stream: 0,
        pts: Some(Timestamp::new(0, Rational::lit(1, 48_000))),
        dts: None,
        duration: None,
        key: true,
        corrupt: false,
        discard: false,
        position: None,
        data: b"a packet".to_vec(),
        side_data: SideData::default(),
    }
}

fn open(mode: &str, open_timeout: Duration) -> Result<AudioDecoder, DecodeError> {
    let me = std::env::current_exe().expect("own path");
    let options = AudioOptions {
        open_timeout,
        ..AudioOptions::new(me)
    };
    AudioDecoder::open(&stream(mode), &options)
}

/// The decoder of the lie `mode` after one packet was sent and its end asked for.
fn started(mode: &str) -> AudioDecoder {
    let mut decoder = undrained(mode);
    decoder.drain().expect("drained");
    decoder
}

/// The decoder of the lie `mode` after one packet was sent, and no end asked for.
fn undrained(mode: &str) -> AudioDecoder {
    let mut decoder = open(mode, PATIENT).expect("the helper opens");
    assert_eq!(decoder.decoder_name(), "aac");
    assert_eq!(decoder.send(&packet()).expect("sent"), Sent::Taken);
    decoder
}

/// What the decoder hands out until its end or its error.
fn all(decoder: &mut AudioDecoder) -> (Vec<AudioBlock>, Result<(), DecodeError>) {
    let mut blocks = Vec::new();
    let deadline = Instant::now() + PATIENT;
    loop {
        match decoder.try_next() {
            Ok(AudioNext::Block(block)) => blocks.push(block),
            Ok(AudioNext::End) => return (blocks, Ok(())),
            Ok(AudioNext::Idle) => std::thread::sleep(Duration::from_millis(1)),
            Err(err) => return (blocks, Err(err)),
        }
        assert!(Instant::now() < deadline, "neither an end nor an error");
    }
}

/// Runs the lie `mode` and checks that the parent names it `why`, hands out `good` blocks from
/// before it and nothing after it.
fn caught(mode: &str, why: &'static str, good: usize) {
    let mut decoder = started(mode);
    let (blocks, result) = all(&mut decoder);
    assert_eq!(
        result,
        Err(DecodeError::Helper(IpcError::Protocol(
            ProtocolError::Invalid(why)
        ))),
        "{mode}"
    );
    assert_eq!(blocks.len(), good, "{mode}");
    // The decoder is finished: the same error for everything, also for what would be well-formed.
    let again = decoder.try_next().expect_err("finished");
    assert!(matches!(again, DecodeError::Helper(_)), "{mode}: {again:?}");
    assert!(decoder.send(&packet()).is_err(), "{mode}");
    assert!(decoder.flush().is_err(), "{mode}");
    assert!(decoder.drain().is_err(), "{mode}");
}

fn an_honest_stream_arrives() {
    let mut decoder = started("honest");
    let (blocks, result) = all(&mut decoder);
    assert_eq!(result, Ok(()));
    assert_eq!(blocks.len(), 2);
    for (n, block) in blocks.iter().enumerate() {
        assert_eq!(
            (block.rate, block.channels, block.channel_mask),
            (48_000, 2, 3)
        );
        assert_eq!(block.frames(), FRAMES as usize);
        assert!(
            block
                .samples
                .iter()
                .all(|s| s.to_bits() == 0.25_f32.to_bits())
        );
        // The second record had no time: it follows the first by its frames.
        let pts = block.pts.expect("timed");
        assert_eq!(
            pts.ticks(),
            i64::from(FRAMES) * i64::try_from(n).unwrap_or(0)
        );
    }
    let stats = decoder.stats();
    assert_eq!((stats.packets, stats.blocks, stats.errors), (1, 2, 0));
    assert_eq!(stats.frames, u64::from(FRAMES) * 2);
}

fn samples_that_are_no_numbers_arrive_as_silence() {
    let mut decoder = started("no-numbers");
    let (blocks, result) = all(&mut decoder);
    assert_eq!(result, Ok(()));
    let samples = &blocks[0].samples;
    assert_eq!(samples.len(), FRAMES as usize * 2);
    assert!(
        samples
            .iter()
            .all(|s| s.is_finite() && s.abs() <= MAX_SAMPLE)
    );
    let part = samples.len() / 6;
    // Not a number and the infinities are silence, a number out of bounds is the bound.
    assert!(samples[..3 * part].iter().all(|s| *s == 0.0));
    assert!(
        samples[3 * part..4 * part]
            .iter()
            .all(|s| s.to_bits() == MAX_SAMPLE.to_bits())
    );
    assert!(
        samples[4 * part..5 * part]
            .iter()
            .all(|s| s.to_bits() == (-MAX_SAMPLE).to_bits())
    );
    assert!(
        samples[5 * part..]
            .iter()
            .all(|s| s.to_bits() == 0.5_f32.to_bits())
    );
}

fn a_body_of_the_wrong_length_ends_the_helper() {
    caught("wrong-length", "length of the samples", 0);
}

fn a_rate_outside_the_limits_ends_the_helper() {
    caught("rate", "sample rate", 0);
}

fn more_channels_than_the_protocol_has_end_the_helper() {
    caught("channels", "channel count", 0);
}

fn a_mask_that_does_not_name_the_channels_ends_the_helper() {
    caught("mask", "channel mask", 0);
}

fn a_count_over_what_was_sent_ends_the_helper() {
    caught("count-ahead", "packets taken", 0);
}

fn a_count_that_runs_backward_ends_the_helper() {
    caught("count-backward", "packets taken", 1);
}

fn sound_after_the_end_ends_the_helper() {
    let mut decoder = started("sound-after-end");
    // The end is handed out, the sound behind it is the lie.
    let (blocks, result) = all(&mut decoder);
    assert_eq!((blocks.len(), result), (0, Ok(())));
    let (blocks, result) = all(&mut decoder);
    assert!(blocks.is_empty());
    assert_eq!(
        result,
        Err(DecodeError::Helper(IpcError::Protocol(
            ProtocolError::Invalid("sound after the end")
        )))
    );
}

fn a_picture_in_place_of_sound_ends_the_helper() {
    caught("picture", "record tag", 0);
}

/// The end of a stream is the parent's to ask for: a helper that ends the sound by itself would
/// cut a stream that goes on.
fn an_end_nobody_asked_for_ends_the_helper() {
    let mut decoder = undrained("honest");
    let (blocks, result) = all(&mut decoder);
    assert_eq!(blocks.len(), 2, "the sound before it is good");
    assert_eq!(
        result,
        Err(DecodeError::Helper(IpcError::Protocol(
            ProtocolError::Invalid("end without a drain")
        )))
    );
}

/// Records that say nothing are no lie, but a helper must not keep the caller with them: one call
/// reads a bounded number and returns, so a deadline of the caller holds.
fn a_flood_of_counts_does_not_keep_the_caller() {
    let mut decoder = started("flood");
    // Time for the helper to write all of it: the ring holds the flood and the end behind it.
    std::thread::sleep(Duration::from_secs(2));
    let first = decoder.try_next().expect("no lie");
    assert!(
        matches!(first, AudioNext::Idle),
        "one call read through the whole flood: {first:?}"
    );
    let mut calls = 1_u32;
    let deadline = Instant::now() + PATIENT;
    loop {
        match decoder.try_next().expect("no lie") {
            AudioNext::End => break,
            AudioNext::Idle => calls += 1,
            AudioNext::Block(_) => panic!("the flood holds no sound"),
        }
        assert!(Instant::now() < deadline, "the end never came");
    }
    assert!(calls >= FLOOD / 256, "{calls} calls for {FLOOD} records");
    // With a deadline: back in time although nothing comes any more.
    let begun = Instant::now();
    let next = decoder.next(Duration::from_millis(100)).expect("no lie");
    assert!(matches!(next, AudioNext::Idle));
    assert!(begun.elapsed() < Duration::from_secs(5));
}

fn a_helper_that_never_opens_is_ended_at_the_deadline() {
    let started = Instant::now();
    let err = open("silent", Duration::from_millis(300)).expect_err("never opens");
    assert!(matches!(err, DecodeError::Helper(_)), "{err:?}");
    assert!(started.elapsed() < PATIENT, "ended at the deadline");
}
