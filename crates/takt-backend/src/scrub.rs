// SPDX-License-Identifier: GPL-3.0-or-later
//! The scrubbing cache of the editor: decoded pictures around the playhead, within a budget.
//!
//! Scrubbing goes back and forth over the same few seconds, and a picture that has to be decoded
//! again costs a seek to the key frame before it. The cache keeps what was decoded and gives up
//! what is farthest from the playhead first. A picture behind the direction of the scrub counts
//! as twice as far: it is less likely to be asked for next.
//!
//! One cache holds the pictures of one track. What a picture is (a frame in memory, a handle to a
//! texture) is up to the caller, and so is its cost, in any unit (bytes, slots of a decoder).

use std::collections::BTreeMap;
use std::ops::Range;

use takt_core::{Rational, Timestamp};

struct Entry<V> {
    end: i64,
    cost: usize,
    value: V,
}

/// Pictures by the time they are on screen. Gives up the picture farthest from the playhead first.
pub struct ScrubCache<V> {
    budget: usize,
    used: usize,
    /// By the start of the picture in nanoseconds.
    entries: BTreeMap<i64, Entry<V>>,
    playhead: i64,
    backwards: bool,
}

fn nanos(at: Timestamp) -> Option<i64> {
    at.rescale(Rational::NANOS).map(Timestamp::ticks)
}

