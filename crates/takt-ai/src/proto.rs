// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The protocol between an AI service and Takt, on top of `takt-ipc`. `docs/AI-PROTOCOL.md` has
//! the same in prose, for a service that is not written in Rust.
//!
//! # The course of a session
//!
//! Takt starts the service; the handshake of `takt-ipc` settles the version ([`APP`]). The
//! service then sends one [`kind::DESCRIBE`] with its [`Description`]: its name, which jobs it
//! does and what it needs. From then on it waits.
//!
//! A job is one [`kind::START`] of Takt, and its number is the `seq` of that frame. The service
//! answers in the ring: every result is a record, in the order it finds them, and the last record
//! of a job is its end ([`End`]) with the number of results before it. So the end keeps its place
//! behind the last result, and a job that fails or is given up ends the same way as one that is
//! done. Meanwhile the service may say how far it is (`PROGRESS` of `takt-ipc`, same `seq`).
//!
//! Takt gives a job up with `CANCEL` (same `seq`). The service stops, writes the end
//! ([`Outcome::Cancelled`]) and waits for the next job. One job runs at a time.
//!
//! # Records
//!
//! ```text
//! head         tag u8 | 0 | 0 | 0 | job u32                              (8 bytes)
//! time         ticks i64 | numerator u32 | denominator u32               (16 bytes)
//!
//! 1 subtitle   head | start time | end time | text
//! 2 marker     head | time | kind u8 | 0 | 0 | 0 | label
//! 3 scene      head | time | confidence u16 | 0 | 0
//! 4 transcript head | start time | end time | speaker u32 | has speaker u8 | 0 | 0 | 0 | text
//! 5 mask       head | time | width u32 | height u32 | width * height bytes
//! 6 end        head | count u64 | code u32 | outcome u8 | 0 | 0 | 0 | text
//! ```
//!
//! Numbers are little-endian; a text is its length as `u16` and that many bytes of UTF-8.
//!
//! # Trust
//!
//! Everything here is parsed from bytes of another process, and the texts in it come from a
//! model. Each parser checks lengths and values before a value is used: a time base is a fraction
//! of two numbers from 1 to 2^31 - 1, a time is not the smallest `i64`, reserved bytes are zero,
//! a mask has exactly the bytes its sides say. The results themselves are built by the
//! constructors of [`takt_core::ai`], which refuse what must not be shown. A message that fails
//! is a [`ProtocolError`], and the owner ends the service.

use takt_core::ai::{
    AiResult, ImageMask, MAX_LABEL, MAX_TEXT, Marker, MarkerKind, SceneChange, Span, SubtitleCue,
    TranscriptSegment,
};
use takt_core::{Rational, Timestamp};
use takt_ipc::message::AppId;
use takt_ipc::wire::{Reader, put_i64, put_text, put_u16, put_u32, put_u64};
use takt_ipc::{ProtocolError, tame};

/// The application of the handshake. The version rises with a change an older side would
/// misread; what can be added without that is a new bit in [`JobKinds`] or [`Needs`].
pub const APP: AppId = AppId {
    name: *b"AISV",
    version: 1,
};

/// The kinds of frames on the pipe, besides those of `takt-ipc`.
pub mod kind {
    use takt_ipc::message::kind::APP;

    /// [`super::Description`], service to Takt, once, right after the handshake.
    pub const DESCRIBE: u16 = APP;
    /// [`super::Start`], Takt to service. The `seq` of the frame is the number of the job.
    pub const START: u16 = APP + 1;
}

/// The tags of records.
pub mod tag {
    /// A line of a subtitle track.
    pub const SUBTITLE: u8 = 1;
    /// A marker.
    pub const MARKER: u8 = 2;
    /// A scene change.
    pub const SCENE: u8 = 3;
    /// A part of a transcript.
    pub const TRANSCRIPT: u8 = 4;
    /// An image mask.
    pub const MASK: u8 = 5;
    /// The end of a job.
    pub const END: u8 = 6;
}

