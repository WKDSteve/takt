// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The parent's side against a real process: `takt-ipc-probe`, a helper that behaves or misbehaves
//! as its first argument says.

use std::io::Write;
use std::process::Command;
use std::time::{Duration, Instant};

use takt_ipc::message::{AppId, Confinement, kind};
use takt_ipc::process::{Helper, HelperCommand, Limits};
use takt_ipc::ring::pause;
use takt_ipc::{IpcError, ProtocolError};

const APP: AppId = AppId {
    name: *b"PROB",
    version: 1,
};
const REQUEST: u16 = kind::APP;
const REPLY: u16 = kind::APP + 1;

fn probe(mode: &str) -> HelperCommand {
    HelperCommand::new(env!("CARGO_BIN_EXE_takt-ipc-probe"), APP)
        .arg(mode)
        .ring_capacity(64 * 1024)
        .limits(patient())
}

/// Limits no loaded machine reaches, for every test whose subject is something else. A helper that is
/// ended by its watchdog or at the end of the grace period would turn such a test red for nothing.
fn patient() -> Limits {
    Limits {
        heartbeat: Duration::from_secs(60),
        handshake: Duration::from_secs(60),
        exit_grace: Duration::from_secs(30),
        ..Limits::default()
    }
}

/// [`patient`] with a short heartbeat, for the tests of the watchdog itself. A helper that has to
/// survive it beats every few milliseconds, and still a loaded machine may keep it waiting for long.
fn watched(heartbeat: Duration) -> Limits {
    Limits {
        heartbeat,
        ..patient()
    }
}

/// Whether a process with this id exists.
fn alive(pid: u32) -> bool {
    if cfg!(windows) {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist runs");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    } else {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .expect("kill runs")
            .status
            .success()
    }
}

