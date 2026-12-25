// SPDX-License-Identifier: GPL-3.0-or-later
//! The marks of the file that plays, in the window: the bars under the timeline and the window
//! "Cut", which says where a cut slides to and writes the export ([`crate::cut`]).
//!
//! The keyframes are read once, when the first mark of a file is made: that takes the whole file
//! through ffprobe, on a thread. The export goes on while another file plays; the marks go with
//! their file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use takt_core::Timestamp;

use crate::cut::export::{self, Index, Order, Work};
use crate::cut::plan::{Cut, Marks, Part, cuts};
use crate::cut::proc::Failure;
use crate::session::TrackChoice;

/// Which sound the export gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Sound {
    /// The track that plays; the first one when nothing says which that is.
    #[default]
    Playing,
    /// The track at this place among those of the file.
    Track(usize),
    /// None.
    Without,
}

impl Sound {
    /// The place of the track, of `count` in the file, while `tracks` can be chosen.
    fn place(self, tracks: &[TrackChoice], count: usize) -> Option<usize> {
        match self {
            Self::Playing => tracks
                .iter()
                .position(|track| track.selected)
                .or_else(|| (tracks.is_empty() && count > 0).then_some(0)),
            Self::Track(place) => Some(place),
            Self::Without => None,
        }
    }
}

/// What is known of where the file can be cut.
#[derive(Debug, Default)]
enum Keyframes {
    /// Nobody asked yet.
    #[default]
    Unread,
    Reading(Work<Index>),
    Read(Arc<Index>),
    /// Why not.
    Unknown(String),
}

/// Marks, keyframes and export of the window.
#[derive(Debug, Default)]
pub struct CutPanel {
    /// The file the marks belong to.
    file: Option<PathBuf>,
    marks: Marks,
    keyframes: Keyframes,
    sound: Sound,
    level: bool,
    export: Option<Work<PathBuf>>,
    /// How the last export ended.
    said: Option<String>,
}

impl CutPanel {
    /// `file` is what plays now: the marks of another one go.
    pub fn follow(&mut self, file: Option<&Path>) {
        if self.file.as_deref() != file {
            self.file = file.map(Path::to_path_buf);
            self.marks.clear();
            self.keyframes = Keyframes::Unread;
            self.sound = Sound::default();
        }
    }

    /// A part starts at `millis`; the line for the bar.
    pub fn start_at(&mut self, millis: i64) -> String {
        if self.file.is_none() {
            return "only a file can be cut".to_owned();
        }
        self.marks.start_at(millis);
        self.read_keyframes();
        format!("part from {}", time(millis))
    }

    /// The part ends at `millis`; the line for the bar.
    pub fn end_at(&mut self, millis: i64) -> String {
        if self.file.is_none() {
            return "only a file can be cut".to_owned();
        }
        match self.marks.end_at(millis) {
            Ok(()) => {
                self.read_keyframes();
                format!("part to {}: e exports", time(millis))
            }
            Err(why) => why,
        }
    }

    fn read_keyframes(&mut self) {
        if let (Keyframes::Unread, Some(file)) = (&self.keyframes, self.file.clone()) {
            self.keyframes = match Work::start(move |cancel, _| export::index(&file, cancel)) {
                Ok(work) => Keyframes::Reading(work),
                Err(why) => Keyframes::Unknown(why),
            };
        }
    }

    /// Asks once a pass what the threads have done.
    pub fn poll(&mut self) {
        if let Keyframes::Reading(work) = &self.keyframes
            && let Some(read) = work.poll()
        {
            self.keyframes = match read {
                Ok(index) => Keyframes::Read(Arc::new(index)),
                Err(why) => Keyframes::Unknown(why.to_string()),
            };
        }
        if let Some(ended) = self.export.as_ref().and_then(Work::poll) {
            self.export = None;
            self.said = Some(match ended {
                Ok(file) => format!("written: {}", file.display()),
                Err(Failure::Cancelled) => "cancelled, nothing was written".to_owned(),
                Err(Failure::Said(why)) => format!("not exported: {why}"),
            });
        }
    }

    /// Where the parts are really cut, once the keyframes are read.
    fn cuts(&self) -> Option<Vec<Cut>> {
        match &self.keyframes {
            Keyframes::Read(index) => Some(cuts(self.marks.parts(), &index.keyframes, index.end)),
            _ => None,
        }
    }

