// SPDX-License-Identifier: GPL-3.0-or-later
//! What a pass of the window wants of the core, but need not have at once:
//! the tracks for an open menu, where a jump landed, the colour of the file,
//! a new lead of the frames.
//!
//! The core does not answer while the render thread draws the subtitles. A
//! pass that asked itself waited as long (measured 2026-12-25 with subtitles
//! that take 150 ms a frame: 559 ms for the tracks, 281 ms for the colour,
//! 150 ms for the end of a jump or a lead). So a thread of its own asks
//! ([`desk_loop`]), and a pass takes the answer that is there. Not the probe
//! thread: a list of tracks is many questions, and the anchor of the clock
//! would wait for all of them.

use std::ffi::{CStr, CString};
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use takt_core::{ColorDescription, ColorRange, TransferFunction};

use super::backend::{
    LISTED_TRACKS, Shared, TRACK_LIST_ENTRIES, Track, TrackEntry, label_text, primaries_of,
    range_of, seconds_text, transfer_of,
};
use super::ffi::Asker;
use super::micros;

/// Reads properties of the core.
pub(super) trait Ask {
    fn string(&self, name: &CStr) -> Option<String>;
    fn int(&self, name: &CStr) -> Option<i64>;
}

impl Ask for Asker {
    fn string(&self, name: &CStr) -> Option<String> {
        Self::string(self, name)
    }

    fn int(&self, name: &CStr) -> Option<i64> {
        Self::int(self, name)
    }
}

/// The tracks of `kind` in the order of the file, at most [`LISTED_TRACKS`].
pub(super) fn tracks(ask: &impl Ask, kind: Track) -> Vec<TrackEntry> {
    let wanted = match kind {
        Track::Audio => "audio",
        Track::Subtitle => "sub",
    };
    let count = ask
        .int(c"track-list/count")
        .unwrap_or(0)
        .clamp(0, TRACK_LIST_ENTRIES);
    let mut out = Vec::new();
    for index in 0..count {
        if out.len() >= LISTED_TRACKS {
            break;
        }
        let text = |field: &str| {
            CString::new(format!("track-list/{index}/{field}"))
                .ok()
                .and_then(|name| ask.string(&name))
        };
        if text("type").as_deref() != Some(wanted) {
            continue;
        }
        let Some(id) = text("id").and_then(|id| id.parse::<i64>().ok()) else {
            continue;
        };
        let named: Vec<String> = [text("lang"), text("title")]
            .into_iter()
            .flatten()
            .map(|text| label_text(&text))
            .filter(|text| !text.is_empty())
            .collect();
        let label = if named.is_empty() {
            id.to_string()
        } else {
            format!("{id} ({})", named.join(", "))
        };
        out.push(TrackEntry {
            id,
            label,
            selected: text("selected").as_deref() == Some("yes"),
        });
    }
    out
}

/// What the file says about the colour of its picture, `None` without one.
pub(super) fn source_color(ask: &impl Ask) -> Option<ColorDescription> {
    let primaries = ask.string(c"video-params/primaries")?;
    let transfer = ask.string(c"video-params/gamma");
    let range = ask.string(c"video-params/colorlevels");
    Some(ColorDescription {
        primaries: primaries_of(&primaries),
        transfer: transfer.map_or(TransferFunction::Unknown, |name| transfer_of(&name)),
        range: range.map_or(ColorRange::Limited, |name| range_of(&name)),
    })
}

/// One thing to ask or to set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    /// The lead of the frames, in microseconds.
    Lead(u32),
    /// Where the last jump landed, once mpv has arrived.
    Landing,
    Colour,
    Tracks(Track),
}

/// What an answer has to be of to count: an older one is dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Epoch {
    /// Files asked for.
    file: u64,
    /// Jumps asked for.
    jump: u64,
    /// Changes of the tracks: another one plays, or a file was added.
    choice: u64,
}