fn gone_within(pid: u32, time: Duration) -> bool {
    let deadline = Instant::now() + time;
    while alive(pid) {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Waits until the helper is gone and returns why.
fn end_of(helper: &Helper, time: Duration) -> IpcError {
    let deadline = Instant::now() + time;
    loop {
        if let Err(err) = helper.check() {
            return err;
        }
        assert!(Instant::now() < deadline, "the helper still runs");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn frames_and_records_go_back_and_forth_and_the_helper_leaves_when_told() {
    let (mut helper, mut reader) = probe("echo").spawn_reading().unwrap();
    let mut record = Vec::new();
    for seq in 0..200u32 {
        let payload = vec![(seq % 251) as u8; (seq as usize * 7) % 900];
        helper.send(REQUEST, seq, &payload).unwrap();
        let reply = helper.recv(Duration::from_secs(20)).unwrap();
        assert_eq!((reply.kind, reply.seq), (REPLY, seq));
        assert_eq!(reply.payload, payload);
        // The record was written before the reply was sent.
        assert!(reader.try_read(&mut record).unwrap());
        assert_eq!(record, payload);
    }
    assert!(!reader.try_read(&mut record).unwrap());
    let pid = helper.pid();
    assert_eq!(helper.shutdown(), Some(0));
    assert!(gone_within(pid, Duration::from_secs(10)));
}

#[test]
fn the_parent_writes_the_ring_when_the_helper_is_the_reader() {
    let (mut helper, mut writer) = probe("echo").spawn_writing().unwrap();
    for i in 0..50u8 {
        let mut attempt = 0;
        while !writer.try_write(&[&[i; 100]]).unwrap() {
            pause(attempt);
            attempt += 1;
        }
    }
    for i in 0..50u8 {
        let reply = helper.recv(Duration::from_secs(20)).unwrap();
        assert_eq!(reply.payload, [i; 100]);
    }
    assert_eq!(helper.shutdown(), Some(0));
}

#[test]
fn an_unknown_request_is_answered_with_a_fault() {
    let (mut helper, _reader) = probe("echo").spawn_reading().unwrap();
    helper.send(kind::APP + 77, 5, b"?").unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!((reply.kind, reply.seq), (kind::FAULT, 5));
    let fault = takt_ipc::message::Fault::parse(&reply.payload).unwrap();
    assert_eq!((fault.code, fault.text.as_str()), (1, "unknown request"));
}

#[test]
fn a_helper_that_hangs_is_ended_by_the_watchdog() {
    let limit = Duration::from_millis(500);
    let (helper, _reader) = probe("hang")
        .limits(watched(limit))
        .spawn_reading()
        .unwrap();
    let pid = helper.pid();
    let started = Instant::now();
    assert_eq!(
        end_of(&helper, Duration::from_secs(30)),
        IpcError::Timeout("heartbeat")
    );
    // Not before the limit, and the process is really gone.
    assert!(started.elapsed() >= limit);
    assert!(gone_within(pid, Duration::from_secs(10)));
}

#[test]
fn a_helper_that_is_slow_to_start_is_not_taken_for_hung() {
    // Four seconds until its hello, against a heartbeat limit of three: the time a program needs to
    // start counts against the handshake, not against the watchdog.
    let limits = watched(Duration::from_secs(3));
    let (mut helper, _reader) = probe("slow").limits(limits).spawn_reading().unwrap();
    helper.send(REQUEST, 1, b"there?").unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!(reply.payload, b"there?");
    assert_eq!(helper.check(), Ok(()));
    assert_eq!(helper.shutdown(), Some(0));
}

#[test]
fn a_helper_that_never_answers_is_ended_at_the_deadline_of_the_call() {
    let (mut helper, _reader) = probe("deaf").spawn_reading().unwrap();
    let pid = helper.pid();
    helper.send(REQUEST, 1, b"anyone?").unwrap();
    assert_eq!(
        helper.recv(Duration::from_millis(300)),
        Err(IpcError::Timeout("answer"))
    );
    // And it stays the reason.
    assert_eq!(helper.check(), Err(IpcError::Timeout("answer")));
    assert_eq!(helper.try_recv(), Err(IpcError::Timeout("answer")));
    assert!(gone_within(pid, Duration::from_secs(10)));
}

#[test]
fn a_helper_that_floods_the_pipe_is_ended() {
    let limits = Limits {
        max_queued_frames: 16,
        ..patient()
    };
    let (helper, _reader) = probe("flood").limits(limits).spawn_reading().unwrap();
    let pid = helper.pid();
    assert_eq!(
        end_of(&helper, Duration::from_secs(30)),
        IpcError::Limit("frames nobody fetched")
    );
    assert!(gone_within(pid, Duration::from_secs(10)));
}

#[test]
fn bytes_that_are_no_frame_end_the_helper() {
    let (helper, _reader) = probe("garbage").spawn_reading().unwrap();
    let pid = helper.pid();
    assert!(matches!(
        end_of(&helper, Duration::from_secs(30)),
        IpcError::Protocol(ProtocolError::TooLarge { .. })
    ));
    assert!(gone_within(pid, Duration::from_secs(10)));
}

#[test]
fn a_program_that_is_no_helper_fails_the_handshake() {
    let err = probe("stranger").spawn_reading().unwrap_err();
    assert!(
        matches!(err, IpcError::Protocol(ProtocolError::TooLarge { .. })),
        "{err:?}"
    );
}

#[test]
fn a_helper_of_another_version_fails_the_handshake() {
    let newer = AppId {
        name: *b"PROB",
        version: 2,
    };
    let err = HelperCommand::new(env!("CARGO_BIN_EXE_takt-ipc-probe"), newer)
        .arg("echo")
        .limits(patient())
        .spawn_reading()
        .unwrap_err();
    // Whichever side notices first: the parent reads the helper's hello, or the helper refuses the
    // parent's and exits.
    assert!(
        matches!(
            err,
            IpcError::Protocol(ProtocolError::Version { theirs: 1, ours: 2 })
                | IpcError::Exited { code: Some(2), .. }
        ),
        "{err:?}"
    );
}

#[test]
fn too_much_on_stderr_ends_the_helper() {
    let limits = Limits {
        max_stderr: 64 * 1024,
        ..patient()
    };
    let (helper, _reader) = probe("stderr").limits(limits).spawn_reading().unwrap();
    assert_eq!(
        end_of(&helper, Duration::from_secs(30)),
        IpcError::Limit("bytes on stderr")
    );
}

#[test]
fn a_helper_that_dies_leaves_its_code_and_its_last_words() {
    let (mut helper, _reader) = probe("exit").spawn_reading().unwrap();
    let err = helper.recv(Duration::from_secs(20)).unwrap_err();
    let IpcError::Exited { code, stderr } = err else {
        panic!("{err:?}");
    };
    assert_eq!(code, Some(7));
    // Foreign text: the escape sequence it ended with is gone.
    assert_eq!(stderr, "takt-ipc-probe: giving up [31m");
}

/// On a busy machine the pipe of stderr is read long after the process is gone. Here a process that
/// holds the pipe makes it so every time. Not under Windows: there it would hold stdout as well, and
/// the end of the helper would only be seen when all is said. `scripts/load-test.py` shows it there.
#[cfg(unix)]
#[test]
fn the_last_words_of_a_helper_are_waited_for() {
    let limits = Limits {
        child_processes: true,
        ..patient()
    };
    let (mut helper, _reader) = probe("exit-early").limits(limits).spawn_reading().unwrap();
    assert_eq!(
        helper.recv(Duration::from_secs(20)).unwrap_err(),
        IpcError::Exited {
            code: Some(7),
            stderr: "said late".to_owned()
        }
    );
}

#[test]
fn a_program_that_does_not_exist_is_an_error_and_no_panic() {
    let err = HelperCommand::new("no-such-program-of-takt", APP)
        .spawn_reading()
        .unwrap_err();
    assert!(matches!(err, IpcError::Spawn(_)), "{err:?}");
}

#[test]
fn a_ring_that_is_no_power_of_two_is_refused_before_anything_starts() {
    let err = probe("echo")
        .ring_capacity(1000)
        .spawn_reading()
        .unwrap_err();
    assert!(matches!(err, IpcError::Protocol(ProtocolError::Ring(_))));
}

#[test]
fn a_file_reaches_the_helper_as_a_handle() {
    let path = std::env::temp_dir().join(format!("takt-ipc-test-{}.bin", std::process::id()));
    std::fs::File::create(&path)
        .unwrap()
        .write_all(b"0123456789abcdefTAIL")
        .unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let (mut helper, _reader) = probe("file").file(file).spawn_reading().unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!(reply.payload, b"0123456789abcdef");
    assert_eq!(helper.shutdown(), Some(0));
    std::fs::remove_file(&path).unwrap();
}

// The memory limit is a job object under Windows and RLIMIT_AS under Linux; macOS has no such limit.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn the_memory_limit_refuses_a_large_allocation() {
    let limits = Limits {
        memory: Some(512 << 20),
        ..patient()
    };
    let (mut helper, _reader) = probe("alloc").limits(limits).spawn_reading().unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!(
        reply.payload,
        [0],
        "1 GiB was handed out under a 512 MiB limit"
    );
    // Without the limit the same helper gets it: the refusal above was the limit.
    let (mut helper, _reader) = probe("alloc").spawn_reading().unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!(reply.payload, [1]);
}

#[cfg(not(any(windows, target_os = "linux")))]
#[test]
#[ignore = "SKIP: no memory limit for helpers on this system (macOS refuses to set RLIMIT_AS)"]
fn the_memory_limit_refuses_a_large_allocation() {}

// Only the job object of Windows takes the right to start processes away.
#[cfg(windows)]
#[test]
fn a_helper_cannot_start_a_process_of_its_own() {
    let (mut helper, _reader) = probe("spawn").spawn_reading().unwrap();
    let reply = helper.recv(Duration::from_secs(60)).unwrap();
    assert_eq!(reply.payload, [0]);
    let limits = Limits {
        child_processes: true,
        ..patient()
    };
    let (mut helper, _reader) = probe("spawn").limits(limits).spawn_reading().unwrap();
    let reply = helper.recv(Duration::from_secs(60)).unwrap();
    assert_eq!(reply.payload, [1]);
}

#[cfg(not(windows))]
#[test]
#[ignore = "SKIP: helpers are kept from starting processes under Windows only (job object)"]
fn a_helper_cannot_start_a_process_of_its_own() {}

#[test]
fn a_helper_does_not_outlive_its_parent() {
    // The probe in the middle is the parent here: it starts a helper of its own, and then it is
    // ended without any chance to clean up.
    let limits = Limits {
        child_processes: true,
        ..patient()
    };
    let (mut middle, _reader) = probe("nest").limits(limits).spawn_reading().unwrap();
    let reply = middle.recv(Duration::from_secs(60)).unwrap();
    let inner = u32::from_le_bytes(reply.payload.try_into().unwrap());
    assert!(alive(inner));
    let middle_pid = middle.pid();
    drop(middle);
    assert!(gone_within(middle_pid, Duration::from_secs(10)));
    assert!(
        gone_within(inner, Duration::from_secs(10)),
        "the helper of an ended parent still runs"
    );
}

#[test]
fn dropping_the_helper_ends_the_process() {
    let (helper, _reader) = probe("deaf").spawn_reading().unwrap();
    let pid = helper.pid();
    assert!(alive(pid));
    drop(helper);
    assert!(gone_within(pid, Duration::from_secs(10)));
}

/// A descriptor of this process that a child inherits: what a C library leaves behind when it
/// opens something without close-on-exec.
#[cfg(unix)]
mod leak {
    #![allow(unsafe_code)]

    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// A copy of a descriptor of `/dev/null` without the close-on-exec flag, at a number far above
    /// the ones a fresh process hands out by itself.
    pub fn inheritable() -> OwnedFd {
        let null = File::open("/dev/null").unwrap();
        // SAFETY: duplicates a descriptor this function owns; the kernel picks a free number.
        let raw = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 200) };
        assert_ne!(raw, -1, "no copy of the descriptor");
        // SAFETY: the copy was made above and belongs to nobody else.
        unsafe { OwnedFd::from_raw_fd(raw) }
    }
}

// What the parent holds open without close-on-exec (a C library does not always set the flag)
// must not reach a helper: it gets its pipes, its ring and the files named for it.
#[cfg(unix)]
#[test]
fn a_helper_does_not_see_a_descriptor_the_parent_left_inheritable() {
    use std::os::fd::AsRawFd;

    let leaked = leak::inheritable();
    let number = leaked.as_raw_fd().to_string();
    // The descriptor does reach a child that is started without the care of a helper.
    let reaches = Command::new("sh")
        .args(["-c", &format!("test -e /dev/fd/{number}")])
        .status()
        .unwrap()
        .success();
    assert!(
        reaches,
        "the descriptor is not inheritable: the test proves nothing"
    );

    let (mut helper, _reader) = probe("fd").arg(&number).spawn_reading().unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!(reply.payload, [0], "the helper sees descriptor {number}");
    assert_eq!(helper.shutdown(), Some(0));
    drop(leaked);
}

#[cfg(not(unix))]
#[test]
#[ignore = "SKIP: descriptors without close-on-exec are a matter of Unix"]
fn a_helper_does_not_see_a_descriptor_the_parent_left_inheritable() {}

/// A handle of this process that a child inherits when it is started without a list of handles:
/// what a library leaves behind, or another thread in the moment of its own start.
#[cfg(windows)]
mod leak {
    #![allow(unsafe_code)]

    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };

    /// Makes the handle of `file` inheritable and says whether the system agrees that it is.
    pub fn inheritable(file: &File) -> bool {
        let mut flags = 0u32;
        // SAFETY: a live handle for the length of the borrow; the first call changes one flag,
        // the second writes the flags to a valid place.
        unsafe {
            SetHandleInformation(
                file.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ) != 0
                && GetHandleInformation(file.as_raw_handle(), &raw mut flags) != 0
                && flags & HANDLE_FLAG_INHERIT != 0
        }
    }
}

