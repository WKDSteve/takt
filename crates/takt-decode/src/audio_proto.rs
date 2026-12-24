// SPDX-License-Identifier: GPL-3.0-or-later
//! The protocol between the audio decode helper and its parent, on top of `takt-ipc`.
//!
//! It is the protocol of the picture ([`crate::proto`]) with sound in the ring: the same course of
//! a session (configure, packets over the pipe within a window, a serial per flush, drain and end
//! record), the same status, end and error records. What differs:
//!
//! * [`AudioConfig`] describes an audio stream.
//! * A packet carries eight more bytes at its end: the samples to throw away at the start and at
//!   the end of what it decodes to ([`parse_packet`]). The helper hands them to libavcodec, which
//!   cuts the decoded block and moves its time.
//! * The helper writes sound, not pictures: a record of interleaved `f32` samples.
//!
//! ```text
//! audio    samples | pts i64 | consumed u64 | channel mask u64 | serial u32 | frames u32
//!                  | rate u32 | channels u8 | flags u8 | 0 | tag 5            (tail: 40 bytes)
//! ```
//!
//! The samples are `frames * channels` little-endian `f32`, frame after frame, whatever format the
//! decoder works in: the helper converts. `pts` is the time of the first frame in ticks of the
//! stream's time base. A decoded block longer than [`MAX_FRAMES`] is cut into several records; only
//! the first carries a time, the others follow it without a gap.
//!
//! # Trust
//!
//! As for pictures: every number is checked against its limit before it is used. A record is only
//! taken when it has 1 to [`MAX_CHANNELS`] channels, a rate within [`MIN_RATE`] to [`MAX_RATE`],
//! 1 to [`MAX_FRAMES`] frames, a channel mask that names exactly its channels or none, and a body
//! of exactly `frames * channels * 4` bytes. The samples themselves are foreign too: a decoder
//! that was led astray can write anything, so [`copy_samples`] turns what is no number into
//! silence and bounds the rest ([`MAX_SAMPLE`]), before any of it reaches a filter or a speaker.

use takt_ipc::ProtocolError;
use takt_ipc::message::AppId;
use takt_ipc::wire::{Reader, put_blob, put_text, put_u32, put_u64};

use crate::proto::{self, MAX_EXTRADATA, MAX_NAME, PacketHead, WirePacket};

pub use crate::proto::{Configured, fault, flush, kind, parse_flush};

/// The application of the audio decode helper in the handshake.
pub const APP: AppId = AppId {
    name: *b"DECA",
    version: 1,
};

/// The codecs the helper decodes, by FFmpeg's name of the codec, and the decoder of libavcodec
/// that does it: all of them libavcodec's own. The list is fixed (decided with the task
/// `takt/eigene-pipeline-ton`); every further codec is a parser more that reads foreign bytes and
/// joins it on purpose.
pub const CODECS: [(&str, &str); 10] = [
    ("aac", "aac"),
    ("opus", "opus"),
    ("ac3", "ac3"),
    ("flac", "flac"),
    ("pcm_s16le", "pcm_s16le"),
    ("pcm_s24le", "pcm_s24le"),
    ("pcm_s32le", "pcm_s32le"),
    ("pcm_f32le", "pcm_f32le"),
    ("pcm_s16be", "pcm_s16be"),
    ("pcm_s24be", "pcm_s24be"),
];

/// The decoder of libavcodec for the codec `codec`, when the helper decodes it.
#[must_use]
pub fn decoder_for(codec: &str) -> Option<&'static str> {
    CODECS
        .iter()
        .find(|(name, _)| *name == codec)
        .map(|(_, decoder)| *decoder)
}

/// Most channels of a stream or a record.
pub const MAX_CHANNELS: u32 = 8;
/// Lowest sample rate that is taken for one.
pub const MIN_RATE: u32 = 8_000;
/// Highest sample rate that is taken for one.
pub const MAX_RATE: u32 = 384_000;
/// Most frames of one record; the helper cuts longer blocks.
pub const MAX_FRAMES: u32 = 16_384;
/// Most samples a packet may ask to have thrown away at either end.
pub const MAX_SKIP: u32 = 1 << 20;
/// Largest block size (PCM) a stream may state, in bytes.
pub const MAX_BLOCK_ALIGN: u32 = 1 << 16;
/// Most bits per coded sample a stream may state.
pub const MAX_CODED_BITS: u32 = 64;
/// Largest numerator or denominator of a time base.
pub const MAX_TIME_BASE: u32 = 1 << 30;
/// The bound of a sample: full scale is 1, a decoder may overshoot it, nothing sane reaches this.
pub const MAX_SAMPLE: f32 = 8.0;

