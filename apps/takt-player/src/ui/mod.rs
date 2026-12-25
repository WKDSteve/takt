// SPDX-License-Identifier: GPL-3.0-or-later
//! The window: egui through eframe, rendered with wgpu. A bar with play and
//! pause, the position and the volume, above it the video surface.
//!
//! What plays is a [`Session`]: at start the moving test picture of
//! `NullBackend` (NV12, BT.709, limited range), and a file through the
//! `MpvBackend` (`rgb0`) once one is dropped on the window, in a build that
//! links libmpv. Both are drawn by [`render`], each on its own texture path.
//!
//! # The render loop
//!
//! eframe calls [`eframe::App::update`] once per display refresh (vsync, no
//! sleep anywhere). Each call asks the source for the frame that is due on the
//! clock and gives the answer to the [`Scheduler`], exactly as the headless
//! loop does, so the measurements of both can be compared. While paused,
//! the source is still asked (a jump shows its picture) but nothing is
//! counted. The clock is the one of the session, an audio master clock in
//! both cases; a jump moves the media position and resets the scheduler (its
//! numbers are about the old position).
//!
//! F3 shows the diagnostic overlay ([`crate::diagnostics`]): presentation
//! counters with the histogram of the errors, anchor age, pool, audio
//! counters, CPU and memory, and what the overlay itself costs per pass. F4
//! copies the same as text to the clipboard and saves it in the temporary
//! directory (`takt-diagnostics-<unix seconds>.txt`), for gate reports.
//!
//! Files and folders dropped on the window become the playlist (Shift
//! appends); `>` and `<` go to the next and the entry before, the end of an
//! entry goes on to the next, F8 shows the playlist (select, remove,
//! shuffle) and `?` the keys of [`crate::app::BINDINGS`]. An entry plays
//! through mpv; `j` and `#` step through its subtitle and sound tracks. In a
//! build without libmpv an entry plays as the test picture: the list, the
//! keys and the drop work, the file itself is not read. An empty playlist
//! shows the test picture again.
//!
//! `i` and `o` mark the parts of the file that are kept, `e` shows them and exports ([`cut`]); while
//! the timeline is dragged they mark the place it is dragged to.
//!
//! A file with chapters beside it ([`crate::chapters`]) gets the menu "Chapters", lines on the timeline, and
//! PageUp and PageDown ([`chapters`]).
//!
//! A minimized window gets no redraw, and eframe calls `update` from the redraw only. Somebody
//! who listens to a playlist would hear its first entry and no more. So the player lives behind
//! a lock ([`Tended`]) and a thread makes a pass without a picture when the interface has made
//! none for half a second: see `PlayerApp::idle_pass`.
//!
//! The source learns the display period ([`RefreshMeter`], the median of the
//! passes), so a frame is due at the refresh nearest its timestamp.

mod chapters;
mod cut;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use takt_backend::{Presentation, Scheduler};
use takt_clock::SystemMonotonic;
use takt_core::{Rational, Timestamp};

use crate::app::{
    BINDINGS, Command, Key, MOUSE, PlayerState, Reported, SEEK_STEP_MILLIS, command_for,
    seek_target,
};
use crate::diagnostics::{self, AudioCounters, ProcessMeter, Snapshot};
use crate::handover::{self, Listener};
use crate::playlist::{self, Playlist};
use crate::refresh::RefreshMeter;
use crate::render::{self, Picture, Shown};
use crate::session::{Pipeline, Session, TrackKind};
use crate::start_at::{self, Asked};

/// What the overlay read last: when, its lines and the error classes.
type ShownDiagnostics = (Instant, Vec<diagnostics::Line>, [u32; 16]);

/// Changed lines the overlay takes per pass ([`diagnostics::trickle`]).
const OVERLAY_LINES_PER_PASS: usize = 1;

/// How often the overlay reads the counters again.
const OVERLAY_INTERVAL: Duration = Duration::from_millis(250);

/// The player in its window.
struct PlayerApp {
    /// When the interface made its last pass ([`Tended`]).
    passed: Instant,
    state: PlayerState,
    /// What plays, with the one clock it plays on.
    session: Session,
    scheduler: Scheduler,
    /// `--seconds N`: close after N seconds (a measuring run).
    close_at: Option<Instant>,
    /// The track chosen last, or why a file does not play: one line in the
    /// bar. Foreign text (names of tracks and files), shown as it is.
    notice: Option<String>,
    /// The entry that is being opened, as the bar names it.
    opening: Option<String>,
    /// The file that is being opened is the one that played, on its way to the other pipeline.
    switching: bool,
    /// The fault of the source said last: it repeats every pass.
    source_fault: Reported,
    shown: Option<Shown>,
    refresh: RefreshMeter,
    started: Instant,
    process: ProcessMeter,
    /// What building the overlay costs per pass.
    overlay_cost: takt_audio::DurationHistogram,
    /// The line of the last F4, shown in the overlay.
    saved: Option<String>,
    /// What the overlay shows, with the time it was read.
    shown_diagnostics: Option<ShownDiagnostics>,
    /// The lines on screen, which follow the lines read last a line per pass, and the line
    /// taken last.
    overlay_lines: Vec<diagnostics::Line>,
    overlay_cursor: usize,
    /// The target of the last jump, until it is known where it landed.
    seek_probe: Option<i64>,
    /// The last jump: its target and the timestamp of the first frame shown
    /// after it, in milliseconds.
    last_seek: Option<(i64, i64)>,
    /// The position the timeline is dragged to, before the jump.
    scrub: Option<i64>,
    /// The marks of the file that plays, and the export.
    cut: cut::CutPanel,
    /// The chapters of the file that plays.
    chapters: chapters::ChapterPanel,
    /// Where the file that is being opened starts, in milliseconds: the start time of the command line. It
    /// stays through a change of the pipeline meanwhile.
    start: Option<i64>,
    playlist: Playlist,
    /// What the last drop could not take (folders without media, errors).
    drop_problems: Vec<String>,
    /// The upload times of the texture path used last, as read in the last
    /// pass: the window is gone when the run prints its numbers.
    uploads: Option<takt_audio::DurationSnapshot>,
    /// The request of the render thread for real-time priority: the handle
    /// to give it back with, or why there is none.
    priority: Result<(), String>,
    /// `--imported`: the pictures go to the GPU through a shared texture, or
    /// why they do not.
    #[cfg(windows)]
    importer: Option<Result<render::import::Importer, String>>,
    /// `--ai-null`: the AI service of this run. `None` without the option: nothing is started.
    ai: Option<crate::ai::Ai>,
    /// What other calls give to this window (`--reuse-window`). `None` in a measuring run.
    handover: Option<Listener>,
    /// The `HWND` of the window, to bring it back while it is minimized.
    #[cfg(windows)]
    window: Option<isize>,
}

