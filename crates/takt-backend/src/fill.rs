// SPDX-License-Identifier: GPL-3.0-or-later
//! Filling the scrubbing cache from a source: the stretches that [`ScrubCache::wanted`] names,
//! decoded forward one picture at a time.
//!
//! The filler never blocks. One step pulls at most one picture, so the caller can change its plan
//! between two of them, when the playhead has moved on.

use std::collections::VecDeque;
use std::ops::Range;

use takt_clock::TimelineClock;
use takt_core::{Rational, Timestamp, VideoFrame};

use crate::{ScrubCache, SeekMode, VideoBackend};

/// What a step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing is planned: every stretch is done, or the cache takes no more.
    Idle,
    /// The source has no picture yet.
    Waiting,
    /// The source moved on by one picture, or reached its end.
    Decoded,
}

/// A picture that waits for the next one, which tells how long it is on screen.
struct Held<V> {
    start: i64,
    cost: usize,
    value: V,
}

/// Fills one [`ScrubCache`] from one source.
pub struct ScrubFill<V> {
    /// The nominal time a picture is on screen, for one without a successor.
    frame: i64,
    queue: VecDeque<Range<i64>>,
    current: Option<Range<i64>>,
    held: Option<Held<V>>,
    /// The end of the stretch the source has just run past: a stretch that starts there goes on
    /// without a jump.
    reached: Option<i64>,
}

fn nanos(at: Timestamp) -> Option<i64> {
    at.rescale(Rational::NANOS).map(Timestamp::ticks)
}

impl<V> ScrubFill<V> {
    /// A filler for a source whose pictures are on screen for `frame_duration` nanoseconds.
    #[must_use]
    pub const fn new(frame_duration: i64) -> Self {
        Self {
            frame: if frame_duration > 0 {
                frame_duration
            } else {
                1
            },
            queue: VecDeque::new(),
            current: None,
            held: None,
            reached: None,
        }
    }

    /// Takes these stretches as what there is to do, in their order. A stretch that is being
    /// decoded goes on when the first of the new ones ends where it does.
    pub fn plan(&mut self, stretches: Vec<Range<Timestamp>>) {
        let mut queue: VecDeque<Range<i64>> = stretches
            .into_iter()
            .filter_map(|r| Some(nanos(r.start)?..nanos(r.end)?))
            .filter(|r| r.start < r.end)
            .collect();
        match (&self.current, queue.front()) {
            (Some(current), Some(first)) if current.end == first.end => {
                queue.pop_front();
            }
            (Some(_), _) => {
                self.current = None;
                self.held = None;
                self.reached = None;
            }
            (None, _) => {}
        }
        self.queue = queue;
    }

    /// Pulls at most one picture from `source` into `cache`. `keep` turns a decoded frame into
    /// what the cache holds, with its cost; the frame goes back to the source's pool after it.
    ///
    /// # Errors
    ///
    /// Whatever the source says when it is positioned or read.
    pub fn step(
        &mut self,
        source: &mut dyn VideoBackend,
        cache: &mut ScrubCache<V>,
        keep: impl FnOnce(&VideoFrame) -> (usize, V),
    ) -> takt_core::Result<Step> {
        let Some(stretch) = self.current.clone().or_else(|| self.queue.pop_front()) else {
            return Ok(Step::Idle);
        };
        if self.current.is_none() {
            if self.reached != Some(stretch.start) || self.held.is_none() {
                self.held = None;
                // One picture early: the one on screen at the start may have begun before it.
                let from = stretch.start.saturating_sub(self.frame).max(0);
                source.seek(Timestamp::from_nanos(from), SeekMode::Exact)?;
            }
            self.reached = None;
            self.current = Some(stretch.clone());
        }
        // Every picture is due: a timeline clock drops none.
        let far = Timestamp::from_nanos(i64::MAX / 4);
        let clock = TimelineClock::new(far);
        clock.seek(far);
        let Some(frame) = source.next_frame(&clock)? else {
            if !source.is_eof() {
                return Ok(Step::Waiting);
            }
            self.current = None;
            if let Some(last) = self.held.take() {
                self.insert(cache, last, self.frame);
            }
            return Ok(Step::Decoded);
        };
        let Some(start) = nanos(frame.get().meta().pts) else {
            return Ok(Step::Decoded);
        };
        if let Some(before) = self.held.take() {
            let duration = start.saturating_sub(before.start);
            let duration = if duration > 0 { duration } else { self.frame };
            if !self.insert(cache, before, duration) {
                return Ok(Step::Idle);
            }
        }
        let (cost, value) = keep(frame.get());
        self.held = Some(Held { start, cost, value });
        if start >= stretch.end {
            self.current = None;
            self.reached = Some(stretch.end);
        }
        Ok(Step::Decoded)
    }

    /// Puts a picture into the cache; one the cache refuses ends the plan, as every further one
    /// of it is farther from the playhead.
    fn insert(&mut self, cache: &mut ScrubCache<V>, picture: Held<V>, duration: i64) -> bool {
        let kept = cache.insert(
            Timestamp::from_nanos(picture.start),
            Timestamp::from_nanos(duration),
            picture.cost,
            picture.value,
        );
        if !kept {
            self.queue.clear();
            self.current = None;
            self.held = None;
            self.reached = None;
        }
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendStats, MediaInfo, NullBackend, Pattern};
    use takt_core::{
        ColorDetail, ColorPrimaries, ColorRange, FrameMeta, PixelFormat, PooledFrame, Source,
        TransferFunction,
    };

    const FRAME: i64 = 40_000_000;

    fn ms(millis: i64) -> Timestamp {
        Timestamp::from_nanos(millis * 1_000_000)
    }