/// Longest name of a service, in bytes.
pub const MAX_NAME: usize = 64;

/// Longest text of a failed job, in bytes.
pub const MAX_FAILURE_TEXT: usize = 1024;

/// Bytes of the head of a record.
pub const RECORD_HEAD: usize = 8;

/// Bytes of a time on the wire.
pub const TIME_LEN: usize = 16;

/// Smallest record limit the protocol works with: the longest record that is not a mask (a part
/// of a transcript with the longest text).
pub const MIN_RECORD: usize = RECORD_HEAD + 2 * TIME_LEN + 8 + 2 + MAX_TEXT;

/// Largest numerator and denominator of a time base on the wire.
const MAX_BASE: u32 = i32::MAX.unsigned_abs();

/// What a job asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobKind {
    /// Markers at places worth a look.
    Markers,
    /// The scene changes.
    SceneChanges,
    /// A subtitle track.
    Subtitles,
    /// A transcript.
    Transcript,
    /// Image masks.
    Masks,
}

impl JobKind {
    /// Every kind this build knows.
    pub const ALL: [Self; 5] = [
        Self::Markers,
        Self::SceneChanges,
        Self::Subtitles,
        Self::Transcript,
        Self::Masks,
    ];

    /// The number of the kind on the wire.
    #[must_use]
    pub const fn code(self) -> u16 {
        match self {
            Self::Markers => 1,
            Self::SceneChanges => 2,
            Self::Subtitles => 3,
            Self::Transcript => 4,
            Self::Masks => 5,
        }
    }

    /// The kind with this number.
    #[must_use]
    pub const fn from_code(code: u16) -> Option<Self> {
        match code {
            1 => Some(Self::Markers),
            2 => Some(Self::SceneChanges),
            3 => Some(Self::Subtitles),
            4 => Some(Self::Transcript),
            5 => Some(Self::Masks),
            _ => None,
        }
    }

    /// A word for the kind, for a status line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Markers => "markers",
            Self::SceneChanges => "scene changes",
            Self::Subtitles => "subtitles",
            Self::Transcript => "transcript",
            Self::Masks => "masks",
        }
    }

    const fn bit(self) -> u32 {
        1 << (self.code() - 1)
    }
}

/// The jobs a service does: a set of [`JobKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JobKinds(u32);

impl JobKinds {
    /// No job.
    pub const NONE: Self = Self(0);

    /// This set and `kind`.
    #[must_use]
    pub const fn with(self, kind: JobKind) -> Self {
        Self(self.0 | kind.bit())
    }

    /// Whether `kind` is in the set.
    #[must_use]
    pub const fn has(self, kind: JobKind) -> bool {
        self.0 & kind.bit() != 0
    }

    /// The bits a build of today knows. A service of tomorrow may set others; they are dropped,
    /// for a job Takt has no name for is one it never asks for.
    const fn known() -> u32 {
        let mut bits = 0;
        let mut i = 0;
        while i < JobKind::ALL.len() {
            bits |= JobKind::ALL[i].bit();
            i += 1;
        }
        bits
    }
}

/// What a service needs beyond a process of its own: a set. Takt grants none of it by itself; a
/// need is a statement the user sees before the service is used for anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Needs(u32);

impl Needs {
    /// Nothing: the service works within the sandbox of `takt-ipc`.
    pub const NONE: Self = Self(0);
    /// A graphics processor.
    pub const GPU: Self = Self(1);
    /// The network.
    pub const NETWORK: Self = Self(1 << 1);
    /// Files besides what Takt hands it (a model on disk).
    pub const FILES: Self = Self(1 << 2);
    /// Every need this build knows.
    const KNOWN: u32 = 0b111;

