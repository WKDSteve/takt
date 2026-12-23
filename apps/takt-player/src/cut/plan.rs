// SPDX-License-Identifier: GPL-3.0-or-later
//! What is to be kept of a file, and where a cut without re-encoding can really be.
//!
//! A picture that is copied can only be decoded from a keyframe on. So a part begins at the keyframe
//! at or before its mark and ends at the first keyframe at or after it (or the end of the file):
//! nothing that was marked is lost, and what comes along is less than the distance of two keyframes.

/// A part of the file between two marks, in milliseconds of the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    /// The first moment that is kept.
    pub start: i64,
    /// The first moment that is not.
    pub end: i64,
}

/// Most parts of one export: each is an input of its own for ffmpeg.
pub const MAX_PARTS: usize = 50;

/// The marks of one file: the parts to keep, in the order of the file and apart from each other, and
/// a start that waits for its end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    parts: Vec<Part>,
    open: Option<i64>,
}

impl Marks {
    /// The parts, in the order of the file.
    #[must_use]
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// The start that has no end yet.
    #[must_use]
    pub const fn open(&self) -> Option<i64> {
        self.open
    }

    /// Whether nothing is marked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty() && self.open.is_none()
    }

    /// A part starts at `millis`; a start before it that has no end is replaced.
    pub fn start_at(&mut self, millis: i64) {
        self.open = Some(millis.max(0));
    }

    /// The part ends at `millis`. Without a start it starts where the part before `millis` ended, or
    /// with the file. Parts that touch or overlap become one.
    ///
    /// # Errors
    ///
    /// A text for the user: the end is not after the start, or there are too many parts.
    pub fn end_at(&mut self, millis: i64) -> Result<(), String> {
        let start = self.open.unwrap_or_else(|| {
            self.parts
                .iter()
                .map(|part| part.end)
                .filter(|end| *end < millis)
                .max()
                .unwrap_or(0)
        });
        if millis <= start {
            return Err("the part would end before it starts".to_owned());
        }
        if self.parts.len() >= MAX_PARTS {
            return Err(format!("no more than {MAX_PARTS} parts"));
        }
        self.open = None;
        self.parts.push(Part { start, end: millis });
        self.parts.sort_unstable_by_key(|part| part.start);
        self.parts = joined(&self.parts);
        Ok(())
    }

    /// Takes the part `index` away.
    pub fn remove(&mut self, index: usize) {
        if index < self.parts.len() {
            self.parts.remove(index);
        }
    }

    /// Takes all marks away.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// `parts` (sorted by their start) with those that touch or overlap made one.
fn joined(parts: &[Part]) -> Vec<Part> {
    let mut out: Vec<Part> = Vec::with_capacity(parts.len());
    for part in parts {
        match out.last_mut() {
            Some(last) if part.start <= last.end => last.end = last.end.max(part.end),
            _ => out.push(*part),
        }
    }
    out
}

/// A part as it is cut, in microseconds since the start of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut {
    /// The time of its first keyframe.
    pub start: i64,
    /// The time of the keyframe after its last picture, or the end of the file.
    pub end: i64,
}

impl Cut {
    /// How long it is, in microseconds.
    #[must_use]
    pub const fn length(self) -> i64 {
        self.end.saturating_sub(self.start)
    }

    /// Its marks in milliseconds, for the display.
    #[must_use]
    pub const fn millis(self) -> Part {
        Part {
            start: self.start / 1000,
            end: self.end / 1000,
        }
    }
}

