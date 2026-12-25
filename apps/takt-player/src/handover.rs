// SPDX-License-Identifier: GPL-3.0-or-later
//! `--reuse-window`: a call gives its files to the window that is open already, instead of opening its own.
//!
//! The two processes meet in a folder only the user can write to: the folder for temporary files on Windows and
//! macOS, `XDG_RUNTIME_DIR` elsewhere (without one there is no handover, never in the shared `/tmp`). There
//!
//! - the open window holds a lock on `window.lock` ([`Listener`]). The system gives it back when the process ends,
//!   however it ends, so a lock never tells of a window that is gone;
//! - a call that cannot get the lock writes `<name>.request` ([`give`]) and waits for the window to take it. Taking
//!   is renaming, by the thread of the interface: a window that hangs takes nothing. After [`PATIENCE`] the call
//!   takes its request back, also by renaming, and opens a window of its own. Only one of the two renames can
//!   succeed, so a film is never lost, and it plays twice only if another program keeps the call from taking the
//!   request back and the window wakes up right after.
//!
//! No network, no port, no shell. A request is foreign data all the same: [`decode`] reads a bounded number of
//! bytes and takes absolute paths and a start time, nothing else. Whoever can write there runs as this user and
//! could start the player with the same files.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::start_at::{Asked, LATEST_MILLIS};

/// The option of the command line.
const OPTION: &str = "--reuse-window";
/// The first field of a request; another version is not read.
const HEAD: &str = "takt-window/1";
/// A request is not larger.
const MOST_BYTES: u64 = 256 * 1024;
/// Nor does it name more files.
const MOST_FILES: usize = 1_000;
/// A line for the bar is cut there.
const MOST_NOTE: usize = 300;
/// How long a call waits for the window to take its request.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long the call tries to take its request back while another program (a virus scanner) holds the file.
const TAKE_BACK: Duration = Duration::from_secs(1);
/// Behind this age a request is one whose call has ended without taking it back.
const STALE: Duration = Duration::from_secs(30);
/// What the bar says about a request that is none.
const UNREADABLE: &str = "another call gave this window something it cannot read";
/// How often the window looks for requests, and a window without the lock tries to get it.
const LOOK: Duration = Duration::from_millis(200);

/// Whether the command line asks for the open window: the option in front of `--`.
#[must_use]
pub fn wanted(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == OPTION)
}

/// The folder calls and window meet in; `None` where the system names none of the user's own.
#[must_use]
pub fn folder() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::temp_dir()
    } else if cfg!(target_os = "macos") {
        // Of the user; without the variable `temp_dir` would be the shared /tmp.
        PathBuf::from(std::env::var_os("TMPDIR")?)
    } else {
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?)
    };
    base.is_absolute().then(|| base.join("takt-player-window"))
}