impl PlayerApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        priority: Result<(), String>,
        seconds: Option<u64>,
        overlay: bool,
        imported: bool,
        asked: Asked,
    ) -> Self {
        if let Some(state) = cc.wgpu_render_state.as_ref() {
            render::install(state);
        }
        #[cfg(windows)]
        let importer = imported.then(|| {
            cc.wgpu_render_state
                .as_ref()
                .ok_or_else(|| "no wgpu device".to_owned())
                .and_then(render::import::Importer::new)
        });
        #[cfg(not(windows))]
        if imported {
            eprintln!("takt-player: --imported is Windows only, the pictures are uploaded");
        }
        crate::theme::install(&cc.egui_ctx);
        let session = Session::test(Arc::new(SystemMonotonic::new()));
        let mut app = Self::bare(
            session,
            priority,
            seconds,
            overlay,
            #[cfg(windows)]
            importer,
        );
        app.take_asked(asked);
        if seconds.is_none() {
            app.handover = handover::folder().and_then(Listener::start);
        }
        #[cfg(windows)]
        {
            app.window = window_of(cc);
        }
        app
    }

    /// Plays what other calls gave to this window. True when there was one: the window comes to the front.
    fn take_handed(&mut self, ctx: &egui::Context) -> bool {
        let handed = self.handover.as_ref().map(Listener::take);
        let handed = handed.unwrap_or_default();
        let any = !handed.is_empty();
        for asked in handed {
            // A call without a file only wants to see the window; its start time is nobody's.
            if asked.files.is_empty() {
                self.notice = asked.problem.or(self.notice.take());
                continue;
            }
            self.take_asked(asked);
            // It asks for a film to play, also when the one before was paused.
            if !self.state.playing() {
                self.run(ctx, Command::TogglePlay);
            }
        }
        any
    }

    /// Plays what the command line asks for. The start time is that of the first entry: when that one does not
    /// even begin to open, the next one plays from its start.
    fn take_asked(&mut self, asked: Asked) {
        self.take_paths(&asked.files, false);
        if self.session.opening() && self.playlist.current() == Some(0) {
            self.start = asked.start;
        }
        if let Some(problem) = asked.problem {
            eprintln!("takt-player: {problem}");
            self.add_notice(&problem);
        }
    }

    /// The player around `session`, with nothing of a window in it and an empty playlist.
    fn bare(
        session: Session,
        priority: Result<(), String>,
        seconds: Option<u64>,
        overlay: bool,
        #[cfg(windows)] importer: Option<Result<render::import::Importer, String>>,
    ) -> Self {
        let mut state = PlayerState::default();
        if overlay {
            state.apply(Command::ToggleOverlay);
        }
        Self {
            passed: Instant::now(),
            state,
            session,
            scheduler: Scheduler::new(),
            close_at: seconds.map(|s| Instant::now() + Duration::from_secs(s)),
            notice: None,
            opening: None,
            switching: false,
            source_fault: Reported::default(),
            shown: None,
            refresh: RefreshMeter::default(),
            started: Instant::now(),
            process: ProcessMeter::start(),
            overlay_cost: takt_audio::DurationHistogram::default(),
            saved: None,
            shown_diagnostics: None,
            overlay_lines: Vec::new(),
            overlay_cursor: 0,
            seek_probe: None,
            last_seek: None,
            scrub: None,
            cut: cut::CutPanel::default(),
            chapters: chapters::ChapterPanel::default(),
            start: None,
            playlist: Playlist::default(),
            drop_problems: Vec::new(),
            uploads: None,
            priority,
            #[cfg(windows)]
            importer,
            ai: None,
            handover: None,
            #[cfg(windows)]
            window: None,
        }
    }

    /// A pass without a window, for the time the interface makes none (a minimized window
    /// gets no redraw, and eframe calls [`eframe::App::update`] from the redraw only): what
    /// keeps a playlist going for somebody who listens. A file that was being opened
    /// plays, the pictures that are due are fetched and go back unseen (so the pipeline
    /// keeps its pace and the picture is there when the window is), and the end of an
    /// entry goes on to the next one. Nothing is measured and nothing is drawn.
    fn idle_pass(&mut self) {
        // The window has to be there to take a film: brought back, it makes passes again and takes it.
        #[cfg(windows)]
        if self.handover.as_ref().is_some_and(Listener::is_waiting)
            && let Some(window) = self.window
        {
            crate::console::restore(window);
        }
        self.take_opened();
        if !self.session.is_file() && !self.session.opening() {
            // The test picture needs nobody.
            return;
        }
        let frame = match self.session.next_frame() {
            Ok(frame) => frame,
            Err(e) => {
                let fault = format!("source: {e}");
                if self.source_fault.is_news(&fault) {
                    eprintln!("takt-player: {fault}");
                    self.notice = Some(fault);
                }
                return;
            }
        };
        if self.state.playing()
            && frame.is_none()
            && self.session.is_eof()
            && !self.session.opening()
            && let Some(next) = self.playlist.next().map(Path::to_path_buf)
        {
            self.play(&next);
        }
    }

    /// One pass of the render loop: the frame that is due now, judged by the
    /// scheduler; a new picture when it is shown.
    fn take_due_frame(&mut self) {
        let elapsed = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.refresh.pass(elapsed);
        self.session.set_display_period(self.refresh.period_nanos());
        self.take_opened();
        let frame = match self.session.next_frame() {
            Ok(frame) => frame,
            Err(e) => {
                // Once in the terminal and once in the bar, not every pass.
                let fault = format!("source: {e}");
                if self.source_fault.is_news(&fault) {
                    eprintln!("takt-player: {fault}");
                    self.notice = Some(fault);
                }
                return;
            }
        };
        if frame.is_some() {
            self.source_fault.clear();
        }
        // What the person should know about this file, once: when it opens,
        // or with its first frame when mpv names its colour only then. A
        // line that is in the bar already stays (why the entry before did
        // not play); the diagnostics name the limit as well.
        if let Some(note) = self.session.take_limit_note()
            && self.notice.is_none()
        {
            self.notice = Some(note.to_owned());
        }
        // A file without a picture says why, over any other line: once.
        if let Some(missing) = self.session.take_missing_picture() {
            eprintln!("takt-player: {missing}");
            // Nor does the last picture of the file before stay in its place.
            self.shown = None;
            self.notice = Some(missing);
        }
        if self.state.playing() {
            // While a file is being opened nothing has ended: the source
            // that is on its way has no frames yet.
            let eof = self.session.is_eof() && !self.session.opening();
            if eof && frame.is_none() {
                // The end of an entry: on to the next one, if there is one.
                if let Some(next) = self.playlist.next().map(Path::to_path_buf) {
                    if self.session.missing_picture().is_some() {
                        // The bar goes on saying why nothing was seen.
                        self.play_or_skip(next);
                    } else {
                        self.play(&next);
                    }
                    return;
                }
            }
            if !matches!(
                self.scheduler
                    .accept(self.session.clock(), frame.as_ref(), eof),
                Presentation::Shown { .. }
            ) {
                self.probe_seek(None);
                return;
            }
        }
        self.probe_seek(frame.as_ref());
        // While paused nothing is counted: a frame that comes all the same
        // (the picture of a jump) is shown.
        if let Some(frame) = frame {
            // The frame itself goes to the renderer; it returns to the pool
            // of its source when the next picture has replaced it.
            #[cfg(windows)]
            let picture = match &mut self.importer {
                Some(Ok(importer)) => importer.frame(frame).map(Picture::from_gpu),
                _ => Picture::from_frame(frame),
            };
            #[cfg(not(windows))]
            let picture = Picture::from_frame(frame);
            match picture {
                Ok(image) => {
                    let generation = self.shown.as_ref().map_or(0, |s| s.generation + 1);
                    self.shown = Some(Shown {
                        image: Arc::new(image),
                        generation,
                    });
                }
                Err(e) => eprintln!("takt-player: frame not shown: {e}"),
            }
        }
    }

    /// Begins to open `path`; it plays from its start once it is open
    /// ([`PlayerApp::take_opened`]). The window is not held up meanwhile,
    /// and another entry asked for replaces this one.
    ///
    /// An entry that is refused at once (it does not exist) is named in the
    /// bar and the playlist goes on to the next one, as it does at the end
    /// of an entry.
    fn play(&mut self, path: &Path) {
        self.notice = None;
        self.play_or_skip(path.to_path_buf());
    }

    /// As [`PlayerApp::play`], keeping what the bar says: the reason the
    /// entry before did not play.
    fn play_or_skip(&mut self, mut path: PathBuf) {
        self.start = None;
        loop {
            let label = Playlist::label(&path);
            match self.session.open_file(&path) {
                Ok(()) => {
                    self.opening = Some(label);
                    return;
                }
                Err(e) => self.cannot_play(&label, &e),
            }
            match self.playlist.next() {
                Some(next) => path = next.to_path_buf(),
                None => return,
            }
        }
    }

    /// Asks once a pass how the open ended: the file plays, or the bar says
    /// why it does not.
    fn take_opened(&mut self) {
        let Some(ended) = self.session.poll_open() else {
            return;
        };
        let label = self.opening.take().unwrap_or_default();
        let start = self.start.take();
        // The line of the switch has done its part once the other pipeline has the file open:
        // the bar is free for what there is to say about the file as that pipeline plays it.
        if std::mem::take(&mut self.switching) && ended.is_ok() {
            self.notice = None;
        }
        match ended {
            Ok(()) => {
                self.scheduler.reset();
                self.source_fault.clear();
                self.seek_probe = None;
                self.last_seek = None;
                self.shown = None;
                if let Some(start) = start {
                    self.start_at(start);
                }
            }
            Err(e) => {
                self.cannot_play(&label, &e);
                // On to the next entry, as at the end of one; the bar keeps
                // the reason until an entry is chosen again.
                if let Some(next) = self.playlist.next().map(Path::to_path_buf) {
                    self.play_or_skip(next);
                }
            }
        }
    }

    /// The file that has just been opened starts at `millis`. At or behind its end there is nothing to see, and the
    /// playlist would go on at once: it plays from its start then, and the bar says so.
    fn start_at(&mut self, millis: i64) {
        let duration = self.session.duration_millis();
        if duration > 0 && millis >= duration {
            self.notice = Some(format!(
                "{} is behind the end ({}): from the start",
                start_at::label(millis),
                start_at::label(duration)
            ));
        } else {
            self.jump_exactly(millis);
        }
    }

    /// Says `line` in the bar behind what it says already: a limit of the pipeline is told with every file, and
    /// would hide it.
    fn add_notice(&mut self, line: &str) {
        self.notice = Some(match self.notice.take() {
            Some(before) => format!("{before}; {line}"),
            None => line.to_owned(),
        });
    }

    fn cannot_play(&mut self, label: &str, why: &str) {
        let line = format!("cannot play {label}: {why}");
        eprintln!("takt-player: {line}");
        self.notice = Some(line);
    }

    /// The playlist is empty: the test picture again.
    fn stop(&mut self) {
        self.session.show_test_picture();
        self.scheduler.reset();
        self.source_fault.clear();
        self.notice = None;
        self.opening = None;
        self.start = None;
        self.shown = None;
    }

    /// The chapters are those of the file that plays; asked once a pass.
    fn follow_chapters(&mut self) {
        self.chapters
            .follow(self.session.current().filter(|_| self.session.is_file()));
        if let Some(line) = self.chapters.poll() {
            eprintln!("takt-player: {line}");
            self.add_notice(&line);
        }
    }

    /// Takes the files dropped on the window: they replace the playlist, or
    /// are appended with Shift held.
    fn take_drops(&mut self, ctx: &egui::Context) {
        let (dropped, append) = ctx.input(|i| {
            (
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect::<Vec<_>>(),
                i.modifiers.shift,
            )
        });
        self.take_paths(&dropped, append);
    }

    /// Makes `paths` (files, or folders of media files) the playlist, or
    /// appends them, and plays the entry the playlist starts with.
    fn take_paths(&mut self, paths: &[PathBuf], append: bool) {
        let base = std::env::current_dir().unwrap_or_default();
        // The chapters of a film are read from beside it, and are no text for its picture.
        let (chapters, paths): (Vec<PathBuf>, Vec<PathBuf>) = paths
            .iter()
            .cloned()
            .partition(|path| crate::chapters::is_chapters(path));
        // A subtitle file is no entry of the playlist: it is shown with the
        // file that plays.
        let (subtitles, paths): (Vec<PathBuf>, Vec<PathBuf>) = paths
            .into_iter()
            .partition(|path| playlist::is_subtitles(path));
        if !paths.is_empty() {
            self.take_entries(&paths, &base, append);
        }
        // After the entries: subtitles that come with their film are for
        // that film, which is being opened now.
        for file in subtitles {
            let file = playlist::normalise(&file, &base);
            self.notice = Some(match self.session.add_subtitles(&file) {
                Ok(track) => track,
                Err(e) => format!("cannot show {}: {e}", Playlist::label(&file)),
            });
        }
        if !chapters.is_empty() && paths.is_empty() {
            self.notice =
                Some("chapters are read from beside the film, as <name>.chapters.vtt".to_owned());
        }
    }

    /// The part of a drop that is for the playlist.
    fn take_entries(&mut self, paths: &[PathBuf], base: &Path, append: bool) {
        let (entries, problems) = playlist::expand(paths, base);
        self.drop_problems = problems;
        let start = if append {
            self.playlist.append(entries)
        } else {
            self.playlist.replace(entries)
        }
        .map(Path::to_path_buf);
        if let Some(path) = start {
            self.play(&path);
        } else if !append && let Some(problem) = self.drop_problems.first() {
            // Nothing of the drop can play (a list with addresses only): the
            // bar says so, the playlist window has every line.
            self.notice = Some(problem.clone());
        }
    }

    /// The playlist window (F8): select, remove, shuffle.
    fn playlist_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let mut play = None;
        let mut remove = None;
        let mut shuffle = false;
        egui::Window::new("Playlist")
            .open(&mut open)
            .default_width(360.0)
            .show(ctx, |ui| {
                if self.playlist.entries().is_empty() {
                    ui.weak("Drop files or folders on the window (Shift appends).");
                }
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        for (i, entry) in self.playlist.entries().iter().enumerate() {
                            ui.horizontal(|ui| {
                                if ui.small_button("x").on_hover_text("remove").clicked() {
                                    remove = Some(i);
                                }
                                // The name is foreign text: shown, never interpreted.
                                let label = Playlist::label(entry);
                                let current = self.playlist.current() == Some(i);
                                if ui
                                    .selectable_label(current, label)
                                    .on_hover_text(entry.display().to_string())
                                    .clicked()
                                {
                                    play = Some(i);
                                }
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button("Shuffle")
                        .on_hover_text("the entries after the playing one")
                        .clicked()
                    {
                        shuffle = true;
                    }
                    ui.weak(format!("{} entries", self.playlist.entries().len()));
                });
                for problem in &self.drop_problems {
                    ui.weak(problem);
                }
            });
        if shuffle {
            let seed = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(1);
            self.playlist.shuffle(seed);
        }
        if let Some(i) = remove
            && self.playlist.remove(i)
        {
            match self.playlist.current_entry().map(Path::to_path_buf) {
                Some(path) => self.play(&path),
                None => self.stop(),
            }
        }
        if let Some(path) = play
            .and_then(|i| self.playlist.select(i))
            .map(Path::to_path_buf)
        {
            self.play(&path);
        }
        if !open {
            self.state.apply(Command::TogglePlaylist);
        }
    }

    /// The parts of the file that plays, and the export (`e`).
    fn cut_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let tracks = self.session.tracks(TrackKind::Audio);
        if let Some(to) = self.cut.show(ctx, &mut open, &tracks) {
            self.run(ctx, Command::SeekTo(to));
        }
        if !open {
            self.state.apply(Command::ToggleCut);
        }
    }

    /// The list of keys (`?`), from the same table as `docs/KEYS.md`.
    fn help_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        egui::Window::new("Keys")
            .open(&mut open)
            .collapsible(false)
            .show(ctx, |ui| {
                egui::Grid::new("keys")
                    .num_columns(2)
                    .striped(true)
                    .show(ui, |ui| {
                        for (_, key, what) in BINDINGS {
                            ui.monospace(key);
                            ui.label(what);
                            ui.end_row();
                        }
                        for (what, effect) in MOUSE {
                            ui.weak(what);
                            ui.label(effect);
                            ui.end_row();
                        }
                    });
            });
        if !open {
            self.state.apply(Command::ToggleHelp);
        }
    }

    /// A button of the bar that opens the list of the tracks of `kind`:
    /// the one that plays is marked, a click plays another one or none. The
    /// list is read from the source while the menu is open, not otherwise.
    fn track_menu(&mut self, ui: &mut egui::Ui, title: &str, hint: &str, kind: TrackKind) {
        let mut chosen = None;
        ui.menu_button(title, |ui| {
            let tracks = self.session.tracks(kind);
            let none = tracks.iter().all(|track| !track.selected);
            if ui.radio(none, "off").clicked() {
                chosen = Some(None);
            }
            for track in &tracks {
                if ui.radio(track.selected, &track.label).clicked() {
                    chosen = Some(Some(track.id));
                }
            }
            if chosen.is_some() {
                ui.close();
            }
        })
        .response
        .on_hover_text(hint);
        if let Some(id) = chosen {
            self.notice = self.session.select_track(kind, id);
        }
    }

    /// Jumps to `millis`: clock, source and scheduler.
    fn seek_to(&mut self, millis: i64) {
        self.session.seek_to(millis);
        self.scheduler.reset();
        self.seek_probe = Some(millis);
    }

    /// The same to the frame: a start time, a chapter.
    fn jump_exactly(&mut self, millis: i64) {
        self.session.seek_exactly(millis);
        self.scheduler.reset();
        self.seek_probe = Some(millis);
    }

    /// One pass of the measurement of the last jump: `shown` is the frame
    /// this pass shows, if it shows one ([`Session::seek_landed`]).
    fn probe_seek(&mut self, shown: Option<&takt_core::PooledFrame>) {
        let Some(target) = self.seek_probe else {
            return;
        };
        let millis = shown.and_then(|frame| {
            frame
                .get()
                .meta()
                .pts
                .rescale(Rational::MILLIS)
                .map(Timestamp::ticks)
        });
        if let Some(landed) = self.session.seek_landed(millis) {
            self.last_seek = Some((target, landed));
            self.seek_probe = None;
        }
    }

    fn now_millis(&self) -> i64 {
        self.session.now_millis()
    }

    fn run(&mut self, ctx: &egui::Context, command: Command) {
        if self.state.apply(command) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        match command {
            Command::SeekBy(by) => {
                let limit = self.session.seek_limit();
                self.seek_to(seek_target(self.now_millis(), by, limit));
            }
            Command::SeekStart => self.seek_to(0),
            Command::SeekTo(to) => self.seek_to(to),
            Command::PreviousChapter | Command::NextChapter => {
                let list = self.chapters.of(self.session.duration_millis());
                let now = self.now_millis();
                let to = if command == Command::NextChapter {
                    crate::chapters::next(list, now)
                } else {
                    crate::chapters::previous(list, now)
                };
                if let Some(to) = to {
                    self.jump_exactly(to);
                }
            }
            Command::CycleSubtitles | Command::CycleAudio => {
                let kind = if command == Command::CycleAudio {
                    TrackKind::Audio
                } else {
                    TrackKind::Subtitle
                };
                self.notice = Some(
                    self.session
                        .cycle_track(kind)
                        .unwrap_or_else(|| "the test picture has no tracks".to_owned()),
                );
            }
            Command::ShiftSubtitles(by) => {
                self.notice = Some(
                    self.session
                        .shift_subtitles(by)
                        .unwrap_or_else(|| "the test picture has no subtitles".to_owned()),
                );
            }
            Command::Next => {
                if let Some(path) = self.playlist.next().map(Path::to_path_buf) {
                    self.play(&path);
                }
            }
            Command::Previous => {
                if let Some(path) = self.playlist.previous().map(Path::to_path_buf) {
                    self.play(&path);
                }
            }
            Command::SaveDiagnostics => self.save_diagnostics(ctx),
            Command::MarkStart | Command::MarkEnd => {
                let at = self.scrub.unwrap_or_else(|| self.now_millis());
                self.notice = Some(if command == Command::MarkStart {
                    self.cut.start_at(at)
                } else {
                    self.cut.end_at(at)
                });
            }
            Command::SwitchPipeline => {
                let to = self.session.pipeline().other();
                self.notice = Some(match self.session.switch_pipeline(to) {
                    Ok(line) => {
                        // The file that plays is opened again by the other pipeline; how
                        // that ends is asked every pass, like any other open.
                        if self.session.opening() {
                            self.opening = self.session.current().map(Playlist::label);
                            self.switching = true;
                        }
                        line
                    }
                    Err(e) => e,
                });
            }
            Command::TogglePlay
            | Command::Quit
            | Command::ToggleOverlay
            | Command::VolumeUp
            | Command::VolumeDown
            | Command::ToggleMute
            | Command::TogglePlaylist
            | Command::ToggleHelp
            | Command::ToggleCut => {}
        }
        self.session.set_paused(!self.state.playing());
        self.session.set_volume(self.state.effective_volume());
    }

    /// All counters, read now.
    fn snapshot(&mut self) -> Snapshot {
        let clock = self.session.master();
        Snapshot {
            source: self.session.source_line(),
            scheduler: self.scheduler.stats().clone(),
            dropped: self.session.stats().dropped,
            pool: self.session.pool(),
            anchor_age_nanos: clock.anchor_age_nanos(),
            max_extrapolation_nanos: clock.max_extrapolation_nanos(),
            display_period_nanos: self.refresh.period_nanos(),
            pass_gaps: self.refresh.gaps(),
            render_priority: priority_label(&self.priority),
            audio_line: self.session.audio_line(),
            audio: self
                .session
                .device_stats()
                .map(|s| AudioCounters::read(&s).with_ring(self.session.feeder_stats().as_deref())),
            seek: self.last_seek,
            // Only read with the counters of the device, which a file has not.
            sample_rate: clock.sample_rate(),
            process: self.process.load(),
            overlay_cost: diagnostics::overlay_cost(&self.overlay_cost.snapshot()),
            ai: self.ai.as_ref().map(crate::ai::Ai::line),
        }
    }

    /// F4: the diagnostics as text, to the clipboard and into a file.
    fn save_diagnostics(&mut self, ctx: &egui::Context) {
        let text = self.snapshot().report(&format!(
            "takt diagnostics at {}",
            self.session.clock().now().format_hms()
        ));
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = std::env::temp_dir().join(format!("takt-diagnostics-{secs}.txt"));
        let line = match diagnostics::save_new(&path, &text) {
            Ok(()) => format!("saved: {} (and the clipboard)", path.display()),
            Err(e) => format!("not saved ({e}), in the clipboard"),
        };
        println!("takt-player: diagnostics {line}");
        ctx.copy_text(text);
        self.saved = Some(line);
    }

    /// The overlay over the video, its own cost measured.
    fn overlay(&mut self, ctx: &egui::Context) {
        let start = Instant::now();
        // Read four times a second: numbers that change every pass cannot be
        // read anyway, and unchanged text keeps its layout in egui's cache.
        // What changed comes on screen a line per pass, so no pass lays out
        // all the text at once.
        let stale = self
            .shown_diagnostics
            .as_ref()
            .is_none_or(|(at, _, _)| at.elapsed() >= OVERLAY_INTERVAL);
        if stale {
            let snapshot = self.snapshot();
            #[cfg_attr(
                not(windows),
                expect(unused_mut, reason = "only --imported adds a line")
            )]
            let mut lines = snapshot.lines();
            #[cfg(windows)]
            match &self.importer {
                Some(Ok(importer)) => lines.push(("picture path", importer.status())),
                Some(Err(why)) => lines.push(("picture path", format!("upload ({why})"))),
                None => {}
            }
            self.shown_diagnostics = Some((Instant::now(), lines, snapshot.scheduler.histogram));
        }
        let Some((_, latest, classes)) = &self.shown_diagnostics else {
            return;
        };
        diagnostics::trickle(
            &mut self.overlay_lines,
            latest,
            &mut self.overlay_cursor,
            OVERLAY_LINES_PER_PASS,
        );
        let lines = &self.overlay_lines;
        egui::Area::new(egui::Id::new("diagnostics"))
            .anchor(egui::Align2::LEFT_TOP, [8.0, 8.0])
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    overlay_title(ui);
                    egui::Grid::new("diagnostics-grid")
                        .num_columns(2)
                        .spacing([12.0, 2.0])
                        .show(ui, |ui| {
                            for (label, value) in lines {
                                ui.weak(*label);
                                ui.monospace(value.as_str());
                                ui.end_row();
                            }
                        });
                    ui.add_space(4.0);
                    ui.weak("presentation error");
                    histogram(ui, classes);
                    if let Some(saved) = &self.saved {
                        ui.weak(saved);
                    }
                    #[cfg(windows)]
                    if let Some(Ok(importer)) = &self.importer
                        && let Some(verdict) = importer.verdict()
                    {
                        ui.label(verdict);
                    }
                });
            });
        let nanos = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.overlay_cost.record(nanos);
    }

    /// The measurements, as the headless run prints them.
    fn summary(&self) -> String {
        let s = self.scheduler.stats();
        #[expect(clippy::cast_precision_loss, reason = "a display value, not time")]
        let mean = s.mean_abs_error_nanos() as f64 / 1e6;
        #[expect(clippy::cast_precision_loss, reason = "a display value, not time")]
        let late = s.worst_late_nanos as f64 / 1e6;
        #[expect(clippy::cast_precision_loss, reason = "a display value, not time")]
        let refresh = self
            .refresh
            .period_nanos()
            .map_or("-".to_owned(), |p| format!("{:.1} Hz", 1e9 / p as f64));
        let (gap, missed) = self.refresh.gaps();
        format!(
            "{}: shown {}, repeated {} ({:.1} %), dropped {}, mean error {mean:.3} ms, \
             late max {late:.3} ms, display {refresh}, pass_gap_us={} missed={missed}",
            self.session.backend_name(),
            s.shown,
            s.repeated,
            s.repeat_ratio(),
            self.session.stats().dropped,
            gap / 1_000,
        )
    }
}