/// Bytes of the tail of an audio record.
pub const AUDIO_TAIL: usize = 40;
/// Bytes a packet carries behind the packet of the picture protocol.
pub const SKIP_TAIL: usize = 8;
/// Bytes of the longest tail of a record: what a reader copies out first.
pub const MAX_TAIL: usize = proto::MAX_TAIL;

// A reader copies the last `MAX_TAIL` bytes of a record first and the samples in front of them
// in parts: the samples it finds in that end must start on a sample.
const _: () = assert!(MAX_TAIL >= AUDIO_TAIL && (MAX_TAIL - AUDIO_TAIL).is_multiple_of(4));

const TAG_AUDIO: u8 = 5;

const AUDIO_PTS: u8 = 1;
const AUDIO_CORRUPT: u8 = 1 << 1;

/// The stream a helper is to decode: what `takt_demux::StreamInfo` says about it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioConfig {
    /// FFmpeg's name of the codec (`aac`, `opus`).
    pub codec: String,
    /// The codec configuration from the container. Foreign bytes.
    pub extradata: Vec<u8>,
    /// Samples per second as the container states it, 0 when unknown.
    pub sample_rate: u32,
    /// Channels as the container states them, 0 when unknown.
    pub channels: u32,
    /// Which speakers, 0 when unknown.
    pub channel_mask: u64,
    /// Bits per sample in the coded stream, 0 when unknown.
    pub bits_per_coded_sample: u32,
    /// Bytes per block, 0 when unknown.
    pub block_align: u32,
    /// The unit of the times of the packets, as a fraction of a second: the decoder moves the
    /// time of a block by the samples it throws away, and needs the unit for it.
    pub time_base: (u32, u32),
}

impl AudioConfig {
    /// The payload of [`kind::CONFIGURE`].
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + self.extradata.len());
        put_text(&mut out, &self.codec, MAX_NAME);
        put_blob(
            &mut out,
            &self.extradata[..self.extradata.len().min(MAX_EXTRADATA)],
        );
        put_u32(&mut out, self.sample_rate);
        put_u32(&mut out, self.channels);
        put_u64(&mut out, self.channel_mask);
        put_u32(&mut out, self.bits_per_coded_sample);
        put_u32(&mut out, self.block_align);
        put_u32(&mut out, self.time_base.0);
        put_u32(&mut out, self.time_base.1);
        out
    }

    /// Reads the payload of [`kind::CONFIGURE`].
    ///
    /// # Errors
    /// A [`ProtocolError`] for anything outside the limits.
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        let codec = r.text(MAX_NAME)?;
        if codec.is_empty() || !codec.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ProtocolError::Invalid("codec name"));
        }
        let codec = codec.to_owned();
        let extradata = r.blob(MAX_EXTRADATA)?.to_vec();
        let sample_rate = r.u32()?;
        let channels = r.u32()?;
        let channel_mask = r.u64()?;
        let bits_per_coded_sample = r.u32()?;
        let block_align = r.u32()?;
        let time_base = (r.u32()?, r.u32()?);
        r.finish()?;
        if sample_rate != 0 && !(MIN_RATE..=MAX_RATE).contains(&sample_rate) {
            return Err(ProtocolError::Invalid("sample rate"));
        }
        if channels > MAX_CHANNELS {
            return Err(ProtocolError::Invalid("channel count"));
        }
        if channel_mask != 0 && channel_mask.count_ones() != channels {
            return Err(ProtocolError::Invalid("channel mask"));
        }
        if bits_per_coded_sample > MAX_CODED_BITS {
            return Err(ProtocolError::Invalid("bits per sample"));
        }
        if block_align > MAX_BLOCK_ALIGN {
            return Err(ProtocolError::Invalid("block size"));
        }
        let unit = 1..=MAX_TIME_BASE;
        if !unit.contains(&time_base.0) || !unit.contains(&time_base.1) {
            return Err(ProtocolError::Invalid("time base"));
        }
        Ok(Self {
            codec,
            extradata,
            sample_rate,
            channels,
            channel_mask,
            bits_per_coded_sample,
            block_align,
            time_base,
        })
    }
}

