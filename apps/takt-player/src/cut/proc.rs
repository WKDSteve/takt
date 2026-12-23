// SPDX-License-Identifier: GPL-3.0-or-later
//! `ffmpeg` and `ffprobe` as child processes under one frame: no shell, an empty environment plus a
//! fixed list of names, the program from a closed enum, stdin closed after what it is given, both
//! pipes drained on threads of their own with byte limits, no console window. Every way out ends
//! with the child gone and reaped.
//!
//! The pattern is the one of `proc.rs` in streamtap (same author, MIT). What is new here: a child
//! may be cancelled, and it has no fixed time to finish in, since a film takes as long as the disk
//! needs. Instead it must get on: [`STALL`] without news of its progress ends it.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The variables a child gets from the player; everything else is cleared.
const ENV_ALLOW: [&str; 9] = [
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "windir",
    "TEMP",
    "TMP",
    "TMPDIR",
    "HOME",
    "USERPROFILE",
];

/// The directory of the two programs, when they are not in `PATH`.
pub const DIR_VARIABLE: &str = "TAKT_FFMPEG_BIN";

/// Bytes a child may write to stdout: the packet list of ffprobe has some 12 bytes per picture, so
/// this is a day of 60 pictures a second. More ends the child.
const MAX_STDOUT: usize = 64 << 20;

/// Bytes of stderr that are kept, the last ones: the summary of a measurement is at the end.
const MAX_STDERR: usize = 64 << 10;

/// How long a child may go without news before it is ended.
const STALL: Duration = Duration::from_secs(120);

/// How often the child is asked whether it is done.
const POLL: Duration = Duration::from_millis(20);

/// The programs that are started: never a name from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// Cuts and measures.
    Ffmpeg,
    /// Reads where the keyframes are.
    Ffprobe,
}

impl Tool {
    const fn name(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }

    /// The program: in the directory [`DIR_VARIABLE`] names, else by its name in `PATH`.
    fn program(self) -> OsString {
        std::env::var_os(DIR_VARIABLE).map_or_else(
            || self.name().into(),
            |dir| PathBuf::from(dir).join(self.name()).into_os_string(),
        )
    }
}

/// Why a child gave no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// It was asked to stop.
    Cancelled,
    /// A text for the user.
    Said(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Said(text) => f.write_str(text),
        }
    }
}

/// What a child that ended well wrote.
#[derive(Debug, Default)]
pub struct Output {
    /// All of its stdout.
    pub stdout: Vec<u8>,
    /// The end of its stderr.
    pub stderr: Vec<u8>,
}

/// Runs `tool` with `args` to its end. `stdin` is written to it, then its stdin closes. `line` gets
/// every line of its stdout as it comes.
///
/// # Errors
///
/// [`Failure::Cancelled`] once `cancel` is set, else a text that says what went wrong.
pub fn run(
    tool: Tool,
    args: &[OsString],
    stdin: Vec<u8>,
    cancel: &AtomicBool,
    line: impl FnMut(&str) + Send + 'static,
) -> Result<Output, Failure> {
    let mut command = Command::new(tool.program());
    command.args(args);
    run_command(tool.name(), command, stdin, cancel, STALL, line)
}

