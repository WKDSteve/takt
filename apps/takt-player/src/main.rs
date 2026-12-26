// SPDX-License-Identifier: GPL-3.0-or-later
//! Takt Player.
//!
//! Opens a window (egui through eframe, rendered with wgpu) with play and
//! pause, the position of the audio master clock and the volume. It starts
//! with a moving test picture; a file dropped on it plays through libmpv
//! (`MpvBackend`) in a build that links it (`TAKT_LIBMPV_DIR`,
//! `docs/BUILD.md`); files and folders named on the command line are the
//! playlist it starts with, and `--start=<time>` or `film.mkv#t=<time>` says
//! where the first one starts (`start_at`). `--reuse-window` gives them to the
//! window that is open already (`handover`). `--headless` runs the measuring loop of Phase 0
//! without a window instead. `--help` or `-h` lists the switches (`help`).
//!
//! For the test picture, sound goes to the default output device
//! (`takt-audio`, cpal) and drives the audio master clock; without a device,
//! or with `TAKT_AUDIO=sim`, a thread stands in for the callback and the
//! player says so. For a file, mpv plays the sound and the clock follows it
//! (`session`).
//!
//! A release build for Windows is a window program: started from the Start
//! menu it opens no console window next to the player. Started from a
//! terminal it writes there all the same (`console`).
//!
//! `takt-player --install` (Windows) installs the unpacked release the program
//! lies in (`install`). `takt-player --uninstall` (Windows) removes the install
//! the program is part of; it is what the entry in Settings > Apps runs
//! (`uninstall`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod app;
mod audio;
mod chapters;
mod check_start;
// The own pipeline against libmpv, picture by picture: only in a build that has both.
#[cfg(all(test, takt_libmpv, takt_ffmpeg))]
mod compare;
mod console;
mod cut;
mod diagnostics;
mod handover;
mod headless;
mod help;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod install_sys;
#[cfg(takt_libmpv)]
mod mpv;
#[cfg(windows)]
mod old_script;
mod palette;
mod playlist;
mod refresh;
mod render;
mod session;
mod sound;
mod start_at;
mod startlog;
mod theme;
mod ui;
#[cfg(windows)]
mod uninstall;

use std::path::PathBuf;
use std::process::ExitCode;

use assert_no_alloc::AllocDisabler;

// Jede Allokation im Audio-Callback bricht den Prozess ab, im Debug und im
// Release (`assert_no_alloc` ohne `disable_release`).
#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

/// The files named on the command line: every argument that is no option
/// and not the value of `--seconds`. After `--` everything is a file, also
/// a name that starts with a dash.
fn files(args: &[String]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                files.extend(args.by_ref().map(PathBuf::from));
            }
            "--seconds" => {
                args.next();
            }
            option if option.starts_with("--") => {}
            file => files.push(PathBuf::from(file)),
        }
    }
    files
}

fn main() -> ExitCode {
    let code = run();
    // The window is gone. A helper of the own pipeline that hung when its file was closed has a
    // moment more to exit, and is ended after it; none may outlive the player.
    if !takt_decode::end_closed(std::time::Duration::from_secs(5)) {
        eprintln!("takt-player: a helper process did not end in time");
    }
    code
}

