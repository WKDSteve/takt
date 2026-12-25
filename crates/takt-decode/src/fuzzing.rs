// SPDX-License-Identifier: GPL-3.0-or-later
//! The reading side of the decoder's protocol as one function over arbitrary bytes: what the fuzz
//! target (`fuzz/fuzz_targets/decode_reader.rs`) runs.
//!
//! It lives here and not in the fuzz crate so that it is compiled, linted and run by the ordinary
//! tests (with the inputs of [`seeds`]) on every platform; the fuzz target is one call. Everything
//! the main program does with a record of the decode helper goes through it, with the same
//! [`Intake`] the real decoder uses: the head of a frame, the copy of its planes into a frame of
//! the pool, the counts of the window. The frames of the pipe and the ring itself are the business
//! of `takt_demux::fuzzing`, which feeds the same `takt-ipc`; here a record also goes through a real
//! ring once, because that is where the decoder copies the planes from. The reading side of the
//! audio decoder ([`AudioIntake`], [`audio_proto`]) goes through the same function, in entries of
//! its own.
//!
//! A panic in here is a finding. Besides "does not panic" it checks what the parsers promise:
//! nothing larger than the limits comes out, a picture lands in a frame of its own size, and the
//! pool never holds more frames than it was made for; a block of sound has the channels, the rate
//! and the length its record stated, and every sample of it is a number within bounds.

use std::sync::Arc;

use takt_core::{PixelFormat, Rational};
use takt_ipc::{Region, ring};

use crate::audio_intake::{AudioIntake, AudioTaken};
use crate::audio_proto::{self, AudioConfig, AudioHead, Skip};
use crate::intake::{Intake, Taken};
use crate::proto::{
    self, Config, Configured, FrameHead, Layout, MAX_DIMENSION, MAX_ERROR_TEXT, MAX_EXTRADATA,
    MAX_THREADS, PacketHead, WireFormat, WirePacket, end_tail, error_tail, parse_flush,
    parse_packet, status_record,
};

/// Frames of the pools the harness lets an intake make.
const POOL: usize = 2;
/// Packets the intake of the harness has sent: what a count may reach.
const SENT: u64 = 8;

/// Feeds `data` to the reading side. The first byte picks the entry: 0 one record into planar
/// frames, 1 one record into semi-planar frames, 2 a row of records (each with a `u16` length in
/// front) into one decoder, 3 the answer to a configuration, 4 what the helper reads (a
/// configuration, a packet, a flush), 5 one record that lies in a ring, from the position the next
/// byte says (so that it wraps anywhere), next to the same record as plain bytes. Sound: 6 a row
/// of records into one audio decoder, 7 what the audio helper reads (a configuration, a packet),
/// 8 one audio record that lies in a ring, as entry 5.
///
/// # Panics
/// When a parser breaks one of its promises: that is what a fuzzer is looking for.
pub fn read_untrusted(data: &[u8]) {
    let Some((&entry, rest)) = data.split_first() else {
        return;
    };
    match entry % 9 {
        0 => drop(record(&mut intake(Layout::Planar), rest)),
        1 => drop(record(&mut intake(Layout::SemiPlanar), rest)),
        2 => records(rest),
        3 => answer(rest),
        4 => requests(rest),
        5 => in_ring(rest),
        6 => audio_records(rest),
        7 => audio_requests(rest),
        _ => audio_in_ring(rest),
    }
}

fn intake(layout: Layout) -> Intake {
    let mut intake = Intake::new(Rational::lit(1, 12_800), layout, POOL);
    for _ in 0..SENT {
        intake.sent();
    }
    intake
}