// The standard library starts a child with every handle that is inheritable at that moment. A
// helper gets the handles on its list: its pipes, its ring and the files named for it. Here the
// helper is told the number of a handle that is not on the list, as if it had guessed it.
#[cfg(windows)]
#[test]
fn a_helper_does_not_see_a_handle_the_parent_left_inheritable() {
    use std::os::windows::io::AsRawHandle;

    let path = std::env::temp_dir().join(format!("takt-ipc-leak-{}.bin", std::process::id()));
    std::fs::write(&path, b"0123456789abcdefTAIL").unwrap();
    let leaked = std::fs::File::open(&path).unwrap();
    assert!(
        leak::inheritable(&leaked),
        "the handle is not inheritable: the test proves nothing"
    );
    let number = leaked.as_raw_handle().addr();

    let (mut helper, _reader) = probe("file")
        .arg(format!("--takt-ipc-file={number}"))
        .spawn_reading()
        .unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_ne!(
        reply.payload, b"0123456789abcdef",
        "the helper read the file behind handle {number}"
    );
    assert_eq!(helper.shutdown(), Some(0));
    drop(leaked);
    std::fs::remove_file(&path).unwrap();
}

#[cfg(not(windows))]
#[test]
#[ignore = "SKIP: a list of the handles a child inherits is a matter of Windows"]
fn a_helper_does_not_see_a_handle_the_parent_left_inheritable() {}