/// What `parts` become when they are cut at `keyframes` (sorted, microseconds since the start of the
/// file) in a file that ends at `end`. Parts whose cuts touch or overlap become one; a part behind
/// the end of the file, or a file without keyframes, gives none.
#[must_use]
pub fn cuts(parts: &[Part], keyframes: &[i64], end: i64) -> Vec<Cut> {
    let Some(first) = keyframes.first() else {
        return Vec::new();
    };
    let slid: Vec<Part> = parts
        .iter()
        .filter_map(|part| {
            // A mark counts whole milliseconds and a keyframe microseconds: one that lies in the
            // millisecond of the mark is at the mark, not after it.
            let (from, to) = (
                part.start.saturating_mul(1000).saturating_add(999),
                part.end.saturating_mul(1000),
            );
            if from >= end {
                return None;
            }
            let after = keyframes.partition_point(|key| *key <= from);
            let start = after
                .checked_sub(1)
                .and_then(|i| keyframes.get(i))
                .unwrap_or(first);
            let stop = keyframes
                .get(keyframes.partition_point(|key| *key < to))
                .copied()
                .unwrap_or(end)
                .min(end);
            (stop > *start).then_some(Part {
                start: *start,
                end: stop,
            })
        })
        .collect();
    joined(&slid)
        .into_iter()
        .map(|part| Cut {
            start: part.start,
            end: part.end,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(start: i64, end: i64) -> Part {
        Part { start, end }
    }

    #[test]
    fn marks_become_parts_in_the_order_of_the_file() {
        let mut marks = Marks::default();
        assert!(marks.is_empty());
        marks.start_at(20_000);
        assert_eq!(marks.open(), Some(20_000));
        marks.end_at(30_000).unwrap();
        marks.start_at(5_000);
        marks.start_at(1_000);
        marks.end_at(9_000).unwrap();
        assert_eq!(marks.parts(), [part(1_000, 9_000), part(20_000, 30_000)]);
        // Overlapping and touching parts are one.
        marks.start_at(8_000);
        marks.end_at(20_000).unwrap();
        assert_eq!(marks.parts(), [part(1_000, 30_000)]);
        marks.remove(7);
        marks.remove(0);
        assert!(marks.is_empty());
    }

    #[test]
    fn an_end_without_a_start_takes_what_is_before_it() {
        let mut marks = Marks::default();
        marks.end_at(4_000).unwrap();
        assert_eq!(
            marks.parts(),
            [part(0, 4_000)],
            "from the start of the file"
        );
        marks.start_at(10_000);
        assert!(marks.end_at(10_000).is_err(), "no part of nothing");
        assert_eq!(marks.open(), Some(10_000), "the start still waits");
        assert!(marks.end_at(3_000).is_err());
    }

    #[test]
    fn there_is_a_most_of_parts() {
        let mut marks = Marks::default();
        for i in 0..=i64::try_from(MAX_PARTS).unwrap() {
            marks.start_at(i * 1000);
            let ended = marks.end_at(i * 1000 + 500);
            assert_eq!(ended.is_ok(), i < i64::try_from(MAX_PARTS).unwrap());
        }
        assert_eq!(marks.parts().len(), MAX_PARTS);
    }

    /// Keyframes every two seconds of a file of ten and a half.
    const KEYS: [i64; 6] = [0, 2_000_000, 4_000_000, 6_000_000, 8_000_000, 10_000_000];
    const END: i64 = 10_500_000;

    fn cut(start: i64, end: i64) -> Cut {
        Cut { start, end }
    }

    #[test]
    fn a_cut_slides_outwards_to_the_keyframes() {
        assert_eq!(
            cuts(&[part(2_500, 5_000)], &KEYS, END),
            [cut(2_000_000, 6_000_000)]
        );
        // Marks at keyframes stay where they are.
        assert_eq!(
            cuts(&[part(2_000, 6_000)], &KEYS, END),
            [cut(2_000_000, 6_000_000)]
        );
        // After the last keyframe there is only the end of the file.
        assert_eq!(
            cuts(&[part(9_000, 10_200)], &KEYS, END),
            [cut(8_000_000, END)]
        );
        assert_eq!(cuts(&[part(0, 99_000)], &KEYS, END), [cut(0, END)]);
    }

    #[test]
    fn a_mark_in_the_millisecond_of_a_keyframe_is_at_it() {
        // 24000/1001 pictures a second: the keyframe is at 2.002 s and 833 us.
        let keys = [0, 2_002_833, 4_005_666];
        assert_eq!(
            cuts(&[part(2_002, 4_005)], &keys, 9_000_000),
            [cut(2_002_833, 4_005_666)]
        );
    }

    #[test]
    fn cuts_that_meet_become_one() {
        assert_eq!(
            cuts(&[part(500, 1_000), part(2_100, 3_000)], &KEYS, END),
            [cut(0, 4_000_000)]
        );
        assert_eq!(
            cuts(&[part(500, 1_000), part(4_100, 5_000)], &KEYS, END),
            [cut(0, 2_000_000), cut(4_000_000, 6_000_000)]
        );
    }

    #[test]
    fn nothing_comes_of_nothing() {
        assert!(cuts(&[part(0, 1_000)], &[], END).is_empty());
        assert!(cuts(&[part(20_000, 30_000)], &KEYS, END).is_empty());
        assert!(cuts(&[], &KEYS, END).is_empty());
        // Before the first keyframe: from it on.
        assert_eq!(
            cuts(&[part(0, 1_000)], &[80_000, 2_080_000], END),
            [cut(80_000, 2_080_000)]
        );
    }
}