/// One record into `intake`; what came out of it, for the caller to hold or drop.
fn record(intake: &mut Intake, bytes: &[u8]) -> Option<Taken> {
    let before = intake.stats();
    if !intake.ready() {
        // Every frame is out: the record stays in the ring.
        assert_eq!(intake.pool().0, POOL);
        return None;
    }
    let taken = intake.accept(bytes).ok()?;
    let after = intake.stats();
    assert!(intake.in_flight() <= SENT);
    assert!(intake.pool().0 <= POOL);
    if let Taken::Frame(decoded) = &taken {
        let frame = decoded.frame.get();
        let meta = frame.meta();
        assert!((1..=MAX_DIMENSION).contains(&meta.width));
        assert!((1..=MAX_DIMENSION).contains(&meta.height));
        assert!(matches!(
            meta.format,
            PixelFormat::Yuv420P
                | PixelFormat::Yuv420P10
                | PixelFormat::Yuv420P12
                | PixelFormat::Yuv422P
                | PixelFormat::Yuv422P10
                | PixelFormat::Yuv422P12
                | PixelFormat::Yuv444P
                | PixelFormat::Yuv444P10
                | PixelFormat::Yuv444P12
                | PixelFormat::Nv12
                | PixelFormat::P010
        ));
        // The picture came out of this record: a frame cannot be larger than what was read,
        // but for the padding of its rows and the widening of nothing (the formats keep their
        // sample size).
        let used: usize = (0..meta.format.planes())
            .map(|plane| frame.row_bytes(plane).unwrap_or(0))
            .sum();
        assert!(used <= bytes.len());
        assert_eq!(after.frames, before.frames + 1);
        // A timestamp can be compared and rescaled without a panic.
        let _ = meta.pts.rescale(Rational::NANOS);
        let _ = meta.pts.cmp(&takt_core::Timestamp::from_millis(0));
        let _ = meta.pts.format_hms();
    } else {
        assert_eq!(after.frames, before.frames);
    }
    if let Some((code, text)) = intake.last_error() {
        assert_ne!(*code, 0);
        assert!(text.len() <= MAX_ERROR_TEXT);
        assert!(!text.chars().any(char::is_control));
    }
    Some(taken)
}

/// Largest record that goes through the ring of the harness, and the ring.
const MAX_RECORD: usize = 4096;
const RING: usize = 8192;

/// One record copied out of a ring, and the same record as plain bytes: the same comes out.
fn in_ring(data: &[u8]) {
    let Some((&at, bytes)) = data.split_first() else {
        return;
    };
    let layout = if at & 1 == 0 {
        Layout::Planar
    } else {
        Layout::SemiPlanar
    };
    let region = Arc::new(Region::heap(RING));
    let Ok((mut writer, mut reader)) = ring::pair(&region, MAX_RECORD) else {
        return;
    };
    // Moves the record on, up to the end of the ring.
    let ahead = [0u8; MAX_RECORD];
    let mut out = Vec::new();
    for len in [MAX_RECORD, usize::from(at) * 16] {
        assert_eq!(writer.try_write(&[&ahead[..len]]), Ok(true));
        assert_eq!(reader.try_read(&mut out), Ok(true));
    }
    if writer.try_write(&[bytes]) != Ok(true) {
        return; // larger than a record of this ring
    }
    let Ok(Some(record)) = reader.peek() else {
        panic!("the record that was just written is not there");
    };
    let mut from_ring = intake(layout);
    let mut from_bytes = intake(layout);
    match (from_ring.accept(&record), from_bytes.accept(bytes)) {
        (Ok(Taken::Frame(a)), Ok(Taken::Frame(b))) => {
            let (a, b) = (a.frame.get(), b.frame.get());
            assert_eq!(a.meta(), b.meta());
            for plane in 0..a.meta().format.planes() {
                assert_eq!(a.plane(plane), b.plane(plane));
            }
        }
        (Ok(Taken::End), Ok(Taken::End)) | (Ok(Taken::Nothing), Ok(Taken::Nothing)) => {}
        (Err(a), Err(b)) => assert_eq!(a, b),
        (a, b) => panic!("{a:?} out of the ring, {b:?} out of plain bytes"),
    }
    assert_eq!(from_ring.last_error(), from_bytes.last_error());
    record.finish();
    assert_eq!(reader.pending(), Ok(0));
}

/// Records one after the other into one decoder, as a ring delivers them. The pictures are held
/// for a while, so the pool runs dry and frames come back in between.
fn records(mut data: &[u8]) {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    data = rest;
    let layout = if mode & 1 == 0 {
        Layout::Planar
    } else {
        Layout::SemiPlanar
    };
    let mut intake = intake(layout);
    let mut held = Vec::new();
    // A row of at most 64 records: the input is bounded, and so is the loop.
    for _ in 0..64 {
        let Some((len, rest)) = data.split_at_checked(2) else {
            return;
        };
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        let Some((bytes, rest)) = rest.split_at_checked(len) else {
            return;
        };
        data = rest;
        // A consumer that gives its frames back early, or one that holds them until none is left.
        if (mode & 2 != 0 && held.len() >= POOL) || held.len() >= 8 {
            held.clear();
        }
        if !intake.ready() {
            // The pool is empty and stays so until a frame comes back: the stall is counted once
            // however often it is looked at, and the record stays where it is.
            let stalls = intake.stats().pool_exhausted;
            assert!(!intake.ready());
            assert_eq!(intake.stats().pool_exhausted, stalls);
            held.clear();
            assert!(intake.ready(), "the frames came back");
        }
        if let Some(Taken::Frame(decoded)) = record(&mut intake, bytes) {
            held.push(decoded);
        }
        if mode & 4 != 0 {
            intake.flush();
        }
    }
}

