// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What an AI service hands back: subtitle lines, markers, scene changes, a transcript, image
//! masks.
//!
//! These are the result types of the helper processes of zone 3 (`docs/AI-PROTOCOL.md`). They
//! live here so that every part of Takt reads them the same way, whichever service made them.
//!
//! # Trust
//!
//! A result comes from another process, and its text from a model: neither is trusted. The only
//! way to one of these values is its constructor, and each constructor checks what it is given:
//! an end is never before its start, a text is bounded and carries no control character and no
//! character that turns the reading direction around, a mask has exactly as many bytes as its
//! sides say. So a value of these types can be shown and stored without a second look.
//!
//! Time is a [`Timestamp`], as everywhere in Takt.

use crate::error::{Error, Result};
use crate::time::Timestamp;

/// Longest text of a subtitle line or of a part of a transcript, in bytes.
pub const MAX_TEXT: usize = 4096;

/// Longest label of a marker, in bytes.
pub const MAX_LABEL: usize = 256;

/// Longest side of an image mask, in pixels.
pub const MAX_MASK_SIDE: u32 = 8192;

/// The highest confidence: a thousand parts in a thousand.
pub const FULL_CONFIDENCE: u16 = 1000;

/// A stretch of media time. The end is never before the start; a span may be empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    start: Timestamp,
    end: Timestamp,
}

impl Span {
    /// The span from `start` to `end`.
    ///
    /// # Errors
    /// [`Error::InvalidAiResult`] when `end` is before `start`.
    pub fn new(start: Timestamp, end: Timestamp) -> Result<Self> {
        if end < start {
            return Err(Error::InvalidAiResult("a span ends before it starts"));
        }
        Ok(Self { start, end })
    }

    /// Where it starts.
    #[must_use]
    pub const fn start(&self) -> Timestamp {
        self.start
    }

    /// Where it ends.
    #[must_use]
    pub const fn end(&self) -> Timestamp {
        self.end
    }

    /// Whether `at` lies in the span: from the start on, before the end.
    #[must_use]
    pub fn contains(&self, at: Timestamp) -> bool {
        self.start <= at && at < self.end
    }
}

/// Checks a text of a result: not empty, at most `max` bytes, no control character besides the
/// line feed where `lines` allows it, no other character that breaks a line (the separators of
/// lines and paragraphs), and no character that overrides or isolates the direction of reading
/// (they can make a text show something else than it says).
fn checked_text(text: &str, max: usize, lines: bool) -> Result<()> {
    if text.is_empty() {
        return Err(Error::InvalidAiResult("a text is empty"));
    }
    if text.len() > max {
        return Err(Error::InvalidAiResult("a text is too long"));
    }
    for c in text.chars() {
        if c.is_control() && !(lines && c == '\n') {
            return Err(Error::InvalidAiResult("a text has a control character"));
        }
        if matches!(u32::from(c), 0x2028 | 0x2029) {
            return Err(Error::InvalidAiResult("a text has a hidden line break"));
        }
        if matches!(u32::from(c), 0x202A..=0x202E | 0x2066..=0x2069) {
            return Err(Error::InvalidAiResult(
                "a text overrides the direction of reading",
            ));
        }
    }
    Ok(())
}

/// One line of a subtitle track: a text and when it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    span: Span,
    text: String,
}

impl SubtitleCue {
    /// A line that shows during `span`. The text may have line feeds.
    ///
    /// # Errors
    /// [`Error::InvalidAiResult`] for a text that is empty, longer than [`MAX_TEXT`] or carries
    /// a character that is not allowed.
    pub fn new(span: Span, text: impl Into<String>) -> Result<Self> {
        let text = text.into();
        checked_text(&text, MAX_TEXT, true)?;
        Ok(Self { span, text })
    }

    /// When it shows.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// What it says.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// What a marker stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkerKind {
    /// A place worth a look, nothing more.
    Note,
    /// The start of a chapter.
    Chapter,
    /// A place the service found remarkable.
    Highlight,
}

