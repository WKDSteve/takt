// SPDX-License-Identifier: GPL-3.0-or-later
//! What the main program does with a record of the audio decode helper: check it, count it, and
//! copy its samples into a block of its own.
//!
//! [`AudioIntake`] is the counterpart of [`crate::intake::Intake`] for sound and follows the same
//! rules: it holds no process and no shared memory, so the tests and the fuzz harness
//! ([`crate::fuzzing`]) run exactly the code that reads the bytes of a real helper; the end of a
//! record is copied out once and checked as that copy; no byte is read a second time.
//!
//! # Blocks
//!
//! A record becomes an [`AudioBlock`]: interleaved `f32`, each sample through
//! [`audio_proto::tame_sample`]. The memory of a block comes from a small store the caller fills
//! again with [`AudioIntake::recycle`], so a stream that plays allocates nothing per record.
//!
//! # Time
//!
//! Every block gets the time of its first frame where one can be known: the time the decoder gave
//! it, or, for a record without one, the end of the block before it (a decoder cuts long blocks,
//! and some packets come without a time). The count is in frames from the last time the decoder
//! gave, so it does not drift.
//!
//! # The target of a jump
//!
//! A decoder starts before the target of a jump (at a packet it can start with, earlier still for
//! a codec that needs a run-up). [`AudioIntake::skip_before`] cuts that off: blocks that end before
//! the target are counted and dropped, the block that holds it loses its frames in front of it.
//! The cut is as exact as the time of the block, which is a whole number of ticks: to the sample
//! where a tick is a sample (MP4), within a millisecond where the container counts in those
//! (Matroska; 48 frames at 48 kHz).

use takt_core::{Rational, Timestamp};
use takt_ipc::ProtocolError;

use crate::audio_proto::{self, AUDIO_TAIL, AudioEnding, AudioHead, MAX_TAIL, parse_ending};
use crate::intake::Source;
use crate::proto::error_text;

/// Blocks of memory the intake keeps for reuse at most.
const SPARE_BLOCKS: usize = 16;
/// Bytes of a record copied in one go.
const CHUNK: usize = 4096;

/// The counters of an audio decoder. Numbers only, cheap to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioStats {
    /// Packets sent to the helper.
    pub packets: u64,
    /// Blocks handed on.
    pub blocks: u64,
    /// Frames in those blocks.
    pub frames: u64,
    /// Packets the decoder could not decode (the stream went on).
    pub errors: u64,
    /// Records from before a flush that were thrown away.
    pub stale: u64,
    /// Frames from before the target of a jump that were thrown away
    /// ([`AudioIntake::skip_before`]).
    pub skipped_frames: u64,
}

/// A block of decoded sound.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioBlock {
    /// The time of its first frame in the time base of the stream, when it is known.
    pub pts: Option<Timestamp>,
    /// Samples per second.
    pub rate: u32,
    /// Channels of a frame: 1 to 8.
    pub channels: u8,
    /// Which speakers, in the order of the channels (ascending bits); 0 when the decoder names
    /// none.
    pub channel_mask: u64,
    /// The decoder marks the block as damaged.
    pub corrupt: bool,
    /// The frames, interleaved: `frames * channels` samples, none of them outside
    /// [`audio_proto::MAX_SAMPLE`], none of them not a number.
    pub samples: Vec<f32>,
}

impl AudioBlock {
    /// Frames in the block.
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }
}

/// What a record turned out to be.
#[derive(Debug, PartialEq)]
pub enum AudioTaken {
    /// Sound.
    Block(AudioBlock),
    /// The decoder has handed out everything after a drain.
    End,
    /// Nothing to hand on: a count, an error that was counted, a record from before a flush or
    /// before the target of a jump.
    Nothing,
}

/// Where the next record without a time of its own starts: `frames` frames at `rate` after the
/// time `ticks`.
#[derive(Debug, Clone, Copy)]
struct Run {
    ticks: i64,
    rate: u32,
    frames: u64,
}

/// The rules of the reading side of an audio decoder.
#[derive(Debug)]
pub struct AudioIntake {
    time_base: Rational,
    serial: u32,
    /// The packets taken as the end record of this serial counted them, once it has come.
    ended: Option<u64>,
    /// Drains asked for in this serial whose end has not come yet.
    drains: u32,
    sent: u64,
    consumed: u64,
    /// Frames before this many ticks are counted and not handed on.
    skip_before: Option<i64>,
    run: Option<Run>,
    stats: AudioStats,
    last_error: Option<(i32, String)>,
    spare: Vec<Vec<f32>>,
}