fn answer(payload: &[u8]) {
    if let Ok(configured) = Configured::parse(payload) {
        assert!(!configured.decoder.is_empty());
        assert!(configured.decoder.bytes().all(|b| b.is_ascii_graphic()));
        assert_eq!(Configured::parse(&configured.encode()), Ok(configured));
    }
}

/// What the helper reads: it checks its parent the same way.
fn requests(payload: &[u8]) {
    if let Ok(config) = Config::parse(payload) {
        assert!(config.extradata.len() <= MAX_EXTRADATA);
        assert!(config.width <= MAX_DIMENSION && config.height <= MAX_DIMENSION);
        assert!(config.threads <= MAX_THREADS);
        assert_eq!(Config::parse(&config.encode()), Ok(config));
    }
    if let Ok(packet) = parse_packet(payload) {
        let WirePacket {
            data,
            new_extradata,
            head,
        } = packet;
        assert!(new_extradata.len() <= MAX_EXTRADATA);
        assert_eq!(
            data.len() + new_extradata.len() + proto::PACKET_TAIL,
            payload.len()
        );
        assert!(head.duration.is_none_or(|d| d >= 0));
        for time in [head.pts, head.dts].into_iter().flatten() {
            assert_ne!(time, i64::MIN);
        }
        let mut again = data.to_vec();
        again.extend_from_slice(new_extradata);
        again.extend_from_slice(&head.tail(new_extradata.len()));
        assert_eq!(parse_packet(&again), Ok(packet));
    }
    if let Ok(serial) = parse_flush(payload) {
        assert_eq!(parse_flush(&proto::flush(serial)), Ok(serial));
    }
}

fn audio_intake() -> AudioIntake {
    let mut intake = AudioIntake::new(Rational::lit(1, 48_000));
    for _ in 0..SENT {
        intake.sent();
    }
    // An end is asked for, so that end records are more than a lie to the harness.
    intake.drained();
    intake
}

/// One record into `intake`; what came out of it.
fn audio_record(intake: &mut AudioIntake, bytes: &[u8]) -> Option<AudioTaken> {
    let before = intake.stats();
    let taken = intake.accept(bytes).ok()?;
    let after = intake.stats();
    assert!(intake.in_flight() <= SENT);
    if let AudioTaken::Block(block) = &taken {
        let channels = usize::from(block.channels);
        assert!((1..=audio_proto::MAX_CHANNELS).contains(&u32::from(block.channels)));
        assert!((audio_proto::MIN_RATE..=audio_proto::MAX_RATE).contains(&block.rate));
        assert!(
            block.channel_mask == 0 || block.channel_mask.count_ones() == u32::from(block.channels)
        );
        let frames = block.frames();
        assert!((1..=audio_proto::MAX_FRAMES as usize).contains(&frames));
        assert_eq!(block.samples.len(), frames * channels);
        // The sound came out of this record: a block cannot hold more than was read.
        assert!(block.samples.len() * 4 + audio_proto::AUDIO_TAIL <= bytes.len());
        assert!(
            block
                .samples
                .iter()
                .all(|s| s.is_finite() && s.abs() <= audio_proto::MAX_SAMPLE)
        );
        assert_eq!(after.blocks, before.blocks + 1);
        assert_eq!(after.frames, before.frames + frames as u64);
        // A timestamp can be compared and rescaled without a panic.
        if let Some(pts) = block.pts {
            let _ = pts.rescale(Rational::NANOS);
            let _ = pts.cmp(&takt_core::Timestamp::from_millis(0));
            let _ = pts.format_hms();
        }
    } else {
        assert_eq!(after.blocks, before.blocks);
        assert_eq!(after.frames, before.frames);
    }
    assert!(after.skipped_frames >= before.skipped_frames);
    if let Some((code, text)) = intake.last_error() {
        assert_ne!(*code, 0);
        assert!(text.len() <= MAX_ERROR_TEXT);
        assert!(!text.chars().any(char::is_control));
    }
    Some(taken)
}