fn run_command(
    name: &str,
    mut command: Command,
    stdin: Vec<u8>,
    cancel: &AtomicBool,
    stall: Duration,
    line: impl FnMut(&str) + Send + 'static,
) -> Result<Output, Failure> {
    // Whoever sets a variable on the command means it; only what would be inherited is cut.
    let set: Vec<(OsString, OsString)> = command
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
        .collect();
    command
        .env_clear()
        .envs(set)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in ENV_ALLOW {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    no_window(&mut command);
    let child = command.spawn().map_err(|e| {
        Failure::Said(if e.kind() == std::io::ErrorKind::NotFound {
            format!("{name} was not found (in PATH, or in the directory {DIR_VARIABLE} names)")
        } else {
            format!("{name} did not start: {e}")
        })
    })?;
    let mut child = Reaped(child);
    let news = Arc::new(AtomicU64::new(0));
    let flooded = Arc::new(AtomicBool::new(false));

    if let Some(mut pipe) = child.0.stdin.take() {
        // On a thread: a child that does not read must not hold up the one that waits for it.
        std::thread::spawn(move || {
            let _ = pipe.write_all(&stdin);
        });
    }
    let stdout = child.0.stdout.take().map(|pipe| {
        let (news, flooded) = (Arc::clone(&news), Arc::clone(&flooded));
        std::thread::spawn(move || read_lines(pipe, &news, &flooded, line))
    });
    let stderr = child
        .0
        .stderr
        .take()
        .map(|pipe| std::thread::spawn(move || read_tail(pipe)));

    let mut last = (0, Instant::now());
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(Failure::Said(format!("{name}: {e}"))),
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Failure::Cancelled);
        }
        if flooded.load(Ordering::Relaxed) {
            return Err(Failure::Said(format!("{name} wrote too much")));
        }
        let now = news.load(Ordering::Relaxed);
        if now != last.0 {
            last = (now, Instant::now());
        } else if last.1.elapsed() >= stall {
            return Err(Failure::Said(format!(
                "{name} did not get on for {} s",
                stall.as_secs()
            )));
        }
        std::thread::sleep(POLL);
    };
    let output = Output {
        stdout: join(stdout),
        stderr: join(stderr),
    };
    if flooded.load(Ordering::Relaxed) {
        return Err(Failure::Said(format!("{name} wrote too much")));
    }
    if status.success() {
        return Ok(output);
    }
    // A test that goes red elsewhere has only its log to say why.
    #[cfg(test)]
    eprintln!("{name}: {}", String::from_utf8_lossy(&output.stderr));
    let how = status
        .code()
        .map_or_else(|| status.to_string(), |code| format!("exit code {code}"));
    Err(Failure::Said(match last_line(&output.stderr) {
        Some(why) => format!("{name} failed: {why}"),
        None => format!("{name} failed ({how})"),
    }))
}

/// The child, which is gone when this is dropped, on whatever way.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        // Fails only for a child that has ended; waiting reaps it either way.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn join(thread: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    thread
        .and_then(|thread| thread.join().ok())
        .unwrap_or_default()
}

/// Reads to the end or to [`MAX_STDOUT`] (then `flooded` is set and the child is ended).
fn read_lines(
    pipe: impl Read,
    news: &AtomicU64,
    flooded: &AtomicBool,
    mut line: impl FnMut(&str),
) -> Vec<u8> {
    let mut all = Vec::new();
    let mut reader = BufReader::new(pipe);
    loop {
        let start = all.len();
        let room = MAX_STDOUT.saturating_sub(start);
        let mut limited = (&mut reader).take(u64::try_from(room).unwrap_or(u64::MAX));
        match limited.read_until(b'\n', &mut all) {
            Ok(0) if room == 0 => {
                flooded.store(true, Ordering::Relaxed);
                return all;
            }
            Ok(0) | Err(_) => return all,
            Ok(_) => {}
        }
        // ffmpeg tells its progress every half second, also when there is none: the same line
        // again is no news.
        let text = String::from_utf8_lossy(&all[start..]);
        let text = text.trim();
        if text.strip_prefix("out_time_us=").is_none_or(|time| {
            let time = time.parse::<u64>().unwrap_or(0);
            news.fetch_max(time, Ordering::Relaxed) < time
        }) && !text.contains('=')
        {
            news.fetch_add(1, Ordering::Relaxed);
        }
        line(text);
    }
}

/// Reads to the end and keeps the last [`MAX_STDERR`] bytes, so the child never waits for the pipe.
fn read_tail(mut pipe: impl Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0_u8; 8192];
    while let Ok(n @ 1..) = pipe.read(&mut chunk) {
        kept.extend_from_slice(&chunk[..n]);
        if kept.len() > 2 * MAX_STDERR {
            kept.drain(..kept.len() - MAX_STDERR);
        }
    }
    if kept.len() > MAX_STDERR {
        kept.drain(..kept.len() - MAX_STDERR);
    }
    kept
}