/// A point in time with a label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    at: Timestamp,
    kind: MarkerKind,
    label: String,
}

impl Marker {
    /// A marker at `at`. The label is one line.
    ///
    /// # Errors
    /// [`Error::InvalidAiResult`] for a label that is empty, longer than [`MAX_LABEL`] or
    /// carries a character that is not allowed (a line feed among them).
    pub fn new(at: Timestamp, kind: MarkerKind, label: impl Into<String>) -> Result<Self> {
        let label = label.into();
        checked_text(&label, MAX_LABEL, false)?;
        Ok(Self { at, kind, label })
    }

    /// Where it stands.
    #[must_use]
    pub const fn at(&self) -> Timestamp {
        self.at
    }

    /// What it stands for.
    #[must_use]
    pub const fn kind(&self) -> MarkerKind {
        self.kind
    }

    /// Its label.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }
}

/// A cut: the picture at this time belongs to another scene than the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneChange {
    at: Timestamp,
    confidence: u16,
}

impl SceneChange {
    /// A scene change at `at`. The confidence is in parts of a thousand, a whole number: it is
    /// compared and sorted, never shown as more exact than it is.
    ///
    /// # Errors
    /// [`Error::InvalidAiResult`] for a confidence above [`FULL_CONFIDENCE`].
    pub const fn new(at: Timestamp, confidence: u16) -> Result<Self> {
        if confidence > FULL_CONFIDENCE {
            return Err(Error::InvalidAiResult("a confidence is above 1000"));
        }
        Ok(Self { at, confidence })
    }

    /// The first picture of the new scene.
    #[must_use]
    pub const fn at(&self) -> Timestamp {
        self.at
    }

    /// How sure the service is, in parts of a thousand.
    #[must_use]
    pub const fn confidence(&self) -> u16 {
        self.confidence
    }
}

/// A part of a transcript: what was said during a stretch of time, and by whom when the service
/// tells speakers apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSegment {
    span: Span,
    speaker: Option<u32>,
    text: String,
}

impl TranscriptSegment {
    /// What was said during `span`. `speaker` is a number the service gives each voice; it
    /// means nothing beyond "the same voice as the other parts with this number".
    ///
    /// # Errors
    /// [`Error::InvalidAiResult`] for a text that is empty, longer than [`MAX_TEXT`] or carries
    /// a character that is not allowed.
    pub fn new(span: Span, speaker: Option<u32>, text: impl Into<String>) -> Result<Self> {
        let text = text.into();
        checked_text(&text, MAX_TEXT, true)?;
        Ok(Self {
            span,
            speaker,
            text,
        })
    }

    /// When it was said.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// Which voice, when the service tells them apart.
    #[must_use]
    pub const fn speaker(&self) -> Option<u32> {
        self.speaker
    }