    /// A source of 25 pictures per second that counts its jumps and can be slow once.
    struct Film {
        pictures: NullBackend,
        jumps: usize,
        slow: usize,
    }

    impl Film {
        fn new(millis: i64) -> Self {
            let meta = FrameMeta {
                width: 16,
                height: 16,
                format: PixelFormat::Nv12,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferFunction::Bt709,
                range: ColorRange::Limited,
                detail: ColorDetail::default(),
                pts: ms(0),
            };
            let rate = Rational::new(25, 1).unwrap();
            Self {
                pictures: NullBackend::new(meta, rate, ms(millis), Pattern::Flat, 2),
                jumps: 0,
                slow: 0,
            }
        }
    }

    impl VideoBackend for Film {
        fn name(&self) -> &'static str {
            "film"
        }
        fn open(&mut self, source: &Source) -> takt_core::Result<MediaInfo> {
            self.pictures.open(source)
        }
        fn seek(&mut self, to: Timestamp, mode: SeekMode) -> takt_core::Result<()> {
            self.jumps += 1;
            self.pictures.seek(to, mode)
        }
        fn next_frame(
            &mut self,
            clock: &dyn takt_clock::Clock,
        ) -> takt_core::Result<Option<PooledFrame>> {
            if self.slow > 0 {
                self.slow -= 1;
                return Ok(None);
            }
            self.pictures.next_frame(clock)
        }
        fn is_eof(&self) -> bool {
            self.pictures.is_eof()
        }
        fn stats(&self) -> BackendStats {
            self.pictures.stats()
        }
    }

    /// The pictures of the cache are their start in milliseconds, each of a cost of one.
    fn step(fill: &mut ScrubFill<i64>, film: &mut Film, cache: &mut ScrubCache<i64>) -> Step {
        fill.step(film, cache, |frame| {
            (1, nanos(frame.meta().pts).unwrap() / 1_000_000)
        })
        .unwrap()
    }

    fn run(fill: &mut ScrubFill<i64>, film: &mut Film, cache: &mut ScrubCache<i64>) {
        for _ in 0..1_000 {
            if step(fill, film, cache) == Step::Idle {
                return;
            }
        }
        panic!("the filler never came to an end");
    }

    #[test]
    fn a_stretch_is_filled_from_the_picture_on_screen_at_its_start() {
        let (mut fill, mut film) = (ScrubFill::new(FRAME), Film::new(10_000));
        let mut cache = ScrubCache::new(100);
        // The source rounds a jump to the nearest picture, here to the one after the start.
        fill.plan(vec![ms(430)..ms(530)]);
        run(&mut fill, &mut film, &mut cache);
        for at in [430, 440, 480, 520] {
            assert_eq!(cache.get(ms(at)), Some(&(at - at % 40)), "{at}");
        }
        assert_eq!(cache.get(ms(359)), None);
    }

    #[test]
    fn what_the_cache_wants_is_filled_until_it_wants_nothing() {
        let (mut fill, mut film) = (ScrubFill::new(FRAME), Film::new(10_000));
        let mut cache = ScrubCache::new(100);
        cache.set_playhead(ms(1_000));
        fill.plan(cache.wanted(ms(500), ms(200), ms(130)));
        run(&mut fill, &mut film, &mut cache);
        assert_eq!(cache.wanted(ms(500), ms(200), ms(130)), Vec::new());
        // The pieces ahead join without a jump, those behind jump once each.
        assert_eq!(film.jumps, 3, "one for the way ahead, one per piece behind");
    }

    #[test]
    fn the_end_of_the_source_keeps_its_last_picture() {
        let (mut fill, mut film) = (ScrubFill::new(FRAME), Film::new(200));
        let mut cache = ScrubCache::new(100);
        fill.plan(vec![ms(100)..ms(1_000)]);
        run(&mut fill, &mut film, &mut cache);
        assert_eq!(cache.get(ms(199)), Some(&160));
        assert_eq!(cache.get(ms(200)), None);
    }

    #[test]
    fn a_source_that_is_not_ready_is_asked_again() {
        let (mut fill, mut film) = (ScrubFill::new(FRAME), Film::new(10_000));
        let mut cache = ScrubCache::new(100);
        film.slow = 1;
        fill.plan(vec![ms(0)..ms(80)]);
        assert_eq!(step(&mut fill, &mut film, &mut cache), Step::Waiting);
        run(&mut fill, &mut film, &mut cache);
        assert_eq!(cache.get(ms(60)), Some(&40));
    }

    #[test]
    fn a_full_cache_ends_the_plan() {
        let (mut fill, mut film) = (ScrubFill::new(FRAME), Film::new(10_000));
        let mut cache = ScrubCache::new(3);
        fill.plan(vec![ms(0)..ms(400), ms(2_000)..ms(2_200)]);
        run(&mut fill, &mut film, &mut cache);
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(ms(2_000)), None);
        assert_eq!(film.jumps, 1);
    }

    #[test]
    fn a_new_plan_goes_on_with_the_stretch_that_still_ends_there() {
        let (mut fill, mut film) = (ScrubFill::new(FRAME), Film::new(10_000));
        let mut cache = ScrubCache::new(100);
        fill.plan(vec![ms(0)..ms(400)]);
        for _ in 0..3 {
            step(&mut fill, &mut film, &mut cache);
        }
        fill.plan(vec![ms(80)..ms(400)]);
        step(&mut fill, &mut film, &mut cache);
        assert_eq!(film.jumps, 1);
        fill.plan(vec![ms(2_000)..ms(2_100)]);
        run(&mut fill, &mut film, &mut cache);
        assert_eq!(film.jumps, 2);
        assert_eq!(cache.get(ms(2_080)), Some(&2_080));
    }
}