/// The last line of `stderr` that says something, printable and cut to a line of the window.
fn last_line(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    Some(
        line.trim()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(200)
            .collect(),
    )
}

#[cfg(windows)]
fn no_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn no_window(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The variable that makes [`child_helper`] a child.
    const CHILD: &str = "TAKT_TEST_CHILD";

    /// No test of its own: the others start this test program with the variable set, and then it is
    /// a child that sleeps, floods, fails or prints its environment.
    #[test]
    fn child_helper() {
        let Ok(mode) = std::env::var(CHILD) else {
            return;
        };
        match mode.as_str() {
            "sleep" => std::thread::sleep(Duration::from_secs(120)),
            "still" => {
                for _ in 0..1200 {
                    println!("out_time_us=1000");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            "fail" => {
                eprintln!("first\nboom: the last line\n");
                std::process::exit(3);
            }
            "env" => {
                for (name, _) in std::env::vars_os() {
                    println!("ENV:{}", name.to_string_lossy());
                }
            }
            "stdin" => {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text).unwrap();
                println!("GOT:{}", text.len());
            }
            other => panic!("{other}"),
        }
    }

    fn child(
        mode: &str,
        stdin: Vec<u8>,
        cancel: &AtomicBool,
        stall: Duration,
    ) -> Result<Output, Failure> {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "cut::proc::tests::child_helper", "--nocapture"])
            .env(CHILD, mode);
        run_command("child", command, stdin, cancel, stall, |_| {})
    }

    #[test]
    fn a_child_that_does_not_get_on_is_ended() {
        let go = AtomicBool::new(false);
        // Silent, and one that repeats the same progress for ever.
        for mode in ["sleep", "still"] {
            let started = Instant::now();
            let failure = child(mode, Vec::new(), &go, Duration::from_secs(3)).unwrap_err();
            assert_eq!(
                failure,
                Failure::Said("child did not get on for 3 s".to_owned()),
                "{mode}"
            );
            assert!(started.elapsed() < Duration::from_secs(60), "{mode}");
        }
    }

    #[test]
    fn a_child_is_cancelled() {
        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        let failure = child("sleep", Vec::new(), &cancel, STALL).unwrap_err();
        assert_eq!(failure, Failure::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[test]
    fn a_child_that_fails_says_why_in_its_last_line() {
        let go = AtomicBool::new(false);
        let failure = child("fail", Vec::new(), &go, STALL).unwrap_err();
        assert_eq!(
            failure,
            Failure::Said("child failed: boom: the last line".to_owned())
        );
    }

    #[test]
    fn a_child_gets_the_listed_variables_and_its_stdin() {
        let go = AtomicBool::new(false);
        let output = child("env", Vec::new(), &go, STALL).unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let names: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("ENV:"))
            .collect();
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("PATH")));
        for name in names {
            // macOS adds `__CF_USER_TEXT_ENCODING` to every process it starts, whatever the parent passes.
            if cfg!(target_os = "macos") && name == "__CF_USER_TEXT_ENCODING" {
                continue;
            }
            assert!(
                name == CHILD || ENV_ALLOW.iter().any(|n| n.eq_ignore_ascii_case(name)),
                "{name}"
            );
        }
        let output = child("stdin", vec![b'x'; 200_000], &go, STALL).unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("GOT:200000"));
    }

    #[test]
    fn a_program_that_is_missing_is_named() {
        let go = AtomicBool::new(false);
        let failure = run_command(
            "ffmpeg",
            Command::new("takt-no-such-program-4711"),
            Vec::new(),
            &go,
            STALL,
            |_| {},
        )
        .unwrap_err();
        assert!(
            failure.to_string().contains("ffmpeg was not found"),
            "{failure}"
        );
    }

    #[test]
    fn more_than_the_limit_on_stdout_is_a_flood() {
        let news = AtomicU64::new(0);
        let flooded = AtomicBool::new(false);
        let endless = std::io::repeat(b'x');
        let read = read_lines(endless, &news, &flooded, |_| {});
        assert_eq!(read.len(), MAX_STDOUT);
        assert!(flooded.load(Ordering::Relaxed));
    }
}