/// Decoded samples of a packet that are not to be heard: so many at the start, so many at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Skip {
    /// Samples to throw away at the start.
    pub start: u32,
    /// Samples to throw away at the end.
    pub end: u32,
}

/// The bytes a packet carries at its very end; the payload of [`kind::PACKET`] is the data, the
/// new codec configuration, the tail of [`PacketHead::tail`] and these bytes. Counts beyond
/// [`MAX_SKIP`] are cut to it: more than a packet can hold either way.
#[must_use]
pub fn skip_tail(skip: Skip) -> [u8; SKIP_TAIL] {
    let mut tail = [0u8; SKIP_TAIL];
    tail[0..4].copy_from_slice(&skip.start.min(MAX_SKIP).to_le_bytes());
    tail[4..8].copy_from_slice(&skip.end.min(MAX_SKIP).to_le_bytes());
    tail
}

/// One packet as the helper gets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireAudioPacket<'a> {
    /// Data, new codec configuration, times and flags: as in the picture protocol.
    pub packet: WirePacket<'a>,
    /// What to throw away of what it decodes to.
    pub skip: Skip,
}

/// Reads the payload of [`kind::PACKET`].
///
/// # Errors
/// A [`ProtocolError`].
pub fn parse_packet(payload: &[u8]) -> Result<WireAudioPacket<'_>, ProtocolError> {
    let (rest, tail) = payload
        .len()
        .checked_sub(SKIP_TAIL)
        .and_then(|at| payload.split_at_checked(at))
        .ok_or(ProtocolError::Truncated)?;
    let mut r = Reader::new(tail);
    let skip = Skip {
        start: r.u32()?,
        end: r.u32()?,
    };
    if skip.start > MAX_SKIP || skip.end > MAX_SKIP {
        return Err(ProtocolError::Invalid("samples to skip"));
    }
    Ok(WireAudioPacket {
        packet: proto::parse_packet(rest)?,
        skip,
    })
}

/// The whole payload of [`kind::PACKET`] for a packet without a new codec configuration: for
/// tests and the fuzz harness; a sender writes the parts one after the other instead.
#[must_use]
pub fn packet_payload(data: &[u8], head: &PacketHead, skip: Skip) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + proto::PACKET_TAIL + SKIP_TAIL);
    out.extend_from_slice(data);
    out.extend_from_slice(&head.tail(0));
    out.extend_from_slice(&skip_tail(skip));
    out
}

/// What the tail of an audio record says about its samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHead {
    /// The serial of the flush the record comes after.
    pub serial: u32,
    /// Packets the helper has taken so far.
    pub consumed: u64,
    /// Time of the first frame in ticks of the stream's time base; `None` when the decoder gave
    /// none or the record continues the one before.
    pub pts: Option<i64>,
    /// Frames in the record.
    pub frames: u32,
    /// Samples per second.
    pub rate: u32,
    /// Channels of a frame.
    pub channels: u8,
    /// Which speakers, in the order of the channels (ascending bits); 0 when the decoder names
    /// none.
    pub channel_mask: u64,
    /// The decoder marks the block as damaged.
    pub corrupt: bool,
}

impl AudioHead {
    /// Bytes of the samples of this record.
    #[must_use]
    pub const fn body_len(&self) -> usize {
        // At most 16 384 * 8 * 4 after the checks of the reader.
        self.frames as usize * self.channels as usize * 4
    }