    /// What was said.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// A mask over one picture: one byte per pixel, row by row from the top, 0 for "not part of it"
/// up to 255 for "part of it".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMask {
    at: Timestamp,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl ImageMask {
    /// A mask for the picture at `at`.
    ///
    /// # Errors
    /// [`Error::InvalidGeometry`] for a side of 0 or above [`MAX_MASK_SIDE`], and
    /// [`Error::InvalidAiResult`] when `data` does not have `width * height` bytes.
    pub fn new(at: Timestamp, width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        let len = Self::byte_len(width, height)?;
        if data.len() != len {
            return Err(Error::InvalidAiResult(
                "a mask has another size than its sides say",
            ));
        }
        Ok(Self {
            at,
            width,
            height,
            data,
        })
    }

    /// The bytes a mask of these sides has.
    ///
    /// # Errors
    /// [`Error::InvalidGeometry`] for a side of 0 or above [`MAX_MASK_SIDE`].
    pub fn byte_len(width: u32, height: u32) -> Result<usize> {
        let bad = Error::InvalidGeometry { width, height };
        if width == 0 || height == 0 || width > MAX_MASK_SIDE || height > MAX_MASK_SIDE {
            return Err(bad);
        }
        usize::try_from(u64::from(width) * u64::from(height)).map_err(|_| bad)
    }

    /// The picture it belongs to.
    #[must_use]
    pub const fn at(&self) -> Timestamp {
        self.at
    }

    /// Pixels per row.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Rows.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The bytes, row by row from the top.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

/// One result of a job, whatever its type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiResult {
    /// A line of a subtitle track.
    Subtitle(SubtitleCue),
    /// A marker.
    Marker(Marker),
    /// A scene change.
    SceneChange(SceneChange),
    /// A part of a transcript.
    Transcript(TranscriptSegment),
    /// An image mask.
    Mask(ImageMask),
}

impl AiResult {
    /// The time the result is sorted by: its start, or the point it stands at.
    #[must_use]
    pub const fn at(&self) -> Timestamp {
        match self {
            Self::Subtitle(cue) => cue.span.start,
            Self::Marker(marker) => marker.at,
            Self::SceneChange(change) => change.at,
            Self::Transcript(segment) => segment.span.start,
            Self::Mask(mask) => mask.at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Rational;

    fn ms(value: i64) -> Timestamp {
        Timestamp::from_millis(value)
    }

    fn span(start: i64, end: i64) -> Span {
        Span::new(ms(start), ms(end)).expect("a span in order")
    }

    #[test]
    fn a_span_never_ends_before_it_starts() {
        assert!(Span::new(ms(10), ms(9)).is_err());
        assert!(Span::new(ms(10), ms(10)).is_ok());
        // The same instant in two time bases is in order, and one tick earlier is not.
        let in_samples = Timestamp::from_samples(480, 48_000).expect("a sample rate");
        assert!(Span::new(ms(10), in_samples).is_ok());
        let earlier = Timestamp::from_samples(479, 48_000).expect("a sample rate");
        assert!(Span::new(ms(10), earlier).is_err());
    }

    #[test]
    fn a_span_contains_its_start_and_not_its_end() {
        let s = span(100, 200);
        assert!(s.contains(ms(100)));
        assert!(s.contains(Timestamp::new(199_999, Rational::MICROS)));
        assert!(!s.contains(ms(200)));
        assert!(!s.contains(ms(99)));
        assert!(!span(5, 5).contains(ms(5)));
    }

    #[test]
    fn a_text_is_bounded() {
        assert!(SubtitleCue::new(span(0, 1), "").is_err());
        assert!(SubtitleCue::new(span(0, 1), "a".repeat(MAX_TEXT)).is_ok());
        assert!(SubtitleCue::new(span(0, 1), "a".repeat(MAX_TEXT + 1)).is_err());
        assert!(Marker::new(ms(0), MarkerKind::Note, "a".repeat(MAX_LABEL)).is_ok());
        assert!(Marker::new(ms(0), MarkerKind::Note, "a".repeat(MAX_LABEL + 1)).is_err());
        assert!(TranscriptSegment::new(span(0, 1), None, "a".repeat(MAX_TEXT + 1)).is_err());
    }

    #[test]
    fn a_text_carries_no_control_character() {
        let escape = String::from_utf8(vec![b'a', 0x1b, b'[', b'2', b'J']).expect("ASCII");
        assert!(SubtitleCue::new(span(0, 1), escape.as_str()).is_err());
        assert!(Marker::new(ms(0), MarkerKind::Chapter, escape.as_str()).is_err());
        assert!(TranscriptSegment::new(span(0, 1), Some(1), escape).is_err());
        let nul = String::from_utf8(vec![b'a', 0]).expect("ASCII");
        assert!(SubtitleCue::new(span(0, 1), nul).is_err());
        let tab = String::from_utf8(vec![b'a', 9, b'b']).expect("ASCII");
        assert!(SubtitleCue::new(span(0, 1), tab).is_err());
        // A line feed belongs to a subtitle and to a transcript, not to a label.
        let two_lines = String::from_utf8(vec![b'a', 10, b'b']).expect("ASCII");
        assert!(SubtitleCue::new(span(0, 1), two_lines.as_str()).is_ok());
        assert!(TranscriptSegment::new(span(0, 1), None, two_lines.as_str()).is_ok());
        assert!(Marker::new(ms(0), MarkerKind::Note, two_lines).is_err());
        // The carriage return is a control character like the others.
        let carriage = String::from_utf8(vec![b'a', 13, 10, b'b']).expect("ASCII");
        assert!(SubtitleCue::new(span(0, 1), carriage).is_err());
    }

    #[test]
    fn a_text_cannot_turn_its_reading_direction_around() {
        for code in [
            0x202A_u32, 0x202B, 0x202C, 0x202D, 0x202E, 0x2066, 0x2067, 0x2068, 0x2069,
        ] {
            let mut text = String::from("abc");
            text.push(char::from_u32(code).expect("a scalar value"));
            text.push_str("def");
            assert!(
                SubtitleCue::new(span(0, 1), text.as_str()).is_err(),
                "U+{code:04X}"
            );
            assert!(Marker::new(ms(0), MarkerKind::Note, text).is_err());
        }
        // The line feed is the one line break: the separators of lines and paragraphs are none.
        for code in [0x2028_u32, 0x2029] {
            let mut text = String::from("abc");
            text.push(char::from_u32(code).expect("a scalar value"));
            assert!(
                SubtitleCue::new(span(0, 1), text.as_str()).is_err(),
                "U+{code:04X}"
            );
            assert!(Marker::new(ms(0), MarkerKind::Note, text).is_err());
        }
        // Text in a script that reads from right to left is text like any other.
        let hebrew: String = [0x05E9_u32, 0x05DC, 0x05D5, 0x05DD]
            .iter()
            .filter_map(|&c| char::from_u32(c))
            .collect();
        assert_eq!(hebrew.chars().count(), 4);
        assert!(SubtitleCue::new(span(0, 1), hebrew).is_ok());
    }

    #[test]
    fn a_confidence_is_at_most_a_thousand() {
        assert!(SceneChange::new(ms(0), 0).is_ok());
        assert!(SceneChange::new(ms(0), FULL_CONFIDENCE).is_ok());
        assert!(SceneChange::new(ms(0), FULL_CONFIDENCE + 1).is_err());
    }

    #[test]
    fn a_mask_has_the_bytes_its_sides_say() {
        assert!(ImageMask::new(ms(0), 4, 3, vec![0; 12]).is_ok());
        assert!(ImageMask::new(ms(0), 4, 3, vec![0; 11]).is_err());
        assert!(ImageMask::new(ms(0), 4, 3, vec![0; 13]).is_err());
        assert_eq!(
            ImageMask::new(ms(0), 0, 3, Vec::new()),
            Err(Error::InvalidGeometry {
                width: 0,
                height: 3
            })
        );
        assert!(ImageMask::byte_len(MAX_MASK_SIDE, MAX_MASK_SIDE).is_ok());
        assert!(ImageMask::byte_len(MAX_MASK_SIDE + 1, 1).is_err());
        assert!(ImageMask::byte_len(1, MAX_MASK_SIDE + 1).is_err());
        assert!(ImageMask::byte_len(u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn a_result_is_sorted_by_its_start() {
        let cue = SubtitleCue::new(span(300, 400), "three").expect("a cue");
        let marker = Marker::new(ms(100), MarkerKind::Highlight, "one").expect("a marker");
        let change = SceneChange::new(ms(200), 900).expect("a scene change");
        let segment = TranscriptSegment::new(span(50, 60), Some(2), "zero").expect("a segment");
        let mask = ImageMask::new(ms(500), 1, 1, vec![255]).expect("a mask");
        let mut results = [
            AiResult::Mask(mask),
            AiResult::Subtitle(cue),
            AiResult::SceneChange(change),
            AiResult::Marker(marker),
            AiResult::Transcript(segment),
        ];
        results.sort_by_key(AiResult::at);
        let order: Vec<i64> = results.iter().map(|r| r.at().ticks()).collect();
        assert_eq!(order, [50, 100, 200, 300, 500]);
    }
}
