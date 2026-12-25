// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The parent's side: starting a helper, talking to it, and ending it on every path.
//!
//! What holds for every helper started here (rules RS-04 and ENG-03 of the native rule set, applied
//! to a helper that lives as long as its work):
//!
//! * **A watchdog.** The helper raises a counter in the shared memory while it works and while it
//!   waits ([`crate::ring::Heartbeat`]). A thread of the parent ends a helper whose counter stands
//!   still for [`Limits::heartbeat`]: a parser in an endless loop does not outlive that time.
//!   Waiting for an answer has its own deadline ([`Helper::recv`]), and missing it ends the helper
//!   too. Until its hello the helper is under [`Limits::handshake`] instead: how long a program
//!   takes to start is the system's doing (a virus scanner, a cold disk), not a sign of a hang.
//! * **Byte limits.** A frame above [`Limits::max_frame`], a record above [`Limits::max_record`],
//!   more than [`Limits::max_stderr`] bytes on stderr or more than [`Limits::max_queued_frames`]
//!   frames nobody fetched end the helper. Under Windows and Linux [`Limits::memory`] bounds its
//!   memory.
//! * **An end.** Dropping the [`Helper`] ends and reaps the process. Should the parent die without
//!   that, the helper ends itself as soon as its stdin closes (a thread of [`crate::child`] does
//!   nothing but watch for it), and under Windows a job object ends it even when it hangs.
//!
//! The pipes are the child's stdin (commands) and stdout (answers); both are drained by threads, so
//! neither side blocks the other. The handle of the shared memory and of any file given with
//! [`HelperCommand::file`] is inherited; nothing has a name another process could open.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{IpcError, ProtocolError, tame};
use crate::ffi::{Region, SharedMemory};
use crate::frame::{Frame, FrameDecoder, encode};
use crate::message::{AppId, Confinement, Fault, Hello, kind};
use crate::ring::{self, Heartbeat, RingReader, RingWriter};

/// Bytes of stderr kept for the message of an [`IpcError::Exited`].
const STDERR_TAIL: usize = 2048;

/// The bounds a helper lives in.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Largest payload of a frame on the control pipe, either direction.
    pub max_frame: usize,
    /// Largest payload of a record in the ring.
    pub max_record: usize,
    /// Bytes the helper may write to stderr in its whole life.
    pub max_stderr: usize,
    /// Frames of the helper that may wait for [`Helper::recv`].
    pub max_queued_frames: usize,
    /// Bytes of memory the helper may have: committed memory under Windows (job object), address
    /// space under Linux (`RLIMIT_AS`). Not enforced elsewhere.
    pub memory: Option<u64>,
    /// Whether the helper may start processes of its own. Enforced under Windows (job object).
    pub child_processes: bool,
    /// Whether the helper confines itself with the means of the operating system before it reads
    /// anything foreign, and says what holds ([`Helper::confinement`]). Under Linux:
    /// `no_new_privs`, Landlock and a seccomp filter, each as far as the kernel has it. Under
    /// Windows: a restricted token that opens nothing by a name, low integrity and a job that
    /// keeps the helper from the desktop; when the token cannot be made, nothing is started.
    /// Under macOS: the sandbox profile for pure computation; when the system refuses it, the
    /// helper runs on and says so ([`Helper::confinement_refused`]).
    /// Elsewhere nothing holds, and the helper says so. A helper program that does not know
    /// the request fails the start.
    pub sandbox: bool,
    /// How long the heartbeat may stand still.
    pub heartbeat: Duration,
    /// How long the helper has for its first frame.
    pub handshake: Duration,
    /// How long the helper has to exit after it was told to or closed its pipes, and how long its
    /// last words on stderr may take after that.
    pub exit_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame: 1 << 20,
            max_record: 4 << 20,
            max_stderr: 1 << 20,
            max_queued_frames: 1024,
            memory: None,
            child_processes: false,
            sandbox: false,
            heartbeat: Duration::from_secs(5),
            handshake: Duration::from_secs(5),
            exit_grace: Duration::from_secs(1),
        }
    }
}