/// The keys of this frame, as commands, in the order they came. Arrow left and
/// right and the space bar are the player's alone: no widget of this pass sees
/// them ([`take_player_keys`]). A text field that has the focus keeps every
/// character and the keys of its caret, so there only Escape and the function
/// keys are commands.
fn commands(ctx: &egui::Context) -> Vec<Command> {
    let writing = text_field_has_focus(ctx);
    let commands = ctx.input(|input| {
        input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    ..
                } => match key {
                    egui::Key::Escape => Some(command_for(Key::Escape)),
                    egui::Key::F3 => Some(command_for(Key::F3)),
                    egui::Key::F4 => Some(command_for(Key::F4)),
                    egui::Key::F6 => Some(command_for(Key::F6)),
                    egui::Key::F8 => Some(command_for(Key::F8)),
                    _ if writing => None,
                    egui::Key::Space => Some(command_for(Key::Space)),
                    egui::Key::ArrowLeft => Some(command_for(Key::Left)),
                    egui::Key::ArrowRight => Some(command_for(Key::Right)),
                    egui::Key::Home => Some(command_for(Key::Home)),
                    egui::Key::PageUp => Some(command_for(Key::PageUp)),
                    egui::Key::PageDown => Some(command_for(Key::PageDown)),
                    egui::Key::Num9 => Some(command_for(Key::Nine)),
                    egui::Key::Num0 => Some(command_for(Key::Zero)),
                    egui::Key::M => Some(command_for(Key::M)),
                    egui::Key::J => Some(command_for(Key::J)),
                    egui::Key::Z => Some(command_for(Key::Z)),
                    egui::Key::X => Some(command_for(Key::X)),
                    egui::Key::I => Some(command_for(Key::I)),
                    egui::Key::O => Some(command_for(Key::O)),
                    egui::Key::E => Some(command_for(Key::E)),
                    _ => None,
                },
                // Characters that sit on different keys per layout come as text.
                egui::Event::Text(text) if !writing => match text.as_str() {
                    "?" => Some(command_for(Key::Question)),
                    ">" => Some(command_for(Key::Greater)),
                    "<" => Some(command_for(Key::Less)),
                    "#" => Some(command_for(Key::Hash)),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    });
    if !writing {
        take_player_keys(ctx);
    }
    commands
}

