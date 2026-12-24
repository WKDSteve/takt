// SPDX-License-Identifier: GPL-3.0-or-later
//! The parent's side of the decoder against a helper that lies.
//!
//! The helper of these tests is this very program: started with the ring argument of `takt-ipc` it
//! plays a compromised decode helper (it speaks the handshake, reads the configuration, then writes
//! what the name of the lie says: the stream's codec configuration carries it); started plainly it
//! is the test runner. That needs a `main` of its own (`harness = false` in `Cargo.toml`), because
//! the standard harness writes to stdout, which is the control pipe of a helper. No FFmpeg is
//! involved: what is tested is what the main program does with bytes of a helper it cannot trust.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use takt_backend::VideoBackend;
use takt_clock::Clock;
use takt_core::{Rational, Timestamp};
use takt_decode::proto::{
    self, Config, Configured, FrameHead, MAX_DIMENSION, WireFormat, end_tail, parse_packet,
    status_record,
};
use takt_decode::{BackendOptions, DecodeError, Decoder, Next, Options, Sent, SoftwareBackend};
use takt_demux::proto::{MediaInfo, PacketHead as DemuxPacketHead};
use takt_demux::{Packet, SideData, StreamInfo, StreamKind, VideoParams};
use takt_ipc::child::{HelperContext, RingEnd, connect};
use takt_ipc::message::kind as core_kind;
use takt_ipc::ring::RingWriter;
use takt_ipc::wire::put_u16;
use takt_ipc::{IpcError, ProtocolError};

/// The lies, by the name the stream's codec configuration carries to the helper.
const MODES: [&str; 11] = [
    "honest",
    "wrong-length",
    "stride-below-row",
    "oversize",
    "count-ahead",
    "count-backward",
    "unknown-tag",
    "frame-after-end",
    "control-chars",
    "no-record-tag-room",
    "flood",
];

/// Records of the flood: counts and nothing else, far more than one call may read.
const FLOOD: u32 = 10_000;

