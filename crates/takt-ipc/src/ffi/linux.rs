// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Linux: what a helper gives up before it reads its first foreign byte.
//!
//! Three layers, each on its own, each reported:
//!
//! * `no_new_privs`: nothing this process starts can gain rights (a precondition of the other two
//!   for a process without privileges).
//! * Landlock without a single rule: no path of the file system can be opened, created, removed
//!   or executed; from ABI 4 on no TCP socket can be bound or connected, from ABI 6 on no signal
//!   and no abstract Unix socket leaves the process. Descriptors that are open already stay
//!   usable: that is how the helper keeps its pipes, its ring and the file it was handed.
//! * A seccomp filter that answers the system calls a helper has no business with by an error
//!   instead of running them: opening by path, sockets, starting programs and processes, reading
//!   other processes, `io_uring`, new anonymous files and the calls that change the file system.
//!   It is a list of what is refused, not of what is allowed: FFmpeg, its threads and the C
//!   library use far more calls than this crate can name with confidence. A refused call fails
//!   with `EPERM` (`ENOSYS` for `clone3`, so the C library falls back to `clone`, whose flags the
//!   filter can read); a call made in another architecture's numbering ends the process.
//!
//! A kernel or a container that lacks a layer leaves it out; the caller reports which ones hold.
#![allow(unsafe_code)]

use crate::message::Confinement;

/// `struct landlock_ruleset_attr`, as large as ABI 6 knows it. Older kernels are handed a shorter
/// prefix of it.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `LANDLOCK_CREATE_RULESET_VERSION`: ask for the ABI instead of a ruleset.
const LANDLOCK_VERSION: libc::c_uint = 1;
/// Every right of ABI 1 (`EXECUTE` to `MAKE_SYM`).
const FS_V1: u64 = (1 << 13) - 1;
/// `LANDLOCK_ACCESS_FS_REFER`, ABI 2.
const FS_REFER: u64 = 1 << 13;
/// `LANDLOCK_ACCESS_FS_TRUNCATE`, ABI 3.
const FS_TRUNCATE: u64 = 1 << 14;
/// `LANDLOCK_ACCESS_FS_IOCTL_DEV`, ABI 5.
const FS_IOCTL_DEV: u64 = 1 << 15;
/// `LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP`, ABI 4.
const NET_TCP: u64 = 0b11;
/// `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET | LANDLOCK_SCOPE_SIGNAL`, ABI 6.
const SCOPE_ALL: u64 = 0b11;

/// Gives up what a helper does not need. Call it while the process has one thread: Landlock
/// binds the calling thread and the ones it starts.
pub(crate) fn confine() -> Confinement {
    let mut held = Confinement::NONE;
    // SAFETY: a system call with integer arguments that changes a flag of this process.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0 {
        held = held.with(Confinement::NO_NEW_PRIVS);
    }
    if landlock() {
        held = held.with(Confinement::LANDLOCK);
    }
    if seccomp() {
        held = held.with(Confinement::SECCOMP);
    }
    held
}

/// Whether a Landlock domain without rules now binds this thread.
fn landlock() -> bool {
    // SAFETY: a system call with a null pointer and a zero size, which this flag asks for; it
    // answers the ABI of the kernel or fails (no Landlock in the kernel, or switched off).
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_VERSION,
        )
    };
    if abi < 1 {
        return false;
    }
    let mut attr = RulesetAttr {
        handled_access_fs: FS_V1,
        handled_access_net: 0,
        scoped: 0,
    };
    // How much of the structure this kernel knows.
    let mut size = 8usize;
    if abi >= 2 {
        attr.handled_access_fs |= FS_REFER;
    }
    if abi >= 3 {
        attr.handled_access_fs |= FS_TRUNCATE;
    }
    if abi >= 4 {
        attr.handled_access_net = NET_TCP;
        size = 16;
    }
    if abi >= 5 {
        attr.handled_access_fs |= FS_IOCTL_DEV;
    }
    if abi >= 6 {
        attr.scoped = SCOPE_ALL;
        size = 24;
    }
    // SAFETY: a system call that reads `size` bytes of a structure that lives across it and is
    // at least that large.
    let ruleset = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size,
            0 as libc::c_uint,
        )
    };
    let Ok(ruleset) = libc::c_int::try_from(ruleset) else {
        return false;
    };
    if ruleset < 0 {
        return false;
    }
    // SAFETY: system calls on the descriptor that was just made; it is closed once here.
    unsafe {
        let bound = libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0 as libc::c_uint);
        libc::close(ruleset);
        bound == 0
    }
}

