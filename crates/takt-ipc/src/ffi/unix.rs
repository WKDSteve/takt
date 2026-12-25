// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Unix: descriptors a child keeps across `exec`, and the limit on its address space.
#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Makes the child of `command` keep the descriptors `keep` and no other besides its three
/// pipes, and, under Linux, limits its address space to `memory` bytes.
///
/// std opens everything close-on-exec, but a C library in this process (libmpv, a driver) does
/// not always: what it left open without the flag would reach every helper. So the child marks
/// every descriptor from 3 on before it becomes the helper, and takes the mark off the ones it
/// is to keep.
///
/// The descriptors must stay open in this process until the child is started.
pub(crate) fn prepare(command: &mut Command, keep: Vec<RawFd>, memory: Option<u64>) {
    let hook = move || -> io::Result<()> {
        close_others_on_exec();
        for fd in &keep {
            // SAFETY: an async-signal-safe call on a descriptor number; a number that is not open
            // fails with EBADF, which ends the start of the child with that error.
            if unsafe { libc::fcntl(*fd, libc::F_SETFD, 0) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        limit_address_space(memory)
    };
    // SAFETY: the hook runs in the forked child before `exec`. It only makes system calls that
    // touch nothing but the descriptor table and the limits of the child (`close_range`, `fcntl`,
    // `getrlimit`, `setrlimit`), reads a vector that was built before the fork, and does not
    // allocate: `last_os_error` stores the number of the error only.
    unsafe {
        command.pre_exec(hook);
    }
}

/// The highest descriptor number looked at where the system has no call for "all from here on":
/// a limit of open files above it (or none at all) is not walked to its end.
const SWEEP_LIMIT: RawFd = 65_536;

/// Marks every descriptor from 3 on close-on-exec. Runs in the forked child; what fails is left
/// as it was (a number that is not open, a system that knows none of the calls).
fn close_others_on_exec() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a system call that takes three integers and touches the descriptor table of
        // this process only. Linux 5.11 and later; an older kernel answers ENOSYS or EINVAL.
        let done = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if done == 0 {
            return;
        }
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a system call that fills a structure that lives across it.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0;
    let top = if known {
        RawFd::try_from(limit.rlim_cur).map_or(SWEEP_LIMIT, |top| top.min(SWEEP_LIMIT))
    } else {
        SWEEP_LIMIT
    };
    for fd in 3..top {
        // SAFETY: calls on a descriptor number; one that is not open fails with EBADF.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn limit_address_space(memory: Option<u64>) -> io::Result<()> {
    let Some(bytes) = memory else {
        return Ok(());
    };
    let limit = libc::rlimit {
        rlim_cur: bytes as libc::rlim_t,
        rlim_max: bytes as libc::rlim_t,
    };
    // SAFETY: an async-signal-safe call with a pointer to a structure that lives across it.
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// No limit elsewhere: macOS refuses to set `RLIMIT_AS` (`EINVAL`, measured on macOS 26.7).
#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
fn limit_address_space(_memory: Option<u64>) -> io::Result<()> {
    Ok(())
}

/// The file behind a descriptor this process inherited from its parent. Takes the descriptor over:
/// `raw` must be passed in once only.
pub(crate) fn adopt_file(raw: u64) -> io::Result<File> {
    let raw = RawFd::try_from(raw)
        .ok()
        .filter(|fd| *fd > 2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "descriptor out of range"))?;
    // SAFETY: the parent left this descriptor open for this process and names it once on the
    // command line; the caller passes it in once, so the file is its only owner here. A number
    // that is not open makes the first read fail, nothing else.
    Ok(unsafe { File::from_raw_fd(raw) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    /// Whether a shell started from here sees the descriptors `open` and none of `closed`.
    /// (`/dev/fd` lists the descriptors of the process that looks, here the shell.)
    fn child_sees(prepared: Option<Vec<RawFd>>, open: &[RawFd], closed: &[RawFd]) -> bool {
        let mut script = String::from("true");
        for fd in open {
            script.push_str(&format!(" && test -e /dev/fd/{fd}"));
        }
        for fd in closed {
            script.push_str(&format!(" && ! test -e /dev/fd/{fd}"));
        }
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        if let Some(keep) = prepared {
            prepare(&mut command, keep, None);
        }
        command.status().unwrap().success()
    }

    /// A descriptor some C library of the parent opened without close-on-exec does not reach a
    /// helper; the ones named for it do.
    #[test]
    fn a_child_keeps_the_descriptors_named_for_it_and_no_other() {
        let leaked = File::open("/dev/null").unwrap();
        // SAFETY: takes the close-on-exec flag off a descriptor this test owns.
        let cleared = unsafe { libc::fcntl(leaked.as_raw_fd(), libc::F_SETFD, 0) };
        assert_ne!(cleared, -1);
        let kept = File::open("/dev/null").unwrap();
        let (leaked, kept) = (leaked.as_raw_fd(), kept.as_raw_fd());

        // Any other child of this process gets the leaked one: the check below can see it.
        assert!(child_sees(None, &[leaked], &[kept]));
        // A helper gets what was named for it and nothing else.
        assert!(child_sees(Some(vec![kept]), &[kept], &[leaked]));
        assert!(child_sees(Some(Vec::new()), &[], &[kept, leaked]));
    }
}