impl AudioIntake {
    /// The rules for a stream with the time base `time_base`.
    #[must_use]
    pub fn new(time_base: Rational) -> Self {
        Self {
            time_base,
            serial: 0,
            ended: None,
            drains: 0,
            sent: 0,
            consumed: 0,
            skip_before: None,
            run: None,
            stats: AudioStats::default(),
            last_error: None,
            spare: Vec::with_capacity(SPARE_BLOCKS),
        }
    }

    /// The counters.
    #[must_use]
    pub const fn stats(&self) -> AudioStats {
        self.stats
    }

    /// The serial records must carry to be taken.
    #[must_use]
    pub const fn serial(&self) -> u32 {
        self.serial
    }

    /// Packets sent that the helper has not taken yet.
    #[must_use]
    pub const fn in_flight(&self) -> u64 {
        self.sent - self.consumed
    }

    /// Counts a packet as sent.
    pub const fn sent(&mut self) {
        self.sent += 1;
        self.stats.packets += 1;
    }

    /// Counts a drain as asked for: the helper answers each with one end record, and an end
    /// nobody asked for is a lie (it would end the sound of a stream that goes on).
    pub const fn drained(&mut self) {
        self.drains = self.drains.saturating_add(1);
    }

    /// Starts a new serial (a flush) and returns it: records of the old one are thrown away from
    /// here on, and the time starts anew. A limit of [`skip_before`](Self::skip_before) ends
    /// with it, and so does the wait for the end of a drain from before.
    pub const fn flush(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.ended = None;
        self.drains = 0;
        self.skip_before = None;
        self.run = None;
        self.serial
    }

    /// Frames before `ticks` (in the time base of the stream) are counted and thrown away: what
    /// a decoder puts out between the packet a jump landed on and the target of the jump. A block
    /// without a known time is handed on whole. `None` takes every frame again.
    pub const fn skip_before(&mut self, ticks: Option<i64>) {
        self.skip_before = ticks;
    }

    /// The last error the decoder reported for a packet: the library's number and text.
    #[must_use]
    pub fn last_error(&self) -> Option<&(i32, String)> {
        self.last_error.as_ref()
    }

    /// Gives the memory of a block back for the blocks to come.
    pub fn recycle(&mut self, block: AudioBlock) {
        if self.spare.len() < SPARE_BLOCKS {
            self.spare.push(block.samples);
        }
    }

    /// Takes one record, copying out of it what is needed and nothing twice.
    ///
    /// # Errors
    /// A [`ProtocolError`] for a record that is not the protocol or counts that cannot be: the
    /// helper has lied and is to be ended.
    pub fn accept<S: Source + ?Sized>(&mut self, record: &S) -> Result<AudioTaken, ProtocolError> {
        let mut end = [0u8; MAX_TAIL];
        let end = &mut end[..record.len().min(MAX_TAIL)];
        let before_end = record.len() - end.len();
        record.read_at(before_end, end)?;
        let (serial, consumed, ending) = parse_ending(end, record.len())?;
        // The text of an error counts as part of the check, also in a record from before a flush.
        let error = match ending {
            AudioEnding::Error { code, text_len } => {
                // What `end` does not hold of the text is read, the rest is there already.
                let mut text = vec![0u8; text_len.min(before_end)];
                record.read_at(0, &mut text)?;
                text.extend_from_slice(&end[..text_len - text.len()]);
                Some((code, error_text(&text)?))
            }
            _ => None,
        };
        // The count runs through every record, also the ones from before a flush.
        if consumed < self.consumed || consumed > self.sent {
            return Err(ProtocolError::Invalid("packets taken"));
        }
        self.consumed = consumed;
        if serial != self.serial {
            self.stats.stale += 1;
            return Ok(AudioTaken::Nothing);
        }
        match ending {
            AudioEnding::Status => Ok(AudioTaken::Nothing),
            AudioEnding::End => {
                let Some(left) = self.drains.checked_sub(1) else {
                    return Err(ProtocolError::Invalid("end without a drain"));
                };
                self.drains = left;
                self.ended = Some(consumed);
                Ok(AudioTaken::End)
            }
            AudioEnding::Error { .. } => {
                self.stats.errors += 1;
                self.last_error = error;
                Ok(AudioTaken::Nothing)
            }
            // A drained decoder has nothing more to say until it takes another packet.
            AudioEnding::Audio(_) if self.ended.is_some_and(|end| consumed <= end) => {
                Err(ProtocolError::Invalid("sound after the end"))
            }
            AudioEnding::Audio(head) => self.block(&head, record, end),
        }
    }

