// SPDX-License-Identifier: GPL-3.0-or-later
//! The chapters of the file that plays, in the window: the menu "Chapters" and the lines on the timeline. The file is
//! read on a thread ([`crate::chapters`]): it may lie on a slow drive, and the film does not wait for it.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};

use crate::chapters::{self, Chapter, Parsed};
use crate::start_at::label;

/// What a reading thread sends: nothing when there is no chapters file.
type Reading = Receiver<Option<Result<Parsed, String>>>;

/// The chapters of the file that plays.
#[derive(Debug, Default)]
pub struct ChapterPanel {
    /// The file the chapters belong to.
    file: Option<PathBuf>,
    reading: Option<Reading>,
    list: Vec<Chapter>,
}

impl ChapterPanel {
    /// The file that plays now; another one than before is read. What was still being read for the one before is
    /// given up: nobody waits for that thread.
    pub fn follow(&mut self, file: Option<&Path>) {
        if self.file.as_deref() == file {
            return;
        }
        self.file = file.map(Path::to_path_buf);
        self.list.clear();
        self.reading = self.file.clone().and_then(|video| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("takt-chapters".to_owned())
                .spawn(move || {
                    let _ = tx.send(chapters::read(&video));
                })
                .map_err(|e| eprintln!("takt-player: chapters: {e}"))
                .ok()
                .map(|_| rx)
        });
    }

    /// Asks once a pass whether the file is read; a line for the bar when there is something to say.
    pub fn poll(&mut self) -> Option<String> {
        let read = match self.reading.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(read) => read,
            Err(TryRecvError::Disconnected) => None,
        };
        self.reading = None;
        match read? {
            Ok(parsed) => {
                let complaint = parsed.complaint();
                self.list = parsed.chapters;
                complaint
            }
            Err(why) => Some(why),
        }
    }

    /// The chapters of a film of `duration` milliseconds (0: not known), without those behind its end.
    pub fn of(&self, duration: i64) -> &[Chapter] {
        if duration <= 0 {
            return &self.list;
        }
        let inside = self.list.partition_point(|c| c.start < duration);
        &self.list[..inside]
    }

    /// The menu of the bar, with the chapter at `now` marked; nothing without chapters. The start of the chapter
    /// that was clicked.
    pub fn menu(&self, ui: &mut egui::Ui, now: i64, duration: i64) -> Option<i64> {
        let list = self.of(duration);
        if list.is_empty() {
            return None;
        }
        let mut chosen = None;
        ui.separator();
        ui.menu_button("Chapters", |ui| {
            let at = chapters::current(list, now);
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    for (index, chapter) in list.iter().enumerate() {
                        // The title is foreign text: shown, never interpreted.
                        let line = format!("{}  {}", label(chapter.start), chapter.title);
                        if ui.selectable_label(at == Some(index), line).clicked() {
                            chosen = Some(chapter.start);
                        }
                    }
                });
            if chosen.is_some() {
                ui.close();
            }
        })
        .response
        .on_hover_text("PageUp and PageDown go to the chapter before and the next one");
        chosen
    }

    /// Draws a line where a chapter starts over `rect`, the place of the timeline.
    pub fn paint(&self, ui: &egui::Ui, rect: egui::Rect, duration: i64) {
        if duration <= 0 {
            return;
        }
        let stroke = egui::Stroke::new(1.0_f32, ui.visuals().text_color());
        for chapter in self.of(duration).iter().filter(|c| c.start > 0) {
            let x = super::cut::place(rect, chapter.start, duration);
            ui.painter().vline(x, rect.top()..=rect.top() + 5.0, stroke);
        }
    }

    /// A panel with these chapters and no file behind them.
    #[cfg(test)]
    pub fn with(list: Vec<Chapter>) -> Self {
        Self {
            list,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> Vec<Chapter> {
        [(0, "Intro"), (10_000, "Middle"), (60_000, "Behind the end")]
            .map(|(start, title)| Chapter {
                start,
                end: None,
                title: title.to_owned(),
            })
            .to_vec()
    }

    /// One pass of a bar with the menu; the texts a screen reader is told, and what was clicked.
    fn pass(
        ctx: &egui::Context,
        panel: &ChapterPanel,
        events: Vec<egui::Event>,
    ) -> (Vec<(String, egui::accesskit::NodeId)>, Option<i64>) {
        let mut clicked = None;
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                clicked = panel.menu(ui, 12_000, 30_000).or(clicked);
            });
        });
        let nodes = output.platform_output.accesskit_update;
        let told = nodes
            .map(|update| update.nodes)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, node)| Some((node.label()?.to_owned(), id)))
            .collect();
        (told, clicked)
    }

    fn click(target: egui::accesskit::NodeId) -> Vec<egui::Event> {
        vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target,
                data: None,
            },
        )]
    }

    #[test]
    fn the_menu_lists_the_chapters_inside_the_film_and_a_click_says_where_to() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let panel = ChapterPanel::with(list());
        let (told, _) = pass(&ctx, &panel, vec![]);
        let menu = told.iter().find(|(text, _)| text == "Chapters").unwrap().1;
        pass(&ctx, &panel, click(menu));
        // The first pass of a popup only measures it.
        let mut told = pass(&ctx, &panel, vec![]).0;
        told.extend(pass(&ctx, &panel, vec![]).0);
        let entry = told.iter().find(|(text, _)| text == "0:10  Middle");
        assert!(
            !told.iter().any(|(text, _)| text.contains("Behind")),
            "{told:?}"
        );
        let (_, clicked) = pass(&ctx, &panel, click(entry.unwrap().1));
        assert_eq!(clicked, Some(10_000));
    }

    #[test]
    fn without_chapters_there_is_no_menu() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let (told, _) = pass(&ctx, &ChapterPanel::default(), vec![]);
        assert!(!told.iter().any(|(text, _)| text == "Chapters"), "{told:?}");
    }

    #[test]
    fn a_file_is_read_beside_the_film_and_goes_with_it() {
        let dir = std::env::temp_dir().join(format!("takt-chapter-panel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("film.chapters.vtt"),
            "WEBVTT\n\n00:01.000 --> 00:02.000\nOne\n\nodd\n",
        )
        .unwrap();
        let mut panel = ChapterPanel::default();
        panel.follow(Some(&dir.join("film.mkv")));
        let asked = std::time::Instant::now();
        let mut said = None;
        while panel.reading.is_some() {
            assert!(asked.elapsed().as_secs() < 10, "never read");
            said = panel.poll().or(said);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(panel.of(0).len(), 1);
        assert_eq!(said.as_deref(), Some("chapters: line 6 is no chapter"));
        panel.follow(None);
        assert!(panel.of(0).is_empty() && panel.reading.is_none());
    }
}