impl<V> ScrubCache<V> {
    /// An empty cache that holds pictures of at most `budget` cost together.
    #[must_use]
    pub const fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            entries: BTreeMap::new(),
            playhead: 0,
            backwards: false,
        }
    }

    /// The cost of all pictures held.
    #[must_use]
    pub const fn used(&self) -> usize {
        self.used
    }

    /// The number of pictures held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no picture is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Says where the playhead is. The direction of the scrub follows from the last position;
    /// a position that stands keeps it.
    pub fn set_playhead(&mut self, to: Timestamp) {
        let Some(to) = nanos(to) else { return };
        if to != self.playhead {
            self.backwards = to < self.playhead;
        }
        self.playhead = to;
    }

    /// The picture that is on screen at `at`: from its start up to, not with, its end.
    #[must_use]
    pub fn get(&self, at: Timestamp) -> Option<&V> {
        let at = nanos(at)?;
        let (_, entry) = self.entries.range(..=at).next_back()?;
        (at < entry.end).then_some(&entry.value)
    }

    /// Keeps the picture that is on screen from `start` for `duration`, and makes room for it.
    ///
    /// A picture with the same start is replaced. Returns whether the picture is held: not when
    /// it costs more than the whole budget, has no duration, or is farther from the playhead than
    /// everything that would have to go for it.
    pub fn insert(&mut self, start: Timestamp, duration: Timestamp, cost: usize, value: V) -> bool {
        let (Some(start), Some(duration)) = (nanos(start), nanos(duration)) else {
            return false;
        };
        if duration <= 0 {
            return false;
        }
        if let Some(old) = self.entries.remove(&start) {
            self.used -= old.cost;
        }
        if cost > self.budget {
            return false;
        }
        // Given back when the new picture turns out not to be worth the room after all.
        let mut gone: Vec<(i64, Entry<V>)> = Vec::new();
        while cost > self.budget - self.used {
            let (Some((&first, _)), Some((&last, _))) = (
                self.entries.first_key_value(),
                self.entries.last_key_value(),
            ) else {
                return false;
            };
            // The farthest picture is at one of the two ends.
            let farthest = if self.distance(first) >= self.distance(last) {
                first
            } else {
                last
            };
            if self.distance(start) > self.distance(farthest) {
                for (at, old) in gone {
                    self.used += old.cost;
                    self.entries.insert(at, old);
                }
                return false;
            }
            if let Some(old) = self.entries.remove(&farthest) {
                self.used -= old.cost;
                gone.push((farthest, old));
            }
        }
        self.used += cost;
        self.entries.insert(
            start,
            Entry {
                end: start.saturating_add(duration),
                cost,
                value,
            },
        );
        true
    }

    /// What to decode next: the stretches without a picture within `ahead` of the playhead in
    /// the direction of the scrub and `behind` it on the other side, nearest first and all of
    /// those ahead before those behind. Each stretch is to be decoded forward, from its start;
    /// one longer than `piece` comes in pieces, the one nearest the playhead first (a piece of
    /// zero or less leaves them whole). Nothing is asked for before the time zero.
    #[must_use]
    pub fn wanted(
        &self,
        ahead: Timestamp,
        behind: Timestamp,
        piece: Timestamp,
    ) -> Vec<Range<Timestamp>> {
        let (Some(ahead), Some(behind), Some(piece)) = (nanos(ahead), nanos(behind), nanos(piece))
        else {
            return Vec::new();
        };
        let (before, after) = if self.backwards {
            (ahead, behind)
        } else {
            (behind, ahead)
        };
        let head = self.playhead.max(0);
        let low = head.saturating_sub(before.max(0)).max(0);
        let high = head.saturating_add(after.max(0));
        let later = self.pieces(self.gaps(head, high), piece, false);
        let earlier = self.pieces(self.gaps(low, head), piece, true);
        let (mut first, second) = if self.backwards {
            (earlier, later)
        } else {
            (later, earlier)
        };
        first.extend(second);
        first
    }

    /// The stretches of `[from, to)` that no picture covers, in order of time.
    fn gaps(&self, from: i64, to: i64) -> Vec<Range<i64>> {
        let mut gaps = Vec::new();
        // The picture that starts before `from` may reach into the stretch.
        let mut covered = self
            .entries
            .range(..from)
            .next_back()
            .map_or(from, |(_, entry)| entry.end.max(from));
        for (&start, entry) in self.entries.range(from..to) {
            if start > covered {
                gaps.push(covered..start);
            }
            covered = covered.max(entry.end);
        }
        if covered < to {
            gaps.push(covered..to);
        }
        gaps
    }

    /// Cuts `gaps` into pieces of at most `piece` and orders them from the playhead outwards:
    /// with `earlier` the gaps lie before it.
    fn pieces(&self, gaps: Vec<Range<i64>>, piece: i64, earlier: bool) -> Vec<Range<Timestamp>> {
        let at = |nanos| Timestamp::new(nanos, Rational::NANOS);
        let mut all = Vec::new();
        let mut cut = |gap: Range<i64>| {
            let mut rest = gap;
            while rest.start < rest.end {
                let length = if piece > 0 { piece } else { i64::MAX };
                let next = if earlier {
                    let from = rest.end.saturating_sub(length).max(rest.start);
                    let next = from..rest.end;
                    rest.end = from;
                    next
                } else {
                    let to = rest.start.saturating_add(length).min(rest.end);
                    let next = rest.start..to;
                    rest.start = to;
                    next
                };
                all.push(at(next.start)..at(next.end));
            }
        };
        if earlier {
            gaps.into_iter().rev().for_each(&mut cut);
        } else {
            gaps.into_iter().for_each(&mut cut);
        }
        all
    }

    /// Forgets every picture, after a change of the track that makes them wrong.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }

    fn distance(&self, start: i64) -> u64 {
        let ahead = if self.backwards {
            start < self.playhead
        } else {
            start >= self.playhead
        };
        let distance = start.abs_diff(self.playhead);
        if ahead {
            distance
        } else {
            distance.saturating_mul(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(millis: i64) -> Timestamp {
        Timestamp::new(millis * 1_000_000, Rational::NANOS)
    }

    /// Pictures of 40 ms, each with its start in milliseconds as value and a cost of one.
    fn filled(budget: usize, starts: &[i64]) -> ScrubCache<i64> {
        let mut cache = ScrubCache::new(budget);
        for &start in starts {
            cache.insert(ms(start), ms(40), 1, start);
        }
        cache
    }

    fn held(cache: &ScrubCache<i64>, starts: &[i64]) -> Vec<i64> {
        starts
            .iter()
            .copied()
            .filter(|&start| cache.get(ms(start)) == Some(&start))
            .collect()
    }

    #[test]
    fn a_picture_answers_from_its_start_to_just_before_its_end() {
        let cache = filled(4, &[40]);
        assert_eq!(cache.get(ms(39)), None);
        assert_eq!(cache.get(ms(40)), Some(&40));
        assert_eq!(cache.get(ms(79)), Some(&40));
        assert_eq!(cache.get(ms(80)), None);
    }

    #[test]
    fn a_time_in_another_base_finds_the_same_picture() {
        let cache = filled(4, &[40]);
        let millis = Rational::new(1, 1_000).unwrap();
        assert_eq!(cache.get(Timestamp::new(41, millis)), Some(&40));
    }

    #[test]
    fn the_picture_behind_the_scrub_goes_before_the_one_as_far_ahead() {
        let mut cache = filled(3, &[60, 100, 140]);
        cache.set_playhead(ms(100));
        assert!(cache.insert(ms(120), ms(20), 1, 120));
        assert_eq!(held(&cache, &[60, 100, 120, 140]), [100, 120, 140]);

        // Backwards the other side is ahead.
        let mut cache = filled(3, &[60, 100, 140]);
        cache.set_playhead(ms(200));
        cache.set_playhead(ms(100));
        assert!(cache.insert(ms(80), ms(20), 1, 80));
        assert_eq!(held(&cache, &[60, 80, 100, 140]), [60, 80, 100]);
    }

    #[test]
    fn a_picture_farther_than_everything_held_is_not_kept() {
        let mut cache = filled(2, &[0, 40]);
        cache.set_playhead(ms(10));
        assert!(!cache.insert(ms(4_000), ms(40), 1, 4_000));
        assert_eq!(held(&cache, &[0, 40, 4_000]), [0, 40]);
    }

    #[test]
    fn a_picture_that_is_not_kept_costs_none_of_the_others() {
        let mut cache = ScrubCache::new(4);
        cache.insert(ms(1_000), ms(40), 1, 1_000);
        cache.insert(ms(40), ms(40), 2, 40);
        cache.set_playhead(ms(40));
        // Farther than the picture at the playhead, nearer than the other one.
        assert!(!cache.insert(ms(100), ms(40), 3, 100));
        assert_eq!(held(&cache, &[40, 100, 1_000]), [40, 1_000]);
        assert_eq!(cache.used(), 3);
    }

    #[test]
    fn a_dear_picture_takes_the_room_of_several_and_one_too_dear_none() {
        let mut cache = filled(3, &[0, 40, 80]);
        cache.set_playhead(ms(80));
        assert!(!cache.insert(ms(80), ms(40), 4, 80));
        assert_eq!(held(&cache, &[0, 40]), [0, 40]);
        assert_eq!(cache.used(), 2);
        assert!(cache.insert(ms(120), ms(40), 3, 120));
        assert_eq!(held(&cache, &[0, 40, 120]), [120]);
        assert_eq!(cache.used(), 3);
    }

    #[test]
    fn a_picture_with_the_same_start_is_replaced_and_counted_once() {
        let mut cache = filled(2, &[0]);
        assert!(cache.insert(ms(0), ms(80), 2, 7));
        assert_eq!((cache.len(), cache.used()), (1, 2));
        assert_eq!(cache.get(ms(79)), Some(&7));
    }

    #[test]
    fn a_picture_without_duration_is_not_kept() {
        let mut cache = ScrubCache::new(2);
        assert!(!cache.insert(ms(0), ms(0), 1, 0));
        assert!(cache.is_empty());
    }

    fn stretches(cache: &ScrubCache<i64>, ahead: i64, behind: i64, piece: i64) -> Vec<(i64, i64)> {
        let millis = |at: Timestamp| at.ticks() / 1_000_000;
        cache
            .wanted(ms(ahead), ms(behind), ms(piece))
            .into_iter()
            .map(|r| (millis(r.start), millis(r.end)))
            .collect()
    }

    #[test]
    fn what_is_wanted_is_ahead_first_then_behind_and_without_what_is_held() {
        let mut cache = filled(8, &[100, 180]);
        cache.set_playhead(ms(110));
        // The picture at the playhead runs to 140, the next one stands from 180 to 220.
        assert_eq!(
            stretches(&cache, 200, 50, 0),
            [(140, 180), (220, 310), (60, 100)]
        );
    }

    #[test]
    fn a_long_stretch_comes_in_pieces_from_the_playhead_outwards() {
        let mut cache = ScrubCache::<i64>::new(8);
        cache.set_playhead(ms(100));
        assert_eq!(
            stretches(&cache, 100, 100, 40),
            [
                (100, 140),
                (140, 180),
                (180, 200),
                (60, 100),
                (20, 60),
                (0, 20)
            ]
        );
    }

    #[test]
    fn backwards_the_earlier_side_is_ahead_and_nothing_is_before_zero() {
        let mut cache = ScrubCache::<i64>::new(8);
        cache.set_playhead(ms(500));
        cache.set_playhead(ms(100));
        assert_eq!(
            stretches(&cache, 150, 60, 50),
            [(50, 100), (0, 50), (100, 150), (150, 160)]
        );
    }

    #[test]
    fn a_stretch_that_is_held_all_over_wants_nothing() {
        let mut cache = filled(8, &[0, 40, 80]);
        cache.set_playhead(ms(40));
        assert_eq!(stretches(&cache, 80, 40, 0), []);
    }

    #[test]
    fn clear_forgets_all_and_their_cost() {
        let mut cache = filled(2, &[0, 40]);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.used(), 0);
    }
}
