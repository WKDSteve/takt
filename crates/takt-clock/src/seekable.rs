// SPDX-License-Identifier: Apache-2.0 OR MIT
//! A clock that can jump: the media position as the position of another
//! clock plus an offset.
//!
//! The audio master clock counts the frames the device played since the
//! stream started; it cannot be set, because the device keeps playing. A seek
//! changes what that count *means*: from now on, media position = device
//! position + offset. [`SeekableClock::seek`] sets the offset so that the media
//! position is the target at this moment; the inner clock goes on as before,
//! so its interpolation and its anchor stay untouched.
//!
//! Pausing is done here too, not by the inner clock: the device plays on
//! (silence) during a pause and keeps reporting, so the audio master clock
//! moves on even with `set_paused`. [`SeekableClock::set_paused`] keeps the
//! media position of the moment and, on resume, seeks to it.
//!
//! # Starting with the sound
//!
//! `seek` and `set_paused(false)` anchor the media position to the moment of
//! the call. Sound cannot start at the moment of a call: it starts with the
//! first frame the audio callback takes after it, at a device position only
//! the callback knows. So a seek or a resume with sound is done in two steps:
//! [`SeekableClock::hold`] keeps the media position at the target while the
//! audio path gets ready, and [`SeekableClock::release_at`] lets it run from
//! the device position at which the first frame of the new sound plays. The
//! picture then follows a clock that is tied to the sound by frame count, not
//! by when two threads happened to look.

use takt_core::Timestamp;

use crate::{Clock, ClockKind};

/// `inner` plus an offset in nanoseconds.
#[derive(Debug)]
pub struct SeekableClock<C> {
    inner: C,
    offset_nanos: i64,
    /// The media position while it does not run, for either reason below.
    frozen: Option<Timestamp>,
    /// The user paused ([`SeekableClock::set_paused`]).
    paused: bool,
    /// Waiting for the sound: between [`SeekableClock::hold`] and
    /// [`SeekableClock::release_at`].
    holding: bool,
    /// After `release_at`: the held position and the position of the inner
    /// clock (in nanoseconds) from which the media position runs on.
    release: Option<(Timestamp, i64)>,
}

fn nanos_of(t: Timestamp) -> i64 {
    t.rescale(takt_core::Rational::NANOS)
        .map_or(i64::MAX, Timestamp::ticks)
}

impl<C: Clock> SeekableClock<C> {
    /// `inner` with no offset: the media position is its position.
    #[must_use]
    pub const fn new(inner: C) -> Self {
        Self {
            inner,
            offset_nanos: 0,
            frozen: None,
            paused: false,
            holding: false,
            release: None,
        }
    }

    /// The clock underneath.
    #[must_use]
    pub const fn inner(&self) -> &C {
        &self.inner
    }

    /// Makes `to` the media position of this moment; while paused, the
    /// position it holds and resumes from.
    pub fn seek(&mut self, to: Timestamp) {
        if self.frozen.is_some() {
            // In the base of the inner clock, as `now` gives it otherwise.
            let base = self.inner.now().base();
            self.frozen = Some(to.rescale(base).unwrap_or(to));
        } else {
            self.release = None;
            self.offset_nanos = nanos_of(to).saturating_sub(nanos_of(self.inner.now()));
        }
    }

    /// Holds the media position at `at`, whatever it was, until the sound is
    /// ready. The first step of a seek or a resume with sound;
    /// [`release_at`](Self::release_at) is the second.
    ///
    /// Waiting for the sound and a pause of the user are two states: a pause
    /// set or lifted in between is kept ([`set_paused`](Self::set_paused)),
    /// and the position runs only when neither holds it.
    pub fn hold(&mut self, at: Timestamp) {
        let base = self.inner.now().base();
        self.release = None;
        self.frozen = Some(at.rescale(base).unwrap_or(at));
        self.holding = true;
    }

    /// Lets a held media position run on from the moment the inner clock
    /// reaches `at` (a position of the inner clock, for the audio master clock
    /// the device position of the first frame of the new sound). Until then
    /// the position stays held; if the inner clock is already past `at`, the
    /// media position is ahead by as much, as the sound is. Does nothing
    /// without a [`hold`](Self::hold) before it. While the user has paused,
    /// the wait for the sound ends and the pause stays: the position runs on
    /// with `set_paused(false)`, or with a new `hold` and `release_at` when
    /// the resume is to start with the sound.
    pub fn release_at(&mut self, at: Timestamp) {
        if !self.holding {
            return;
        }
        self.holding = false;
        if self.paused {
            return;
        }
        if let Some(held) = self.frozen.take() {
            let at = nanos_of(at);
            self.offset_nanos = nanos_of(held).saturating_sub(at);
            self.release = Some((held, at));
        }
    }

    /// The held position, while the inner clock has not reached the position
    /// of a `release_at` yet.
    fn waiting(&self, inner: Timestamp) -> Option<Timestamp> {
        self.release
            .filter(|(_, at)| nanos_of(inner) < *at)
            .map(|(held, _)| held)
    }