    /// The tail of the record; the record is the samples followed by these bytes.
    #[must_use]
    pub fn tail(&self) -> [u8; AUDIO_TAIL] {
        let mut flags = 0u8;
        if self.pts.is_some() {
            flags |= AUDIO_PTS;
        }
        if self.corrupt {
            flags |= AUDIO_CORRUPT;
        }
        let mut tail = [0u8; AUDIO_TAIL];
        tail[0..8].copy_from_slice(&self.pts.unwrap_or(0).to_le_bytes());
        tail[8..16].copy_from_slice(&self.consumed.to_le_bytes());
        tail[16..24].copy_from_slice(&self.channel_mask.to_le_bytes());
        tail[24..28].copy_from_slice(&self.serial.to_le_bytes());
        tail[28..32].copy_from_slice(&self.frames.to_le_bytes());
        tail[32..36].copy_from_slice(&self.rate.to_le_bytes());
        tail[36] = self.channels;
        tail[37] = flags;
        tail[39] = TAG_AUDIO;
        tail
    }
}

/// What the end of a record says ([`parse_ending`]): everything but its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEnding {
    /// Decoded sound. The body is exactly as long as its samples ([`AudioHead::body_len`]).
    Audio(AudioHead),
    /// Nothing but the count of packets taken; the body is empty.
    Status,
    /// The decoder has handed out everything after a drain; the body is empty.
    End,
    /// A packet was not decoded.
    Error {
        /// The library's error number, never 0.
        code: i32,
        /// Bytes of the body, the text of the error: at most [`proto::MAX_ERROR_TEXT`].
        text_len: usize,
    },
}

fn audio_head(tail: &[u8]) -> Result<AudioHead, ProtocolError> {
    let mut r = Reader::new(tail);
    let pts = r.i64()?;
    let consumed = r.u64()?;
    let channel_mask = r.u64()?;
    let serial = r.u32()?;
    let frames = r.u32()?;
    let rate = r.u32()?;
    let channels = r.u8()?;
    let flags = r.u8()?;
    if r.u8()? != 0 {
        return Err(ProtocolError::Invalid("reserved byte of an audio record"));
    }
    if flags & !(AUDIO_PTS | AUDIO_CORRUPT) != 0 {
        return Err(ProtocolError::Invalid("flags of an audio record"));
    }
    if !(1..=MAX_CHANNELS).contains(&u32::from(channels)) {
        return Err(ProtocolError::Invalid("channel count"));
    }
    if !(MIN_RATE..=MAX_RATE).contains(&rate) {
        return Err(ProtocolError::Invalid("sample rate"));
    }
    if !(1..=MAX_FRAMES).contains(&frames) {
        return Err(ProtocolError::Invalid("frame count"));
    }
    if channel_mask != 0 && channel_mask.count_ones() != u32::from(channels) {
        return Err(ProtocolError::Invalid("channel mask"));
    }
    // The same rule as for the times of a picture: no value is flag off and zero, and the
    // number libavcodec uses for "no time" never arrives as a time.
    let pts = match (flags & AUDIO_PTS != 0, pts) {
        (false, 0) => None,
        (true, pts) if pts != i64::MIN => Some(pts),
        _ => return Err(ProtocolError::Invalid("pts of an audio record")),
    };
    Ok(AudioHead {
        serial,
        consumed,
        pts,
        frames,
        rate,
        channels,
        channel_mask,
        corrupt: flags & AUDIO_CORRUPT != 0,
    })
}

/// Reads the end of a record of `len` bytes: its serial, the number of packets the helper has
/// taken, and what it says. `end` is the last [`MAX_TAIL`] bytes of the record, or all of it when
/// it is shorter.
///
/// `len` is checked against what the tail says, so a reader knows how long the body is and what
/// lies in it before it copies a byte of it.
///
/// # Errors
/// A [`ProtocolError`] for anything that is not a record of this protocol; a picture is none.
pub fn parse_ending(end: &[u8], len: usize) -> Result<(u32, u64, AudioEnding), ProtocolError> {
    if end.len() != len.min(MAX_TAIL) {
        return Err(ProtocolError::Truncated);
    }
    if end.last() != Some(&TAG_AUDIO) {
        // Status, end and error records are the ones of the picture protocol.
        let (serial, consumed, ending) = proto::parse_ending(end, len)?;
        let ending = match ending {
            proto::Ending::Status => AudioEnding::Status,
            proto::Ending::End => AudioEnding::End,
            proto::Ending::Error { code, text_len } => AudioEnding::Error { code, text_len },
            proto::Ending::Frame(_) => return Err(ProtocolError::Invalid("record tag")),
        };
        return Ok((serial, consumed, ending));
    }
    let tail = end
        .len()
        .checked_sub(AUDIO_TAIL)
        .and_then(|at| end.get(at..))
        .ok_or(ProtocolError::Truncated)?;
    let head = audio_head(tail)?;
    if len - AUDIO_TAIL != head.body_len() {
        return Err(ProtocolError::Invalid("length of the samples"));
    }
    Ok((head.serial, head.consumed, AudioEnding::Audio(head)))
}