/// Audio records one after the other into one decoder, as a ring delivers them: with a target of
/// a jump to cut at, with flushes in between, with blocks given back or held.
fn audio_records(mut data: &[u8]) {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    data = rest;
    let mut intake = audio_intake();
    if mode & 2 != 0 {
        intake.skip_before(Some(i64::from(mode) * 16));
    }
    let mut held = Vec::new();
    // A row of at most 64 records: the input is bounded, and so is the loop.
    for _ in 0..64 {
        let Some((len, rest)) = data.split_at_checked(2) else {
            return;
        };
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        let Some((bytes, rest)) = rest.split_at_checked(len) else {
            return;
        };
        data = rest;
        if let Some(AudioTaken::Block(block)) = audio_record(&mut intake, bytes) {
            if mode & 1 == 0 {
                intake.recycle(block);
            } else {
                held.push(block);
                if held.len() > 4 {
                    held.clear();
                }
            }
        }
        if mode & 4 != 0 {
            intake.flush();
        }
    }
}

/// What the audio helper reads: it checks its parent the same way.
fn audio_requests(payload: &[u8]) {
    if let Ok(config) = AudioConfig::parse(payload) {
        assert!(config.extradata.len() <= MAX_EXTRADATA);
        assert!(config.channels <= audio_proto::MAX_CHANNELS);
        assert!(config.sample_rate <= audio_proto::MAX_RATE);
        assert!(config.time_base.0 >= 1 && config.time_base.1 >= 1);
        assert_eq!(AudioConfig::parse(&config.encode()), Ok(config));
    }
    if let Ok(packet) = audio_proto::parse_packet(payload) {
        let WirePacket {
            data,
            new_extradata,
            head,
        } = packet.packet;
        assert!(new_extradata.len() <= MAX_EXTRADATA);
        assert!(packet.skip.start <= audio_proto::MAX_SKIP);
        assert!(packet.skip.end <= audio_proto::MAX_SKIP);
        assert_eq!(
            data.len() + new_extradata.len() + proto::PACKET_TAIL + audio_proto::SKIP_TAIL,
            payload.len()
        );
        let mut again = data.to_vec();
        again.extend_from_slice(new_extradata);
        again.extend_from_slice(&head.tail(new_extradata.len()));
        again.extend_from_slice(&audio_proto::skip_tail(packet.skip));
        assert_eq!(audio_proto::parse_packet(&again), Ok(packet));
    }
}

/// One audio record copied out of a ring, and the same record as plain bytes: the same comes out.
fn audio_in_ring(data: &[u8]) {
    let Some((&at, bytes)) = data.split_first() else {
        return;
    };
    let region = Arc::new(Region::heap(RING));
    let Ok((mut writer, mut reader)) = ring::pair(&region, MAX_RECORD) else {
        return;
    };
    // Moves the record on, up to the end of the ring.
    let ahead = [0u8; MAX_RECORD];
    let mut out = Vec::new();
    for len in [MAX_RECORD, usize::from(at) * 16] {
        assert_eq!(writer.try_write(&[&ahead[..len]]), Ok(true));
        assert_eq!(reader.try_read(&mut out), Ok(true));
    }
    if writer.try_write(&[bytes]) != Ok(true) {
        return; // larger than a record of this ring
    }
    let Ok(Some(record)) = reader.peek() else {
        panic!("the record that was just written is not there");
    };
    let mut from_ring = audio_intake();
    let mut from_bytes = audio_intake();
    if at & 1 != 0 {
        from_ring.skip_before(Some(i64::from(at)));
        from_bytes.skip_before(Some(i64::from(at)));
    }
    assert_eq!(from_ring.accept(&record), from_bytes.accept(bytes));
    assert_eq!(from_ring.last_error(), from_bytes.last_error());
    assert_eq!(from_ring.stats(), from_bytes.stats());
    record.finish();
    assert_eq!(reader.pending(), Ok(0));
}