    /// The pause of the user: holds the media position (`true`) or lets it
    /// run on from where it was held (`false`). While the clock waits for
    /// the sound ([`hold`](Self::hold)), lifting the pause does not start it:
    /// it starts with [`release_at`](Self::release_at).
    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        if paused {
            if self.frozen.is_none() {
                self.frozen = Some(self.now());
            }
        } else if !self.holding
            && let Some(at) = self.frozen.take()
        {
            self.seek(at);
        }
    }

    /// Whether the user has paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Whether the clock waits for the sound: after [`hold`](Self::hold),
    /// before [`release_at`](Self::release_at).
    #[must_use]
    pub const fn is_holding(&self) -> bool {
        self.holding
    }

    /// The offset now in force, in nanoseconds.
    #[must_use]
    pub const fn offset_nanos(&self) -> i64 {
        self.offset_nanos
    }
}

impl<C: Clock> Clock for SeekableClock<C> {
    fn kind(&self) -> ClockKind {
        self.inner.kind()
    }

    fn now(&self) -> Timestamp {
        if let Some(at) = self.frozen {
            return at;
        }
        let inner = self.inner.now();
        if let Some(held) = self.waiting(inner) {
            return held;
        }
        Timestamp::from_nanos(self.offset_nanos)
            .rescale(inner.base())
            .and_then(|offset| inner.offset(offset.ticks()))
            .unwrap_or(inner)
    }

    fn until_nanos(&self, pts: Timestamp) -> i64 {
        if let Some(at) = self.frozen {
            return nanos_of(pts).saturating_sub(nanos_of(at));
        }
        if let Some(held) = self.waiting(self.inner.now()) {
            return nanos_of(pts).saturating_sub(nanos_of(held));
        }
        // until(pts) = pts - media = pts - (inner + offset).
        self.inner
            .until_nanos(pts)
            .saturating_sub(self.offset_nanos)
    }