#[derive(Default)]
struct State {
    stop: bool,
    epoch: Epoch,
    lead: Option<u32>,
    want_landing: bool,
    want_colour: bool,
    want_tracks: [bool; 2],
    landing: Option<i64>,
    colour: Option<ColorDescription>,
    tracks: [Vec<TrackEntry>; 2],
}

const fn place(kind: Track) -> usize {
    match kind {
        Track::Audio => 0,
        Track::Subtitle => 1,
    }
}

/// What the thread that steers and the desk thread share. The lock is never
/// held across a question to mpv.
#[derive(Default)]
pub(super) struct Desk {
    state: Mutex<State>,
    changed: Condvar,
}

impl Desk {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes what is wanted and wakes the thread.
    fn want<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let out = change(&mut self.state());
        self.changed.notify_all();
        out
    }

    /// Ends the thread, after the question it is at.
    pub fn stop(&self) {
        self.want(|state| state.stop = true);
    }

    /// Another file is asked for: nothing known is of it. A lead stays asked for.
    pub fn forget(&self) {
        let mut state = self.state();
        let mut epoch = state.epoch;
        epoch.file += 1;
        *state = State {
            stop: state.stop,
            epoch,
            lead: state.lead,
            ..State::default()
        };
    }

    /// A jump is asked for: where the one before landed is no answer.
    pub fn jumped(&self) {
        let mut state = self.state();
        state.epoch.jump += 1;
        state.landing = None;
    }

    /// The tracks as read while the file opened.
    pub fn know_tracks(&self, kind: Track, tracks: Vec<TrackEntry>) {
        self.state().tracks[place(kind)] = tracks;
    }

    /// The tracks changed; `playing` is the one of `kind` that plays now
    /// when the caller chose it by its number. Until they are read again the
    /// list says that.
    pub fn tracks_changed(&self, kind: Track, playing: Option<Option<i64>>) {
        let mut state = self.state();
        state.epoch.choice += 1;
        if let Some(playing) = playing {
            for track in &mut state.tracks[place(kind)] {
                track.selected = Some(track.id) == playing;
            }
        }
    }

    /// The tracks as last read, and asks for them again.
    pub fn tracks(&self, kind: Track) -> Vec<TrackEntry> {
        self.want(|state| {
            state.want_tracks[place(kind)] = true;
            state.tracks[place(kind)].clone()
        })
    }

    /// Where the jump landed, in milliseconds, once; asks for it while it is
    /// not known.
    pub fn landing(&self) -> Option<i64> {
        self.want(|state| {
            let landing = state.landing.take();
            state.want_landing = landing.is_none();
            landing
        })
    }

    /// Asks for the colour of the file.
    pub fn ask_colour(&self) {
        self.want(|state| state.want_colour = true);
    }

    /// The colour of the file, when an answer named one.
    pub fn colour(&self) -> Option<ColorDescription> {
        self.state().colour
    }

    /// Has the lead set; one not set yet is replaced.
    pub fn set_lead(&self, micros: u32) {
        self.want(|state| state.lead = Some(micros));
    }

    /// Waits for the next job; `None` when the thread is to end.
    fn next(&self) -> Option<(Job, Epoch)> {
        let mut state = self.state();
        loop {
            if state.stop {
                return None;
            }
            let job = if let Some(micros) = state.lead.take() {
                Some(Job::Lead(micros))
            } else if std::mem::take(&mut state.want_landing) {
                Some(Job::Landing)
            } else if std::mem::take(&mut state.want_colour) {
                Some(Job::Colour)
            } else {
                [Track::Audio, Track::Subtitle]
                    .into_iter()
                    .find(|&kind| std::mem::take(&mut state.want_tracks[place(kind)]))
                    .map(Job::Tracks)
            };
            if let Some(job) = job {
                return Some((job, state.epoch));
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Stores what `change` holds when it still is of `epoch`, in the parts
    /// of it `counts` looks at.
    fn put(&self, epoch: Epoch, counts: fn(Epoch) -> (u64, u64), change: impl FnOnce(&mut State)) {
        let mut state = self.state();
        if counts(state.epoch) == counts(epoch) {
            change(&mut state);
        }
    }
}

/// Asks for one job, and stops asking when nobody wants the answer any more:
/// the end of the backend waits for one question at most.
struct Asking<'a> {
    asker: &'a Asker,
    desk: &'a Desk,
    file: u64,
}

impl Asking<'_> {
    fn wanted(&self) -> bool {
        let state = self.desk.state();
        !state.stop && state.epoch.file == self.file
    }
}