    /// The time of the first frame of a record: its own, or the end of the record before.
    fn time_of(&mut self, head: &AudioHead) -> Option<i64> {
        let frames = u64::from(head.frames);
        match (head.pts, &mut self.run) {
            (Some(ticks), run) => {
                *run = Some(Run {
                    ticks,
                    rate: head.rate,
                    frames,
                });
                Some(ticks)
            }
            (None, Some(run)) if run.rate == head.rate => {
                let ticks = frames_to_ticks(self.time_base, run.frames, run.rate)
                    .and_then(|offset| run.ticks.checked_add(offset));
                run.frames += frames;
                ticks
            }
            // No time yet, or the rate changed without one: nothing to count from.
            (None, run) => {
                *run = None;
                None
            }
        }
    }

    fn block<S: Source + ?Sized>(
        &mut self,
        head: &AudioHead,
        record: &S,
        end: &[u8],
    ) -> Result<AudioTaken, ProtocolError> {
        let ticks = self.time_of(head);
        let channels = usize::from(head.channels);
        let frames = head.frames as usize;
        // Frames in front of the target of a jump.
        let cut = match (self.skip_before, ticks) {
            (Some(limit), Some(ticks)) if ticks < limit => ticks_to_frames(
                self.time_base,
                i128::from(limit) - i128::from(ticks),
                head.rate,
            )
            .min(frames),
            _ => 0,
        };
        self.stats.skipped_frames += cut as u64;
        if cut == frames {
            return Ok(AudioTaken::Nothing);
        }
        let mut samples = self.spare.pop().unwrap_or_default();
        samples.clear();
        samples.resize((frames - cut) * channels, 0.0);

        // The samples, from the first frame that is kept: what lies before the copied end is
        // read in parts, the rest of the body is in `end` already.
        let body_len = head.body_len();
        let end_body = &end[..end.len() - AUDIO_TAIL];
        let from_record = body_len - end_body.len();
        let mut offset = cut * channels * 4;
        let mut written = 0;
        let mut chunk = [0u8; CHUNK];
        while offset < from_record {
            let part = &mut chunk[..(from_record - offset).min(CHUNK)];
            record.read_at(offset, part)?;
            written += audio_proto::copy_samples(part, &mut samples[written..]);
            offset += part.len();
        }
        audio_proto::copy_samples(&end_body[offset - from_record..], &mut samples[written..]);

        let pts = ticks
            .and_then(|ticks| {
                let cut = frames_to_ticks(self.time_base, cut as u64, head.rate)?;
                ticks.checked_add(cut)
            })
            .map(|ticks| Timestamp::new(ticks, self.time_base));
        self.stats.blocks += 1;
        self.stats.frames += (frames - cut) as u64;
        Ok(AudioTaken::Block(AudioBlock {
            pts,
            rate: head.rate,
            channels: head.channels,
            channel_mask: head.channel_mask,
            corrupt: head.corrupt,
            samples,
        }))
    }
}

/// `frames` frames at `rate` in ticks of `base`, rounded down; `None` when it does not fit.
fn frames_to_ticks(base: Rational, frames: u64, rate: u32) -> Option<i64> {
    // ticks = frames / rate / (num / den).
    let per_tick = i128::from(rate).checked_mul(i128::from(base.num()))?;
    let ticks = i128::from(frames).checked_mul(i128::from(base.den()))? / per_tick.max(1);
    i64::try_from(ticks).ok()
}