/// The folder, made for this user alone when it is not there.
fn made(folder: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

/// The lock of the open window, or `None` while another process holds it.
fn lock(folder: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(folder.join("window.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Gives `asked` to the open window. `Ok(true)`: it took it, this process has nothing left to do. `Ok(false)`: no
/// window is open.
///
/// # Errors
///
/// Why the open window did not take it, as a line for the terminal; the caller opens its own window.
pub fn give(folder: &Path, asked: &Asked) -> Result<bool, String> {
    give_within(folder, asked, PATIENCE)
}

fn give_within(folder: &Path, asked: &Asked, patience: Duration) -> Result<bool, String> {
    let failed = |e: io::Error| format!("the open window cannot be reached: {e}");
    made(folder).map_err(failed)?;
    if lock(folder).map_err(failed)?.is_some() {
        return Ok(false);
    }
    let bytes = encode(asked)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!("{stamp:032}-{}", std::process::id());
    let part = folder.join(format!("{name}.part"));
    let request = folder.join(format!("{name}.request"));
    // Under its name only when it is whole: the window never reads half a request.
    let written = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&part)
        .and_then(|mut file| file.write_all(&bytes))
        .and_then(|()| std::fs::rename(&part, &request));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(failed(e));
    }
    let given = Instant::now();
    while given.elapsed() < patience {
        if !request.exists() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let since = Instant::now();
    loop {
        match std::fs::rename(&request, &part) {
            Ok(()) => {
                let _ = std::fs::remove_file(&part);
                break;
            }
            // Taken in the last moment. Only this says so: every other error leaves the request where it is.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(_) if since.elapsed() < TAKE_BACK => {
                std::thread::sleep(Duration::from_millis(20));
            }
            // The film plays in a window of its own; the request is stale before long.
            Err(_) => break,
        }
    }
    Err("the open window does not answer".to_owned())
}

/// `asked` as the bytes of a request: fields that each end with a NUL, which no path can hold.
fn encode(asked: &Asked) -> Result<Vec<u8>, String> {
    let mut fields = vec![HEAD.to_owned()];
    if let Some(start) = asked.start {
        fields.push(format!("start={start}"));
    }
    if let Some(problem) = &asked.problem {
        fields.push(format!("note={problem}"));
    }
    for file in &asked.files {
        // Relative names are those of this process, not of the window.
        let file = std::path::absolute(file).map_err(|e| format!("no path: {e}"))?;
        let name = file
            .to_str()
            .ok_or("a name that is no Unicode goes to a window of its own")?;
        fields.push(format!("file={name}"));
    }
    let bytes: Vec<u8> = fields
        .iter()
        .flat_map(|field| field.bytes().filter(|&b| b != 0).chain(Some(0)))
        .collect();
    if asked.files.len() > MOST_FILES
        || u64::try_from(bytes.len()).is_ok_and(|len| len > MOST_BYTES)
    {
        return Err("too many files for the open window".to_owned());
    }
    Ok(bytes)
}

/// Reads a request; `None` for everything that is not exactly one.
fn decode(bytes: &[u8]) -> Option<Asked> {
    let text = std::str::from_utf8(bytes).ok()?.strip_suffix('\0')?;
    let mut fields = text.split('\0');
    if fields.next()? != HEAD {
        return None;
    }
    let mut asked = Asked::default();
    for field in fields {
        match field.split_once('=')? {
            ("start", millis) if asked.start.is_none() => {
                let digits = !millis.is_empty() && millis.bytes().all(|b| b.is_ascii_digit());
                let millis = millis.parse().ok().filter(|_| digits)?;
                asked.start = (millis <= LATEST_MILLIS).then_some(Some(millis))?;
            }
            ("note", line) if asked.problem.is_none() => {
                let line = line.chars().filter(|c| !c.is_control()).take(MOST_NOTE);
                asked.problem = Some(line.collect());
            }
            ("file", name) if asked.files.len() < MOST_FILES => {
                let file = PathBuf::from(name);
                // An address (`http://...`) is no absolute path either.
                if !file.is_absolute() {
                    return None;
                }
                asked.files.push(file);
            }
            _ => return None,
        }
    }
    Some(asked)
}

/// The requests that lie in the folder, the oldest first.
fn requests(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "request"))
        .collect();
    found.sort();
    found
}

/// Whether nobody waits for the answer to this request any more.
fn is_stale(request: &Path) -> bool {
    std::fs::metadata(request)
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE))
}

/// Takes every request, the oldest first. One that cannot be read is gone all the same, and the bar says so: its call
/// counts it as taken.
fn take_all(folder: &Path) -> Vec<Asked> {
    let mut taken = Vec::new();
    for request in requests(folder) {
        let stale = is_stale(&request);
        let mine = request.with_extension("taken");
        // Its call may take it back at this moment: then it is no longer there.
        if std::fs::rename(&request, &mine).is_err() {
            continue;
        }
        let mut bytes = Vec::new();
        let read = File::open(&mine).and_then(|f| f.take(MOST_BYTES + 1).read_to_end(&mut bytes));
        let _ = std::fs::remove_file(&mine);
        let whole = u64::try_from(bytes.len()).is_ok_and(|len| len <= MOST_BYTES);
        match read.ok().filter(|_| whole).and_then(|_| decode(&bytes)) {
            Some(_) if stale => {}
            Some(asked) => taken.push(asked),
            None => taken.push(Asked {
                problem: Some(UNREADABLE.to_owned()),
                ..Asked::default()
            }),
        }
    }
    taken
}