impl Ask for Asking<'_> {
    fn string(&self, name: &CStr) -> Option<String> {
        self.wanted().then(|| self.asker.string(name)).flatten()
    }

    fn int(&self, name: &CStr) -> Option<i64> {
        self.wanted().then(|| self.asker.int(name)).flatten()
    }
}

/// The desk thread: one job after the other until [`Desk::stop`].
pub(super) fn desk_loop(asker: &Asker, desk: &Desk, shared: &Shared) {
    while let Some((job, epoch)) = desk.next() {
        let ask = Asking {
            asker,
            desk,
            file: epoch.file,
        };
        match job {
            Job::Lead(micros) => {
                // A refusal leaves the lead as it was; the error of the frames shows it.
                if asker.set(c"video-timing-offset", &seconds_text(i64::from(micros))) {
                    shared.lead.store(u64::from(micros), Ordering::Relaxed);
                }
            }
            Job::Landing => {
                // Asked as well as the events: a second jump may have been asked for while the
                // first one ended.
                if asker.flag(c"seeking").unwrap_or(false) {
                    continue;
                }
                let landed = asker.double(c"time-pos").and_then(micros);
                desk.put(
                    epoch,
                    |e| (e.file, e.jump),
                    |state| state.landing = landed.map(|micros| micros / 1_000),
                );
            }
            Job::Colour => {
                let colour = source_color(&ask);
                desk.put(epoch, |e| (e.file, 0), |state| state.colour = colour);
            }
            Job::Tracks(kind) => {
                let list = tracks(&ask, kind);
                desk.put(
                    epoch,
                    |e| (e.file, e.choice),
                    |state| state.tracks[place(kind)] = list,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64, selected: bool) -> TrackEntry {
        TrackEntry {
            id,
            label: id.to_string(),
            selected,
        }
    }

    /// An answer that was on its way when a jump, another track or another
    /// file came is of what was before.
    #[test]
    fn an_answer_from_before_a_change_is_dropped() {
        let desk = Desk::default();
        assert_eq!(desk.landing(), None);
        let (job, epoch) = desk.next().unwrap();
        assert_eq!(job, Job::Landing);
        desk.jumped();
        let counts = |e: Epoch| (e.file, e.jump);
        desk.put(epoch, counts, |state| state.landing = Some(1));
        assert_eq!(desk.landing(), None, "of the jump before");
        let (_, epoch) = desk.next().unwrap();
        desk.put(epoch, counts, |state| state.landing = Some(2));
        assert_eq!(desk.landing(), Some(2));
        assert!(!desk.state().want_landing, "answered");

        desk.know_tracks(Track::Audio, vec![track(1, true), track(2, false)]);
        let _ = desk.tracks(Track::Audio);
        let (job, epoch) = desk.next().unwrap();
        assert_eq!(job, Job::Tracks(Track::Audio));
        desk.tracks_changed(Track::Audio, Some(Some(2)));
        let counts = |e: Epoch| (e.file, e.choice);
        desk.put(epoch, counts, |state| {
            state.tracks[0] = vec![track(1, true), track(2, false)];
        });
        let now = desk.tracks(Track::Audio);
        assert_eq!(now, [track(1, false), track(2, true)], "the choice stands");

        desk.set_lead(5);
        desk.forget();
        assert!(desk.state().tracks[0].is_empty());
        assert_eq!(desk.next().map(|(job, _)| job), Some(Job::Lead(5)));
        desk.stop();
        assert_eq!(desk.next(), None);
    }
}