/// An audio record of `frames` stereo frames at 48 kHz whose samples count up; with a time when
/// `pts` gives one.
#[must_use]
pub fn sample_audio(serial: u32, consumed: u64, pts: Option<i64>, frames: u16) -> Vec<u8> {
    let head = AudioHead {
        serial,
        consumed,
        pts,
        frames: u32::from(frames),
        rate: 48_000,
        channels: 2,
        channel_mask: 0b11,
        corrupt: false,
    };
    let mut record = Vec::with_capacity(head.body_len() + audio_proto::AUDIO_TAIL);
    for frame in 0..frames {
        let sample = f32::from(frame) / 65_536.0;
        record.extend_from_slice(&sample.to_le_bytes());
        record.extend_from_slice(&(-sample).to_le_bytes());
    }
    record.extend_from_slice(&head.tail());
    record
}

/// A frame record of a small picture whose samples count up.
#[must_use]
pub fn sample_frame(format: WireFormat, serial: u32, consumed: u64) -> Vec<u8> {
    let (width, height) = (6, 4);
    let mut head = FrameHead {
        serial,
        consumed,
        pts: Some(512 * i64::try_from(consumed).unwrap_or(0)),
        width,
        height,
        format,
        stride: [0; 3],
        range: 1,
        primaries: 1,
        transfer: 1,
        matrix: 1,
        chroma: 3,
        hdr: takt_core::HdrMetadata {
            mastering_max: 10_000_000,
            mastering_min: 50,
            max_cll: 900,
            max_fall: 200,
        },
        key: consumed == 1,
        corrupt: false,
    };
    // A few bytes of padding behind every row, as a decoder leaves them.
    head.stride = [0, 1, 2].map(|plane| {
        let (row, _) = format.plane(plane, width, height);
        u32::try_from(row + 2).unwrap_or(u32::MAX)
    });
    let mut record: Vec<u8> = (0..head.body_len())
        .map(|at| u8::try_from(at % 251).unwrap_or(0))
        .collect();
    record.extend_from_slice(&head.tail());
    record
}