    /// These needs and those of `other`.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every need of `other` is in the set.
    #[must_use]
    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether the service needs nothing.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

impl std::fmt::Display for Needs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_none() {
            return f.write_str("nothing");
        }
        let names = [
            (Self::GPU, "gpu"),
            (Self::NETWORK, "network"),
            (Self::FILES, "files"),
        ];
        let mut first = true;
        for (need, name) in names {
            if self.has(need) {
                if !first {
                    f.write_str(", ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// Who a service is: the payload of [`kind::DESCRIBE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// Its name: 1 to [`MAX_NAME`] characters, printable ASCII.
    pub name: String,
    /// The version of the service itself (not of the protocol), a number of its own counting.
    pub version: u32,
    /// The jobs it does.
    pub offers: JobKinds,
    /// What it needs.
    pub needs: Needs,
}

impl Description {
    /// The payload of the frame.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 + self.name.len());
        put_u32(&mut out, self.version);
        put_u32(&mut out, self.offers.0);
        put_u32(&mut out, self.needs.0);
        put_text(&mut out, &self.name, MAX_NAME);
        out
    }

    /// Reads the payload of a frame of kind [`kind::DESCRIBE`].
    ///
    /// # Errors
    /// What the fields say. A name that is empty or has anything but printable ASCII and a need
    /// this build has no name for are [`ProtocolError::Invalid`]: a need Takt does not know is
    /// one it could not tell the user about.
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        let version = r.u32()?;
        let offers = JobKinds(r.u32()? & JobKinds::known());
        let needs = r.u32()?;
        let name = r.text(MAX_NAME)?;
        r.finish()?;
        if needs & !Needs::KNOWN != 0 {
            return Err(ProtocolError::Invalid("needs"));
        }
        if name.is_empty() || !name.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
            return Err(ProtocolError::Invalid("name of the service"));
        }
        Ok(Self {
            name: name.to_owned(),
            version,
            offers,
            needs: Needs(needs),
        })
    }
}

/// A time this protocol cannot carry: its time base is not a fraction of two numbers from 1 to
/// 2^31 - 1, or it is the smallest `i64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unrepresentable;

impl std::fmt::Display for Unrepresentable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a time the protocol cannot carry")
    }
}

impl std::error::Error for Unrepresentable {}

fn put_time(out: &mut Vec<u8>, time: Timestamp) -> Result<(), Unrepresentable> {
    let num = u32::try_from(time.base().num()).map_err(|_| Unrepresentable)?;
    let den = u32::try_from(time.base().den()).map_err(|_| Unrepresentable)?;
    let fits = |n: u32| (1..=MAX_BASE).contains(&n);
    if !fits(num) || !fits(den) || time.ticks() == i64::MIN {
        return Err(Unrepresentable);
    }
    put_i64(out, time.ticks());
    put_u32(out, num);
    put_u32(out, den);
    Ok(())
}

fn time(r: &mut Reader<'_>) -> Result<Timestamp, ProtocolError> {
    let ticks = r.i64()?;
    let num = r.u32()?;
    let den = r.u32()?;
    let fits = |n: u32| (1..=MAX_BASE).contains(&n);
    if !fits(num) || !fits(den) {
        return Err(ProtocolError::Invalid("time base"));
    }
    if ticks == i64::MIN {
        return Err(ProtocolError::Invalid("time"));
    }
    let base =
        Rational::new(i64::from(num), i64::from(den)).ok_or(ProtocolError::Invalid("time base"))?;
    Ok(Timestamp::new(ticks, base))
}

fn span(r: &mut Reader<'_>) -> Result<Span, ProtocolError> {
    let start = time(r)?;
    let end = time(r)?;
    Span::new(start, end).map_err(|_| ProtocolError::Invalid("span"))
}

fn zeros(r: &mut Reader<'_>, n: usize) -> Result<(), ProtocolError> {
    if r.bytes(n)?.iter().any(|&b| b != 0) {
        return Err(ProtocolError::Invalid("reserved bytes"));
    }
    Ok(())
}