/// `BPF_LD | BPF_W | BPF_ABS`: load a word of `struct seccomp_data`.
const LOAD: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`.
const JUMP_EQ: u16 = 0x15;
/// `BPF_JMP | BPF_JGE | BPF_K`.
#[cfg(target_arch = "x86_64")]
const JUMP_GE: u16 = 0x35;
/// `BPF_JMP | BPF_JSET | BPF_K`.
const JUMP_SET: u16 = 0x45;
/// `BPF_RET | BPF_K`.
const RETURN: u16 = 0x06;

/// Offsets in `struct seccomp_data`: the number of the call, the architecture, the low word of
/// the first argument (both architectures below are little endian).
const AT_NR: u32 = 0;
const AT_ARCH: u32 = 4;
const AT_ARG0: u32 = 16;

const RET_ALLOW: u32 = 0x7fff_0000;
const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_ERRNO: u32 = 0x0005_0000;

/// `AUDIT_ARCH_*` of the architecture this was built for; `None` where the list below was not
/// written (the filter is then left out and reported as missing).
#[cfg(target_arch = "x86_64")]
const ARCH: Option<u32> = Some(0xC000_003E);
#[cfg(target_arch = "aarch64")]
const ARCH: Option<u32> = Some(0xC000_00B7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const ARCH: Option<u32> = None;

/// `CLONE_THREAD`: the flag that makes `clone` start a thread and not a process.
const CLONE_THREAD: u32 = 0x0001_0000;

/// `fchmodat2`, `setxattrat` and `removexattrat`: newer than the names of the `libc` crate this
/// builds against, and numbered alike on every architecture.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const FCHMODAT2: libc::c_long = 452;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const SETXATTRAT: libc::c_long = 463;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const REMOVEXATTRAT: libc::c_long = 466;

/// The calls that exist on both architectures and are refused.
///
/// Most of this only matters where Landlock is missing and the filter holds alone. Left out on
/// purpose, because the C library or FFmpeg may need them on a descriptor the helper holds or
/// on itself: `fchmod`, `fchown`, `ftruncate`, `fsetxattr` (a descriptor, no path),
/// `sched_setaffinity` and `sched_setscheduler` (thread pools), `prctl`, `ioctl`.
/// `utimensat` is refused although `futimens` on a descriptor goes through it: a helper has no
/// business with the times of a file.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const REFUSED: &[libc::c_long] = &[
    // Files by path.
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_open_by_handle_at,
    libc::SYS_name_to_handle_at,
    libc::SYS_unlinkat,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_mkdirat,
    libc::SYS_mknodat,
    libc::SYS_linkat,
    libc::SYS_symlinkat,
    libc::SYS_fchmodat,
    libc::SYS_fchownat,
    FCHMODAT2,
    libc::SYS_truncate,
    libc::SYS_utimensat,
    libc::SYS_setxattr,
    libc::SYS_lsetxattr,
    libc::SYS_removexattr,
    libc::SYS_lremovexattr,
    SETXATTRAT,
    REMOVEXATTRAT,
    libc::SYS_inotify_add_watch,
    libc::SYS_chroot,
    libc::SYS_pivot_root,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_open_tree,
    libc::SYS_move_mount,
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_fspick,
    libc::SYS_mount_setattr,
    libc::SYS_swapon,
    libc::SYS_swapoff,
    libc::SYS_acct,
    libc::SYS_fanotify_init,
    // The network and other ways to another process.
    libc::SYS_socket,
    libc::SYS_socketpair,
    libc::SYS_connect,
    libc::SYS_bind,
    libc::SYS_listen,
    libc::SYS_accept,
    libc::SYS_accept4,
    libc::SYS_shmget,
    libc::SYS_shmat,
    libc::SYS_shmctl,
    libc::SYS_msgget,
    libc::SYS_msgctl,
    libc::SYS_semget,
    libc::SYS_semctl,
    libc::SYS_mq_open,
    libc::SYS_mq_unlink,
    // Programs and processes.
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_kill,
    libc::SYS_tkill,
    libc::SYS_rt_sigqueueinfo,
    libc::SYS_rt_tgsigqueueinfo,
    libc::SYS_pidfd_open,
    libc::SYS_pidfd_send_signal,
    libc::SYS_pidfd_getfd,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_process_madvise,
    libc::SYS_kcmp,
    libc::SYS_setns,
    libc::SYS_unshare,
    // Kernel surface a decoder never needs.
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_memfd_create,
    libc::SYS_memfd_secret,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_keyctl,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_kexec_load,
];

/// The older calls only x86-64 still has.
#[cfg(target_arch = "x86_64")]
const REFUSED_LEGACY: &[libc::c_long] = &[
    libc::SYS_open,
    libc::SYS_creat,
    libc::SYS_unlink,
    libc::SYS_rename,
    libc::SYS_mkdir,
    libc::SYS_rmdir,
    libc::SYS_mknod,
    libc::SYS_link,
    libc::SYS_symlink,
    libc::SYS_chmod,
    libc::SYS_chown,
    libc::SYS_lchown,
    libc::SYS_utime,
    libc::SYS_utimes,
    libc::SYS_futimesat,
    libc::SYS_fork,
    libc::SYS_vfork,
];
#[cfg(target_arch = "aarch64")]
const REFUSED_LEGACY: &[libc::c_long] = &[];

const fn op(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// A system call number as the filter compares it. Every number this file names is small and
/// positive; one that is not would compare against a number no call has.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn nr(call: libc::c_long) -> u32 {
    u32::try_from(call).unwrap_or(u32::MAX)
}

/// The filter. Every refused call is two instructions ("is it this one? then answer the error"),
/// so no jump reaches further than the next instruction but one and nothing has to be counted.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn program(arch: u32, pid: u32) -> Vec<libc::sock_filter> {
    let eperm = RET_ERRNO | libc::EPERM.unsigned_abs();
    let enosys = RET_ERRNO | libc::ENOSYS.unsigned_abs();
    let mut out = vec![
        // Another architecture's numbering (a 32-bit call on x86-64) means other numbers for
        // other calls: nothing of the list below would hold.
        op(LOAD, 0, 0, AT_ARCH),
        op(JUMP_EQ, 1, 0, arch),
        op(RETURN, 0, 0, RET_KILL_PROCESS),
        op(LOAD, 0, 0, AT_NR),
    ];
    // The x32 numbering shares the architecture word and sets this bit.
    #[cfg(target_arch = "x86_64")]
    {
        out.push(op(JUMP_GE, 0, 1, 0x4000_0000));
        out.push(op(RETURN, 0, 0, RET_KILL_PROCESS));
    }
    for call in REFUSED.iter().chain(REFUSED_LEGACY) {
        out.push(op(JUMP_EQ, 0, 1, nr(*call)));
        out.push(op(RETURN, 0, 0, eperm));
    }
    // The C library tries `clone3` first; its flags lie behind a pointer the filter cannot
    // follow. "Not implemented" sends it to `clone`.
    out.push(op(JUMP_EQ, 0, 1, nr(libc::SYS_clone3)));
    out.push(op(RETURN, 0, 0, enosys));
    // `clone` for a thread, not for a process. (The accumulator is given up here; both ways out
    // of the four instructions return.)
    out.push(op(JUMP_EQ, 0, 4, nr(libc::SYS_clone)));
    out.push(op(LOAD, 0, 0, AT_ARG0));
    out.push(op(JUMP_SET, 1, 0, CLONE_THREAD));
    out.push(op(RETURN, 0, 0, eperm));
    out.push(op(RETURN, 0, 0, RET_ALLOW));
    // The limits of this process only (the C library reads and sets its own through this call
    // with 0 for "me"), never those of another one.
    out.push(op(JUMP_EQ, 0, 5, nr(libc::SYS_prlimit64)));
    out.push(op(LOAD, 0, 0, AT_ARG0));
    out.push(op(JUMP_EQ, 2, 0, 0));
    out.push(op(JUMP_EQ, 1, 0, pid));
    out.push(op(RETURN, 0, 0, eperm));
    out.push(op(RETURN, 0, 0, RET_ALLOW));
    // A signal to this process only: `abort` raises one on itself.
    out.push(op(JUMP_EQ, 0, 4, nr(libc::SYS_tgkill)));
    out.push(op(LOAD, 0, 0, AT_ARG0));
    out.push(op(JUMP_EQ, 1, 0, pid));
    out.push(op(RETURN, 0, 0, eperm));
    out.push(op(RETURN, 0, 0, RET_ALLOW));
    out.push(op(RETURN, 0, 0, RET_ALLOW));
    out
}

/// Whether the filter now binds every thread of this process.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn seccomp() -> bool {
    let Some(arch) = ARCH else {
        return false;
    };
    let mut filter = program(arch, std::process::id());
    let Ok(len) = u16::try_from(filter.len()) else {
        return false;
    };
    let prog = libc::sock_fprog {
        len,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: a system call that reads the program behind a pointer that lives across it; the
    // kernel copies and checks it. It fails without `no_new_privs` or without seccomp.
    let set = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &raw const prog,
        )
    };
    set == 0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn seccomp() -> bool {
    false
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;

    /// Every jump of the program stays inside it and the last instruction returns: the kernel
    /// would refuse the program otherwise, and the helper would run without the filter.
    #[test]
    fn the_program_is_well_formed() {
        let program = program(ARCH.unwrap(), 4711);
        assert!(program.len() < 4096);
        for (at, ins) in program.iter().enumerate() {
            if ins.code == JUMP_EQ || ins.code == JUMP_SET || ins.code == 0x35 {
                let far = at + 1 + usize::from(ins.jt.max(ins.jf));
                assert!(far < program.len(), "instruction {at} jumps out");
            }
        }
        assert_eq!(program.last().unwrap().code, RETURN);
        // Each refused call is in it once.
        for call in REFUSED.iter().chain(REFUSED_LEGACY) {
            let hits = program
                .iter()
                .filter(|ins| ins.code == JUMP_EQ && ins.k == nr(*call))
                .count();
            assert_eq!(hits, 1, "call {call}");
        }
    }
}