/// How a decoder holds one sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleKind {
    /// Signed 16 bit, native byte order.
    I16,
    /// Signed 32 bit, native byte order (what decoders use for 24 bit as well).
    I32,
    /// 32 bit floating point, native byte order.
    F32,
}

impl SampleKind {
    /// Bytes of one sample.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I32 | Self::F32 => 4,
        }
    }

    /// The sample at the start of `bytes` (at least [`bytes`](Self::bytes) long) as `f32` with
    /// full scale at 1: the conversions libswresample makes, so the result is what the `ffmpeg`
    /// program writes for the same block.
    fn read(self, bytes: &[u8]) -> f32 {
        match (self, bytes) {
            (Self::I16, [a, b, ..]) => f32::from(i16::from_ne_bytes([*a, *b])) * (1.0 / 32_768.0),
            // The nearest `f32` of the number, then the scale: rounding is the point here.
            #[allow(clippy::cast_precision_loss)]
            (Self::I32, [a, b, c, d, ..]) => {
                i32::from_ne_bytes([*a, *b, *c, *d]) as f32 * (1.0 / 2_147_483_648.0)
            }
            (Self::F32, [a, b, c, d, ..]) => f32::from_ne_bytes([*a, *b, *c, *d]),
            _ => 0.0,
        }
    }
}

/// Writes `frames` frames of a decoded block, from frame `from` on, as the body of a record:
/// interleaved little-endian `f32` appended to `out`.
///
/// `planes` is the block as the decoder holds it: one slice with the frames interleaved, or one
/// slice per channel (`planes.len() == channels`). Returns `false` and appends nothing when the
/// slices do not hold what is asked for.
#[must_use]
pub fn pack_samples(
    kind: SampleKind,
    planes: &[&[u8]],
    channels: usize,
    from: usize,
    frames: usize,
    out: &mut Vec<u8>,
) -> bool {
    let size = kind.bytes();
    let Some(end) = from.checked_add(frames) else {
        return false;
    };
    match planes {
        [packed] if channels >= 1 => {
            let step = size * channels;
            let Some(part) = end
                .checked_mul(step)
                .and_then(|end| packed.get(from * step..end))
            else {
                return false;
            };
            out.reserve(frames * channels * 4);
            for sample in part.chunks_exact(size) {
                out.extend_from_slice(&kind.read(sample).to_le_bytes());
            }
            true
        }
        planar if channels >= 2 && planar.len() == channels => {
            let Some(end) = end.checked_mul(size) else {
                return false;
            };
            if planar.iter().any(|plane| plane.len() < end) {
                return false;
            }
            out.reserve(frames * channels * 4);
            for frame in from..from + frames {
                for plane in planar {
                    out.extend_from_slice(&kind.read(&plane[frame * size..]).to_le_bytes());
                }
            }
            true
        }
        _ => false,
    }
}

/// One sample as it may be used: what is no number is silence, the rest stays within
/// [`MAX_SAMPLE`].
#[must_use]
pub fn tame_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-MAX_SAMPLE, MAX_SAMPLE)
    } else {
        0.0
    }
}