/// The open window's side: a thread (`takt-player-window`) that gets the lock, as soon as no other window has it,
/// and looks for requests, so the thread of the interface touches the folder only when there is one.
pub struct Listener {
    folder: PathBuf,
    waiting: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Listener {
    /// Listens in `folder`; `None`, with a line in the terminal, when no thread can be started.
    pub fn start(folder: PathBuf) -> Option<Self> {
        let waiting = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (folder, waiting, stop) = (folder.clone(), Arc::clone(&waiting), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("takt-player-window".to_owned())
                .spawn(move || listen(&folder, &waiting, &stop))
        };
        match thread {
            Ok(thread) => Some(Self {
                folder,
                waiting,
                stop,
                thread: Some(thread),
            }),
            Err(e) => {
                eprintln!("takt-player: this window takes no files of another call: {e}");
                None
            }
        }
    }

    /// Whether a request waits; not one its call has taken back since.
    /// Only Windows can bring a minimized window back for it.
    #[cfg(any(windows, test))]
    pub fn is_waiting(&self) -> bool {
        self.waiting.load(Ordering::Acquire) && !requests(&self.folder).is_empty()
    }

    /// What other calls gave to this window since the last time.
    pub fn take(&self) -> Vec<Asked> {
        if self.waiting.swap(false, Ordering::AcqRel) {
            take_all(&self.folder)
        } else {
            Vec::new()
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// The thread of the [`Listener`]: the lock lives as long as it does.
fn listen(folder: &Path, waiting: &AtomicBool, stop: &AtomicBool) {
    let mut held = None;
    let mut told = false;
    while !stop.load(Ordering::Acquire) {
        if held.is_none() {
            match made(folder).and_then(|()| lock(folder)) {
                Ok(got) => held = got,
                Err(e) if !told => {
                    told = true;
                    eprintln!("takt-player: this window takes no files of another call yet: {e}");
                }
                Err(_) => {}
            }
        }
        if held.is_some() && !requests(folder).is_empty() {
            waiting.store(true, Ordering::Release);
        }
        std::thread::park_timeout(LOOK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own that goes with the test.
    struct Place(PathBuf);

    impl Place {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("takt-handover-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            made(&dir).unwrap();
            Self(dir)
        }

        fn left(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn film() -> Asked {
        Asked {
            files: vec![std::env::temp_dir().join("a film; & calc #1.mkv")],
            start: Some(312_500),
            problem: Some("a line".to_owned()),
        }
    }

    fn listening(place: &Place) -> Listener {
        let listener = Listener::start(place.0.clone()).unwrap();
        let since = Instant::now();
        while lock(&place.0).unwrap().is_some() {
            assert!(since.elapsed() < Duration::from_secs(10), "no lock");
            std::thread::sleep(Duration::from_millis(5));
        }
        listener
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&a| a.to_owned()).collect()
    }

    #[test]
    fn the_option_stands_in_front_of_the_files() {
        assert!(wanted(&args(&["--reuse-window", "a.mkv"])));
        assert!(!wanted(&args(&["a.mkv", "--", "--reuse-window"])));
        assert!(!wanted(&args(&["--reuse-windows"])));
    }

    #[test]
    fn a_request_is_read_as_it_was_written() {
        for asked in [film(), Asked::default()] {
            assert_eq!(decode(&encode(&asked).unwrap()), Some(asked));
        }
        // A relative name is made absolute by the call: the window has another working folder.
        let relative = Asked {
            files: vec![PathBuf::from("film.mkv")],
            ..Asked::default()
        };
        let read = decode(&encode(&relative).unwrap()).unwrap();
        assert_eq!(
            read.files,
            [std::env::current_dir().unwrap().join("film.mkv")]
        );
    }

    #[test]
    fn what_is_no_request_is_refused() {
        let whole = encode(&film()).unwrap();
        for cut in 0..whole.len() {
            // Cut behind a field it is a shorter request, never another one.
            if let Some(read) = decode(&whole[..cut]) {
                assert_eq!(whole[cut - 1], 0, "{cut}");
                assert!(read.files.is_empty(), "{cut}");
            }
        }
        for text in [
            "",
            "\0",
            "takt-window/2\0",
            "takt-window/1",
            "takt-window/1\0file=film.mkv\0",
            "takt-window/1\0file=http://example.org/a.mkv\0",
            "takt-window/1\0file=\0",
            "takt-window/1\0start=-1\0",
            "takt-window/1\0start=+1\0",
            "takt-window/1\0start=1.5\0",
            "takt-window/1\0start=\0",
            "takt-window/1\0start=360000000\0",
            "takt-window/1\0start=1\0start=2\0",
            "takt-window/1\0run=calc\0",
            "takt-window/1\0calc\0",
        ] {
            assert_eq!(decode(text.as_bytes()), None, "{text:?}");
        }
        assert_eq!(decode(b"takt-window/1\0note=\xff\0"), None);
        let noisy = format!("{HEAD}\0note=a\u{1b}[2Jb{}\0", "x".repeat(1_000));
        let note = decode(noisy.as_bytes()).unwrap().problem.unwrap();
        assert!(note.starts_with("a[2Jb") && note.chars().count() == MOST_NOTE);
    }

    #[test]
    fn without_an_open_window_nothing_is_given() {
        let place = Place::new("none");
        assert_eq!(give(&place.0, &film()), Ok(false));
        assert_eq!(place.left(), ["window.lock"]);
    }

    #[test]
    fn the_open_window_takes_what_a_call_gives() {
        let place = Place::new("takes");
        let listener = listening(&place);
        let call = {
            let folder = place.0.clone();
            std::thread::spawn(move || give_within(&folder, &film(), Duration::from_secs(20)))
        };
        let since = Instant::now();
        let mut taken = Vec::new();
        while taken.is_empty() {
            assert!(since.elapsed() < Duration::from_secs(20), "nothing came");
            taken = listener.take();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(taken, [film()]);
        assert_eq!(call.join().unwrap(), Ok(true));
        assert_eq!(place.left(), ["window.lock"]);
        // Closed, it holds nothing any more.
        drop(listener);
        assert_eq!(give(&place.0, &film()), Ok(false));
    }

    #[test]
    fn a_window_that_hangs_takes_nothing_and_the_call_gets_its_files_back() {
        let place = Place::new("hangs");
        let listener = listening(&place);
        let said = give_within(&place.0, &film(), Duration::from_millis(600));
        assert_eq!(said, Err("the open window does not answer".to_owned()));
        assert_eq!(place.left(), ["window.lock"]);
        // It had seen the request; when it wakes up there is nothing to play twice, nor to come back for.
        assert!(!listener.is_waiting());
        assert_eq!(listener.take(), []);
    }

    /// A virus scanner holds the request open just when the call takes it back: that is not "taken".
    #[cfg(windows)]
    #[test]
    fn a_request_another_program_holds_is_not_taken_for_taken() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let place = Place::new("held");
        let _listener = listening(&place);
        let scanner = {
            let folder = place.0.clone();
            std::thread::spawn(move || {
                let since = Instant::now();
                loop {
                    assert!(since.elapsed() < Duration::from_secs(20), "no request");
                    if let Some(request) = requests(&folder).first()
                        // FILE_SHARE_READ and FILE_SHARE_WRITE, not FILE_SHARE_DELETE: no rename meanwhile.
                        && let Ok(held) = OpenOptions::new().read(true).share_mode(3).open(request)
                    {
                        std::thread::sleep(Duration::from_millis(700));
                        drop(held);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let said = give_within(&place.0, &film(), Duration::from_millis(300));
        scanner.join().unwrap();
        assert_eq!(said, Err("the open window does not answer".to_owned()));
        assert_eq!(place.left(), ["window.lock"]);
    }

    #[test]
    fn a_request_nobody_waits_for_and_one_that_is_none_are_only_removed() {
        let place = Place::new("stale");
        let old = place.0.join("1.request");
        std::fs::write(&old, encode(&film()).unwrap()).unwrap();
        let file = OpenOptions::new().write(true).open(&old).unwrap();
        file.set_modified(SystemTime::now() - 2 * STALE).unwrap();
        drop(file);
        std::fs::write(place.0.join("2.request"), "calc.exe").unwrap();
        let large = usize::try_from(MOST_BYTES).unwrap() + 1;
        std::fs::write(place.0.join("3.request"), vec![b'x'; large]).unwrap();
        std::fs::write(place.0.join("4.request"), encode(&film()).unwrap()).unwrap();
        let unreadable = Asked {
            problem: Some(UNREADABLE.to_owned()),
            ..Asked::default()
        };
        assert_eq!(take_all(&place.0), [unreadable.clone(), unreadable, film()]);
        assert_eq!(place.left(), Vec::<String>::new());
    }
}