fn run() -> ExitCode {
    // Before the first line is written: a window program has no console of its own.
    console::attach_parent();
    // A panic also goes to the log, and without a console into a message window (`startlog`).
    startlog::install_panic_hook();
    // `--help`, `-h`: in front of every other switch, so that asking changes nothing (`help`).
    let given: Vec<String> = std::env::args().skip(1).collect();
    if help::wanted(&given) {
        println!("{}", help::USAGE);
        return ExitCode::SUCCESS;
    }
    // `--install`, as the first argument: the player puts the release it lies in in place, in this
    // process (`install`).
    #[cfg(windows)]
    if std::env::args()
        .nth(1)
        .is_some_and(|arg| arg == "--install")
    {
        return install::run(std::env::args().skip(2));
    }
    // `--uninstall`: the entry in Settings > Apps. The program removes its own install, in this
    // process and with a question in a window (`uninstall`).
    #[cfg(windows)]
    if std::env::args().skip(1).any(|arg| arg == "--uninstall") {
        return uninstall::run(&uninstall::PRODUCT, std::env::args().skip(1));
    }
    // `--keys`: the list of keys as Markdown (the text of docs/KEYS.md).
    if std::env::args().skip(1).any(|arg| arg == "--keys") {
        print!("{}", app::keys_markdown());
        return ExitCode::SUCCESS;
    }
    // `--check-start`: would the player start? One line `appkit-check-start/1`, no window, no
    // sound (`check_start`). The console is attached above, as the kit's answer expects.
    let rest: Vec<String> = std::env::args().skip(1).collect();
    if let Some(asked) = appkit_check_start::requested(&rest) {
        let code = match asked {
            Ok(()) => appkit_check_start::answer(&check_start::this()),
            Err(why) => appkit_check_start::usage(&format!("takt-player: {why}")),
        };
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let args: Vec<String> = std::env::args().collect();
    // `--headless [--fps N[/D]] [--hz N[/D]] [--seconds N]`: the measuring loop without a window.
    if args.iter().skip(1).any(|arg| arg == "--headless") {
        // 2: the options are wrong; 1: the run itself failed.
        return match headless::Options::parse(&args[1..]) {
            Ok(options) => match headless::run(&options) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("takt-player: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("takt-player: {e}");
                ExitCode::from(2)
            }
        };
    }
    // `--seconds N`: a measuring run of the window, closed after N seconds.
    let seconds = args
        .iter()
        .position(|arg| arg == "--seconds")
        .and_then(|i| args.get(i + 1))
        .and_then(|n| n.parse().ok());
    // `--overlay`: start with the diagnostic overlay shown (F3 toggles it).
    let overlay = args.iter().any(|arg| arg == "--overlay");
    // `--imported`: the pictures reach the GPU as those of a hardware decoder will, through a texture
    // another device wrote (Windows; a check of that path, the overlay says how it went).
    let imported = args.iter().any(|arg| arg == "--imported");
    // `--ai-null`: start the AI service without a model and give it one job for dummy markers;
    // the overlay shows its state. Without the option no service is started.
    let ai_null = args.iter().any(|arg| arg == "--ai-null");
    // `--start=<time>`: where the first file starts, as `film.mkv#t=<time>` does (`start_at`).
    let asked = start_at::asked(files(&args[1..]), start_at::option(&args[1..]));
    // `--reuse-window`: the window that is open already plays it (`handover`). A measuring run is its own window.
    if handover::wanted(&args[1..])
        && seconds.is_none()
        && let Some(folder) = handover::folder()
    {
        match handover::give(&folder, &asked) {
            Ok(true) => return ExitCode::SUCCESS,
            Ok(false) => {}
            Err(why) => eprintln!("takt-player: {why}; this call opens its own"),
        }
    }
    match ui::run(seconds, overlay, imported, ai_null, asked) {
        // The window closed because its GPU device was lost; it said why (`render::loss`).
        Ok(()) if render::loss::recorded().is_some() => ExitCode::FAILURE,
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let message = format!("no window: {e} (--headless runs without one)");
            eprintln!("takt-player: {message}");
            // Started from the Start menu nobody reads stderr: a log and a message window.
            startlog::report(&message);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&a| a.to_owned()).collect()
    }

    #[test]
    fn files_are_what_is_no_option_and_no_value_of_one() {
        let named = files(&args(&[
            "--overlay",
            "a film.mkv",
            "--seconds",
            "8",
            "folder",
            "--",
            "--odd name.mp4",
            "--seconds",
        ]));
        assert_eq!(
            named,
            ["a film.mkv", "folder", "--odd name.mp4", "--seconds"].map(PathBuf::from)
        );
        assert!(files(&args(&["--seconds", "5", "--overlay"])).is_empty());
        assert!(files(&[]).is_empty());
    }
}