/// A job: the payload of [`kind::START`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    /// What is asked for.
    pub kind: JobKind,
    /// The stretch of the medium the job is about.
    pub span: Span,
}

impl Start {
    /// The payload of the frame.
    ///
    /// # Errors
    /// [`Unrepresentable`] for a span whose times the protocol cannot carry.
    pub fn encode(&self) -> Result<Vec<u8>, Unrepresentable> {
        let mut out = Vec::with_capacity(4 + 2 * TIME_LEN);
        put_u16(&mut out, self.kind.code());
        put_u16(&mut out, 0);
        put_time(&mut out, self.span.start())?;
        put_time(&mut out, self.span.end())?;
        Ok(out)
    }

    /// Reads the payload of a frame of kind [`kind::START`].
    ///
    /// # Errors
    /// What the fields say; a kind this build has no name for is [`ProtocolError::Invalid`].
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        let kind = JobKind::from_code(r.u16()?).ok_or(ProtocolError::Invalid("job kind"))?;
        zeros(&mut r, 2)?;
        let span = span(&mut r)?;
        r.finish()?;
        Ok(Self { kind, span })
    }
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every result is there.
    Done,
    /// Takt gave it up.
    Cancelled,
    /// The service could not do it.
    Failed {
        /// A number of the service's own counting.
        code: u32,
        /// Why: foreign text, bounded, control characters replaced.
        text: String,
    },
}

/// The last record of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    /// How it ended.
    pub outcome: Outcome,
    /// The results the service wrote for the job before this record. Takt counts them too, and
    /// a service whose count is another one is ended.
    pub count: u64,
}

/// One record of the ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// A result of the job.
    Result(AiResult),
    /// The end of the job.
    End(End),
}

fn put_head(out: &mut Vec<u8>, tag: u8, job: u32) {
    out.clear();
    out.extend_from_slice(&[tag, 0, 0, 0]);
    put_u32(out, job);
}

/// Writes the record of `result` for the job `job` into `out` (what was in it is dropped).
///
/// # Errors
/// [`Unrepresentable`] for a time the protocol cannot carry; `out` is then to be thrown away.
pub fn result_record(
    job: u32,
    result: &AiResult,
    out: &mut Vec<u8>,
) -> Result<(), Unrepresentable> {
    match result {
        AiResult::Subtitle(cue) => {
            put_head(out, tag::SUBTITLE, job);
            put_time(out, cue.span().start())?;
            put_time(out, cue.span().end())?;
            put_text(out, cue.text(), MAX_TEXT);
        }
        AiResult::Marker(marker) => {
            put_head(out, tag::MARKER, job);
            put_time(out, marker.at())?;
            let kind = match marker.kind() {
                MarkerKind::Note => 1,
                MarkerKind::Chapter => 2,
                MarkerKind::Highlight => 3,
            };
            out.extend_from_slice(&[kind, 0, 0, 0]);
            put_text(out, marker.label(), MAX_LABEL);
        }
        AiResult::SceneChange(change) => {
            put_head(out, tag::SCENE, job);
            put_time(out, change.at())?;
            put_u16(out, change.confidence());
            put_u16(out, 0);
        }
        AiResult::Transcript(segment) => {
            put_head(out, tag::TRANSCRIPT, job);
            put_time(out, segment.span().start())?;
            put_time(out, segment.span().end())?;
            put_u32(out, segment.speaker().unwrap_or(0));
            out.extend_from_slice(&[u8::from(segment.speaker().is_some()), 0, 0, 0]);
            put_text(out, segment.text(), MAX_TEXT);
        }
        AiResult::Mask(mask) => {
            put_head(out, tag::MASK, job);
            put_time(out, mask.at())?;
            put_u32(out, mask.width());
            put_u32(out, mask.height());
            out.extend_from_slice(mask.data());
        }
    }
    Ok(())
}