/// Whether the focus is in a text field: the number beside the volume is one
/// while it has the focus.
fn text_field_has_focus(ctx: &egui::Context) -> bool {
    ctx.memory(egui::Memory::focused)
        .is_some_and(|id| egui::text_edit::TextEditState::load(ctx, id).is_some())
}

/// Takes arrow left and right and the space bar out of the input of this pass,
/// with every modifier and with the repeats of a held key. Not for a text field:
/// it moves its caret with the arrows and writes a space.
///
/// egui moves the focus with the arrows, and a slider that has it goes a step:
/// the timeline then jumped to its own position plus 1 ms, over the jump by
/// 5 s. The space bar clicks the button that has the focus: on "Pause" that
/// undid the command, on any other button it did two things. Tab, arrow up and
/// arrow down still move the focus, Enter still clicks.
fn take_player_keys(ctx: &egui::Context) {
    let mut arrows = false;
    ctx.input_mut(|input| {
        input.events.retain(|event| match event {
            egui::Event::Key {
                key: egui::Key::ArrowLeft | egui::Key::ArrowRight,
                pressed: true,
                ..
            } => {
                arrows = true;
                false
            }
            egui::Event::Key {
                key: egui::Key::Space,
                pressed: true,
                ..
            } => false,
            _ => true,
        });
    });
    if arrows {
        // egui read the direction before the pass and moves the focus at its end.
        ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    }
}

/// The timeline: the jump happens when the drag ends or on a click, `scrub`
/// follows the drag before that. A step of a screen reader is the jump of the
/// arrows. The position to show, and the jump.
fn timeline(
    ui: &mut egui::Ui,
    now: i64,
    duration: i64,
    scrub: &mut Option<i64>,
) -> (i64, Option<Command>) {
    let mut position = scrub.unwrap_or(now).clamp(0, duration);
    ui.spacing_mut().slider_width = 320.0;
    let timeline = ui
        .add(
            egui::Slider::new(&mut position, 0..=duration)
                .show_value(false)
                .trailing_fill(true),
        )
        .on_hover_text("click or drag to jump; arrows 5 s, Home to the start");
    // The slider counts whole milliseconds, so a click stays exact, and would
    // go 1 ms per step. Some systems ask for a step, others (Windows) read its
    // size and set the value.
    ui.ctx().accesskit_node_builder(timeline.id, |node| {
        #[expect(clippy::cast_precision_loss, reason = "a step size of a few seconds")]
        node.set_numeric_value_step(SEEK_STEP_MILLIS as f64);
    });
    let steps = ui.input(|input| {
        let asked = |action| {
            i64::try_from(input.num_accesskit_action_requests(timeline.id, action)).unwrap_or(0)
        };
        asked(egui::accesskit::Action::Increment) - asked(egui::accesskit::Action::Decrement)
    });
    if steps != 0 {
        return (now, Some(Command::SeekBy(steps * SEEK_STEP_MILLIS)));
    }
    if timeline.dragged() {
        *scrub = Some(position);
    }
    let jump = timeline.drag_stopped() || (timeline.changed() && !timeline.dragged());
    if jump {
        *scrub = None;
    }
    (position, jump.then_some(Command::SeekTo(position)))
}

