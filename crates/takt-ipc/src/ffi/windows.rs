// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Windows: the start of a helper (suspended, with the list of the handles it inherits), and the
//! job that ends the child with its parent.
#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr;

use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, GetTokenInformation,
    SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_GROUPS,
    TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER, TokenGroups, TokenUser, WinNullSid,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`: the handles a new process inherits, and no other.
const ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

/// For [`Process::exited`]: wait until the process is gone.
pub(crate) const FOREVER: u32 = u32::MAX;

/// Turns the message windows of the system for a failing start off for this process and every
/// process it starts from now on (a missing DLL, a crash): they would wait for a click nobody
/// makes. Returns the mode that was set before, for [`restore_error_mode`].
pub(crate) fn quiet_error_mode() -> u32 {
    // SAFETY: the call changes a setting of this process and has no other effect.
    let before = unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    // SAFETY: as above; the bits that were set before stay set.
    unsafe { SetErrorMode(before | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    before
}

/// Puts the error mode of this process back to `mode`.
pub(crate) fn restore_error_mode(mode: u32) {
    // SAFETY: the call changes a setting of this process and has no other effect.
    unsafe { SetErrorMode(mode) };
}

/// Lets child processes started from now on inherit `handle`, or stops that.
pub(crate) fn set_inheritable(handle: &impl AsRawHandle, inherit: bool) -> io::Result<()> {
    let flags = if inherit { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: `handle` is a live handle for the length of the borrow; the call changes one flag.
    let ok = unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, flags) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A job for one helper: when the last handle to the job closes (this process ends, however), the
/// system ends the helper. `memory` limits the memory the helper may commit; without
/// `child_processes` it cannot start a process of its own.
pub(crate) fn job(memory: Option<u64>, child_processes: bool) -> io::Result<OwnedHandle> {
    // SAFETY: no security attributes, no name: neither pointer is read.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a handle this call just created and nobody else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: the structure is plain data for which all zeroes means "no limit".
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if !child_processes {
        info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        info.BasicLimitInformation.ActiveProcessLimit = 1;
    }
    if let Some(bytes) = memory {
        info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        info.ProcessMemoryLimit = usize::try_from(bytes).unwrap_or(usize::MAX);
    }
    let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
        .map_err(|_| io::Error::other("size of the job limits"))?;
    // SAFETY: `job` is a live job handle; `info` is the structure the class names, `size` its size,
    // and it lives across the call.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Puts a process into a job.
pub(crate) fn assign(job: &OwnedHandle, process: &impl AsRawHandle) -> io::Result<()> {
    // SAFETY: both are live handles for the length of the borrows.
    let ok = unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The file behind a handle this process inherited from its parent. Takes the handle over: `raw`
/// must be passed in once only.
pub(crate) fn adopt_file(raw: u64) -> io::Result<File> {
    let raw = usize::try_from(raw)
        .ok()
        .filter(|raw| *raw != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "handle out of range"))?;
    // SAFETY: the parent made this handle inheritable for this process and names it once on the
    // command line; the caller passes it in once, so the file is its only owner here. A number
    // that is no file handle makes the first read fail, nothing else.
    Ok(unsafe { File::from_raw_handle(ptr::without_provenance_mut(raw)) })
}

/// An anonymous pipe: the end to read from and the end to write to. Both are plain (no
/// overlapped I/O, what the standard streams of a child must be) and neither is inheritable.
pub(crate) fn pipe() -> io::Result<(File, File)> {
    let mut read = ptr::null_mut();
    let mut write = ptr::null_mut();
    // SAFETY: both pointers are valid for a write for the length of the call; without security
    // attributes the handles are not inheritable.
    let ok = unsafe { CreatePipe(&raw mut read, &raw mut write, ptr::null(), 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call just created both handles, and nobody else owns them.
    Ok(unsafe { (File::from_raw_handle(read), File::from_raw_handle(write)) })
}

/// A process this program started.
pub(crate) struct Process {
    handle: OwnedHandle,
    id: u32,
}

impl Process {
    pub(crate) const fn id(&self) -> u32 {
        self.id
    }

    /// Ends the process. Harmless when it is gone already.
    pub(crate) fn kill(&self) {
        // SAFETY: a live process handle with the right to end it (it comes from the start).
        unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) };
    }

    /// The exit code once the process is gone, waiting at most `wait_ms` for that ([`FOREVER`]:
    /// until it is).
    pub(crate) fn exited(&self, wait_ms: u32) -> io::Result<Option<i32>> {
        // SAFETY: a live process handle for the length of the call.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), wait_ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0u32;
        // SAFETY: a live process handle; `code` is valid for a write.
        let ok = unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &raw mut code) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // The code as the standard library gives it: the same bits, signed.
        Ok(Some(i32::from_ne_bytes(code.to_ne_bytes())))
    }
}

impl AsRawHandle for Process {
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.as_raw_handle()
    }
}

/// A process that exists and has not run an instruction yet. Dropping it ends the process.
pub(crate) struct Suspended {
    process: Option<Process>,
    thread: OwnedHandle,
}

impl Suspended {
    /// The process, to put it under a job before it runs.
    pub(crate) fn process(&self) -> Option<&Process> {
        self.process.as_ref()
    }

    /// Lets the process run.
    pub(crate) fn resume(mut self) -> io::Result<Process> {
        // SAFETY: the handle of the first thread of the process, from its start.
        if unsafe { ResumeThread(self.thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        self.process
            .take()
            .ok_or_else(|| io::Error::other("the process was taken before"))
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            process.kill();
            let _ = process.exited(FOREVER);
        }
    }
}

/// How many [`Token`]s are open in this process.
static OPEN_TOKENS: AtomicUsize = AtomicUsize::new(0);

/// A handle to an access token. Counted, so that a test can say that a start leaves none open:
/// a token that stays open in this process is one more thing that could reach a helper.
pub(crate) struct Token(OwnedHandle);

impl Token {
    /// Takes over `raw`, a token handle nobody else owns.
    fn own(raw: HANDLE) -> Self {
        OPEN_TOKENS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller hands over a handle it just got from the system and owns alone.
        Self(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        OPEN_TOKENS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// `SE_GROUP_INTEGRITY`: the group is the integrity level of the token, not a group to deny.
const GROUP_INTEGRITY: u32 = 0x0000_0020;
/// `SE_GROUP_LOGON_ID`: the group is the logon session.
const GROUP_LOGON_ID: u32 = 0xC000_0000;

/// One piece of information about `token`, in a buffer aligned for the structure it holds.
fn token_information(token: &Token, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut size = 0u32;
    // SAFETY: without a buffer the call only writes the size it needs.
    unsafe { GetTokenInformation(token.raw(), class, ptr::null_mut(), 0, &raw mut size) };
    let words = usize::try_from(size)
        .map_err(|_| io::Error::other("size of the token information"))?
        .div_ceil(size_of::<u64>())
        .max(1);
    let mut buffer = vec![0u64; words];
    // SAFETY: `buffer` holds at least `size` bytes, valid for a write; `token` is a live token
    // that may be queried.
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            class,
            buffer.as_mut_ptr().cast(),
            size,
            &raw mut size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

/// The token of this process, to make restricted ones from.
fn own_token() -> io::Result<Token> {
    let mut raw = ptr::null_mut();
    // SAFETY: the pseudo handle of this process is always valid; `raw` is valid for a write.
    let ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
            &raw mut raw,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Token::own(raw))
}

/// The token a confined helper runs with: the one of this process with every privilege but the
/// one to pass through directories taken away, the user and every group good for refusals only,
/// and one restricting identity that owns nothing (the null SID). The system grants such a token
/// what both its ordinary identities and its restricting ones are granted, so nothing that is
/// opened by a name opens: no file, no key of the registry, no named object.
// Used by the start of a helper from the next step on (the token to borrow comes with it).
#[allow(dead_code)]
pub(crate) fn locked_token() -> io::Result<Token> {
    let own = own_token()?;
    let groups = token_information(&own, TokenGroups)?;
    let user = token_information(&own, TokenUser)?;
    // SAFETY: the system wrote a `TOKEN_GROUPS` to the start of the buffer, which is aligned for
    // it; the array behind it has `GroupCount` entries and lies in the same buffer.
    let groups = unsafe {
        let head = groups.as_ptr().cast::<TOKEN_GROUPS>();
        std::slice::from_raw_parts(
            (&raw const (*head).Groups).cast::<SID_AND_ATTRIBUTES>(),
            (*head).GroupCount as usize,
        )
    };
    // SAFETY: the system wrote a `TOKEN_USER` to the start of the buffer, which is aligned for it.
    let user = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User };
    let deny: Vec<SID_AND_ATTRIBUTES> = groups
        .iter()
        // The integrity level cannot be denied, and the logon session is what the desktop and
        // the window station of the user are granted to.
        .filter(|group| group.Attributes & (GROUP_INTEGRITY | GROUP_LOGON_ID) == 0)
        .chain(std::iter::once(&user))
        .map(|entry| SID_AND_ATTRIBUTES {
            Sid: entry.Sid,
            Attributes: 0,
        })
        .collect();
    // Large enough for any SID (`SECURITY_MAX_SID_SIZE` is 68 bytes), aligned.
    let mut null_sid = [0u32; 17];
    let mut null_len =
        u32::try_from(size_of_val(&null_sid)).map_err(|_| io::Error::other("size of a SID"))?;
    // SAFETY: the buffer is `null_len` bytes, valid for a write; no domain SID is needed.
    let ok = unsafe {
        CreateWellKnownSid(
            WinNullSid,
            ptr::null_mut(),
            null_sid.as_mut_ptr().cast(),
            &raw mut null_len,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let restricting = [SID_AND_ATTRIBUTES {
        Sid: null_sid.as_mut_ptr().cast(),
        Attributes: 0,
    }];
    let deny_count =
        u32::try_from(deny.len()).map_err(|_| io::Error::other("groups of the token"))?;
    let mut raw = ptr::null_mut();
    // SAFETY: `own` is a live token that may be duplicated; `deny` and `restricting` are arrays
    // of the lengths given whose SIDs live in `groups`, `user` and `null_sid` across the call;
    // no privilege is named (the flag takes them all); `raw` is valid for a write.
    let ok = unsafe {
        CreateRestrictedToken(
            own.raw(),
            DISABLE_MAX_PRIVILEGE,
            deny_count,
            deny.as_ptr(),
            0,
            ptr::null(),
            1,
            restricting.as_ptr(),
            &raw mut raw,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Token::own(raw))
}

fn nul_free(text: &OsStr) -> io::Result<()> {
    if text.encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a NUL in the program or an argument",
        ));
    }
    Ok(())
}

/// Appends one argument the way the C runtime of the child takes it apart again (the rules of
/// `CommandLineToArgvW`, as the standard library applies them): quotes around an empty argument
/// or one with a blank, a backslash before every quote, and the backslashes before a quote
/// doubled.
fn append_argument(line: &mut Vec<u16>, argument: &OsStr, always_quote: bool) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let quote = always_quote
        || argument.is_empty()
        || argument
            .encode_wide()
            .any(|unit| unit == u16::from(b' ') || unit == u16::from(b'\t'));
    if quote {
        line.push(QUOTE);
    }
    let mut backslashes = 0usize;
    for unit in argument.encode_wide() {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // The backslashes before it would escape it: double them, and one for the quote.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if quote {
        // Those at the end would escape the closing quote.
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
}

/// The command line of a child: the program, always in quotes, and its arguments. Ends in a NUL.
fn command_line(program: &Path, arguments: &[OsString]) -> io::Result<Vec<u16>> {
    nul_free(program.as_os_str())?;
    if program
        .as_os_str()
        .encode_wide()
        .any(|u| u == u16::from(b'"'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a quote in the name of the program",
        ));
    }
    let mut line = Vec::new();
    append_argument(&mut line, program.as_os_str(), true);
    for argument in arguments {
        nul_free(argument)?;
        line.push(u16::from(b' '));
        append_argument(&mut line, argument, false);
    }
    line.push(0);
    Ok(line)
}

/// The file the system starts, when `program` names one by a path: that path, with `.exe` where
/// it has no extension. A bare name is left to the search of the system (`None`).
fn application(program: &Path) -> Option<Vec<u16>> {
    let has_directory = program
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty());
    if !has_directory {
        return None;
    }
    let mut name: Vec<u16> = program.as_os_str().encode_wide().collect();
    if program.extension().is_none() {
        name.extend(".exe".encode_utf16());
    }
    name.push(0);
    Some(name)
}

/// Starts `program` suspended, without a console window. It gets `stdio` as its standard input,
/// output and error and inherits those and `more`, and no other handle of this process, however
/// inheritable. Every handle named must be inheritable and named once. With `token` the process
/// runs as that token says and not as this process does.
pub(crate) fn start_suspended(
    program: &Path,
    arguments: &[OsString],
    stdio: [RawHandle; 3],
    more: &[RawHandle],
    token: Option<&Token>,
) -> io::Result<Suspended> {
    let application = application(program);
    let mut line = command_line(program, arguments)?;
    let mut handles = stdio.to_vec();
    handles.extend_from_slice(more);

    let mut size = 0usize;
    // SAFETY: without a buffer the call only writes the size one attribute needs.
    unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &raw mut size) };
    // Words, so that the buffer is aligned for whatever the system keeps in it.
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>()).max(1)];
    let list = buffer.as_mut_ptr().cast();
    // SAFETY: `buffer` is at least `size` bytes, which the call above asked for, and outlives the
    // list.
    if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &raw mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let started = (|| {
        // SAFETY: `list` was initialised above; `handles` is an array of live handles that
        // outlives the list (the system keeps the pointer, not a copy).
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                ATTRIBUTE_HANDLE_LIST,
                handles.as_ptr().cast(),
                size_of_val(handles.as_slice()),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: plain data for which all zeroes means "not set".
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>())
            .map_err(|_| io::Error::other("size of the startup information"))?;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = stdio[0];
        startup.StartupInfo.hStdOutput = stdio[1];
        startup.StartupInfo.hStdError = stdio[2];
        startup.lpAttributeList = list;
        // SAFETY: plain data the call fills in.
        let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let name = application
            .as_ref()
            .map_or(ptr::null(), |name| name.as_ptr());
        let flags = CREATE_NO_WINDOW
            | CREATE_SUSPENDED
            | CREATE_UNICODE_ENVIRONMENT
            | EXTENDED_STARTUPINFO_PRESENT;
        // SAFETY: for both calls: `name` (when given) and `line` end in a NUL and live across the
        // call, `line` is writable as the call demands; `startup` is the extended structure the
        // flag announces, with a live attribute list; environment and directory are those of
        // this process (null); `token` is a live primary token made from the one of this
        // process, which needs no privilege to start a process with.
        let ok = unsafe {
            match token {
                Some(token) => CreateProcessAsUserW(
                    token.raw(),
                    name,
                    line.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    1,
                    flags,
                    ptr::null(),
                    ptr::null(),
                    (&raw const startup).cast(),
                    &raw mut information,
                ),
                None => CreateProcessW(
                    name,
                    line.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    1,
                    flags,
                    ptr::null(),
                    ptr::null(),
                    (&raw const startup).cast(),
                    &raw mut information,
                ),
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so both are fresh handles this function owns.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(information.hProcess),
                OwnedHandle::from_raw_handle(information.hThread),
            )
        };
        Ok(Suspended {
            process: Some(Process {
                handle: process,
                id: information.dwProcessId,
            }),
            thread,
        })
    })();
    // SAFETY: the list was initialised above and is not used after this.
    unsafe { DeleteProcThreadAttributeList(list) };
    started
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(program: &str, arguments: &[&str]) -> String {
        let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        let line = command_line(Path::new(program), &arguments).unwrap_or_default();
        String::from_utf16_lossy(&line[..line.len().saturating_sub(1)])
    }

    /// The cases of the standard library's own test of this rule, and the ends of it.
    #[test]
    fn a_command_line_comes_apart_into_the_same_arguments() {
        assert_eq!(
            line("prog", &["aaa", "bbb", "ccc"]),
            r#""prog" aaa bbb ccc"#
        );
        assert_eq!(
            line(r"C:\Program Files\blah\blah.exe", &["aaa"]),
            r#""C:\Program Files\blah\blah.exe" aaa"#
        );
        assert_eq!(line("echo", &["a b c"]), r#""echo" "a b c""#);
        assert_eq!(
            line("echo", &[r#"" \" \"#, r"\"]),
            r#""echo" "\" \\\" \\" \"#
        );
        assert_eq!(line("echo", &[""]), r#""echo" """#);
        assert_eq!(line("echo", &[r"a\b", r"c d\"]), r#""echo" a\b "c d\\""#);
        assert_eq!(
            line("echo", &[r#"a"b"#, "t\tab"]),
            "\"echo\" a\\\"b \"t\tab\""
        );
        assert_eq!(line("\u{e9}cho", &["\u{20ac}"]), "\"\u{e9}cho\" \u{20ac}");
    }

    /// The token of a confined helper is a restricted one, a process starts with it, and neither
    /// a start that fails nor one that works leaves a token open in this process.
    #[test]
    fn a_start_with_the_locked_token_leaves_no_token_open() {
        use windows_sys::Win32::Security::IsTokenRestricted;

        let before = OPEN_TOKENS.load(Ordering::Relaxed);
        {
            let token = locked_token().unwrap();
            // SAFETY: a live token that may be queried.
            assert_ne!(unsafe { IsTokenRestricted(token.raw()) }, 0);
            assert_eq!(OPEN_TOKENS.load(Ordering::Relaxed), before + 1);

            let (stdin, _stdin_ours) = pipe().unwrap();
            let (_stdout_ours, stdout) = pipe().unwrap();
            let (_stderr_ours, stderr) = pipe().unwrap();
            let theirs = [&stdin, &stdout, &stderr];
            for handle in theirs {
                set_inheritable(handle, true).unwrap();
            }
            let stdio = theirs.map(AsRawHandle::as_raw_handle);
            let missing = Path::new(r"C:\takt-ipc\no such program.exe");
            assert!(start_suspended(missing, &[], stdio, &[], Some(&token)).is_err());
            // This test program, which never runs an instruction: dropping it ends it.
            let me = std::env::current_exe().unwrap();
            let suspended = start_suspended(&me, &[], stdio, &[], Some(&token)).unwrap();
            assert!(suspended.process().is_some());
        }
        assert_eq!(OPEN_TOKENS.load(Ordering::Relaxed), before);
    }

    #[test]
    fn a_nul_or_a_quoted_program_is_refused() {
        assert!(command_line(Path::new("a\"b"), &[]).is_err());
        assert!(command_line(Path::new("a\0b"), &[]).is_err());
        assert!(command_line(Path::new("a"), &[OsString::from("b\0c")]).is_err());
    }

    #[test]
    fn a_program_named_by_a_path_is_that_file() {
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
        assert_eq!(application(Path::new("helper.exe")), None);
        assert_eq!(application(Path::new("helper")), None);
        assert_eq!(
            application(Path::new(r"C:\dir\helper.exe")),
            Some(wide(r"C:\dir\helper.exe"))
        );
        assert_eq!(
            application(Path::new(r"dir\helper")),
            Some(wide(r"dir\helper.exe"))
        );
    }
}