    fn may_drop(&self) -> bool {
        self.inner.may_drop()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{AudioMasterClock, ManualMonotonic, MonotonicSource};

    fn setup() -> (SeekableClock<AudioMasterClock>, crate::AudioClockWriter) {
        let source = Arc::new(ManualMonotonic::new());
        let clock = AudioMasterClock::new(48_000, source as Arc<dyn MonotonicSource>, 20_000_000);
        let writer = clock.writer().unwrap();
        (SeekableClock::new(clock), writer)
    }

    #[test]
    fn without_a_seek_it_is_the_inner_clock() {
        let (clock, writer) = setup();
        writer.report(48_000, 0);
        assert_eq!(clock.now().ticks(), 48_000);
        assert_eq!(clock.until_nanos(Timestamp::from_millis(1_020)), 20_000_000);
    }

    #[test]
    fn a_seek_moves_the_media_position_and_the_device_goes_on() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0); // the device has played 1 s
        clock.seek(Timestamp::from_millis(60_000)); // jump to 1 min
        assert_eq!(clock.now().ticks(), 60 * 48_000);
        assert_eq!(clock.offset_nanos(), 59_000_000_000);
        // A frame at 1 min 20 ms is 20 ms away, one at 1 s is long gone.
        assert_eq!(
            clock.until_nanos(Timestamp::from_millis(60_020)),
            20_000_000
        );
        assert!(clock.until_nanos(Timestamp::from_millis(1_000)) < -58_000_000_000);
        // The device plays on: half a second later the media is at 1:00.5.
        writer.report(48_000 + 24_000, 0);
        assert_eq!(clock.now().ticks(), 60 * 48_000 + 24_000);
        // Back to the start.
        clock.seek(Timestamp::from_millis(0));
        assert_eq!(clock.now().ticks(), 0);
        assert!(clock.may_drop());
    }

    #[test]
    fn a_pause_holds_the_media_position_while_the_device_plays_on() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0);
        clock.seek(Timestamp::from_millis(10_000));
        clock.set_paused(true);
        assert!(clock.is_paused());
        writer.report(96_000, 0); // the device plays on (silence) for 1 s
        assert_eq!(clock.now().ticks(), 10 * 48_000, "held at 10 s");
        assert_eq!(
            clock.until_nanos(Timestamp::from_millis(10_040)),
            40_000_000
        );
        clock.set_paused(false);
        assert_eq!(
            clock.now().ticks(),
            10 * 48_000,
            "resumes where it was held"
        );
        writer.report(96_000 + 4_800, 0);
        assert_eq!(clock.now().ticks(), 10 * 48_000 + 4_800, "and runs on");
    }

    #[test]
    fn a_held_position_runs_on_from_the_device_position_of_the_release() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0); // the device has played 1 s
        clock.hold(Timestamp::from_millis(60_000));
        assert!(clock.is_holding() && !clock.is_paused());
        writer.report(50_000, 0);
        assert_eq!(clock.now().ticks(), 60 * 48_000, "held");
        // The new sound starts at device frame 52 800: still 2 800 frames away.
        clock.release_at(Timestamp::from_samples(52_800, 48_000).unwrap());
        assert!(!clock.is_holding());
        assert_eq!(clock.now().ticks(), 60 * 48_000, "waits for the sound");
        assert_eq!(
            clock.until_nanos(Timestamp::from_millis(60_020)),
            20_000_000
        );
        writer.report(52_799, 0);
        assert_eq!(clock.now().ticks(), 60 * 48_000, "one frame before it");
        writer.report(52_800, 0);
        assert_eq!(clock.now().ticks(), 60 * 48_000, "the first frame plays");
        writer.report(52_801, 0);
        assert_eq!(
            clock.now().ticks(),
            60 * 48_000 + 1,
            "and it runs, by frames"
        );
        writer.report(52_800 + 48_000, 0);
        assert_eq!(clock.now().ticks(), 61 * 48_000);
        assert_eq!(
            clock.until_nanos(Timestamp::from_millis(61_020)),
            20_000_000
        );
    }

    #[test]
    fn a_release_behind_the_device_position_is_ahead_like_the_sound() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0);
        clock.hold(Timestamp::from_millis(10_000));
        // The sound started 480 frames (10 ms) ago.
        clock.release_at(Timestamp::from_samples(47_520, 48_000).unwrap());
        assert_eq!(clock.now().ticks(), 10 * 48_000 + 480);
    }

    #[test]
    fn a_release_without_a_hold_does_nothing_and_a_seek_ends_the_wait() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0);
        clock.release_at(Timestamp::from_samples(96_000, 48_000).unwrap());
        assert_eq!(clock.now().ticks(), 48_000, "nothing was held");
        clock.hold(Timestamp::from_millis(5_000));
        clock.release_at(Timestamp::from_samples(96_000, 48_000).unwrap());
        assert_eq!(clock.now().ticks(), 5 * 48_000);
        // A plain seek anchors to this moment again.
        clock.seek(Timestamp::from_millis(20_000));
        writer.report(48_480, 0);
        assert_eq!(clock.now().ticks(), 20 * 48_000 + 480);
        // A pause during the wait keeps the held position, a resume runs now.
        clock.hold(Timestamp::from_millis(7_000));
        clock.release_at(Timestamp::from_samples(96_000, 48_000).unwrap());
        clock.set_paused(true);
        assert_eq!(clock.now().ticks(), 7 * 48_000);
        clock.set_paused(false);
        writer.report(48_960, 0);
        assert_eq!(clock.now().ticks(), 7 * 48_000 + 480);
    }

    /// The pause of the user and the wait for the sound are two states: a
    /// pause set during a jump survives the release.
    #[test]
    fn a_pause_during_a_hold_survives_the_release() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0);
        clock.hold(Timestamp::from_millis(10_000));
        clock.set_paused(true);
        clock.release_at(Timestamp::from_samples(48_480, 48_000).unwrap());
        assert!(clock.is_paused() && !clock.is_holding());
        // The device plays on, far past the release: the position stays.
        writer.report(96_000, 0);
        assert_eq!(clock.now().ticks(), 10 * 48_000, "still paused");
        assert_eq!(
            clock.until_nanos(Timestamp::from_millis(10_020)),
            20_000_000
        );
        clock.set_paused(false);
        assert_eq!(clock.now().ticks(), 10 * 48_000, "runs from the resume");
        writer.report(96_480, 0);
        assert_eq!(clock.now().ticks(), 10 * 48_000 + 480);
    }

    /// Lifting the pause during a jump does not start the clock: it starts
    /// with the sound, or the picture would stay ahead for good.
    #[test]
    fn a_resume_during_a_hold_waits_for_the_sound() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0);
        clock.set_paused(true);
        clock.hold(Timestamp::from_millis(10_000));
        clock.set_paused(false);
        assert!(clock.is_holding() && !clock.is_paused());
        // 100 ms pass before the sound is ready.
        writer.report(52_800, 0);
        assert_eq!(clock.now().ticks(), 10 * 48_000, "held until the sound");
        clock.release_at(Timestamp::from_samples(52_800, 48_000).unwrap());
        assert_eq!(clock.now().ticks(), 10 * 48_000);
        writer.report(53_280, 0);
        assert_eq!(clock.now().ticks(), 10 * 48_000 + 480, "tied to the sound");
        // A pause that was there before the hold and stays is kept too.
        clock.set_paused(true);
        clock.hold(Timestamp::from_millis(20_000));
        clock.release_at(Timestamp::from_samples(53_280, 48_000).unwrap());
        writer.report(60_000, 0);
        assert_eq!(clock.now().ticks(), 20 * 48_000);
        assert!(clock.is_paused());
    }

    #[test]
    fn a_seek_while_paused_moves_the_held_position() {
        let (mut clock, writer) = setup();
        writer.report(48_000, 0);
        clock.set_paused(true);
        clock.seek(Timestamp::from_millis(30_000));
        assert_eq!(clock.now().ticks(), 30 * 48_000);
        writer.report(96_000, 0);
        clock.set_paused(false);
        assert_eq!(clock.now().ticks(), 30 * 48_000);
    }
}