/// The volume slider: the new volume when it was moved.
fn volume_slider(ui: &mut egui::Ui, mut volume: f32) -> Option<f32> {
    ui.spacing_mut().slider_width = 100.0;
    ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).text("Volume"))
        .on_hover_text("9 quieter, 0 louder")
        .changed()
        .then_some(volume)
}

impl eframe::App for PlayerApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.passed = Instant::now();
        self.cut
            .follow(self.session.current().filter(|_| self.session.is_file()));
        self.cut.poll();
        self.follow_chapters();
        if let Some(ai) = self.ai.as_mut() {
            ai.poll();
        }
        for command in commands(ctx) {
            self.run(ctx, command);
        }
        if self.close_at.is_some_and(|at| Instant::now() >= at) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.take_drops(ctx);
        if self.take_handed(ctx) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.take_due_frame();
        if self.state.overlay() {
            self.overlay(ctx);
        }
        if self.state.playlist() {
            self.playlist_window(ctx);
        }
        if self.state.help() {
            self.help_window(ctx);
        }
        if self.state.cut() {
            self.cut_window(ctx);
        }
        let uploads = frame.wgpu_render_state().and_then(render::uploads);
        self.uploads.clone_from(&uploads);

        egui::TopBottomPanel::bottom("controls").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let label = if self.state.playing() {
                    "Pause"
                } else {
                    "Play"
                };
                if ui.button(label).on_hover_text("Space").clicked() {
                    self.run(ctx, Command::TogglePlay);
                }
                let duration = self.session.duration_millis();
                let now = self.now_millis();
                let bar = ui.scope(|ui| timeline(ui, now, duration, &mut self.scrub));
                self.cut.paint(ui, bar.response.rect, duration);
                self.chapters.paint(ui, bar.response.rect, duration);
                let (position, jump) = bar.inner;
                if let Some(jump) = jump {
                    self.run(ctx, jump);
                }
                ui.monospace(format!(
                    "{} / {}",
                    Timestamp::from_millis(position).format_hms(),
                    Timestamp::from_millis(duration).format_hms()
                ));
                ui.separator();
                let mute = if self.state.muted() { "Unmute" } else { "Mute" };
                if ui.button(mute).on_hover_text("m").clicked() {
                    self.run(ctx, Command::ToggleMute);
                }
                // The test picture plays silence; the volume goes to the device all the same.
                if let Some(volume) = volume_slider(ui, self.state.volume()) {
                    self.state.set_volume(volume);
                    self.session.set_volume(self.state.effective_volume());
                }
                if self.session.has_tracks() {
                    ui.separator();
                    self.track_menu(ui, "Audio", "# steps through them", TrackKind::Audio);
                    self.track_menu(
                        ui,
                        "Subtitles",
                        "j steps through them, z and x move them",
                        TrackKind::Subtitle,
                    );
                }
                if let Some(to) = self.chapters.menu(ui, now, duration) {
                    self.jump_exactly(to);
                }
                if self.session.is_file() {
                    ui.separator();
                    if ui
                        .button("Cut")
                        .on_hover_text("i starts a part that is kept, o ends it, e shows them")
                        .clicked()
                    {
                        self.run(ctx, Command::ToggleCut);
                    }
                }
                // What plays files, and the way to the other one: for a file, and whenever the
                // own pipeline is the one (so the way back is on the bar too).
                let pipeline = self.session.pipeline();
                if self.session.is_file() || pipeline == Pipeline::Own {
                    ui.separator();
                    let label = match pipeline {
                        Pipeline::Mpv => "Pipeline: libmpv",
                        Pipeline::Own => "Pipeline: own",
                    };
                    if ui
                        .button(label)
                        .on_hover_text(
                            "F6 switches between libmpv and the own pipeline (no subtitles yet)",
                        )
                        .clicked()
                    {
                        self.run(ctx, Command::SwitchPipeline);
                    }
                }
                if let Some(entry) = &self.opening {
                    ui.separator();
                    ui.label(format!("opening {entry}"));
                } else if let Some(notice) = &self.notice {
                    ui.separator();
                    ui.label(notice);
                }
                ui.separator();
                ui.weak(self.summary());
                ui.separator();
                ui.weak(self.session.audio_line());
                if let Some(u) = uploads.filter(|u| u.total() > 0) {
                    ui.separator();
                    let p50 = u.quantile_micros(1, 2).unwrap_or(0);
                    ui.weak(format!(
                        "upload p50 <{p50} us, max {} us ({} frames)",
                        u.max_nanos() / 1_000,
                        u.total()
                    ));
                }
            });
        });
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| render::video_surface(ui, self.shown.as_ref()));

        // The position moves on: repaint with the next display refresh.
        ctx.request_repaint();
    }
}

/// The head line of the overlay, in the color of plain text: egui draws
/// `strong` in the text color of a pressed button, which is made for the
/// accent under it and not for the ground of the window (`clippy.toml` keeps
/// `strong` out).
fn overlay_title(ui: &mut egui::Ui) {
    ui.label("Diagnostics (F3 hides, F4 saves)");
}

/// The classes of the error histogram as bars, the fullest one wide.
fn histogram(ui: &mut egui::Ui, classes: &[u32; 16]) {
    let peak = classes.iter().copied().max().unwrap_or(0).max(1);
    egui::Grid::new("diagnostics-histogram")
        .num_columns(3)
        .spacing([8.0, 1.0])
        .show(ui, |ui| {
            for (i, &count) in classes.iter().enumerate().filter(|(_, c)| **c > 0) {
                ui.monospace(diagnostics::class_label(i));
                #[expect(clippy::cast_precision_loss, reason = "a bar length, not time")]
                let width = 160.0 * count as f32 / peak as f32;
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(160.0, 10.0), egui::Sense::hover());
                let bar = egui::Rect::from_min_size(rect.min, egui::vec2(width.max(1.0), 10.0));
                ui.painter()
                    .rect_filled(bar, 0.0, ui.visuals().selection.bg_fill);
                ui.monospace(count.to_string());
                ui.end_row();
            }
        });
}

/// The `HWND` of the window that is being made.
#[cfg(windows)]
fn window_of(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// How long the interface makes no pass before the thread of [`Tended`] makes one.
const IDLE_AFTER: Duration = Duration::from_millis(500);
/// How often that thread looks.
const TEND_PERIOD: Duration = Duration::from_millis(100);

/// The player and a thread (`takt-player-tend`) that keeps it going while the interface
/// makes no pass: both hold one lock, so the thread never runs next to a pass. The player
/// stays the business of the thread of the interface: it is made there and ends there (the
/// thread that tends is ended first).
struct Tended {
    app: Arc<Mutex<PlayerApp>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The handle of the real-time priority of the thread of the interface, to give it
    /// back with. It stays on that thread, so it is kept here and not in the player.
    priority: Option<audio_thread_priority::RtPriorityHandle>,
}

fn locked(app: &Mutex<PlayerApp>) -> std::sync::MutexGuard<'_, PlayerApp> {
    app.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Tended {
    fn new(app: PlayerApp, priority: Option<audio_thread_priority::RtPriorityHandle>) -> Self {
        let app = Arc::new(Mutex::new(app));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let app = Arc::clone(&app);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("takt-player-tend".to_owned())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(TEND_PERIOD);
                        // A pass of the interface holds the lock: then there is nothing to do.
                        let app = match app.try_lock() {
                            Ok(app) => Some(app),
                            Err(std::sync::TryLockError::Poisoned(app)) => Some(app.into_inner()),
                            Err(std::sync::TryLockError::WouldBlock) => None,
                        };
                        if let Some(mut app) = app
                            && app.passed.elapsed() >= IDLE_AFTER
                        {
                            app.idle_pass();
                        }
                    }
                })
        };
        if let Err(e) = &thread {
            eprintln!("takt-player: nothing plays on while the window is minimized: {e}");
        }
        Self {
            app,
            stop,
            thread: thread.ok(),
            priority,
        }
    }
}

impl eframe::App for Tended {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        locked(&self.app).update(ctx, frame);
    }
}

impl Drop for Tended {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(handle) = self.priority.take() {
            // The window is closing; a failed demotion changes nothing for it.
            let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
        }
    }
}

impl Drop for PlayerApp {
    /// The measurements of the run, when the window closes.
    fn drop(&mut self) {
        // The handle was given back before ([`Tended`]).
        let rt = u8::from(self.priority.is_ok());
        println!("takt-player: render thread ui_rt={rt}");
        println!("takt-player: {}", self.summary());
        println!("takt-player: source {}", self.session.source_line());
        println!("takt-player: audio {}", self.session.audio_line());
        if let Some(u) = self.uploads.as_ref().filter(|u| u.total() > 0) {
            println!(
                "takt-player: upload p50 <{} us, p99 <{} us, max {} us over {} frames",
                u.quantile_micros(1, 2).unwrap_or(0),
                u.quantile_micros(99, 100).unwrap_or(0),
                u.max_nanos() / 1_000,
                u.total()
            );
        }
        let cost = self.overlay_cost.snapshot();
        if let Some((p50, max)) = diagnostics::overlay_cost(&cost) {
            println!(
                "takt-player: overlay p50 <{p50} us, p99 <{} us, max {} us over {} passes",
                cost.quantile_micros(99, 100).unwrap_or(0),
                max / 1_000,
                cost.total()
            );
        }
    }
}

