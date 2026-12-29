// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a failed start and a panic leave their message.
//!
//! A release build for Windows is a window program: started from the Start menu it has no
//! console, and what `main` and a panic write to stderr goes nowhere. So both also go into a log
//! file, `takt-player.log` in the folder for temporary files (where F4 saves the diagnostics
//! too; not under `%LOCALAPPDATA%\takt`, which the uninstall removes only when it is empty), and
//! without a console a message window of the system shows them (`console::show_error`). Started
//! from a terminal, everything is written there as before.
//!
//! Only on Windows: there the folder for temporary files belongs to the user. Elsewhere it is the
//! shared `/tmp`, where a file of a fixed name could be a link another user laid out; and there
//! stderr goes where the desktop sends it (the journal) anyway. The message window comes only
//! when nobody can read stderr: no console and no stderr at all. A start whose stderr goes to a
//! file or a pipe (a scheduled task, a script) must not wait for a click nobody can give.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};

/// A log larger than this starts anew: it only has to hold the last failures.
const LIMIT: u64 = 64 * 1024;

/// The log file: `takt-player.log` in the folder for temporary files of the user; none outside
/// Windows (module documentation).
pub fn path() -> Option<PathBuf> {
    cfg!(windows).then(|| std::env::temp_dir().join("takt-player.log"))
}

/// Whether a message has to go into a window: nothing reads stderr, neither a console nor a file
/// or pipe it was given.
const fn needs_window(has_console: bool, has_stderr: bool) -> bool {
    !has_console && !has_stderr
}

/// Shows `text` in a message window when nobody reads stderr, naming the log.
fn show_when_unread(text: &str) {
    if needs_window(crate::console::has_console(), crate::console::has_stderr()) {
        let place = path().map_or(String::new(), |p| {
            format!("\n\nThe message is also in {}.", p.display())
        });
        crate::console::show_error(&format!("{text}{place}"));
    }
}

/// Appends `message` as one line to the log at `path`, with the time (seconds since 1970) and
/// the version. Failing to write is no second failure to report: it is ignored.
pub fn record_at(path: &Path, message: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let fresh = std::fs::metadata(path).is_ok_and(|m| m.len() > LIMIT);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(!fresh)
        .truncate(fresh)
        .open(path);
    if let Ok(mut file) = file {
        let _ = writeln!(
            file,
            "{secs} takt-player {}: {message}",
            env!("CARGO_PKG_VERSION")
        );
    }
}

/// A failure of the start: to the log, and into a message window when nobody reads stderr. The
/// caller has written it to stderr already.
pub fn report(message: &str) {
    if let Some(log) = path() {
        record_at(&log, message);
    }
    show_when_unread(message);
}

/// The message of a panic, if it has one.
fn panic_message<'a>(info: &'a PanicHookInfo<'_>) -> &'a str {
    let payload = info.payload();
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no message)")
}

/// What a panic says: where, and its message when it has one.
fn panic_text(info: &PanicHookInfo<'_>) -> String {
    let what = panic_message(info);
    match info.location() {
        Some(at) => format!("panic at {}:{}: {what}", at.file(), at.line()),
        None => format!("panic: {what}"),
    }
}