/// What the probe in mode `escape` could do: read a file of the user, create one, make a socket,
/// start a process, reopen the file it holds by a path (Unix), change the mode of the file.
fn escapes(sandbox: bool) -> (Vec<u8>, Option<Confinement>, bool) {
    let path = std::env::temp_dir().join(format!(
        "takt-ipc-escape-{}-{sandbox}.bin",
        std::process::id()
    ));
    std::fs::write(&path, b"a file of the user").unwrap();
    let mut made = path.clone().into_os_string();
    made.push(".made");
    let limits = Limits {
        child_processes: true,
        sandbox,
        ..patient()
    };
    let held = std::fs::File::open(&path).unwrap();
    let (mut helper, _reader) = probe("escape")
        .arg(&path)
        .file(held)
        .limits(limits)
        .spawn_reading()
        .unwrap();
    let reply = helper.recv(Duration::from_secs(60)).unwrap();
    let confinement = helper.confinement();
    assert_eq!(helper.shutdown(), Some(0));
    let was_made = std::path::Path::new(&made).exists();
    let _ = std::fs::remove_file(&made);
    std::fs::remove_file(&path).unwrap();
    (reply.payload, confinement, was_made)
}

// The control: a helper that was not asked to confine itself can do all of it, so the refusals
// of the test below are the sandbox and not the machine.
#[test]
fn a_helper_that_is_not_confined_reaches_files_sockets_and_programs() {
    let (report, confinement, was_made) = escapes(false);
    assert_eq!(report[..4], [1, 1, 1, 1]);
    // Windows has no directory of the descriptors of a process.
    assert_eq!(report[4], u8::from(cfg!(unix)), "reopen the file it holds");
    assert_eq!(report[5], 1, "change the mode");
    assert!(was_made);
    assert_eq!(confinement, None, "nobody asked");
}