/// Asks real-time priority for the thread that calls it, the render thread
/// of the window, sized for one refresh at 60 Hz.
///
/// Measured under 77 to 100 % load on the machine, five minutes of the test
/// picture each (`docs/reviews/phase-0.md`, „Präsentation unter Nebenlast“):
/// at normal priority 25 refreshes went without a pass, at real time 11, and
/// the thread used 9 % of a core, so `present` waits for vsync and does not
/// spin.
///
/// Only under Windows (`os` as [`std::env::consts::OS`] names it). There
/// MMCSS only throttles a thread that takes too much. Under Linux the crate
/// sets a soft `RLIMIT_RTTIME` of the budget asked for (one refresh) for the
/// whole process, and a real-time thread that computes longer than that
/// without blocking gets `SIGXCPU`, which ends the process: a heavy pass of
/// egui (a large playlist) would end the player. The feeder and the headless
/// loop do microseconds of work per wake-up; the render thread does not.
pub(crate) fn raise_priority(os: &str) -> Result<audio_thread_priority::RtPriorityHandle, String> {
    if os != "windows" {
        return Err(format!(
            "not asked under {os} (a long pass would end the process with SIGXCPU)"
        ));
    }
    audio_thread_priority::promote_current_thread_to_real_time(
        crate::audio::SAMPLE_RATE / 60,
        crate::audio::SAMPLE_RATE,
    )
    .map_err(|e| format!("real time refused: {e}"))
}

/// The render thread's priority in words.
pub(crate) fn priority_label<T>(priority: &Result<T, String>) -> String {
    match priority {
        Ok(_) => "real time".to_owned(),
        Err(why) => format!("normal, {why}"),
    }
}