/// Which side writes the ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// The helper writes, the parent reads (a demuxer).
    HelperWrites,
    /// The parent writes, the helper reads (an encoder).
    HelperReads,
}

/// A helper to be started.
#[derive(Debug)]
pub struct HelperCommand {
    program: PathBuf,
    args: Vec<OsString>,
    app: AppId,
    limits: Limits,
    ring_capacity: usize,
    files: Vec<File>,
}

impl HelperCommand {
    /// The program at `program`, which must speak the application protocol `app`.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, app: AppId) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            app,
            limits: Limits::default(),
            ring_capacity: 1 << 20,
            files: Vec::new(),
        }
    }

    /// One more argument for the program.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// The bounds of the helper.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// The size of the ring's data area in bytes, a power of two.
    #[must_use]
    pub const fn ring_capacity(mut self, bytes: usize) -> Self {
        self.ring_capacity = bytes;
        self
    }

    /// An open file the helper inherits; it fetches the files in this order with
    /// [`crate::child::HelperContext::take_file`]. This is how a helper gets its input without
    /// opening anything by name.
    #[must_use]
    pub fn file(mut self, file: File) -> Self {
        self.files.push(file);
        self
    }

    /// Starts the helper as the writer of the ring and waits for its hello.
    ///
    /// # Errors
    /// An [`IpcError`]; whatever was started is ended again.
    pub fn spawn_reading(self) -> Result<(Helper, RingReader), IpcError> {
        let max_record = self.limits.max_record;
        let (helper, region) = self.spawn(Role::HelperWrites)?;
        let reader = RingReader::attach(region, max_record)?;
        Ok((helper, reader))
    }

    /// Starts the helper as the reader of the ring and waits for its hello.
    ///
    /// # Errors
    /// An [`IpcError`]; whatever was started is ended again.
    pub fn spawn_writing(self) -> Result<(Helper, RingWriter), IpcError> {
        let max_record = self.limits.max_record;
        let (helper, region) = self.spawn(Role::HelperReads)?;
        let writer = RingWriter::attach(region, max_record)?;
        Ok((helper, writer))
    }

    fn spawn(self, role: Role) -> Result<(Helper, Arc<Region>), IpcError> {
        let Self {
            program,
            args,
            app,
            limits,
            ring_capacity,
            files,
        } = self;
        let len = crate::ffi::region::HEAD_LEN
            .checked_add(ring_capacity)
            .ok_or_else(|| IpcError::Spawn("ring too large".to_owned()))?;
        let memory = SharedMemory::create(len).map_err(|e| IpcError::spawn("shared memory", &e))?;
        let ring_raw = memory.raw();
        let region = Region::shared(memory)
            .ok_or_else(|| IpcError::Spawn("shared memory: unusable mapping".to_owned()))?;
        ring::format(&region)?;
        let region = Arc::new(region);

        let mut args = args;
        args.push(
            format!(
                "{}{ring_raw},{len},{},{},{}",
                crate::child::ARG_RING,
                match role {
                    Role::HelperWrites => 'w',
                    Role::HelperReads => 'r',
                },
                limits.max_record,
                limits.max_frame,
            )
            .into(),
        );
        if limits.sandbox {
            args.push(crate::child::ARG_CONFINE.into());
        }
        let Started {
            process,
            stdin,
            stdout,
            stderr,
            job,
        } = start(&program, args, &region, files, &limits)?;

        let pid = process.id();
        let guard = Arc::new(Guard {
            child: Mutex::new(process),
            reason: Mutex::new(None),
            stop: Mutex::new(false),
            wake: Condvar::new(),
            stderr: Mutex::new(StderrState::default()),
            stderr_wake: Condvar::new(),
            exit_grace: limits.exit_grace,
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(limits.max_queued_frames.max(1));
        let threads = (|| -> std::io::Result<()> {
            let g = Arc::clone(&guard);
            let max_frame = limits.max_frame;
            std::thread::Builder::new()
                .name("takt-ipc-stdout".to_owned())
                .spawn(move || pump_frames(stdout, max_frame, &tx, &g))?;
            let g = Arc::clone(&guard);
            let max_stderr = limits.max_stderr;
            std::thread::Builder::new()
                .name("takt-ipc-stderr".to_owned())
                .spawn(move || pump_stderr(stderr, max_stderr, &g))?;
            Ok(())
        })();
        if let Err(err) = threads {
            guard.kill();
            return Err(IpcError::spawn("threads of the helper", &err));
        }
        let mut helper = Helper {
            guard,
            stdin: Some(stdin),
            rx,
            watchdog: None,
            limits,
            pid,
            scratch: Vec::new(),
            confinement: None,
            confinement_refused: None,
            _job: job,
        };
        // From here on dropping `helper` ends the process.
        helper.send(kind::HELLO, 0, &Hello::ours(app).encode())?;
        let handshake = helper.limits.handshake;
        let first = helper.recv_for(handshake, "handshake")?;
        let hello = if first.kind == kind::HELLO {
            Hello::parse(&first.payload).and_then(|hello| hello.accept(app))
        } else {
            Err(ProtocolError::WrongPeer)
        };
        if let Err(err) = hello {
            helper.guard.end(IpcError::Protocol(err.clone()));
            return Err(IpcError::Protocol(err));
        }
        if helper.limits.sandbox {
            // The helper says what holds right behind its hello. A program that does not know
            // the request sends something else or nothing: it must not run on unconfined.
            let mut second = helper.recv_for(handshake, "confinement")?;
            if second.kind == kind::FAULT {
                match Fault::parse(&second.payload) {
                    Ok(fault) => helper.confinement_refused = Some(fault.text),
                    Err(err) => {
                        helper.guard.end(IpcError::Protocol(err.clone()));
                        return Err(IpcError::Protocol(err));
                    }
                }
                second = helper.recv_for(handshake, "confinement")?;
            }
            let held = if second.kind == kind::CONFINED {
                Confinement::parse(&second.payload)
            } else {
                Err(ProtocolError::Invalid("no confinement report"))
            };
            match held {
                Ok(held) => helper.confinement = Some(held),
                Err(err) => {
                    helper.guard.end(IpcError::Protocol(err.clone()));
                    return Err(IpcError::Protocol(err));
                }
            }
        }
        // The helper is up: from here on it owes a heartbeat.
        let guard = Arc::clone(&helper.guard);
        let beat = Heartbeat::new(Arc::clone(&region));
        let timeout = helper.limits.heartbeat;
        let watchdog = std::thread::Builder::new()
            .name("takt-ipc-watchdog".to_owned())
            .spawn(move || watchdog(&guard, &beat, timeout))
            .map_err(|e| IpcError::spawn("watchdog of the helper", &e))?;
        helper.watchdog = Some(watchdog);
        Ok((helper, region))
    }
}

/// A helper that exists, with the ends of its pipes this process keeps.
struct Started {
    process: Process,
    stdin: Stdin,
    stdout: Box<dyn Read + Send>,
    stderr: Box<dyn Read + Send>,
    job: Job,
}

type Stdin = Box<dyn Write + Send>;

/// Whether a process still runs, and its exit code when it has one.
enum State {
    Running,
    Exited(Option<i32>),
}

#[cfg(windows)]
type Job = Option<std::os::windows::io::OwnedHandle>;
/// Nothing to hold where no job object exists.
#[cfg(not(windows))]
struct Job;

/// The process of a helper.
#[cfg(unix)]
struct Process(std::process::Child);

#[cfg(unix)]
impl Process {
    fn id(&self) -> u32 {
        self.0.id()
    }

    /// Ends and reaps the process. Harmless when it is gone already.
    fn kill(&mut self) -> Option<i32> {
        let _ = self.0.kill();
        self.0.wait().ok().and_then(|status| status.code())
    }

    fn state(&mut self) -> std::io::Result<State> {
        Ok(match self.0.try_wait()? {
            Some(status) => State::Exited(status.code()),
            None => State::Running,
        })
    }
}

/// The process of a helper.
#[cfg(windows)]
struct Process(crate::ffi::windows::Process);

#[cfg(windows)]
impl Process {
    const fn id(&self) -> u32 {
        self.0.id()
    }

    /// Ends the process and waits until it is gone. Harmless when it is gone already.
    // `&mut` for the same shape as under Unix.
    #[allow(clippy::needless_pass_by_ref_mut)]
    fn kill(&mut self) -> Option<i32> {
        self.0.kill();
        self.0.exited(crate::ffi::windows::FOREVER).ok().flatten()
    }

    #[allow(clippy::needless_pass_by_ref_mut)]
    fn state(&mut self) -> std::io::Result<State> {
        Ok(match self.0.exited(0)? {
            Some(code) => State::Exited(Some(code)),
            None => State::Running,
        })
    }
}

/// Starts the helper: its pipes, the shared memory and `files` are what it inherits, nothing else.
#[cfg(unix)]
fn start(
    program: &Path,
    args: Vec<OsString>,
    region: &Region,
    files: Vec<File>,
    limits: &Limits,
) -> Result<Started, IpcError> {
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};

    let mut command = Command::new(program);
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut keep = Vec::with_capacity(files.len() + 1);
    if let Some(memory) = region.memory() {
        keep.push(memory.handle().as_raw_fd());
    }
    for file in &files {
        command.arg(format!("{}{}", crate::child::ARG_FILE, file.as_raw_fd()));
        keep.push(file.as_raw_fd());
    }
    crate::ffi::unix::prepare(&mut command, keep, limits.memory);
    let spawned = {
        let _one_at_a_time = lock(&SPAWNING);
        command.spawn()
    };
    // The files stay open until the child exists.
    drop(files);
    let mut child = spawned.map_err(|e| IpcError::Spawn(format!("{}: {e}", program.display())))?;
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut process = Process(child);
    let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
        process.kill();
        return Err(IpcError::Spawn("the pipes of the helper".to_owned()));
    };
    Ok(Started {
        process,
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        job: Job,
    })
}