/// Copies the samples of a record's body (little-endian `f32`) into `out`, each through
/// [`tame_sample`], and returns how many: as many as both sides hold.
pub fn copy_samples(body: &[u8], out: &mut [f32]) -> usize {
    let mut copied = 0;
    for (bytes, sample) in body.as_chunks::<4>().0.iter().zip(out.iter_mut()) {
        *sample = tame_sample(f32::from_le_bytes(*bytes));
        copied += 1;
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_packed_as_swresample_converts_them() {
        // Interleaved 16 bit, two channels, three frames; the last two are taken.
        let packed: Vec<u8> = [0_i16, 1, i16::MIN, i16::MAX, -16_384, 8_192]
            .iter()
            .flat_map(|s| s.to_ne_bytes())
            .collect();
        let mut out = Vec::new();
        assert!(pack_samples(SampleKind::I16, &[&packed], 2, 1, 2, &mut out));
        let mut got = [0.0_f32; 4];
        assert_eq!(copy_samples(&out, &mut got), 4);
        assert_eq!(got, [-1.0, 32_767.0 / 32_768.0, -0.5, 0.25]);

        // Planar float: frame after frame, channel after channel.
        let left: Vec<u8> = [0.1_f32, 0.2, 0.3]
            .iter()
            .flat_map(|s| s.to_ne_bytes())
            .collect();
        let right: Vec<u8> = [-0.1_f32, -0.2, -0.3]
            .iter()
            .flat_map(|s| s.to_ne_bytes())
            .collect();
        out.clear();
        assert!(pack_samples(
            SampleKind::F32,
            &[&left, &right],
            2,
            0,
            3,
            &mut out
        ));
        let mut got = [0.0_f32; 6];
        assert_eq!(copy_samples(&out, &mut got), 6);
        assert_eq!(got, [0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);

        // 32 bit: the nearest float of the number, scaled.
        let wide: Vec<u8> = [i32::MIN, i32::MAX, 1 << 30]
            .iter()
            .flat_map(|s| s.to_ne_bytes())
            .collect();
        out.clear();
        assert!(pack_samples(SampleKind::I32, &[&wide], 1, 0, 3, &mut out));
        let mut got = [0.0_f32; 3];
        assert_eq!(copy_samples(&out, &mut got), 3);
        assert_eq!(got, [-1.0, 1.0, 0.5]);
    }

    #[test]
    fn packing_refuses_what_the_slices_do_not_hold() {
        let mut out = vec![7u8];
        let short = [0u8; 7];
        // Two frames of two 16-bit channels need eight bytes.
        assert!(!pack_samples(SampleKind::I16, &[&short], 2, 0, 2, &mut out));
        assert!(!pack_samples(SampleKind::I16, &[&short], 2, 1, 1, &mut out));
        // A plane too short, the wrong number of planes, no channel, a range that overflows.
        assert!(!pack_samples(
            SampleKind::F32,
            &[&short, &short],
            2,
            0,
            2,
            &mut out
        ));
        assert!(!pack_samples(
            SampleKind::F32,
            &[&short, &short],
            3,
            0,
            1,
            &mut out
        ));
        assert!(!pack_samples(SampleKind::I16, &[&short], 0, 0, 1, &mut out));
        assert!(!pack_samples(SampleKind::I16, &[], 1, 0, 1, &mut out));
        assert!(!pack_samples(
            SampleKind::I16,
            &[&short],
            1,
            usize::MAX,
            2,
            &mut out
        ));
        assert!(!pack_samples(
            SampleKind::I16,
            &[&short],
            1,
            usize::MAX / 2,
            1,
            &mut out
        ));
        assert_eq!(out, [7], "nothing was appended");
        assert!(pack_samples(SampleKind::I16, &[&short], 1, 0, 3, &mut out));
        assert_eq!(out.len(), 1 + 12);
    }

    fn head() -> AudioHead {
        AudioHead {
            serial: 3,
            consumed: 17,
            pts: Some(-512),
            frames: 5,
            rate: 48_000,
            channels: 2,
            channel_mask: 0b11,
            corrupt: false,
        }
    }

    fn record(head: &AudioHead) -> Vec<u8> {
        let mut record = vec![0u8; head.body_len()];
        record.extend_from_slice(&head.tail());
        record
    }

    fn ending(record: &[u8]) -> Result<(u32, u64, AudioEnding), ProtocolError> {
        let end = &record[record.len().saturating_sub(MAX_TAIL)..];
        parse_ending(end, record.len())
    }

    #[test]
    fn a_config_comes_back_as_it_was_written() {
        let config = AudioConfig {
            codec: "aac".into(),
            extradata: vec![0x12, 0x10],
            sample_rate: 44_100,
            channels: 2,
            channel_mask: 0b11,
            bits_per_coded_sample: 16,
            block_align: 4,
            time_base: (1, 44_100),
        };
        assert_eq!(AudioConfig::parse(&config.encode()), Ok(config.clone()));
        // Unknown is fine for what the decoder finds out by itself.
        let bare = AudioConfig {
            codec: "opus".into(),
            time_base: (1, 1_000),
            ..AudioConfig::default()
        };
        assert_eq!(AudioConfig::parse(&bare.encode()), Ok(bare));

        let refused = |change: &dyn Fn(&mut AudioConfig), why: &'static str| {
            let mut bad = config.clone();
            change(&mut bad);
            assert_eq!(
                AudioConfig::parse(&bad.encode()),
                Err(ProtocolError::Invalid(why)),
                "{why}"
            );
        };
        refused(&|c| c.codec = "a c".into(), "codec name");
        refused(&|c| c.codec = String::new(), "codec name");
        refused(&|c| c.sample_rate = MIN_RATE - 1, "sample rate");
        refused(&|c| c.sample_rate = MAX_RATE + 1, "sample rate");
        refused(&|c| c.channels = MAX_CHANNELS + 1, "channel count");
        refused(&|c| c.channel_mask = 0b111, "channel mask");
        refused(&|c| c.bits_per_coded_sample = 65, "bits per sample");
        refused(&|c| c.block_align = MAX_BLOCK_ALIGN + 1, "block size");
        refused(&|c| c.time_base = (0, 44_100), "time base");
        refused(&|c| c.time_base = (1, 0), "time base");
        refused(&|c| c.time_base = (1, MAX_TIME_BASE + 1), "time base");

        let mut long = config.encode();
        long.push(0);
        assert_eq!(AudioConfig::parse(&long), Err(ProtocolError::Trailing));
        assert_eq!(
            AudioConfig::parse(&config.encode()[..10]),
            Err(ProtocolError::Truncated)
        );
    }

    #[test]
    fn the_codec_list_is_the_fixed_one() {
        assert_eq!(decoder_for("aac"), Some("aac"));
        assert_eq!(decoder_for("pcm_s24be"), Some("pcm_s24be"));
        for other in ["mp3", "vorbis", "eac3", "h264", "AAC", ""] {
            assert_eq!(decoder_for(other), None, "{other}");
        }
        assert_ne!(APP, proto::APP, "a picture helper is no sound helper");
    }

    #[test]
    fn a_packet_carries_its_skip_behind_the_packet_of_the_picture_protocol() {
        let head = PacketHead {
            serial: 2,
            pts: Some(-312),
            duration: Some(960),
            key: true,
            ..PacketHead::default()
        };
        let skip = Skip { start: 312, end: 7 };
        let payload = packet_payload(b"opus", &head, skip);
        let parsed = parse_packet(&payload).unwrap();
        assert_eq!(parsed.packet.data, b"opus");
        assert_eq!(parsed.packet.head, head);
        assert_eq!(parsed.skip, skip);
        assert!(parsed.packet.new_extradata.is_empty());

        // Too much to skip is cut by the sender and refused by the reader.
        let cut = packet_payload(
            b"",
            &head,
            Skip {
                start: u32::MAX,
                end: 0,
            },
        );
        assert_eq!(parse_packet(&cut).unwrap().skip.start, MAX_SKIP);
        let mut lie = payload.clone();
        let at = lie.len() - 4;
        lie[at..].copy_from_slice(&(MAX_SKIP + 1).to_le_bytes());
        assert_eq!(
            parse_packet(&lie),
            Err(ProtocolError::Invalid("samples to skip"))
        );
        assert_eq!(parse_packet(&payload[..7]), Err(ProtocolError::Truncated));
        // A packet of the picture protocol is no audio packet: its tail is read as the skip and
        // what is left is no packet.
        let picture = &payload[..payload.len() - SKIP_TAIL];
        assert!(parse_packet(picture).is_err());
    }

    #[test]
    fn an_audio_record_comes_back_as_it_was_written() {
        let head = head();
        assert_eq!(head.body_len(), 40);
        assert_eq!(
            ending(&record(&head)),
            Ok((3, 17, AudioEnding::Audio(head)))
        );
        // The largest record there is, without a time and without a mask.
        let large = AudioHead {
            pts: None,
            frames: MAX_FRAMES,
            rate: MAX_RATE,
            channels: 8,
            channel_mask: 0,
            corrupt: true,
            ..head
        };
        assert_eq!(large.body_len(), 524_288);
        assert_eq!(
            ending(&record(&large)),
            Ok((3, 17, AudioEnding::Audio(large)))
        );
    }

    #[test]
    fn an_audio_record_whose_numbers_do_not_fit_is_refused() {
        let good = head();
        let refused = |change: &dyn Fn(&mut AudioHead), why: &'static str| {
            let mut head = good;
            change(&mut head);
            // The body stays the one of the good record: the head lies about it.
            let mut record = vec![0u8; good.body_len()];
            record.extend_from_slice(&head.tail());
            assert_eq!(ending(&record), Err(ProtocolError::Invalid(why)), "{why}");
        };
        refused(&|h| h.channels = 0, "channel count");
        refused(&|h| h.channels = 9, "channel count");
        refused(&|h| h.rate = MIN_RATE - 1, "sample rate");
        refused(&|h| h.rate = MAX_RATE + 1, "sample rate");
        refused(&|h| h.frames = 0, "frame count");
        refused(&|h| h.frames = MAX_FRAMES + 1, "frame count");
        refused(&|h| h.channel_mask = 0b1, "channel mask");
        refused(&|h| h.channel_mask = u64::MAX, "channel mask");
        refused(&|h| h.frames = 6, "length of the samples");
        refused(&|h| h.frames = 4, "length of the samples");
        refused(
            &|h| {
                h.channels = 1;
                h.channel_mask = 0b100;
            },
            "length of the samples",
        );
        refused(&|h| h.pts = Some(i64::MIN), "pts of an audio record");

        let tail_at = good.body_len();
        let broken = |at: usize, value: u8, why: &'static str| {
            let mut record = record(&good);
            record[tail_at + at] = value;
            assert_eq!(ending(&record), Err(ProtocolError::Invalid(why)), "{why}");
        };
        broken(37, 0b100, "flags of an audio record");
        broken(38, 1, "reserved byte of an audio record");
        // A time without the flag that says there is one.
        broken(37, 0, "pts of an audio record");
        // A tag nobody knows, and the tag of a picture.
        broken(39, 6, "record tag");
        let mut picture = record(&good);
        let last = picture.len() - 1;
        picture[last] = 1;
        assert!(ending(&picture).is_err());

        // Shorter than its tail, and an end that is not the end of the record.
        let whole = record(&good);
        assert_eq!(
            parse_ending(&whole[whole.len() - 30..], 30),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            parse_ending(&whole[whole.len() - 40..], whole.len()),
            Err(ProtocolError::Truncated)
        );
    }

    #[test]
    fn status_end_and_error_are_the_records_of_the_picture_protocol() {
        assert_eq!(
            ending(&proto::status_record(4, 9)),
            Ok((4, 9, AudioEnding::Status))
        );
        assert_eq!(ending(&proto::end_tail(4, 9)), Ok((4, 9, AudioEnding::End)));
        let mut error = b"no such frame".to_vec();
        error.extend_from_slice(&proto::error_tail(4, 9, -22));
        assert_eq!(
            ending(&error),
            Ok((
                4,
                9,
                AudioEnding::Error {
                    code: -22,
                    text_len: 13
                }
            ))
        );
    }

    #[test]
    fn samples_are_tamed_on_their_way_in() {
        let wild = [
            0.5_f32,
            -1.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            1e30,
            -9.0,
            f32::MIN_POSITIVE,
        ];
        let body: Vec<u8> = wild.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = [7.0_f32; 9];
        assert_eq!(copy_samples(&body, &mut out), 8);
        assert_eq!(
            out,
            [0.5, -1.0, 0.0, 0.0, 0.0, 8.0, -8.0, f32::MIN_POSITIVE, 7.0]
        );
        // The shorter side decides, and bytes that are no whole sample are left.
        assert_eq!(copy_samples(&body[..7], &mut out), 1);
        assert_eq!(copy_samples(&body, &mut out[..3]), 3);
    }
}