/// Opens the window and runs until it closes, or for `seconds`. `asked`
/// has the playlist it starts with (files, or folders of media files).
///
/// # Errors
///
/// When no window or no wgpu device could be created.
pub fn run(
    seconds: Option<u64>,
    overlay: bool,
    imported: bool,
    ai_null: bool,
    asked: Asked,
) -> eframe::Result {
    let mut options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("Takt")
            .with_inner_size([960.0, 600.0])
            .with_min_inner_size([320.0, 200.0]),
        ..Default::default()
    };
    // The device of the window with the features takt-gpu uses where the adapter has them (planar decoder
    // textures, 16-bit planes for 10-bit frames); everything else as eframe sets it up.
    if let egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        let base = Arc::clone(&setup.device_descriptor);
        setup.device_descriptor = Arc::new(move |adapter| {
            let mut descriptor = base(adapter);
            descriptor.required_features |= takt_gpu::wanted_features(adapter.features());
            descriptor
        });
        // The import of a foreign texture is per backend, and the textures of Direct3D are shared with DX12.
        if imported && cfg!(windows) {
            setup.instance_descriptor.backends = takt_gpu::preferred_backends();
        }
    }
    eframe::run_native(
        "Takt",
        options,
        Box::new(move |cc| {
            // A lost device ends the window with its reason (`render::loss`).
            let loss = cc
                .wgpu_render_state
                .as_ref()
                .map(|state| render::loss::DeviceLoss::watch(&state.device));
            // Only for the device-loss sheet: the variable makes the player lose its device (`render::loss`).
            if let Some(state) = &cc.wgpu_render_state {
                render::loss::lose_on_request(&state.device);
            }
            Ok(Box::new(render::loss::EndsOnLoss::new(
                {
                    // Asked on this thread, the one that renders.
                    let priority = raise_priority(std::env::consts::OS);
                    let got = priority.as_ref().map(|_| ()).map_err(Clone::clone);
                    let mut app = PlayerApp::new(cc, got, seconds, overlay, imported, asked);
                    if ai_null {
                        app.ai = Some(crate::ai::Ai::null());
                    }
                    Tended::new(app, priority.ok())
                },
                loss,
            )))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A film with chapters beside it, in a folder of its own that goes with it.
    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    struct Film(PathBuf);

    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    impl Film {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("takt-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let clip = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pattern-3s.mkv");
            std::fs::copy(clip, dir.join("film.mkv")).unwrap();
            std::fs::write(
                dir.join("film.chapters.vtt"),
                "WEBVTT\n\n00:00.000 --> 00:01.200\nOne\n\n00:01.200 --> 00:02.400\nTwo\n\n\
                 00:02.400 --> 00:09.000\nThree\n\n00:09.000 --> 99:59:59.999\nBehind\n",
            )
            .unwrap();
            Self(dir)
        }

        fn at(&self, time: &str) -> Asked {
            let name = format!("{}#t={time}", self.0.join("film.mkv").display());
            start_at::asked(vec![PathBuf::from(name)], None)
        }
    }

    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    impl Drop for Film {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The player without a window and without sound, paused, so that a place it is sent to stays the place.
    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    fn paused_player(pipeline: Pipeline) -> PlayerApp {
        let mut session = Session::silent(Arc::new(SystemMonotonic::new()));
        session.switch_pipeline(pipeline).unwrap();
        let mut app = PlayerApp::bare(
            session,
            Err("a test".to_owned()),
            None,
            false,
            #[cfg(windows)]
            None,
        );
        app.run(&egui::Context::default(), Command::TogglePlay);
        app
    }

    /// Passes of the interface until `done`.
    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    fn pass_until(what: &str, app: &mut PlayerApp, done: impl Fn(&PlayerApp) -> bool) {
        let asked = Instant::now();
        while !done(app) {
            assert!(asked.elapsed() < Duration::from_secs(15), "{what}");
            app.follow_chapters();
            app.take_due_frame();
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    /// The jump to `target` has landed there: the test film has a keyframe every second, none of them near.
    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    fn lands(app: &mut PlayerApp, target: i64) {
        pass_until("the jump never landed", app, |app| {
            app.seek_probe.is_none() && app.last_seek.is_some_and(|(to, _)| to == target)
        });
        let landed = app.last_seek.unwrap().1;
        assert!(
            (target - 60..=target + 120).contains(&landed),
            "{landed} for {target}"
        );
    }

    /// A film asked for at a second starts there, the page keys go from chapter to chapter, and a start behind the
    /// end is the start of the film.
    #[cfg(any(takt_ffmpeg, takt_libmpv))]
    fn starts_and_steps(pipeline: Pipeline) {
        let ctx = egui::Context::default();
        let film = Film::new(&format!("start-{pipeline:?}"));
        let mut app = paused_player(pipeline);
        app.take_asked(film.at("1.5"));
        lands(&mut app, 1_500);
        let said = app.notice.clone().unwrap_or_default();
        assert!(!said.contains("start"), "{said}");
        pass_until("no chapters", &mut app, |app| {
            !app.chapters.of(0).is_empty()
        });
        assert_eq!(app.chapters.of(app.session.duration_millis()).len(), 3);
        for (command, target) in [
            (Command::NextChapter, 2_400),
            (Command::PreviousChapter, 1_200),
        ] {
            app.run(&ctx, command);
            lands(&mut app, target);
        }
        // The chapters are no text for the picture.
        let texts = app.session.tracks(TrackKind::Subtitle);
        let embedded = if pipeline == Pipeline::Mpv { 2 } else { 0 };
        assert_eq!(texts.len(), embedded, "{texts:?}");

        app.take_asked(film.at("0:03:00"));
        pass_until("never open", &mut app, |app| !app.session.opening());
        assert!(app.seek_probe.is_none() && app.session.now_millis() < 500);
        let said = app.notice.clone().unwrap_or_default();
        assert!(said.contains("behind the end"), "{said}");
    }

    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_film_starts_at_its_second_and_steps_through_its_chapters_in_the_own_pipeline() {
        let _one_at_a_time = crate::session::OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        starts_and_steps(Pipeline::Own);
    }

    #[cfg(takt_libmpv)]
    #[test]
    fn a_film_starts_at_its_second_and_steps_through_its_chapters_in_libmpv() {
        starts_and_steps(Pipeline::Mpv);
    }

    /// F6 while the film opens: the other pipeline starts it at the same second.
    #[cfg(all(takt_ffmpeg, takt_libmpv))]
    #[test]
    fn a_start_time_outlives_a_change_of_the_pipeline() {
        let _one_at_a_time = crate::session::OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let film = Film::new("start-switch");
        let mut app = paused_player(Pipeline::Mpv);
        app.take_asked(film.at("1.5"));
        app.run(&egui::Context::default(), Command::SwitchPipeline);
        lands(&mut app, 1_500);
        assert_eq!(app.session.backend_name(), "takt-sw");
    }

    /// The start time is the first file's: the one that plays in its place starts at its own start.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_start_time_of_a_file_that_is_missing_is_nobody_elses() {
        let _one_at_a_time = crate::session::OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let film = Film::new("start-missing");
        let mut app = paused_player(Pipeline::Own);
        app.take_asked(Asked {
            files: vec![film.0.join("gone.mkv"), film.0.join("film.mkv")],
            start: Some(1_500),
            problem: None,
        });
        pass_until("never open", &mut app, |app| !app.session.opening());
        assert!(app.session.is_file() && app.seek_probe.is_none());
        assert!(app.session.now_millis() < 500);
    }

    #[test]
    fn a_start_time_that_is_none_is_said_beside_what_the_bar_says_already() {
        let mut app = PlayerApp::bare(
            Session::silent(Arc::new(SystemMonotonic::new())),
            Err("a test".to_owned()),
            None,
            false,
            #[cfg(windows)]
            None,
        );
        app.notice = Some("a limit of the pipeline".to_owned());
        app.take_asked(start_at::asked(Vec::new(), Some("soon")));
        let said = app.notice.clone().unwrap_or_default();
        assert!(
            said.starts_with("a limit of the pipeline; no start time"),
            "{said}"
        );
    }

    /// What a second call gives (`--reuse-window`) plays here at its second, also when the film before was paused;
    /// a call without a file changes nothing that plays.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn a_film_of_another_call_plays_in_this_window() {
        let _one_at_a_time = crate::session::OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fn hand(app: &mut PlayerApp, folder: &Path, asked: Asked) {
            let call = {
                let folder = folder.to_path_buf();
                std::thread::spawn(move || {
                    // Until the window listens there is none to give it to.
                    while !handover::give(&folder, &asked).unwrap() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                })
            };
            let since = Instant::now();
            while !app.take_handed(&egui::Context::default()) {
                assert!(since.elapsed() < Duration::from_secs(15), "nothing came");
                std::thread::sleep(Duration::from_millis(5));
            }
            call.join().unwrap();
        }
        let film = Film::new("start-handed");
        let folder = film.0.join("window");
        let mut app = paused_player(Pipeline::Own);
        app.handover = Listener::start(folder.clone());
        hand(&mut app, &folder, film.at("1.5"));
        assert!(app.state.playing());
        lands(&mut app, 1_500);

        app.run(&egui::Context::default(), Command::TogglePlay);
        hand(&mut app, &folder, start_at::asked(Vec::new(), Some("0.5")));
        assert!(!app.state.playing() && !app.session.opening());
        assert_eq!((app.start, app.playlist.entries().len()), (None, 1));

        // Something that is no request is said in the bar.
        std::fs::write(folder.join("1.request"), "calc.exe").unwrap();
        let since = Instant::now();
        while !app.take_handed(&egui::Context::default()) {
            assert!(since.elapsed() < Duration::from_secs(15), "not seen");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|line| line.contains("cannot read"))
        );
    }

    #[test]
    fn a_chapters_file_dropped_alone_is_no_entry_and_no_subtitle() {
        let mut app = PlayerApp::bare(
            Session::silent(Arc::new(SystemMonotonic::new())),
            Err("a test".to_owned()),
            None,
            false,
            #[cfg(windows)]
            None,
        );
        app.take_paths(&[PathBuf::from("film.chapters.vtt")], false);
        assert!(app.playlist.entries().is_empty() && !app.session.opening());
        let said = app.notice.clone().unwrap_or_default();
        assert!(said.starts_with("chapters are read"), "{said}");
    }

    /// Somebody listens to a playlist with the window minimized: no pass of the interface
    /// comes (nothing here calls `update`), the entry that plays ends, and the next one
    /// starts all the same and plays.
    #[cfg(takt_ffmpeg)]
    #[test]
    fn the_next_entry_plays_while_the_interface_makes_no_pass() {
        fn wait_for(what: &str, tended: &Tended, done: impl Fn(&PlayerApp) -> bool) {
            let asked = Instant::now();
            while !done(&locked(&tended.app)) {
                assert!(asked.elapsed() < Duration::from_secs(12), "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let _one_at_a_time = crate::session::OWN_PIPELINE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let data = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data"));
        let first = data.join("sync-flash-click.mkv");
        let second = data.join("pattern-3s.mkv");

        let mut session = Session::silent(Arc::new(SystemMonotonic::new()));
        if session.pipeline() != Pipeline::Own {
            session.switch_pipeline(Pipeline::Own).unwrap();
        }
        let mut app = PlayerApp::bare(
            session,
            Err("a test".to_owned()),
            None,
            false,
            #[cfg(windows)]
            None,
        );
        app.take_paths(&[first.clone(), second.clone()], false);
        let tended = Tended::new(app, None);

        // The first entry opens and plays without a pass of the interface.
        wait_for("the first entry never played", &tended, |app| {
            app.session.is_file() && !app.session.opening() && app.session.now_millis() > 100
        });
        assert!(
            locked(&tended.app)
                .session
                .current()
                .is_some_and(|path| path.ends_with("sync-flash-click.mkv"))
        );
        // Near its end (six seconds), as a key of the person would jump.
        locked(&tended.app).seek_to(5_200);
        wait_for("the next entry never played", &tended, |app| {
            app.session
                .current()
                .is_some_and(|path| path.ends_with("pattern-3s.mkv"))
                && !app.session.opening()
                && app.session.now_millis() > 100
        });
        let app = locked(&tended.app);
        assert_eq!(app.notice, None);
        assert!(app.session.now_millis() < 3_000, "it plays from its start");
    }

    #[test]
    fn the_render_thread_asks_for_real_time_priority_and_says_what_it_got() {
        // On a thread of its own: the priority must not stay with a thread
        // of the test harness.
        let label = std::thread::spawn(|| {
            let priority = raise_priority(std::env::consts::OS);
            let label = priority_label(&priority);
            if let Ok(handle) = priority {
                let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
            }
            label
        })
        .join()
        .unwrap();
        #[cfg(windows)]
        assert_eq!(label, "real time");
        #[cfg(not(windows))]
        assert_eq!(
            label,
            format!(
                "normal, not asked under {} (a long pass would end the process with SIGXCPU)",
                std::env::consts::OS
            )
        );
        assert_eq!(
            priority_label::<()>(&Err("real time refused: no rtkit".to_owned())),
            "normal, real time refused: no rtkit"
        );
    }

    #[test]
    fn the_render_thread_stays_at_normal_priority_where_a_long_pass_would_end_the_process() {
        // Not even asked: under Linux the request itself sets the limit.
        for os in ["linux", "macos", "freebsd"] {
            let priority = raise_priority(os);
            assert_eq!(
                priority_label(&priority),
                format!(
                    "normal, not asked under {os} (a long pass would end the process with SIGXCPU)"
                )
            );
            if let Ok(handle) = priority {
                let _ = audio_thread_priority::demote_current_thread_from_real_time(handle);
            }
        }
    }

    /// The bar as far as the keys go: "Pause", the timeline, "Mute" and the
    /// volume, one pass per call. The film stays at 20 s of a minute, as it does in
    /// the window until the clock of mpv tells of a jump.
    struct Bar {
        ctx: egui::Context,
        scrub: Option<i64>,
        /// What a screen reader is told of the last pass.
        nodes: Vec<(egui::accesskit::NodeId, egui::accesskit::Node)>,
    }

    impl Bar {
        const NOW: i64 = 20_000;
        const DURATION: i64 = 60_000;

        fn new() -> Self {
            let mut bar = Self {
                ctx: egui::Context::default(),
                scrub: None,
                nodes: Vec::new(),
            };
            bar.ctx.enable_accesskit();
            bar.pass(vec![]);
            bar
        }

        /// What the pass asked for, and the volume when it was changed.
        fn pass(&mut self, events: Vec<egui::Event>) -> (Vec<Command>, Option<f32>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let (mut asked, mut volume) = (Vec::new(), None);
            let output = self.ctx.run(input, |ctx| {
                asked.extend(commands(ctx));
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button("Pause").clicked() {
                            asked.push(Command::TogglePlay);
                        }
                        asked.extend(timeline(ui, Self::NOW, Self::DURATION, &mut self.scrub).1);
                        if ui.button("Mute").clicked() {
                            asked.push(Command::ToggleMute);
                        }
                        volume = volume_slider(ui, 0.5).or(volume);
                    });
                });
            });
            let update = output.platform_output.accesskit_update;
            self.nodes = update.map(|update| update.nodes).unwrap_or_default();
            (asked, volume)
        }

        /// Presses and releases a key; what both passes asked for.
        fn press(&mut self, key: egui::Key) -> (Vec<Command>, Option<f32>) {
            let (mut asked, down) = self.pass(vec![key_event(key, true, false)]);
            let (more, up) = self.pass(vec![key_event(key, false, false)]);
            asked.extend(more);
            (asked, down.or(up))
        }

        fn focused(&self) -> Option<egui::Id> {
            self.ctx.memory(egui::Memory::focused)
        }

        /// The focus on the `stop`th widget of the bar, by Tab.
        fn focus(&mut self, stop: usize) -> egui::Id {
            for _ in 0..stop {
                self.press(egui::Key::Tab);
            }
            self.focused().unwrap()
        }
    }

    fn key_event(key: egui::Key, pressed: bool, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn button_event(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn the_arrows_jump_five_seconds_whatever_widget_has_the_focus() {
        // 1 "Pause", 2 the timeline, 3 "Mute", 4 the volume.
        let mut seen = Vec::new();
        for stop in 1..=4 {
            let mut bar = Bar::new();
            let id = bar.focus(stop);
            assert!(!seen.contains(&id), "stop {stop} is a widget of its own");
            seen.push(id);
            for (key, by) in [
                (egui::Key::ArrowRight, 5_000),
                (egui::Key::ArrowRight, 5_000),
                (egui::Key::ArrowLeft, -5_000),
                (egui::Key::ArrowLeft, -5_000),
            ] {
                assert_eq!(
                    bar.press(key),
                    (vec![Command::SeekBy(by)], None),
                    "stop {stop}, {key:?}"
                );
                assert_eq!(bar.focused(), Some(id), "stop {stop}: the focus stays");
            }
        }
    }

    /// The space bar as the window sends it: the key and its character.
    fn space(repeat: bool) -> Vec<egui::Event> {
        vec![
            key_event(egui::Key::Space, true, repeat),
            egui::Event::Text(" ".to_owned()),
        ]
    }

    #[test]
    fn the_space_bar_only_toggles_play_whatever_widget_has_the_focus() {
        // 1 "Pause", 2 the timeline, 3 "Mute", 4 the volume.
        for stop in 1..=4 {
            let mut bar = Bar::new();
            let id = bar.focus(stop);
            for _ in 0..2 {
                assert_eq!(
                    bar.pass(space(false)),
                    (vec![Command::TogglePlay], None),
                    "stop {stop}"
                );
                assert_eq!(bar.pass(space(true)), (vec![], None), "stop {stop}, held");
                let up = vec![key_event(egui::Key::Space, false, false)];
                assert_eq!(bar.pass(up), (vec![], None), "stop {stop}, released");
            }
            assert_eq!(bar.focused(), Some(id), "stop {stop}: the focus stays");
        }
    }

    #[test]
    fn the_space_bar_writes_a_space_in_the_number_of_the_volume() {
        let mut bar = Bar::new();
        let id = bar.focus(5);
        let end = key_event(egui::Key::End, true, false);
        bar.pass(vec![end]);
        assert_eq!(bar.pass(space(false)).0, []);
        let written = bar.ctx.data(|data| data.get_temp::<String>(id));
        assert!(
            written.as_deref().is_some_and(|text| text.ends_with(' ')),
            "{written:?}"
        );
    }

    /// The keys that write a character, as the window sends them: the key and its
    /// character. The last four sit on other keys per layout.
    fn characters() -> Vec<(Vec<egui::Event>, Key)> {
        let typed = |key, text: &str| {
            vec![
                key_event(key, true, false),
                egui::Event::Text(text.to_owned()),
            ]
        };
        vec![
            (typed(egui::Key::Num9, "9"), Key::Nine),
            (typed(egui::Key::Num0, "0"), Key::Zero),
            (typed(egui::Key::M, "m"), Key::M),
            (typed(egui::Key::J, "j"), Key::J),
            (typed(egui::Key::Z, "z"), Key::Z),
            (typed(egui::Key::X, "x"), Key::X),
            (typed(egui::Key::I, "i"), Key::I),
            (typed(egui::Key::O, "o"), Key::O),
            (typed(egui::Key::E, "e"), Key::E),
            (vec![egui::Event::Text("#".to_owned())], Key::Hash),
            (vec![egui::Event::Text("?".to_owned())], Key::Question),
            (vec![egui::Event::Text(">".to_owned())], Key::Greater),
            (vec![egui::Event::Text("<".to_owned())], Key::Less),
        ]
    }

    #[test]
    fn a_character_is_a_command_outside_the_number_and_text_inside_it() {
        // 1 "Pause", 2 the timeline, 3 "Mute", 4 the volume, 5 its number.
        for stop in 1..=5 {
            for (events, key) in characters() {
                let mut bar = Bar::new();
                bar.focus(stop);
                let want = if stop == 5 {
                    vec![]
                } else {
                    vec![command_for(key)]
                };
                assert_eq!(bar.pass(events).0, want, "stop {stop}, {key:?}");
            }
        }
    }

    #[test]
    fn a_number_typed_for_the_volume_is_the_volume_and_nothing_else() {
        let mut bar = Bar::new();
        let id = bar.focus(5);
        let written = |bar: &Bar| bar.ctx.data(|data| data.get_temp::<String>(id));
        let mut volume = None;
        // The focus selects the whole number, the first character replaces it.
        for (key, text) in [
            (egui::Key::Num0, "0"),
            (egui::Key::Period, "."),
            (egui::Key::Num9, "9"),
        ] {
            let (asked, changed) = bar.pass(vec![
                key_event(key, true, false),
                egui::Event::Text(text.to_owned()),
            ]);
            assert_eq!(asked, [], "{text}");
            volume = changed.or(volume);
        }
        assert_eq!(written(&bar).as_deref(), Some("0.9"));
        assert_eq!(volume, Some(0.9));

        // The arrows and Home move the caret, not the film and not the focus.
        for (key, text, want) in [
            (egui::Key::ArrowLeft, "1", "0.19"),
            (egui::Key::Home, "2", "20.19"),
            (egui::Key::ArrowRight, "3", "203.19"),
        ] {
            assert_eq!(bar.press(key).0, [], "{key:?}");
            assert_eq!(bar.focused(), Some(id), "{key:?}: the focus stays");
            bar.pass(vec![egui::Event::Text(text.to_owned())]);
            assert_eq!(written(&bar).as_deref(), Some(want), "{key:?}");
        }
    }

    #[test]
    fn escape_and_the_function_keys_are_commands_in_the_number_too() {
        for (key, want) in [
            (egui::Key::F3, Key::F3),
            (egui::Key::F4, Key::F4),
            (egui::Key::F6, Key::F6),
            (egui::Key::F8, Key::F8),
            (egui::Key::Escape, Key::Escape),
        ] {
            let mut bar = Bar::new();
            bar.focus(5);
            assert_eq!(bar.press(key).0, [command_for(want)], "{key:?}");
        }
    }

    #[test]
    fn enter_clicks_the_button_that_has_the_focus() {
        for (stop, want) in [
            (1, vec![Command::TogglePlay]),
            (2, vec![]),
            (3, vec![Command::ToggleMute]),
            (4, vec![]),
        ] {
            let mut bar = Bar::new();
            bar.focus(stop);
            assert_eq!(bar.press(egui::Key::Enter), (want, None), "stop {stop}");
        }
    }

    #[test]
    fn a_step_of_a_screen_reader_on_the_timeline_is_the_jump_of_the_arrows() {
        use egui::accesskit::{Action, ActionRequest, NodeId};
        let mut bar = Bar::new();
        let target = NodeId(bar.focus(2).value());
        let step = |action| {
            egui::Event::AccessKitActionRequest(ActionRequest {
                action,
                target,
                data: None,
            })
        };
        for (events, by) in [
            (vec![step(Action::Increment)], 5_000),
            (vec![step(Action::Decrement)], -5_000),
            (
                vec![step(Action::Increment), step(Action::Increment)],
                10_000,
            ),
        ] {
            assert_eq!(bar.pass(events), (vec![Command::SeekBy(by)], None));
        }
        // Windows has no request for a step: a screen reader reads its size and
        // sets the value.
        let node = bar.nodes.iter().find(|(id, _)| *id == target);
        let size = node.and_then(|(_, node)| node.numeric_value_step());
        assert_eq!(size, Some(5_000.0));
    }

    #[test]
    fn a_held_arrow_does_not_creep_along_the_timeline() {
        let mut bar = Bar::new();
        bar.focus(2);
        let right = |repeat| vec![key_event(egui::Key::ArrowRight, true, repeat)];
        assert_eq!(bar.pass(right(false)).0, [Command::SeekBy(5_000)]);
        assert_eq!(bar.pass(right(true)).0, []);
        assert_eq!(bar.pass(right(true)).0, []);
    }

    #[test]
    fn the_timeline_still_jumps_by_click_drag_and_screen_reader() {
        let mut bar = Bar::new();
        let id = bar.focus(2);
        let rect = bar.ctx.read_response(id).unwrap().rect;
        let at = |part: f32| egui::pos2(rect.left() + part * rect.width(), rect.center().y);
        let near = |command: &Command, want: i64| match command {
            Command::SeekTo(to) => (to - want).abs() < 1_500,
            _ => false,
        };

        // A click: one jump, to where it was.
        bar.pass(vec![egui::Event::PointerMoved(at(0.75))]);
        let (mut asked, _) = bar.pass(vec![button_event(at(0.75), true)]);
        asked.extend(bar.pass(vec![button_event(at(0.75), false)]).0);
        assert!(!asked.is_empty(), "a click jumps");
        assert!(asked.iter().all(|c| near(c, 45_000)), "{asked:?}");
        assert_eq!(bar.scrub, None);

        // A drag: the label follows, the jump comes at its end.
        bar.pass(vec![egui::Event::PointerMoved(at(0.25))]);
        bar.pass(vec![button_event(at(0.25), true)]);
        let (asked, _) = bar.pass(vec![egui::Event::PointerMoved(at(0.5))]);
        assert_eq!(asked, []);
        assert!(
            bar.scrub
                .is_some_and(|to| near(&Command::SeekTo(to), 30_000))
        );
        let (asked, _) = bar.pass(vec![button_event(at(0.5), false)]);
        assert!(matches!(&asked[..], [c] if near(c, 30_000)), "{asked:?}");
        assert_eq!(bar.scrub, None);

        // A screen reader sets the value.
        let (asked, _) = bar.pass(vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::SetValue,
                target: egui::accesskit::NodeId(id.value()),
                data: Some(egui::accesskit::ActionData::NumericValue(12_345.0)),
            },
        )]);
        assert_eq!(asked, [Command::SeekTo(12_345)]);
    }

    /// The contrast of two colors after WCAG 2, from 1 (the same) to 21.
    fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
        let luminance = |c: egui::Color32| {
            let [r, g, b, _] = egui::Rgba::from(c).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn the_head_line_of_the_overlay_is_readable_in_both_themes() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let ctx = egui::Context::default();
            crate::theme::install(&ctx);
            ctx.set_theme(theme);
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, overlay_title);
            });
            let colors: Vec<egui::Color32> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some(text),
                    _ => None,
                })
                .map(|text| {
                    let color = text.galley.job.sections[0].format.color;
                    if color == egui::Color32::PLACEHOLDER {
                        text.fallback_color
                    } else {
                        color
                    }
                })
                .collect();
            let visuals = ctx.style().visuals.clone();
            assert_eq!(visuals.dark_mode, theme == egui::Theme::Dark);
            assert_eq!(colors.len(), 1, "{theme:?}: one line of text");
            // The frame of the overlay is a popup: the ground is the window fill.
            let ratio = contrast(colors[0], visuals.window_fill);
            assert!(ratio >= 4.5, "{theme:?}: contrast {ratio:.1}");
            // A pressed button keeps its own text color, on the accent.
            let pressed = visuals.widgets.active;
            let ratio = contrast(pressed.text_color(), pressed.weak_bg_fill);
            assert!(
                ratio >= 4.5,
                "{theme:?}: pressed button, contrast {ratio:.1}"
            );
        }
    }
}