/// Starts the helper: its pipes, the shared memory and `files` are what it inherits, nothing else.
///
/// The standard library cannot do this start: it lets a child inherit every handle of the program
/// that is inheritable at that moment (one a library or another thread made so, too), and the
/// child runs before it can be put under its job. Here the child is created suspended with the
/// list of its handles, put under the job, and only then let go.
#[cfg(windows)]
fn start(
    program: &Path,
    mut args: Vec<OsString>,
    region: &Region,
    files: Vec<File>,
    limits: &Limits,
) -> Result<Started, IpcError> {
    use crate::ffi::windows::{assign, job, pipe, set_inheritable, start_suspended, tokens};
    use std::os::windows::io::AsRawHandle;

    // A helper that is to be confined runs with a token that opens nothing by a name, and its
    // first thread borrows one that does until the helper has loaded its libraries
    // (`crate::child` gives it up). Without the tokens nothing is started: never unconfined in
    // silence. Both handles close when this function returns, on every path.
    let tokens = if limits.sandbox {
        Some(tokens().map_err(|e| IpcError::spawn("confinement: the tokens of the helper", &e))?)
    } else {
        None
    };
    let pipes = || -> std::io::Result<_> { Ok((pipe()?, pipe()?, pipe()?)) };
    let ((stdin_theirs, stdin), (stdout, stdout_theirs), (stderr, stderr_theirs)) =
        pipes().map_err(|e| IpcError::spawn("the pipes of the helper", &e))?;
    // Copies are handed on, never the caller's own handles: those stay as they are.
    let mut copies = Vec::with_capacity(files.len());
    for file in files {
        let copy = file
            .try_clone()
            .map_err(|e| IpcError::spawn("copy of the file handle", &e))?;
        args.push(format!("{}{}", crate::child::ARG_FILE, copy.as_raw_handle().addr()).into());
        copies.push(copy);
    }
    let theirs = [&stdin_theirs, &stdout_theirs, &stderr_theirs];
    let mut more: Vec<_> = copies.iter().map(AsRawHandle::as_raw_handle).collect();
    if let Some(memory) = region.memory() {
        more.push(memory.handle().as_raw_handle());
    }

    let suspended = {
        // One helper is started at a time: a handle on the list has to be inheritable, and for
        // that moment a process this program starts another way (without a list) would get it.
        let _one_at_a_time = lock(&SPAWNING);
        let inheritable = (|| -> std::io::Result<()> {
            for handle in theirs.into_iter().chain(&copies) {
                set_inheritable(handle, true)?;
            }
            if let Some(memory) = region.memory() {
                set_inheritable(memory.handle(), true)?;
            }
            Ok(())
        })();
        // A helper that cannot load a library it links must fail, not sit behind a message window
        // of the system that nobody sees. A child inherits the error mode of its parent, so the
        // mode is set for the moment of the start and put back after.
        let error_mode = crate::ffi::windows::quiet_error_mode();
        let suspended = inheritable.and_then(|()| {
            start_suspended(
                program,
                &args,
                theirs.map(AsRawHandle::as_raw_handle),
                &more,
                tokens.as_ref().map(|tokens| &tokens.locked),
            )
        });
        crate::ffi::windows::restore_error_mode(error_mode);
        if let Some(memory) = region.memory() {
            // A failure leaves the handle inheritable: a child this program starts another way
            // would get a handle to a ring it does not know the number of.
            let _ = set_inheritable(memory.handle(), false);
        }
        suspended
    };
    // The ends of the child: this process must not hold them, or a pipe never ends.
    drop((stdin_theirs, stdout_theirs, stderr_theirs, copies));
    let suspended =
        suspended.map_err(|e| IpcError::Spawn(format!("{}: {e}", program.display())))?;
    // Under the job before the first instruction: there is no moment in which the helper runs
    // without its limits. An error drops `suspended`, which ends the process.
    let limited = (|| {
        let job = job(limits.memory, limits.child_processes, limits.sandbox)?;
        let process = suspended
            .process()
            .ok_or_else(|| std::io::Error::other("no process"))?;
        assign(&job, process)?;
        Ok::<_, std::io::Error>(job)
    })();
    let job = limited.map_err(|e| IpcError::spawn("limits of the process", &e))?;
    if let Some(tokens) = &tokens {
        suspended
            .lend(&tokens.lent)
            .map_err(|e| IpcError::spawn("confinement: the token the helper borrows", &e))?;
    }
    let process = suspended
        .resume()
        .map_err(|e| IpcError::spawn("the first thread of the helper", &e))?;
    Ok(Started {
        process: Process(process),
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        job: Some(job),
    })
}