    /// Draws the marks over `rect`, the place of the timeline of a file of `duration` milliseconds:
    /// a bar per part as it will be cut, and a line where a part waits for its end.
    pub fn paint(&self, ui: &egui::Ui, rect: egui::Rect, duration: i64) {
        if self.marks.is_empty() || duration <= 0 {
            return;
        }
        let color = ui.visuals().warn_fg_color;
        let x = |millis: i64| place(rect, millis, duration);
        let parts: Vec<Part> = self.cuts().map_or_else(
            || self.marks.parts().to_vec(),
            |cuts| cuts.iter().map(|cut| cut.millis()).collect(),
        );
        for part in parts {
            let bar = egui::Rect::from_min_max(
                egui::pos2(x(part.start), rect.bottom() - 3.0),
                egui::pos2(x(part.end), rect.bottom()),
            );
            ui.painter().rect_filled(bar, 0.0, color);
        }
        if let Some(open) = self.marks.open() {
            ui.painter()
                .vline(x(open), rect.y_range(), egui::Stroke::new(2.0_f32, color));
        }
    }

    /// The window "Cut". `tracks` are the sound tracks the player can choose from. The position to
    /// jump to, when a part was clicked.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        open: &mut bool,
        tracks: &[TrackChoice],
    ) -> Option<i64> {
        let mut jump = None;
        egui::Window::new("Cut")
            .open(open)
            .default_width(420.0)
            .show(ctx, |ui| jump = self.contents(ui, tracks));
        jump
    }

    fn contents(&mut self, ui: &mut egui::Ui, tracks: &[TrackChoice]) -> Option<i64> {
        let mut jump = None;
        if self.marks.is_empty() {
            ui.weak("i starts a part that is kept, o ends it; mark as many as you like.");
        }
        let mut remove = None;
        egui::ScrollArea::vertical()
            .max_height(240.0)
            .show(ui, |ui| {
                for (i, part) in self.marks.parts().iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui
                            .small_button("x")
                            .on_hover_text("remove the part")
                            .clicked()
                        {
                            remove = Some(i);
                        }
                        for at in [part.start, part.end] {
                            if ui.link(time(at)).on_hover_text("jump there").clicked() {
                                jump = Some(at);
                            }
                        }
                        ui.weak(self.slides(*part));
                    });
                }
            });
        if let Some(i) = remove {
            self.marks.remove(i);
        }
        if let Some(open) = self.marks.open() {
            ui.weak(format!("from {} on, o ends it", time(open)));
        }
        if let Keyframes::Unknown(why) = &self.keyframes {
            ui.label(format!("cannot cut this file: {why}"));
        }
        ui.separator();
        self.sound_choice(ui, tracks);
        ui.add_enabled(
            self.sound != Sound::Without,
            egui::Checkbox::new(&mut self.level, "level the loudness (EBU R 128, -23 LUFS)"),
        );
        ui.weak("The picture is copied as it is. The sound is encoded again only for a level or a join.");
        self.export_row(ui, tracks);
        jump
    }

    fn sound_choice(&mut self, ui: &mut egui::Ui, tracks: &[TrackChoice]) {
        let count = match &self.keyframes {
            Keyframes::Read(index) => index.sounds.len(),
            _ => tracks.len(),
        };
        ui.horizontal_wrapped(|ui| {
            ui.label("Sound:");
            ui.radio_value(&mut self.sound, Sound::Playing, "the track that plays");
            for place in 0..count {
                // The name is foreign text: shown, never interpreted.
                let label = tracks
                    .get(place)
                    .map_or_else(|| format!("track {}", place + 1), |t| t.label.clone());
                ui.radio_value(&mut self.sound, Sound::Track(place), label);
            }
            ui.radio_value(&mut self.sound, Sound::Without, "none");
        });
    }

    fn export_row(&mut self, ui: &mut egui::Ui, tracks: &[TrackChoice]) {
        ui.horizontal(|ui| {
            if let Some(work) = &self.export {
                if ui.button("Cancel").clicked() {
                    work.cancel();
                }
                #[expect(clippy::cast_precision_loss, reason = "a share of a bar, at most 1000")]
                let share = work.permille() as f32 / 1000.0;
                ui.add(egui::ProgressBar::new(share).show_percentage());
                return;
            }
            let cuts = self.cuts().filter(|cuts| !cuts.is_empty());
            let ready = cuts.is_some();
            if ui
                .add_enabled(ready, egui::Button::new("Export"))
                .on_hover_text("a new file beside this one")
                .clicked()
                && let Some(cuts) = cuts
            {
                self.export(cuts, tracks);
            }
            if matches!(self.keyframes, Keyframes::Reading(_)) {
                ui.weak("reading the keyframes");
            }
        });
        if let Some(said) = &self.said {
            ui.label(said);
        }
    }

    fn export(&mut self, cuts: Vec<Cut>, tracks: &[TrackChoice]) {
        let (Keyframes::Read(index), Some(source)) = (&self.keyframes, &self.file) else {
            return;
        };
        let order = Order {
            source: source.clone(),
            index: Arc::clone(index),
            cuts,
            sound: self.sound.place(tracks, index.sounds.len()),
            level: self.level,
        };
        self.said = None;
        match Work::start(move |cancel, progress| export::export(&order, cancel, progress)) {
            Ok(work) => self.export = Some(work),
            Err(why) => self.said = Some(why),
        }
    }

    /// Where the marks of `part` slide to, in words.
    fn slides(&self, part: Part) -> String {
        let Keyframes::Read(index) = &self.keyframes else {
            return String::new();
        };
        match cuts(&[part], &index.keyframes, index.end).first() {
            None => "behind the end of the file".to_owned(),
            Some(cut) => {
                let cut = cut.millis();
                if cut == part {
                    "cut exactly there".to_owned()
                } else {
                    format!("cut at {} to {}", time(cut.start), time(cut.end))
                }
            }
        }
    }
}