/// Lets every panic go to the log as well, after the default hook has written it to stderr. A
/// panic of the main thread, which calls this, is shown in a message window when nobody reads stderr: the process
/// ends with it, and nothing else would tell.
///
/// A panic of the main thread over a lost GPU device ends the process right here, with its reason
/// and the exit code 1: to unwind would drop the surface with its picture still in it, a second
/// panic that aborts the process.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    let main_thread = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        let main = std::thread::current().id() == main_thread;
        // A panic after the GPU device was lost (egui-wgpu draws on it once more) is that loss.
        let lost = crate::render::loss::behind_panic(panic_message(info));
        if let (true, Some(reason)) = (main, lost) {
            crate::render::loss::tell(&crate::render::loss::ending_text(reason));
            std::process::exit(1);
        }
        default(info);
        let text = match lost {
            Some(reason) => format!(
                "{}; {}",
                crate::render::loss::ending_text(reason),
                panic_text(info)
            ),
            None => panic_text(info),
        };
        if let Some(log) = path() {
            record_at(&log, &text);
        }
        if main {
            show_when_unread(&format!("takt-player stopped: {text}"));
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("takt-startlog-{name}-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn a_failure_is_appended_as_a_line_with_the_version() {
        let path = temp_log("append");
        record_at(&path, "no window: no adapter");
        record_at(&path, "second");
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let version = concat!(" takt-player ", env!("CARGO_PKG_VERSION"), ": ");
        assert!(
            lines[0].ends_with(&format!("{version}no window: no adapter")),
            "{text}"
        );
        assert!(lines[1].ends_with(&format!("{version}second")), "{text}");
    }

    #[test]
    fn a_log_beyond_its_limit_starts_anew() {
        let path = temp_log("limit");
        std::fs::write(&path, vec![b'x'; usize::try_from(LIMIT).unwrap() + 1]).unwrap();
        record_at(&path, "fresh");
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(text.lines().count(), 1, "{}", text.len());
        assert!(text.ends_with(": fresh\n"), "{text}");
    }

    #[test]
    fn only_windows_keeps_a_log_and_only_in_the_temp_folder_of_the_user() {
        // Elsewhere the temp folder is the shared /tmp (module documentation).
        assert_eq!(path().is_some(), cfg!(windows));
        if let Some(log) = path() {
            assert_eq!(log, std::env::temp_dir().join("takt-player.log"));
        }
    }

    #[test]
    fn a_window_only_when_nobody_reads_stderr() {
        assert!(
            needs_window(false, false),
            "Start menu: no console, no stderr"
        );
        assert!(!needs_window(true, true), "a terminal");
        assert!(!needs_window(true, false), "a console of its own");
        assert!(
            !needs_window(false, true),
            "stderr to a file or a pipe: no click to wait for"
        );
    }

    /// The hook ends the process, so it runs in one of its own: this test again, with a folder
    /// for temporary files of its own for the log.
    #[test]
    fn a_picture_drawn_on_a_lost_device_ends_the_player_with_the_reason() {
        const CHILD: &str = "TAKT_TEST_LOSS_IN_A_PICTURE";
        /// Panics when it is dropped, as the surface with its picture still in it does.
        struct Surface;
        impl Drop for Surface {
            fn drop(&mut self) {
                panic!("still in use by a SurfaceTexture");
            }
        }
        if std::env::var_os(CHILD).is_some() {
            install_panic_hook();
            let _surface = Surface;
            panic!(
                "Error in Surface::present: Validation Error\n\nCaused by:\n  Parent device is lost\n"
            );
        }
        let temp = std::env::temp_dir().join(format!("takt-loss-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let name =
            "startlog::tests::a_picture_drawn_on_a_lost_device_ends_the_player_with_the_reason";
        let done = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .envs(["TMP", "TEMP", "TMPDIR"].map(|key| (key, &temp)))
            .output()
            .unwrap();
        let log = std::fs::read_to_string(temp.join("takt-player.log"));
        let _ = std::fs::remove_dir_all(&temp);
        let said = String::from_utf8_lossy(&done.stderr);
        assert_eq!(done.status.code(), Some(1), "{said}");
        assert!(said.contains("the GPU device was lost ("), "{said}");
        assert!(!said.contains("panicked"), "{said}");
        if cfg!(windows) {
            let log = log.unwrap();
            assert!(log.contains("the GPU device was lost ("), "{log}");
            assert!(!log.contains("panic"), "{log}");
        }
    }

    #[test]
    fn a_panic_names_where_and_what() {
        // The hook is global: it keeps only the panic of this thread and hands a panic of
        // another test, on another thread meanwhile, to the hook before, which reports it as
        // always.
        type Hook = dyn Fn(&PanicHookInfo<'_>) + Send + Sync;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let into = std::sync::Arc::clone(&seen);
        let me = std::thread::current().id();
        let before: std::sync::Arc<Hook> = std::panic::take_hook().into();
        let others = std::sync::Arc::clone(&before);
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == me {
                *into.lock().unwrap() = panic_text(info);
            } else {
                others(info);
            }
        }));
        let _ = std::panic::catch_unwind(|| panic!("no adapter {}", 7));
        std::panic::set_hook(Box::new(move |info| before(info)));
        let text = seen.lock().unwrap().clone();
        assert!(text.starts_with("panic at "), "{text}");
        assert!(text.contains("startlog.rs:"), "{text}");
        assert!(text.ends_with(": no adapter 7"), "{text}");
    }
}