fn main() -> ExitCode {
    if std::env::args().any(|arg| arg.starts_with("--takt-ipc=")) {
        // The software path starts two helpers; the test program is both, told apart by the name
        // of the file it was copied to.
        return if is_demux_helper() {
            honest_demuxer()
        } else {
            lie()
        };
    }
    let cases: [(&str, fn()); 13] = [
        ("an_honest_stream_arrives", an_honest_stream_arrives as fn()),
        (
            "a_frame_of_the_wrong_length_ends_the_helper",
            a_frame_of_the_wrong_length_ends_the_helper,
        ),
        (
            "a_stride_below_the_row_ends_the_helper",
            a_stride_below_the_row_ends_the_helper,
        ),
        (
            "a_size_over_the_limit_ends_the_helper",
            a_size_over_the_limit_ends_the_helper,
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
            "an_unknown_tag_ends_the_helper",
            an_unknown_tag_ends_the_helper,
        ),
        (
            "a_frame_after_the_end_ends_the_helper",
            a_frame_after_the_end_ends_the_helper,
        ),
        (
            "a_decoder_name_with_control_characters_ends_the_helper",
            a_decoder_name_with_control_characters_ends_the_helper,
        ),
        (
            "a_record_without_room_for_its_tail_ends_the_helper",
            a_record_without_room_for_its_tail_ends_the_helper,
        ),
        (
            "the_software_backend_reports_the_lie_once_and_is_at_the_end",
            the_software_backend_reports_the_lie_once_and_is_at_the_end,
        ),
        (
            "a_helper_that_never_opens_is_ended_at_the_deadline",
            a_helper_that_never_opens_is_ended_at_the_deadline,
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

/// The picture of every record: 16 by 16 pixels, 8 bit, 4:2:0 (a plane of 256 bytes and two of 64).
const WIDTH: u32 = 16;
const HEIGHT: u32 = 16;
const PLANES: usize = 256 + 64 + 64;

fn head(serial: u32, consumed: u64) -> FrameHead {
    FrameHead {
        serial,
        consumed,
        pts: Some(0),
        width: WIDTH,
        height: HEIGHT,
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
    }
}

fn write(ring: &mut RingWriter, ctx: &HelperContext, parts: &[&[u8]]) {
    while !ring.try_write(parts).unwrap_or(true) {
        ctx.beat();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn frame(ring: &mut RingWriter, ctx: &HelperContext, head: &FrameHead, planes: &[u8]) {
    write(ring, ctx, &[planes, &head.tail()]);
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
    let Ok((mut ctx, RingEnd::Writer(mut ring))) = connect(proto::APP) else {
        return ExitCode::from(2);
    };
    let Some(configure) = wait_for(&mut ctx, proto::kind::CONFIGURE) else {
        return ExitCode::from(2);
    };
    let Ok(config) = Config::parse(&configure.payload) else {
        return ExitCode::from(2);
    };
    let mode = String::from_utf8_lossy(&config.extradata).into_owned();
    if mode == "silent" {
        return linger(ctx);
    }
    if mode == "control-chars" {
        // A name with an escape in it: the helper's own encoder would cut nothing, so the bytes are
        // written by hand.
        let mut payload = Vec::new();
        let name = b"h26\x1b[31m4";
        put_u16(&mut payload, u16::try_from(name.len()).unwrap_or(0));
        payload.extend_from_slice(name);
        let _ = ctx.send(proto::kind::CONFIGURED, configure.seq, &payload);
        return linger(ctx);
    }
    let configured = Configured {
        decoder: "h264".to_owned(),
    }
    .encode();
    let _ = ctx.send(proto::kind::CONFIGURED, configure.seq, &configured);
    // The lie follows the first packet, so that the parent has sent one.
    let Some(packet) = wait_for(&mut ctx, proto::kind::PACKET) else {
        return ExitCode::from(2);
    };
    let serial = parse_packet(&packet.payload).map_or(0, |packet| packet.head.serial);
    let planes = [128u8; PLANES];
    match mode.as_str() {
        "honest" => {
            frame(&mut ring, &ctx, &head(serial, 1), &planes);
            write(&mut ring, &ctx, &[&end_tail(serial, 1)]);
        }
        "wrong-length" => {
            // One byte short of the planes of that geometry.
            frame(&mut ring, &ctx, &head(serial, 1), &planes[..PLANES - 1]);
        }
        "stride-below-row" => {
            let lie = FrameHead {
                stride: [8, 8, 8],
                ..head(serial, 1)
            };
            frame(&mut ring, &ctx, &lie, &planes);
        }
        "oversize" => {
            let lie = FrameHead {
                width: MAX_DIMENSION + 1,
                ..head(serial, 1)
            };
            frame(&mut ring, &ctx, &lie, &planes);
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
            frame(&mut ring, &ctx, &head(serial, 1), &planes);
            write(&mut ring, &ctx, &[&status_record(serial, 0)]);
            // What follows a lie is well-formed, and must not be handed out any more.
            frame(&mut ring, &ctx, &head(serial, 1), &planes);
        }
        "unknown-tag" => {
            write(&mut ring, &ctx, &[&[0u8; 16], &[0xEE]]);
        }
        "frame-after-end" => {
            write(&mut ring, &ctx, &[&end_tail(serial, 1)]);
            frame(&mut ring, &ctx, &head(serial, 1), &planes);
        }
        "no-record-tag-room" => {
            // A frame record that is shorter than its own tail.
            write(&mut ring, &ctx, &[&[0u8; 5], &[1]]);
        }
        // "never-opens" and the rest: the handshake and then nothing.
        _ => {}
    }
    linger(ctx)
}

/// Whether this process was started as the demux helper of the software path.
fn is_demux_helper() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .is_some_and(|stem| stem.contains("demux"))
}

/// The demux helper of the software path test: an honest one with three packets of a stream whose
/// codec configuration names the lie of the decode helper.
fn honest_demuxer() -> ExitCode {
    let Ok((mut ctx, RingEnd::Writer(mut ring))) = connect(takt_demux::proto::APP) else {
        return ExitCode::from(2);
    };
    let table = MediaInfo {
        format: "matroska,webm".to_owned(),
        duration: None,
        start: None,
        streams: vec![stream("wrong-length")],
    };
    let _ = ctx.send(takt_demux::proto::kind::OPENED, 0, &table.encode());
    for n in 0..3 {
        let head = DemuxPacketHead {
            pts: Some(40 * n),
            dts: Some(40 * n),
            duration: Some(40),
            key: n == 0,
            ..DemuxPacketHead::default()
        };
        write(&mut ring, &ctx, &[b"a packet", &head.tail(0)]);
    }
    write(&mut ring, &ctx, &[&takt_demux::proto::end_tail(0, 0)]);
    linger(ctx)
}

// ---------------------------------------------------------------------------------------------
// The cases.

const PATIENT: Duration = Duration::from_secs(30);

fn stream(mode: &str) -> StreamInfo {
    StreamInfo {
        index: 0,
        kind: StreamKind::Video,
        codec: "h264".to_owned(),
        codec_tag: 0,
        time_base: Rational::lit(1, 1000),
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
        video: Some(VideoParams {
            width: WIDTH,
            height: HEIGHT,
            ..VideoParams::default()
        }),
        audio: None,
    }
}

fn packet() -> Packet {
    Packet {
        stream: 0,
        pts: Some(Timestamp::from_millis(0)),
        dts: Some(Timestamp::from_millis(0)),
        duration: Some(Timestamp::from_millis(40)),
        key: true,
        corrupt: false,
        discard: false,
        position: None,
        data: b"a packet".to_vec(),
        side_data: SideData::default(),
    }
}

fn options(open_timeout: Duration) -> Options {
    let me = std::env::current_exe().expect("own path");
    Options {
        open_timeout,
        ..Options::new(me)
    }
}

fn open(mode: &str) -> Result<Decoder, DecodeError> {
    assert!(
        MODES.contains(&mode) || mode == "silent",
        "{mode} is no lie"
    );
    Decoder::open(&stream(mode), &options(PATIENT))
}

fn gone(pid: u32) {
    // The process was ended and reaped before the error was returned; give the system a moment to
    // drop it from its table, then look.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let alive = if cfg!(windows) {
            let out = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output()
                .expect("tasklist runs");
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
        } else {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .output()
                .expect("kill runs")
                .status
                .success()
        };
        if !alive {
            return;
        }
        assert!(Instant::now() < deadline, "the lying helper still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn protocol(err: &DecodeError) -> &ProtocolError {
    let DecodeError::Helper(IpcError::Protocol(err)) = err else {
        panic!("not a protocol error: {err:?}");
    };
    err
}

/// Opens the decoder, sends one packet and reads until it fails; `pictures` good pictures may come
/// first. Checks that the helper is gone and stays the reason for everything after.
fn fails_with(mode: &str, pictures: usize, want: &ProtocolError) {
    let mut decoder = open(mode).unwrap();
    let pid = decoder.helper_pid();
    assert_eq!(decoder.send(&packet()), Ok(Sent::Taken));
    let mut seen = 0;
    let err = loop {
        match decoder.next(PATIENT) {
            Ok(Next::Frame(_)) => seen += 1,
            Ok(Next::End) => assert!(mode == "frame-after-end", "{mode}: the end came"),
            Ok(Next::Idle | Next::PoolExhausted) => panic!("{mode}: nothing came"),
            Err(err) => break err,
        }
    };
    assert_eq!(seen, pictures, "{mode}: pictures before the lie");
    assert_eq!(protocol(&err), want, "{mode}");
    gone(pid);
    // Finished for good: the same error from now on, never a picture, whatever else the helper
    // had written before it was ended.
    for _ in 0..3 {
        assert_eq!(decoder.try_next().unwrap_err(), err, "{mode}");
    }
    assert_eq!(
        decoder.next(Duration::from_millis(50)).unwrap_err(),
        err,
        "{mode}"
    );
    assert_eq!(decoder.send(&packet()).unwrap_err(), err, "{mode}");
    assert_eq!(decoder.drain().unwrap_err(), err, "{mode}");
    assert_eq!(decoder.flush().unwrap_err(), err, "{mode}");
}

fn an_honest_stream_arrives() {
    let mut decoder = open("honest").unwrap();
    assert_eq!(decoder.decoder_name(), "h264");
    assert_eq!(decoder.send(&packet()), Ok(Sent::Taken));
    let Ok(Next::Frame(decoded)) = decoder.next(PATIENT) else {
        panic!("no picture");
    };
    let meta = *decoded.frame.get().meta();
    assert_eq!((meta.width, meta.height), (WIDTH, HEIGHT));
    assert!(matches!(decoder.next(PATIENT), Ok(Next::End)));
}

fn a_frame_of_the_wrong_length_ends_the_helper() {
    fails_with(
        "wrong-length",
        0,
        &ProtocolError::Invalid("length of the planes"),
    );
}

fn a_stride_below_the_row_ends_the_helper() {
    fails_with(
        "stride-below-row",
        0,
        &ProtocolError::Invalid("stride of a frame"),
    );
}

fn a_size_over_the_limit_ends_the_helper() {
    fails_with("oversize", 0, &ProtocolError::Invalid("picture size"));
}

fn a_count_over_what_was_sent_ends_the_helper() {
    fails_with("count-ahead", 0, &ProtocolError::Invalid("packets taken"));
}

fn a_count_that_runs_backward_ends_the_helper() {
    fails_with(
        "count-backward",
        1,
        &ProtocolError::Invalid("packets taken"),
    );
}

fn an_unknown_tag_ends_the_helper() {
    fails_with("unknown-tag", 0, &ProtocolError::Invalid("record tag"));
}

fn a_frame_after_the_end_ends_the_helper() {
    fails_with(
        "frame-after-end",
        0,
        &ProtocolError::Invalid("picture after the end"),
    );
}

fn a_record_without_room_for_its_tail_ends_the_helper() {
    fails_with("no-record-tag-room", 0, &ProtocolError::Truncated);
}

fn a_decoder_name_with_control_characters_ends_the_helper() {
    let err = open("control-chars").unwrap_err();
    assert_eq!(protocol(&err), &ProtocolError::Invalid("decoder name"));
}

/// Records that say nothing are no lie, but a helper must not keep the caller with them: one call
/// reads a bounded number and returns, so a deadline of the caller holds.
fn a_flood_of_counts_does_not_keep_the_caller() {
    let mut decoder = open("flood").unwrap();
    assert_eq!(decoder.send(&packet()).unwrap(), Sent::Taken);
    // Time for the helper to write all of it: the ring holds the flood and the end behind it.
    std::thread::sleep(Duration::from_secs(2));
    let first = decoder.try_next().unwrap();
    assert!(
        matches!(first, Next::Idle),
        "one call read through the whole flood"
    );
    let mut calls = 1_u32;
    let deadline = Instant::now() + PATIENT;
    loop {
        match decoder.try_next().unwrap() {
            Next::End => break,
            Next::Idle => calls += 1,
            Next::Frame(_) | Next::PoolExhausted => panic!("the flood holds no picture"),
        }
        assert!(Instant::now() < deadline, "the end never came");
    }
    assert!(calls >= FLOOD / 256, "{calls} calls for {FLOOD} records");
    // With a deadline: back in time although nothing comes any more.
    let begun = Instant::now();
    assert!(matches!(
        decoder.next(Duration::from_millis(100)),
        Ok(Next::Idle)
    ));
    assert!(begun.elapsed() < Duration::from_secs(5));
}

fn a_helper_that_never_opens_is_ended_at_the_deadline() {
    let started = Instant::now();
    let err = Decoder::open(&stream("silent"), &options(Duration::from_millis(400))).unwrap_err();
    assert_eq!(err, DecodeError::Helper(IpcError::Timeout("answer")));
    assert!(started.elapsed() >= Duration::from_millis(400));
}

/// A clock that stands still and lets nothing be dropped.
struct Still;

impl Clock for Still {
    fn kind(&self) -> takt_clock::ClockKind {
        takt_clock::ClockKind::Timeline
    }
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(0)
    }
    fn until_nanos(&self, pts: Timestamp) -> i64 {
        pts.rescale(Rational::NANOS).map_or(0, Timestamp::ticks)
    }
    fn may_drop(&self) -> bool {
        false
    }
}

fn the_software_backend_reports_the_lie_once_and_is_at_the_end() {
    // The two helpers of the software path are copies of this program under their names.
    let dir = std::env::temp_dir().join(format!("takt-liar-{}-backend", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let me = std::env::current_exe().expect("own path");
    for name in [takt_demux::HELPER_NAME, takt_decode::HELPER_NAME] {
        let copy = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(&me, copy).expect("copy of the test program");
    }
    let source = dir.join("source.bin");
    std::fs::write(
        &source,
        b"no container: the demux helper is honest and reads nothing",
    )
    .expect("source file");
    let mut backend = SoftwareBackend::new(BackendOptions::in_dir(&dir));
    backend.open(source.to_str().expect("utf-8 path")).unwrap();
    let deadline = Instant::now() + PATIENT;
    let err = loop {
        match backend.next_frame(&Still) {
            Ok(Some(_)) => panic!("the lie was handed out"),
            Ok(None) => {
                assert!(Instant::now() < deadline, "no word of the lie");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => break err,
        }
    };
    assert!(
        err.to_string().contains("length of the planes"),
        "the reason is named: {err}"
    );
    // Said once; from then on the playback is at its end.
    for _ in 0..3 {
        assert!(matches!(backend.next_frame(&Still), Ok(None)));
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);
}