#[cfg(target_os = "linux")]
#[test]
fn a_confined_helper_reaches_no_file_no_socket_and_no_program() {
    let (report, confinement, was_made) = escapes(true);
    let held = confinement.expect("the helper was asked");
    println!("confinement on this kernel: {held}");
    // seccomp is in every kernel a current distribution ships; Landlock may be switched off.
    assert!(held.has(Confinement::NO_NEW_PRIVS), "{held}");
    assert!(held.has(Confinement::SECCOMP), "{held}");
    assert_eq!(
        report,
        [0, 0, 0, 0, 0, 0],
        "read, create, socket, start, reopen, change the mode under {held}"
    );
    assert!(!was_made);
}

// Windows: the token of the helper opens nothing by a name, its integrity level is low, and the
// thread gave up the token it borrowed for its start (with it, the file would open). A process
// cannot be started although the job would let it (`child_processes`): the program does not
// open. The socket library does not start.
//
// macOS: the sandbox profile refuses each of them.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_confined_helper_reaches_no_file_no_socket_and_no_program() {
    let (report, confinement, was_made) = escapes(true);
    let held = confinement.expect("the helper was asked");
    assert!(held.is_whole(), "{held}");
    assert_eq!(
        report,
        [0, 0, 0, 0, 0, 0],
        "read, create, socket, start, reopen, change the mode under {held}"
    );
    assert!(!was_made);
}