/// Well-formed inputs for [`read_untrusted`], one per entry and message: where a fuzzer starts.
/// Each is a name and the bytes.
#[must_use]
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let with = |entry: u8, bytes: &[u8]| {
        let mut out = vec![entry];
        out.extend_from_slice(bytes);
        out
    };
    let mut error = b"Invalid data found when processing input".to_vec();
    error.extend_from_slice(&error_tail(0, 2, -1_094_995_529));

    // A row as a decoder writes it: pictures, a count, an error, a flush, pictures again, the end.
    let mut row = vec![2u8, 2];
    let mut push = |record: &[u8]| {
        row.extend_from_slice(&u16::try_from(record.len()).unwrap_or(0).to_le_bytes());
        row.extend_from_slice(record);
    };
    push(&sample_frame(WireFormat::Yuv420P8, 0, 1));
    push(&status_record(0, 2));
    push(&error);
    push(&sample_frame(WireFormat::Yuv420P8, 0, 3));
    push(&sample_frame(WireFormat::Yuv420P10, 0, 4));
    push(&sample_frame(WireFormat::Yuv444P8, 0, 5));
    push(&end_tail(0, 5));

    let config = Config {
        codec: "h264".to_owned(),
        extradata: vec![1, 100, 0, 10, 255, 225, 0, 0],
        width: 1920,
        height: 1080,
        profile: 100,
        level: 40,
        threads: 0,
    };
    let head = PacketHead {
        serial: 1,
        pts: Some(1024),
        dts: Some(512),
        duration: Some(512),
        key: true,
        corrupt: false,
        discard: false,
    };
    let mut packet = b"compressed data".to_vec();
    packet.extend_from_slice(&head.tail(0));
    let mut changing = b"compressed data".to_vec();
    changing.extend_from_slice(&[1, 100, 0, 10]);
    changing.extend_from_slice(&head.tail(4));
    let configured = Configured {
        decoder: "libdav1d".to_owned(),
    };

    // Sound as a decoder writes it: a block with a time, one that follows it, a count, an error,
    // more sound, the end. Once as it comes, once cut at the target of a jump 1 ms in, held.
    let audio_row = |mode: u8| {
        let mut row = vec![6u8, mode];
        let mut push = |record: &[u8]| {
            row.extend_from_slice(&u16::try_from(record.len()).unwrap_or(0).to_le_bytes());
            row.extend_from_slice(record);
        };
        push(&sample_audio(0, 1, Some(0), 96));
        push(&sample_audio(0, 1, None, 96));
        push(&status_record(0, 2));
        push(&error);
        push(&sample_audio(0, 3, Some(192), 48));
        push(&end_tail(0, 3));
        row
    };
    let audio_config = AudioConfig {
        codec: "aac".to_owned(),
        extradata: vec![0x11, 0x90],
        sample_rate: 48_000,
        channels: 2,
        channel_mask: 0b11,
        bits_per_coded_sample: 0,
        block_align: 0,
        time_base: (1, 48_000),
    };
    let audio_packet = audio_proto::packet_payload(
        b"compressed sound",
        &head,
        Skip {
            start: 1024,
            end: 0,
        },
    );
    let mut all = vec![
        (
            "frame-planar",
            with(0, &sample_frame(WireFormat::Yuv420P8, 0, 1)),
        ),
        (
            "frame-planar-10",
            with(0, &sample_frame(WireFormat::Yuv420P10, 0, 1)),
        ),
        (
            "frame-nv12",
            with(1, &sample_frame(WireFormat::Yuv420P8, 0, 1)),
        ),
        (
            "frame-p010",
            with(1, &sample_frame(WireFormat::Yuv420P10, 0, 1)),
        ),
        (
            "frame-444",
            with(1, &sample_frame(WireFormat::Yuv444P8, 0, 1)),
        ),
        ("status", with(0, &status_record(0, 3))),
        ("end", with(0, &end_tail(0, 3))),
        ("error", with(0, &error)),
        ("row", row),
        ("configured", with(3, &configured.encode())),
        ("config", with(4, &config.encode())),
        ("packet", with(4, &packet)),
        ("flush", with(4, &proto::flush(7))),
        // Their heads lie 16 and 32 bytes before the end of the ring: the planes wrap.
        ("ring-planar", {
            let mut out = vec![5, 254];
            out.extend_from_slice(&sample_frame(WireFormat::Yuv444P8, 0, 1));
            out
        }),
        ("ring-p010", {
            let mut out = vec![5, 253];
            out.extend_from_slice(&sample_frame(WireFormat::Yuv420P10, 0, 1));
            out
        }),
        ("packet-new-extradata", with(4, &changing)),
    ];
    all.extend([
        ("audio-row", audio_row(0)),
        ("audio-row-jump", audio_row(3)),
        ("audio-config", with(7, &audio_config.encode())),
        ("audio-packet", with(7, &audio_packet)),
        // Its head lies 16 bytes before the end of the ring: the samples wrap.
        ("audio-ring", {
            let mut out = vec![8, 254];
            out.extend_from_slice(&sample_audio(0, 1, Some(-48), 300));
            out
        }),
        ("audio-ring-jump", {
            let mut out = vec![8, 253];
            out.extend_from_slice(&sample_audio(0, 1, Some(200), 300));
            out
        }),
        (
            "frame-422-12",
            with(1, &sample_frame(WireFormat::Yuv422P12, 0, 1)),
        ),
        ("format-uncarried", {
            let mut out = b"gray".to_vec();
            out.extend_from_slice(&error_tail(0, 1, crate::proto::UNCARRIED_FORMAT));
            with(0, &out)
        }),
    ]);
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Record, parse_record};

    #[test]
    fn the_seeds_are_read_and_accepted() {
        let seeds = seeds();
        assert_eq!(seeds.len(), 24);
        for (name, bytes) in &seeds {
            assert!(bytes.len() > 1, "{name}");
            read_untrusted(bytes);
        }
        // The seeds really are well-formed: the parsers take them, they are not merely survived.
        for (name, bytes) in &seeds[..5] {
            let mut intake = intake(Layout::Planar);
            assert!(
                matches!(record(&mut intake, &bytes[1..]), Some(Taken::Frame(_))),
                "{name}"
            );
        }
        for (name, bytes) in &seeds[5..8] {
            assert!(parse_record(&bytes[1..]).is_ok(), "{name}");
        }
        assert!(matches!(
            parse_record(&seeds[7].1[1..]),
            Ok((_, _, Record::Error(..)))
        ));
        assert!(Configured::parse(&seeds[9].1[1..]).is_ok());
        assert!(Config::parse(&seeds[10].1[1..]).is_ok());
        assert!(parse_packet(&seeds[11].1[1..]).is_ok());
        let changing = parse_packet(&seeds[15].1[1..]).unwrap();
        assert_eq!(changing.new_extradata, [1, 100, 0, 10]);
        assert_eq!(parse_flush(&seeds[12].1[1..]), Ok(7));
        assert!(AudioConfig::parse(&seeds[18].1[1..]).is_ok());
        let packet = audio_proto::parse_packet(&seeds[19].1[1..]).unwrap();
        assert_eq!((packet.skip.start, packet.packet.data.len()), (1024, 16));
        let mut wide = intake(Layout::SemiPlanar);
        assert_eq!(seeds[22].0, "frame-422-12");
        let Some(Taken::Frame(picture)) = record(&mut wide, &seeds[22].1[1..]) else {
            panic!("no picture");
        };
        assert_eq!(picture.frame.get().meta().format, PixelFormat::Yuv422P12);
        let mut gray = intake(Layout::Planar);
        assert!(record(&mut gray, &seeds[23].1[1..]).is_some());
        assert_eq!(gray.uncarried_format(), Some("gray"));
        for (name, bytes) in &seeds[20..22] {
            let mut intake = audio_intake();
            assert!(
                matches!(
                    audio_record(&mut intake, &bytes[2..]),
                    Some(AudioTaken::Block(_))
                ),
                "{name}"
            );
        }
    }

    /// The records of a row seed, one after the other.
    fn rows(row: &[u8]) -> Vec<&[u8]> {
        let mut data = &row[2..];
        let mut records = Vec::new();
        while let Some((len, rest)) = data.split_at_checked(2) {
            let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
            let (bytes, rest) = rest.split_at(len);
            records.push(bytes);
            data = rest;
        }
        records
    }

    #[test]
    fn the_row_of_audio_records_is_taken_whole_and_cut_at_a_jump() {
        let seeds = seeds();
        let mut intake = audio_intake();
        let taken: Vec<_> = rows(&seeds[16].1)
            .into_iter()
            .map(|bytes| audio_record(&mut intake, bytes).unwrap())
            .collect();
        assert_eq!(taken.len(), 6);
        let stats = intake.stats();
        assert_eq!((stats.blocks, stats.frames, stats.errors), (3, 240, 1));
        assert_eq!(taken[5], AudioTaken::End);
        let AudioTaken::Block(second) = &taken[1] else {
            panic!("no sound: {:?}", taken[1]);
        };
        assert_eq!(second.pts.unwrap().ticks(), 96, "it follows the first");

        // The jump seed cuts at tick 48 (mode 3) and holds its blocks; the same row cut at
        // tick 120, inside the second block.
        assert_eq!(seeds[17].1[1], 3);
        let mut intake = audio_intake();
        intake.skip_before(Some(120));
        let frames: Vec<_> = rows(&seeds[17].1)
            .into_iter()
            .filter_map(|bytes| match audio_record(&mut intake, bytes) {
                Some(AudioTaken::Block(block)) => {
                    Some((block.pts.unwrap().ticks(), block.frames()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(frames, [(120, 72), (192, 48)]);
        assert_eq!(intake.stats().skipped_frames, 120);
        read_untrusted(&seeds[17].1);
    }

    #[test]
    fn the_row_of_records_fills_and_empties_the_pool() {
        // The row seed: seven records, four of them pictures in three different formats, each of
        // which makes a pool of its own.
        let row = &seeds()[8].1;
        let mut intake = intake(Layout::SemiPlanar);
        let mut data = &row[2..];
        let mut frames = 0;
        while let Some((len, rest)) = data.split_at_checked(2) {
            let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
            let (bytes, rest) = rest.split_at(len);
            data = rest;
            if let Some(Taken::Frame(_)) = record(&mut intake, bytes) {
                frames += 1;
            }
        }
        assert_eq!(frames, 4);
        assert_eq!(intake.stats().errors, 1);
        assert_eq!(intake.stats().pools, 3);
        assert_eq!(intake.in_flight(), SENT - 5);
    }

    #[test]
    fn every_cut_and_every_flipped_byte_of_a_seed_is_survived() {
        for (_name, bytes) in seeds() {
            for cut in 0..bytes.len() {
                read_untrusted(&bytes[..cut]);
            }
            for at in 0..bytes.len() {
                for flip in [0x01, 0x80, 0xFF] {
                    let mut damaged = bytes.clone();
                    damaged[at] ^= flip;
                    read_untrusted(&damaged);
                }
            }
        }
    }

    #[test]
    fn a_seed_can_be_written_out_for_the_fuzzer() {
        // `TAKT_FUZZ_SEEDS_DECODE=<dir>` writes the corpus the fuzz run starts from
        // (fuzz/README.md).
        let Some(dir) = std::env::var_os("TAKT_FUZZ_SEEDS_DECODE") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in seeds() {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }
}