/// Writes the record that ends the job `job` into `out` (what was in it is dropped).
pub fn end_record(job: u32, end: &End, out: &mut Vec<u8>) {
    put_head(out, tag::END, job);
    put_u64(out, end.count);
    let (outcome, code, text) = match &end.outcome {
        Outcome::Done => (0, 0, ""),
        Outcome::Cancelled => (1, 0, ""),
        Outcome::Failed { code, text } => (2, *code, text.as_str()),
    };
    put_u32(out, code);
    out.extend_from_slice(&[outcome, 0, 0, 0]);
    put_text(out, text, MAX_FAILURE_TEXT);
}

/// Reads one record: the job it belongs to and what it is.
///
/// # Errors
/// What the fields say; nothing of a record that fails is used.
pub fn parse_record(bytes: &[u8]) -> Result<(u32, Record), ProtocolError> {
    let mut r = Reader::new(bytes);
    let tag = r.u8()?;
    zeros(&mut r, 3)?;
    let job = r.u32()?;
    let record = match tag {
        tag::SUBTITLE => {
            let span = span(&mut r)?;
            let text = r.text(MAX_TEXT)?;
            let cue =
                SubtitleCue::new(span, text).map_err(|_| ProtocolError::Invalid("subtitle"))?;
            Record::Result(AiResult::Subtitle(cue))
        }
        tag::MARKER => {
            let at = time(&mut r)?;
            let kind = match r.u8()? {
                1 => MarkerKind::Note,
                2 => MarkerKind::Chapter,
                3 => MarkerKind::Highlight,
                _ => return Err(ProtocolError::Invalid("kind of a marker")),
            };
            zeros(&mut r, 3)?;
            let label = r.text(MAX_LABEL)?;
            let marker =
                Marker::new(at, kind, label).map_err(|_| ProtocolError::Invalid("marker"))?;
            Record::Result(AiResult::Marker(marker))
        }
        tag::SCENE => {
            let at = time(&mut r)?;
            let confidence = r.u16()?;
            zeros(&mut r, 2)?;
            let change = SceneChange::new(at, confidence)
                .map_err(|_| ProtocolError::Invalid("scene change"))?;
            Record::Result(AiResult::SceneChange(change))
        }
        tag::TRANSCRIPT => {
            let span = span(&mut r)?;
            let speaker = r.u32()?;
            let has_speaker = match r.u8()? {
                0 if speaker == 0 => false,
                1 => true,
                _ => return Err(ProtocolError::Invalid("speaker")),
            };
            zeros(&mut r, 3)?;
            let text = r.text(MAX_TEXT)?;
            let segment = TranscriptSegment::new(span, has_speaker.then_some(speaker), text)
                .map_err(|_| ProtocolError::Invalid("transcript"))?;
            Record::Result(AiResult::Transcript(segment))
        }
        tag::MASK => {
            let at = time(&mut r)?;
            let width = r.u32()?;
            let height = r.u32()?;
            // The sides are checked against the bytes that are there before anything is copied.
            let len = ImageMask::byte_len(width, height)
                .map_err(|_| ProtocolError::Invalid("sides of a mask"))?;
            if r.remaining() != len {
                return Err(ProtocolError::Invalid("size of a mask"));
            }
            let data = r.bytes(len)?.to_vec();
            let mask = ImageMask::new(at, width, height, data)
                .map_err(|_| ProtocolError::Invalid("mask"))?;
            Record::Result(AiResult::Mask(mask))
        }
        tag::END => {
            let count = r.u64()?;
            let code = r.u32()?;
            let outcome = r.u8()?;
            zeros(&mut r, 3)?;
            let text = r.text(MAX_FAILURE_TEXT)?;
            let outcome = match outcome {
                0 | 1 if code != 0 || !text.is_empty() => {
                    return Err(ProtocolError::Invalid("end of a job"));
                }
                0 => Outcome::Done,
                1 => Outcome::Cancelled,
                2 => Outcome::Failed {
                    code,
                    text: tame(text, MAX_FAILURE_TEXT),
                },
                _ => return Err(ProtocolError::Invalid("outcome")),
            };
            Record::End(End { outcome, count })
        }
        _ => return Err(ProtocolError::Invalid("tag of a record")),
    };
    r.finish()?;
    Ok((job, record))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: i64) -> Timestamp {
        Timestamp::from_millis(value)
    }

    fn span_ms(start: i64, end: i64) -> Span {
        Span::new(ms(start), ms(end)).expect("a span in order")
    }

    use crate::fuzzing::sample_results as samples;

    #[test]
    fn every_result_comes_back_as_written() {
        let mut out = vec![0xAA; 3];
        for result in samples() {
            result_record(7, &result, &mut out).expect("a time the protocol carries");
            assert_eq!(parse_record(&out), Ok((7, Record::Result(result))));
        }
    }

    #[test]
    fn every_end_comes_back_as_written() {
        let mut out = Vec::new();
        for outcome in [
            Outcome::Done,
            Outcome::Cancelled,
            Outcome::Failed {
                code: 3,
                text: "no model".to_owned(),
            },
        ] {
            let end = End { outcome, count: 12 };
            end_record(u32::MAX, &end, &mut out);
            assert_eq!(parse_record(&out), Ok((u32::MAX, Record::End(end))));
        }
    }

    #[test]
    fn a_record_cut_short_or_with_more_behind_it_is_refused() {
        let mut out = Vec::new();
        for result in samples() {
            result_record(1, &result, &mut out).expect("a time the protocol carries");
            for cut in 0..out.len() {
                assert!(parse_record(&out[..cut]).is_err(), "cut at {cut}");
            }
            out.push(0);
            assert!(parse_record(&out).is_err());
        }
        end_record(
            1,
            &End {
                outcome: Outcome::Done,
                count: 0,
            },
            &mut out,
        );
        for cut in 0..out.len() {
            assert!(parse_record(&out[..cut]).is_err(), "cut at {cut}");
        }
        out.push(0);
        assert_eq!(parse_record(&out), Err(ProtocolError::Trailing));
    }

    #[test]
    fn reserved_bytes_and_unknown_values_are_refused() {
        let mut out = Vec::new();
        result_record(1, &samples()[1], &mut out).expect("a marker");
        let mut bad = out.clone();
        bad[1] = 1;
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("reserved bytes"))
        );
        let mut bad = out.clone();
        bad[RECORD_HEAD + TIME_LEN] = 4;
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("kind of a marker"))
        );
        let mut bad = out.clone();
        bad[0] = 99;
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("tag of a record"))
        );
        // A time base of zero, and one beyond 2^31 - 1.
        let mut bad = out.clone();
        bad[RECORD_HEAD + 8..RECORD_HEAD + 12].fill(0);
        assert_eq!(parse_record(&bad), Err(ProtocolError::Invalid("time base")));
        let mut bad = out.clone();
        bad[RECORD_HEAD + 12..RECORD_HEAD + 16].copy_from_slice(&0x8000_0000_u32.to_le_bytes());
        assert_eq!(parse_record(&bad), Err(ProtocolError::Invalid("time base")));
        let mut bad = out;
        bad[RECORD_HEAD..RECORD_HEAD + 8].copy_from_slice(&i64::MIN.to_le_bytes());
        assert_eq!(parse_record(&bad), Err(ProtocolError::Invalid("time")));
    }

    #[test]
    fn what_the_types_refuse_the_parser_refuses() {
        let mut out = Vec::new();
        // A span that ends before it starts.
        result_record(1, &samples()[0], &mut out).expect("a cue");
        let (start, end) = (RECORD_HEAD, RECORD_HEAD + TIME_LEN);
        let mut bad = out.clone();
        bad[start..start + 8].copy_from_slice(&9000_i64.to_le_bytes());
        assert_eq!(parse_record(&bad), Err(ProtocolError::Invalid("span")));
        // A control character in a text.
        let mut bad = out.clone();
        let text = end + TIME_LEN + 2;
        bad[text] = 0x1b;
        assert_eq!(parse_record(&bad), Err(ProtocolError::Invalid("subtitle")));
        // Bytes that are no UTF-8.
        let mut bad = out.clone();
        bad[text] = 0xFF;
        assert_eq!(parse_record(&bad), Err(ProtocolError::Utf8));
        // A confidence above 1000.
        result_record(1, &samples()[2], &mut out).expect("a scene change");
        let at = RECORD_HEAD + TIME_LEN;
        out[at..at + 2].copy_from_slice(&1001_u16.to_le_bytes());
        assert_eq!(
            parse_record(&out),
            Err(ProtocolError::Invalid("scene change"))
        );
        // A speaker number without a speaker.
        result_record(1, &samples()[4], &mut out).expect("a segment");
        let speaker = RECORD_HEAD + 2 * TIME_LEN;
        out[speaker] = 5;
        assert_eq!(parse_record(&out), Err(ProtocolError::Invalid("speaker")));
    }

    #[test]
    fn a_mask_must_have_the_bytes_its_sides_say() {
        let mut out = Vec::new();
        result_record(1, &samples()[5], &mut out).expect("a mask");
        let width = RECORD_HEAD + TIME_LEN;
        let mut bad = out.clone();
        bad[width..width + 4].copy_from_slice(&4_u32.to_le_bytes());
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("size of a mask"))
        );
        // Sides that would ask for gigabytes are refused before anything is reserved.
        let mut bad = out.clone();
        bad[width..width + 8].copy_from_slice(&[0xFF; 8]);
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("sides of a mask"))
        );
        let mut bad = out;
        bad[width..width + 4].fill(0);
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("sides of a mask"))
        );
    }

    #[test]
    fn an_end_that_is_done_carries_no_failure() {
        let mut out = Vec::new();
        end_record(
            1,
            &End {
                outcome: Outcome::Done,
                count: 2,
            },
            &mut out,
        );
        let code = RECORD_HEAD + 8;
        let mut bad = out.clone();
        bad[code] = 1;
        assert_eq!(
            parse_record(&bad),
            Err(ProtocolError::Invalid("end of a job"))
        );
        let mut bad = out;
        bad[code + 4] = 3;
        assert_eq!(parse_record(&bad), Err(ProtocolError::Invalid("outcome")));
    }

    #[test]
    fn the_text_of_a_failure_is_tamed() {
        let mut out = Vec::new();
        let text = String::from_utf8(vec![b'n', b'o', 0x1b, b'[', b'm']).expect("ASCII");
        let end = End {
            outcome: Outcome::Failed { code: 1, text },
            count: 0,
        };
        end_record(1, &end, &mut out);
        let Ok((
            _,
            Record::End(End {
                outcome: Outcome::Failed { text, .. },
                ..
            }),
        )) = parse_record(&out)
        else {
            panic!("the end of a failed job");
        };
        assert!(!text.chars().any(char::is_control), "{text:?}");
    }

    #[test]
    fn a_description_comes_back_and_its_bounds_hold() {
        let description = Description {
            name: "null service".to_owned(),
            version: 3,
            offers: JobKinds::NONE.with(JobKind::Markers).with(JobKind::Masks),
            needs: Needs::GPU.with(Needs::FILES),
        };
        let bytes = description.encode();
        assert_eq!(Description::parse(&bytes), Ok(description.clone()));
        assert!(description.offers.has(JobKind::Masks));
        assert!(!description.offers.has(JobKind::Subtitles));
        assert_eq!(description.needs.to_string(), "gpu, files");
        assert_eq!(Needs::NONE.to_string(), "nothing");
        // A job of tomorrow is dropped, a need of tomorrow is refused.
        let mut more = bytes.clone();
        more[4..8].copy_from_slice(&(0x8000_0000_u32 | 1).to_le_bytes());
        let parsed = Description::parse(&more).expect("an unknown job is no error");
        assert_eq!(parsed.offers, JobKinds::NONE.with(JobKind::Markers));
        let mut more = bytes.clone();
        more[8] |= 0b1000;
        assert_eq!(
            Description::parse(&more),
            Err(ProtocolError::Invalid("needs"))
        );
        // The name is shown: nothing but printable ASCII, and not nothing.
        let mut bad = bytes.clone();
        bad[14] = 0x07;
        assert_eq!(
            Description::parse(&bad),
            Err(ProtocolError::Invalid("name of the service"))
        );
        // A name longer than the bound is refused, not cut: the bytes are what a service sent.
        for (len, fits) in [(MAX_NAME, true), (MAX_NAME + 1, false)] {
            let mut long = bytes[..12].to_vec();
            let name = "n".repeat(len);
            long.extend_from_slice(&u16::try_from(name.len()).unwrap_or(0).to_le_bytes());
            long.extend_from_slice(name.as_bytes());
            assert_eq!(Description::parse(&long).is_ok(), fits, "{len}");
        }
        let empty = Description {
            name: String::new(),
            ..description
        };
        assert!(Description::parse(&empty.encode()).is_err());
        for cut in 0..bytes.len() {
            assert!(Description::parse(&bytes[..cut]).is_err());
        }
    }

    #[test]
    fn a_start_comes_back_and_an_unknown_kind_is_refused() {
        for kind in JobKind::ALL {
            let start = Start {
                kind,
                span: span_ms(0, 60_000),
            };
            let bytes = start.encode().expect("a span the protocol carries");
            assert_eq!(Start::parse(&bytes), Ok(start));
            assert_eq!(JobKind::from_code(kind.code()), Some(kind));
        }
        let start = Start {
            kind: JobKind::Markers,
            span: span_ms(0, 1),
        };
        let mut bytes = start.encode().expect("a span the protocol carries");
        bytes[0] = 77;
        assert_eq!(
            Start::parse(&bytes),
            Err(ProtocolError::Invalid("job kind"))
        );
        assert_eq!(JobKind::from_code(0), None);
    }

    #[test]
    fn a_time_the_wire_cannot_carry_is_not_sent() {
        let huge = Rational::new(1, i64::from(u32::MAX)).expect("a time base");
        let far = Timestamp::new(1, huge);
        let span = Span::new(ms(0), far).expect("a span in order");
        assert_eq!(
            Start {
                kind: JobKind::Markers,
                span
            }
            .encode(),
            Err(Unrepresentable)
        );
        let marker = Marker::new(
            Timestamp::new(i64::MIN, Rational::MILLIS),
            MarkerKind::Note,
            "x",
        )
        .expect("a marker");
        let mut out = Vec::new();
        assert_eq!(
            result_record(1, &AiResult::Marker(marker), &mut out),
            Err(Unrepresentable)
        );
        let negative = Rational::new(-1, 1000).expect("a time base");
        let marker =
            Marker::new(Timestamp::new(1, negative), MarkerKind::Note, "x").expect("a marker");
        assert_eq!(
            result_record(1, &AiResult::Marker(marker), &mut out),
            Err(Unrepresentable)
        );
    }

    #[test]
    fn the_smallest_record_limit_holds_the_longest_text() {
        let text = "a".repeat(MAX_TEXT);
        let segment = TranscriptSegment::new(span_ms(0, 1), Some(1), text).expect("segment");
        let mut out = Vec::new();
        result_record(1, &AiResult::Transcript(segment), &mut out).expect("a segment");
        assert_eq!(out.len(), MIN_RECORD);
    }
}