/// The frames at `rate` it takes to cover `ticks` (above zero) of `base`, rounded up: the first
/// frame at or after the target is the first that is kept. More than fits is all there is.
fn ticks_to_frames(base: Rational, ticks: i128, rate: u32) -> usize {
    let per_second = i128::from(base.den()).max(1);
    ticks
        .checked_mul(i128::from(base.num()))
        .and_then(|seconds| seconds.checked_mul(i128::from(rate)))
        .and_then(|frames| frames.checked_add(per_second - 1))
        .map_or(usize::MAX, |frames| {
            usize::try_from(frames / per_second).unwrap_or(usize::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{end_tail, error_tail, status_record};

    const BASE: Rational = Rational::lit(1, 1_000);

    fn head(serial: u32, consumed: u64, pts: Option<i64>, frames: u32) -> AudioHead {
        AudioHead {
            serial,
            consumed,
            pts,
            frames,
            rate: 48_000,
            channels: 2,
            channel_mask: 0b11,
            corrupt: false,
        }
    }

    /// A record whose samples count up from `first`: both channels of frame `n` are `first + n`,
    /// scaled down so that they stay below full scale.
    fn record(head: &AudioHead, first: u32) -> Vec<u8> {
        let mut record = Vec::new();
        for frame in 0..head.frames {
            for _ in 0..head.channels {
                record.extend_from_slice(&value(first + frame).to_le_bytes());
            }
        }
        record.extend_from_slice(&head.tail());
        record
    }

    fn value(n: u32) -> f32 {
        f32::from(u16::try_from(n).unwrap()) / 65_536.0
    }

    fn intake(sent: u64) -> AudioIntake {
        let mut intake = AudioIntake::new(BASE);
        for _ in 0..sent {
            intake.sent();
        }
        intake
    }

    fn block(taken: AudioTaken) -> AudioBlock {
        match taken {
            AudioTaken::Block(block) => block,
            other => panic!("no block: {other:?}"),
        }
    }

    #[test]
    fn a_record_becomes_a_block_with_its_time_and_its_samples() {
        let mut intake = intake(4);
        let head = head(0, 1, Some(-20), 480);
        let block = block(intake.accept(record(&head, 0).as_slice()).unwrap());
        assert_eq!(block.pts, Some(Timestamp::new(-20, BASE)));
        assert_eq!(
            (block.rate, block.channels, block.channel_mask),
            (48_000, 2, 0b11)
        );
        assert_eq!(block.frames(), 480);
        assert_eq!(block.samples[..4], [0.0, 0.0, value(1), value(1)]);
        assert_eq!(block.samples[958..], [value(479), value(479)]);
        assert_eq!(intake.in_flight(), 3);
        let stats = intake.stats();
        assert_eq!((stats.packets, stats.blocks, stats.frames), (4, 1, 480));
    }

    #[test]
    fn a_long_record_is_copied_whole_across_the_parts_of_the_copy() {
        // 16 384 frames of 8 channels: 524 288 bytes, far more than one part and than the end.
        let mut intake = intake(1);
        let head = AudioHead {
            frames: audio_proto::MAX_FRAMES,
            channels: 8,
            channel_mask: 0,
            ..head(0, 1, Some(0), 0)
        };
        let long = block(intake.accept(record(&head, 0).as_slice()).unwrap());
        assert_eq!(long.samples.len(), 16_384 * 8);
        for (n, frame) in long.samples.as_chunks::<8>().0.iter().enumerate() {
            let expected = value(u32::try_from(n).unwrap());
            assert!(frame.iter().all(|s| *s == expected), "frame {n}");
        }
        // A record shorter than the end that is copied first.
        let short = AudioHead {
            frames: 1,
            channels: 1,
            channel_mask: 0,
            ..head
        };
        let one = block(intake.accept(record(&short, 77).as_slice()).unwrap());
        assert_eq!(one.samples, [value(77)]);
    }

    #[test]
    fn a_record_without_a_time_follows_the_one_before() {
        let mut intake = intake(8);
        let first = block(
            intake
                .accept(record(&head(0, 1, Some(1_000), 480), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(first.pts.unwrap().ticks(), 1_000);
        // 480 frames at 48 kHz are 10 ms; the count is in frames, so 441 + 441 frames at
        // 44.1 kHz would not drift either.
        let second = block(
            intake
                .accept(record(&head(0, 1, None, 100), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(second.pts.unwrap().ticks(), 1_010);
        let third = block(
            intake
                .accept(record(&head(0, 1, None, 480), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(third.pts.unwrap().ticks(), 1_012, "580 frames are 12.08 ms");
        // A time of its own starts the count anew.
        let fourth = block(
            intake
                .accept(record(&head(0, 2, Some(5_000), 48), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(fourth.pts.unwrap().ticks(), 5_000);
        let fifth = block(
            intake
                .accept(record(&head(0, 2, None, 48), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(fifth.pts.unwrap().ticks(), 5_001);
        // Another rate without a time: nothing to count from.
        let other = AudioHead {
            rate: 44_100,
            ..head(0, 2, None, 48)
        };
        assert_eq!(
            block(intake.accept(record(&other, 0).as_slice()).unwrap()).pts,
            None
        );
        // After a flush the time is unknown until the decoder gives one.
        let serial = intake.flush();
        let after = block(
            intake
                .accept(record(&head(serial, 2, None, 48), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(after.pts, None);
    }

    #[test]
    fn frames_before_the_target_of_a_jump_are_cut_to_the_sample() {
        let mut intake = intake(8);
        let serial = intake.flush();
        intake.skip_before(Some(1_015));
        // 990 to 1 000 ms: all of it before the target.
        let taken = intake.accept(record(&head(serial, 1, Some(990), 480), 0).as_slice());
        assert_eq!(taken, Ok(AudioTaken::Nothing));
        // 1 000 to 1 010 ms without a time of its own: also before it.
        let taken = intake.accept(record(&head(serial, 1, None, 480), 0).as_slice());
        assert_eq!(taken, Ok(AudioTaken::Nothing));
        // 1 010 to 1 020 ms: the target is 5 ms in, 240 frames.
        let cut = block(
            intake
                .accept(record(&head(serial, 2, None, 480), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(cut.pts.unwrap().ticks(), 1_015);
        assert_eq!(cut.frames(), 240);
        assert_eq!(cut.samples[..2], [value(240), value(240)]);
        assert_eq!(cut.samples[478..], [value(479), value(479)]);
        // Behind the target: whole.
        let whole = block(
            intake
                .accept(record(&head(serial, 3, None, 480), 0).as_slice())
                .unwrap(),
        );
        assert_eq!((whole.pts.unwrap().ticks(), whole.frames()), (1_020, 480));
        let stats = intake.stats();
        assert_eq!(stats.skipped_frames, 480 + 480 + 240);
        assert_eq!((stats.blocks, stats.frames), (2, 720));
        // A block without a known time is handed on whole.
        let serial = intake.flush();
        intake.skip_before(Some(9_000));
        let unknown = block(
            intake
                .accept(record(&head(serial, 3, None, 48), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(unknown.frames(), 48);
        // The limit ends with the next flush.
        let serial = intake.flush();
        let early = block(
            intake
                .accept(record(&head(serial, 3, Some(0), 48), 0).as_slice())
                .unwrap(),
        );
        assert_eq!(early.frames(), 48);
    }

    #[test]
    fn a_target_between_two_frames_keeps_the_first_frame_at_or_after_it() {
        // 44.1 kHz: a frame is 22.7 µs. Time base 1/90 000.
        let mut intake = AudioIntake::new(Rational::lit(1, 90_000));
        intake.sent();
        intake.skip_before(Some(90_001));
        let head = AudioHead {
            rate: 44_100,
            ..head(0, 1, Some(90_000), 10)
        };
        // One tick is 0.49 frames: frame 0 lies before the target, frame 1 after it.
        let block = block(intake.accept(record(&head, 0).as_slice()).unwrap());
        assert_eq!(block.frames(), 9);
        assert_eq!(block.samples[0], value(1));
        assert_eq!(
            block.pts.unwrap().ticks(),
            90_002,
            "frame 1 starts at tick 90 002.04"
        );
    }

    #[test]
    fn samples_that_are_no_numbers_come_out_as_silence() {
        let mut intake = intake(1);
        let head = AudioHead {
            frames: 2,
            channels: 2,
            ..head(0, 1, Some(0), 2)
        };
        let mut record = Vec::new();
        for sample in [f32::NAN, f32::INFINITY, -1e20, 0.25] {
            record.extend_from_slice(&sample.to_le_bytes());
        }
        record.extend_from_slice(&head.tail());
        let block = block(intake.accept(record.as_slice()).unwrap());
        assert_eq!(block.samples, [0.0, 0.0, -audio_proto::MAX_SAMPLE, 0.25]);
    }

    #[test]
    fn stale_records_status_errors_and_the_end_are_counted_like_for_pictures() {
        let mut intake = intake(5);
        assert_eq!(
            intake.accept(status_record(0, 1).as_slice()),
            Ok(AudioTaken::Nothing)
        );
        let mut error = b"bad\x07 frame".to_vec();
        error.extend_from_slice(&error_tail(0, 2, -1_094_995_529));
        assert_eq!(intake.accept(error.as_slice()), Ok(AudioTaken::Nothing));
        let (code, text) = intake.last_error().unwrap();
        assert_eq!(*code, -1_094_995_529);
        assert!(!text.chars().any(char::is_control), "{text:?}");
        assert_eq!(intake.stats().errors, 1);

        let serial = intake.flush();
        assert_eq!(serial, 1);
        // Sound from before the flush: counted, thrown away, but its count of packets holds.
        let old = record(&head(0, 3, Some(0), 48), 0);
        assert_eq!(intake.accept(old.as_slice()), Ok(AudioTaken::Nothing));
        assert_eq!((intake.stats().stale, intake.in_flight()), (1, 2));

        intake.drained();
        assert_eq!(
            intake.accept(end_tail(serial, 4).as_slice()),
            Ok(AudioTaken::End)
        );
        // Sound after the end without another packet taken is a lie.
        let late = record(&head(serial, 4, Some(0), 48), 0);
        assert_eq!(
            intake.accept(late.as_slice()),
            Err(ProtocolError::Invalid("sound after the end"))
        );
        // With another packet taken the decoder has started again.
        let again = record(&head(serial, 5, Some(0), 48), 0);
        assert_eq!(block(intake.accept(again.as_slice()).unwrap()).frames(), 48);
    }

    /// The end is the parent's to ask for: one end for each drain of this serial, none without.
    #[test]
    fn an_end_counts_only_after_a_drain_of_ones_own() {
        let mut fresh = intake(4);
        assert_eq!(
            fresh.accept(end_tail(0, 1).as_slice()),
            Err(ProtocolError::Invalid("end without a drain"))
        );
        let mut asked = intake(4);
        asked.drained();
        assert_eq!(asked.accept(end_tail(0, 1).as_slice()), Ok(AudioTaken::End));
        assert_eq!(
            asked.accept(end_tail(0, 1).as_slice()),
            Err(ProtocolError::Invalid("end without a drain")),
            "one drain, one end"
        );
        // A drain from before a flush is over with it: its end is stale, a new one is a lie.
        let mut flushed = intake(4);
        flushed.drained();
        let serial = flushed.flush();
        assert_eq!(
            flushed.accept(end_tail(0, 1).as_slice()),
            Ok(AudioTaken::Nothing)
        );
        assert_eq!(
            flushed.accept(end_tail(serial, 1).as_slice()),
            Err(ProtocolError::Invalid("end without a drain"))
        );
    }

    #[test]
    fn counts_that_cannot_be_are_refused() {
        let mut intake = intake(2);
        assert_eq!(
            intake.accept(status_record(0, 3).as_slice()),
            Err(ProtocolError::Invalid("packets taken")),
            "more taken than sent"
        );
        assert!(intake.accept(status_record(0, 2).as_slice()).is_ok());
        assert_eq!(
            intake.accept(status_record(0, 1).as_slice()),
            Err(ProtocolError::Invalid("packets taken")),
            "the count went back"
        );
        // A picture is no record of this protocol, and neither is nothing.
        let picture = crate::fuzzing::sample_frame(crate::proto::WireFormat::Yuv420P8, 0, 2);
        assert!(intake.accept(picture.as_slice()).is_err());
        assert_eq!(
            intake.accept([0u8; 0].as_slice()),
            Err(ProtocolError::Truncated)
        );
    }

    #[test]
    fn the_memory_of_a_block_is_used_again() {
        let mut intake = intake(1);
        let bytes = record(&head(0, 1, Some(0), 480), 0);
        let first = block(intake.accept(bytes.as_slice()).unwrap());
        let memory = first.samples.as_ptr();
        intake.recycle(first);
        let second = block(intake.accept(bytes.as_slice()).unwrap());
        assert_eq!(second.samples.as_ptr(), memory);
        assert_eq!(second.frames(), 480);
        // The store is bounded.
        for _ in 0..40 {
            intake.recycle(second.clone());
        }
        assert_eq!(intake.spare.len(), SPARE_BLOCKS);
    }

    #[test]
    fn times_at_the_edge_of_what_fits_do_not_overflow() {
        let mut intake = AudioIntake::new(Rational::lit(1, 1_000_000_000));
        intake.sent();
        let far = AudioHead {
            rate: 8_000,
            ..head(0, 1, Some(i64::MAX - 5), 480)
        };
        let first = block(intake.accept(record(&far, 0).as_slice()).unwrap());
        assert_eq!(first.pts.unwrap().ticks(), i64::MAX - 5);
        // The end of that block is beyond what fits: no time, no panic.
        let next = AudioHead { pts: None, ..far };
        assert_eq!(
            block(intake.accept(record(&next, 0).as_slice()).unwrap()).pts,
            None
        );
        // A limit far away from a time far away the other way.
        intake.skip_before(Some(i64::MAX));
        let early = AudioHead {
            pts: Some(i64::MIN + 1),
            ..far
        };
        assert_eq!(
            intake.accept(record(&early, 0).as_slice()),
            Ok(AudioTaken::Nothing)
        );
    }
}