/// Held while a helper is being started (see [`HelperCommand`], `spawn`).
static SPAWNING: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct StderrState {
    tail: Vec<u8>,
    done: bool,
}

/// What the threads of a helper share: the process and why it was ended.
struct Guard {
    child: Mutex<Process>,
    /// The first reason the helper is gone; set once.
    reason: Mutex<Option<IpcError>>,
    stop: Mutex<bool>,
    wake: Condvar,
    stderr: Mutex<StderrState>,
    stderr_wake: Condvar,
    exit_grace: Duration,
}

impl Guard {
    /// Ends the helper for `reason`, unless it is gone for an earlier one.
    fn end(&self, reason: IpcError) {
        lock(&self.reason).get_or_insert(reason);
        self.kill();
    }

    /// Ends and reaps the process. Harmless when it is gone already.
    fn kill(&self) {
        lock(&self.child).kill();
    }

    fn reason(&self) -> Option<IpcError> {
        lock(&self.reason).clone()
    }

    /// Waits for the process to exit by itself, at most `grace`; ends it after that. The exit code,
    /// if it has one.
    fn reap(&self, grace: Duration) -> Option<i32> {
        let deadline = Instant::now() + grace;
        loop {
            {
                let mut child = lock(&self.child);
                match child.state() {
                    Ok(State::Exited(code)) => return code,
                    Ok(State::Running) if Instant::now() < deadline => {}
                    _ => return child.kill(),
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The helper closed its stdout: it is exiting by itself, unless it was ended before.
    fn exited(&self) {
        if self.reason().is_some() {
            return;
        }
        let code = self.reap(self.exit_grace);
        // Its last words may still be on their way through the other pipe. That ends with the process,
        // so the grace is only used up on a busy machine, or when a process it started holds the pipe.
        let state = lock(&self.stderr);
        let (state, _) = self
            .stderr_wake
            .wait_timeout_while(state, self.exit_grace, |state| !state.done)
            .unwrap_or_else(PoisonError::into_inner);
        let stderr = tame(String::from_utf8_lossy(&state.tail).trim(), STDERR_TAIL);
        drop(state);
        lock(&self.reason).get_or_insert(IpcError::Exited { code, stderr });
    }
}

fn pump_frames(mut stdout: impl Read, max_frame: usize, tx: &SyncSender<Frame>, guard: &Guard) {
    let mut decoder = FrameDecoder::new(max_frame);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        decoder.push(&chunk[..n]);
        loop {
            match decoder.next() {
                Ok(Some(frame)) => match tx.try_send(frame) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        guard.end(IpcError::Limit("frames nobody fetched"));
                        return;
                    }
                    // The owner is gone and ends the helper itself.
                    Err(TrySendError::Disconnected(_)) => return,
                },
                Ok(None) => break,
                Err(err) => {
                    guard.end(IpcError::Protocol(err));
                    return;
                }
            }
        }
    }
    guard.exited();
}

fn pump_stderr(mut stderr: impl Read, max_bytes: usize, guard: &Guard) {
    let mut chunk = vec![0u8; 8 * 1024];
    let mut total = 0usize;
    loop {
        let n = match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        total = total.saturating_add(n);
        {
            let mut state = lock(&guard.stderr);
            state.tail.extend_from_slice(&chunk[..n]);
            let excess = state.tail.len().saturating_sub(STDERR_TAIL);
            state.tail.drain(..excess);
        }
        if total > max_bytes {
            guard.end(IpcError::Limit("bytes on stderr"));
            break;
        }
    }
    lock(&guard.stderr).done = true;
    guard.stderr_wake.notify_all();
}

fn watchdog(guard: &Guard, beat: &Heartbeat, timeout: Duration) {
    let interval = (timeout / 4).clamp(Duration::from_millis(1), Duration::from_millis(250));
    let mut last = beat.count();
    let mut since = Instant::now();
    let mut stop = lock(&guard.stop);
    loop {
        if *stop {
            return;
        }
        let (next, _) = guard
            .wake
            .wait_timeout(stop, interval)
            .unwrap_or_else(PoisonError::into_inner);
        stop = next;
        if *stop {
            return;
        }
        let now = beat.count();
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= timeout {
            drop(stop);
            guard.end(IpcError::Timeout("heartbeat"));
            return;
        }
    }
}

/// A running helper process. Dropping it ends the process.
pub struct Helper {
    guard: Arc<Guard>,
    stdin: Option<Stdin>,
    rx: Receiver<Frame>,
    watchdog: Option<JoinHandle<()>>,
    limits: Limits,
    pid: u32,
    scratch: Vec<u8>,
    /// What the helper said holds, when it was asked ([`Limits::sandbox`]).
    confinement: Option<Confinement>,
    confinement_refused: Option<String>,
    /// Under Windows the job that ends the helper with this process; closed after the helper is
    /// gone.
    _job: Job,
}

impl std::fmt::Debug for Helper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Helper")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl Helper {
    /// The process id of the helper.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    /// What the operating system holds the helper to, as the helper reported it in the handshake:
    /// `None` when it was not asked ([`Limits::sandbox`]), otherwise the layers that hold. An
    /// empty set means the helper runs with the rights of the user.
    #[must_use]
    pub const fn confinement(&self) -> Option<Confinement> {
        self.confinement
    }