// What a confined helper was handed, it still reads: the token decides what opens, not what is
// open.
#[test]
fn a_confined_helper_still_reads_the_file_it_was_handed() {
    let path = std::env::temp_dir().join(format!("takt-ipc-held-{}.bin", std::process::id()));
    std::fs::write(&path, b"0123456789abcdefTAIL").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let limits = Limits {
        sandbox: true,
        ..patient()
    };
    let (mut helper, _reader) = probe("file")
        .file(file)
        .limits(limits)
        .spawn_reading()
        .unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!(reply.payload, b"0123456789abcdef");
    assert_eq!(helper.shutdown(), Some(0));
    std::fs::remove_file(&path).unwrap();
}

// The reason a system gives for refusing the confinement reaches the parent, tamed like all
// foreign text, and what holds is still told apart from it.
#[test]
fn a_helper_that_could_not_confine_itself_says_why() {
    let limits = Limits {
        sandbox: true,
        ..patient()
    };
    let (helper, _reader) = probe("refused").limits(limits).spawn_reading().unwrap();
    assert_eq!(helper.confinement(), Some(Confinement::NONE));
    assert_eq!(
        helper.confinement_refused(),
        Some("the system said no [31m")
    );
}

// A helper that cannot be confined is not started without: the error names the confinement.
// Here the program does not exist, which is found after the tokens were made.
#[test]
fn a_confined_start_that_fails_is_an_error_and_starts_nothing() {
    let limits = Limits {
        sandbox: true,
        ..patient()
    };
    let missing = std::env::temp_dir().join("takt-ipc-no-such-helper");
    let result = HelperCommand::new(missing, APP)
        .limits(limits)
        .spawn_reading();
    assert!(result.is_err());
}

// Where this crate has no way yet, a helper that is asked says that nothing holds: the request
// is never answered by silence.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn a_helper_says_that_nothing_holds_where_there_is_no_way_yet() {
    let (report, confinement, _was_made) = escapes(true);
    assert_eq!(confinement, Some(Confinement::NONE));
    assert_eq!(report[..4], [1, 1, 1, 1]);
}

// A confined helper still does its work: frames, the ring, threads of its own, a clean end.
#[test]
fn a_confined_helper_still_talks_and_leaves_when_told() {
    let limits = Limits {
        sandbox: true,
        ..patient()
    };
    let (mut helper, mut reader) = probe("echo").limits(limits).spawn_reading().unwrap();
    assert!(helper.confinement().is_some());
    helper.send(REQUEST, 7, b"still here").unwrap();
    let reply = helper.recv(Duration::from_secs(20)).unwrap();
    assert_eq!((reply.kind, reply.seq), (REPLY, 7));
    assert_eq!(reply.payload, b"still here");
    // The record was written before the reply was sent.
    let mut record = Vec::new();
    assert!(reader.try_read(&mut record).unwrap());
    assert_eq!(record, b"still here");
    assert_eq!(helper.shutdown(), Some(0));
}