/// `millis` as the window writes a time.
fn time(millis: i64) -> String {
    Timestamp::from_millis(millis).format_hms()
}

/// Where `millis` of `duration` lies on `rect`.
#[expect(
    clippy::cast_precision_loss,
    reason = "a place on the screen, off by less than a pixel"
)]
pub(super) fn place(rect: egui::Rect, millis: i64, duration: i64) -> f32 {
    let share = millis.clamp(0, duration) as f32 / duration as f32;
    egui::lerp(rect.x_range(), share)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64, selected: bool) -> TrackChoice {
        TrackChoice {
            id,
            label: format!("{id}"),
            selected,
        }
    }

    #[test]
    fn the_sound_is_the_track_that_plays_unless_one_is_chosen() {
        let tracks = [track(1, false), track(2, true)];
        assert_eq!(Sound::Playing.place(&tracks, 2), Some(1));
        assert_eq!(Sound::Track(0).place(&tracks, 2), Some(0));
        assert_eq!(Sound::Without.place(&tracks, 2), None);
        // The sound is switched off in the player.
        assert_eq!(Sound::Playing.place(&[track(1, false)], 1), None);
        // The own pipeline knows no tracks: the first one of the file.
        assert_eq!(Sound::Playing.place(&[], 3), Some(0));
        assert_eq!(Sound::Playing.place(&[], 0), None);
    }

    #[test]
    fn marks_belong_to_their_file() {
        let mut panel = CutPanel::default();
        assert_eq!(panel.start_at(1_000), "only a file can be cut");
        assert!(panel.marks.is_empty());
        let file = Path::new("takt-no-such-file.mkv");
        panel.follow(Some(file));
        panel.start_at(1_000);
        panel.end_at(2_000);
        panel.follow(Some(file));
        assert_eq!(panel.marks.parts().len(), 1);
        panel.follow(Some(Path::new("another.mkv")));
        assert!(panel.marks.is_empty());
        assert!(matches!(panel.keyframes, Keyframes::Unread));
    }

    #[test]
    fn the_line_of_a_part_says_where_the_cut_slides_to() {
        let mut panel = CutPanel::default();
        assert_eq!(panel.slides(Part { start: 0, end: 1 }), "");
        panel.keyframes = Keyframes::Read(Arc::new(Index::of_keyframes(
            vec![0, 2_000_000, 4_000_000],
            5_000_000,
        )));
        let line = |start, end| panel.slides(Part { start, end });
        assert_eq!(line(2_000, 4_000), "cut exactly there");
        assert_eq!(
            line(2_500, 3_000),
            format!("cut at {} to {}", time(2_000), time(4_000))
        );
        assert_eq!(line(9_000, 9_500), "behind the end of the file");
    }

    #[test]
    fn a_mark_is_drawn_at_its_share_of_the_timeline() {
        let rect = egui::Rect::from_min_max(egui::pos2(100.0, 0.0), egui::pos2(300.0, 10.0));
        assert!((place(rect, 2_500, 10_000) - 150.0).abs() < 1e-3);
        assert!((place(rect, 99_000, 10_000) - 300.0).abs() < 1e-3);
    }
}