    /// Why less holds than was asked for, in the words of the helper's system; `None` when the
    /// helper gave no reason.
    #[must_use]
    pub fn confinement_refused(&self) -> Option<&str> {
        self.confinement_refused.as_deref()
    }

    /// The bounds the helper was started with.
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Sends one frame.
    ///
    /// # Errors
    /// Why the helper is gone, or [`ProtocolError::TooLarge`] for a payload above the frame limit.
    pub fn send(&mut self, kind: u16, seq: u32, payload: &[u8]) -> Result<(), IpcError> {
        self.scratch.clear();
        encode(kind, seq, payload, self.limits.max_frame, &mut self.scratch)?;
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.failure());
        };
        match stdin.write_all(&self.scratch).and_then(|()| stdin.flush()) {
            Ok(()) => Ok(()),
            Err(err) => Err(self.guard.reason().unwrap_or_else(|| {
                // A closed pipe: the reader thread is about to find out why.
                self.guard.exited();
                self.guard
                    .reason()
                    .unwrap_or_else(|| IpcError::io("write to the helper", &err))
            })),
        }
    }

    /// The next frame of the helper, waiting at most `timeout`. A helper that does not answer in
    /// time is ended.
    ///
    /// # Errors
    /// Why the helper is gone.
    pub fn recv(&mut self, timeout: Duration) -> Result<Frame, IpcError> {
        self.recv_for(timeout, "answer")
    }

    fn recv_for(&mut self, timeout: Duration, what: &'static str) -> Result<Frame, IpcError> {
        match self.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(frame),
            Err(RecvTimeoutError::Timeout) => {
                self.guard.end(IpcError::Timeout(what));
                Err(self.failure())
            }
            Err(RecvTimeoutError::Disconnected) => Err(self.failure()),
        }
    }

    /// A frame of the helper if one is waiting.
    ///
    /// # Errors
    /// Why the helper is gone.
    pub fn try_recv(&mut self) -> Result<Option<Frame>, IpcError> {
        match self.rx.try_recv() {
            Ok(frame) => Ok(Some(frame)),
            Err(TryRecvError::Empty) => match self.guard.reason() {
                Some(reason) => Err(reason),
                None => Ok(None),
            },
            Err(TryRecvError::Disconnected) => Err(self.failure()),
        }
    }

    /// Whether the helper still runs.
    ///
    /// # Errors
    /// Why the helper is gone.
    pub fn check(&self) -> Result<(), IpcError> {
        self.guard.reason().map_or(Ok(()), Err)
    }

    /// Ends the helper because its owner found it lying (a record that is not the protocol): the
    /// reason is kept and returned by every later call.
    pub fn condemn(&self, reason: IpcError) {
        self.guard.end(reason);
    }

    /// Says goodbye, waits [`Limits::exit_grace`] for the helper to exit and ends it after that.
    /// The exit code, if it exited by itself.
    #[must_use]
    pub fn shutdown(mut self) -> Option<i32> {
        let _ = self.send(kind::BYE, 0, &[]);
        // The pipe stays open while the helper leaves: closing it now would race the goodbye with
        // the end of the pipe, which the helper takes for the death of its parent.
        self.guard.reap(self.limits.exit_grace)
    }

    fn failure(&self) -> IpcError {
        if let Some(reason) = self.guard.reason() {
            return reason;
        }
        self.guard.exited();
        self.guard.reason().unwrap_or(IpcError::Exited {
            code: None,
            stderr: String::new(),
        })
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        *lock(&self.guard.stop) = true;
        self.guard.wake.notify_all();
        self.stdin = None;
        self.guard.kill();
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
        // The pipe readers end by themselves once the pipes close; they are not waited for (a
        // process that inherited the pipes could hold them open).
    }
}
