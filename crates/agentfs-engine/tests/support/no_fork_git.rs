//! The `git` of the test program `tests/tree_no_fork.rs`, built only with
//! `test-util` (docs/library/engine.md, "Test builds"): never in a release.
//!
//! The test copies this binary to `<dir>/bin/git`, where every git the
//! engine starts as a holder of a volume's lease is looked up
//! (`tree_git::run_git_from`), and writes `<dir>/config`: the test's
//! datagram socket, the lease's lock file, the real git, and any `probe
//! <command> <program>` lines. Each run:
//! 1. finds whether it holds the lease (an open file of the lock's inode);
//! 2. sets `PR_SET_NO_NEW_PRIVS` and installs a seccomp filter whose every
//!    fork (`clone` without `CLONE_THREAD`, `fork`, `vfork`) notifies its
//!    listener (`SECCOMP_RET_USER_NOTIF`); `clone3` answers `ENOSYS`, so
//!    glibc's threads fall back to `clone`, which a thread may call;
//! 3. sends the test one datagram, `<pid> <parent> <held>` and its
//!    arguments, with the filter's listener (`SCM_RIGHTS`);
//! 4. `exec`s the real git (a probe's program for its command), the same
//!    process, under the filter, which every process it starts inherits.
//!
//! The test answers each notification by letting the fork go on, after it
//! has recorded who forked: a fork never fails, so the engine's path runs
//! to the end, and the test names every one.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Between a report's arguments.
const SEP: u8 = 0x1f;

fn main() {
    let error = run();
    eprintln!("agentfs-no-fork-git: {error}");
    std::process::exit(127);
}

/// What the test's `config` says.
struct Config {
    socket: PathBuf,
    lock: PathBuf,
    git: PathBuf,
    /// `(command, program)`: a git whose arguments hold `command` runs
    /// `program` in place of the real git.
    probes: Vec<(String, PathBuf)>,
}

fn config() -> io::Result<Config> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("no directory above the wrapper's"))?;
    let text = std::fs::read_to_string(dir.join("config"))?;
    let mut lines = text.lines();
    let mut next = || {
        lines
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("a short config"))
    };
    let (socket, lock, git) = (next()?, next()?, next()?);
    let probes = text
        .lines()
        .skip(3)
        .filter_map(|line| line.strip_prefix("probe "))
        .filter_map(|rest| rest.split_once(' '))
        .map(|(command, program)| (command.to_owned(), PathBuf::from(program)))
        .collect();
    Ok(Config {
        socket,
        lock,
        git,
        probes,
    })
}

fn run() -> io::Error {
    let config = match config() {
        Ok(config) => config,
        Err(error) => return error,
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let held = holds(&config.lock);
    let listener = match no_fork_filter() {
        Ok(listener) => listener,
        Err(error) => return error,
    };
    let mut line = format!(
        "{} {} {}",
        std::process::id(),
        std::os::unix::process::parent_id(),
        u8::from(held)
    )
    .into_bytes();
    for arg in &args {
        line.push(SEP);
        line.extend_from_slice(arg.as_bytes());
    }
    if let Err(error) = report(&config.socket, &line, &listener) {
        return error;
    }
    drop(listener);
    let program = config
        .probes
        .iter()
        .find(|(command, _)| args.iter().any(|a| a.as_bytes() == command.as_bytes()))
        .map_or(&config.git, |(_, program)| program);
    Command::new(program).arg0("git").args(&args).exec()
}

/// Whether one of this process's open files is the lock's.
fn holds(lock: &Path) -> bool {
    let Ok(lock) = std::fs::metadata(lock) else {
        return false;
    };
    let Ok(fds) = std::fs::read_dir("/proc/self/fd") else {
        return false;
    };
    fds.filter_map(Result::ok)
        .filter_map(|fd| std::fs::metadata(fd.path()).ok())
        .any(|file| file.dev() == lock.dev() && file.ino() == lock.ino())
}

/// `BPF_STMT`.
const fn statement(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

/// `BPF_JUMP`: `jt` and `jf` count the instructions skipped.
const fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const IF_EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const IF_ANY_SET: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const NOTIFY: u32 = libc::SECCOMP_RET_USER_NOTIF;
const NO_SUCH_CALL: u32 = libc::SECCOMP_RET_ERRNO | (libc::ENOSYS as u32 & libc::SECCOMP_RET_DATA);
/// Offsets in `struct seccomp_data`: the call's number, the arch, and the
/// low word of its first argument (both arches are little-endian).
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LOW: u32 = 16;
const CLONE_THREAD: u32 = libc::CLONE_THREAD as u32;

/// After `samples/seccomp/bpf-direct.c` in the kernel tree: another arch's
/// calls (and x32's) answer `ENOSYS`, as does `clone3`; `clone` with
/// `CLONE_THREAD` is allowed, and every other `clone`, `fork` and `vfork`
/// notifies. Everything else is allowed.
#[cfg(target_arch = "x86_64")]
static FILTER: [libc::sock_filter; 16] = {
    const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
    const IF_AT_LEAST: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
    [
        /* 0 */ statement(LOAD, ARCH),
        /* 1 */ jump(IF_EQUAL, AUDIT_ARCH_X86_64, 1, 0),
        /* 2 */ statement(RETURN, NO_SUCH_CALL),
        /* 3 */ statement(LOAD, NR),
        /* 4 */ jump(IF_AT_LEAST, 0x4000_0000, 0, 1),
        /* 5 */ statement(RETURN, NO_SUCH_CALL),
        /* 6 */ jump(IF_EQUAL, libc::SYS_clone3 as u32, 8, 0),
        /* 7 */ jump(IF_EQUAL, libc::SYS_clone as u32, 3, 0),
        /* 8 */ jump(IF_EQUAL, libc::SYS_fork as u32, 5, 0),
        /* 9 */ jump(IF_EQUAL, libc::SYS_vfork as u32, 4, 0),
        /* 10 */ statement(RETURN, ALLOW),
        /* 11 */ statement(LOAD, ARG0_LOW),
        /* 12 */ jump(IF_ANY_SET, CLONE_THREAD, 0, 1),
        /* 13 */ statement(RETURN, ALLOW),
        /* 14 */ statement(RETURN, NOTIFY),
        /* 15 */ statement(RETURN, NO_SUCH_CALL),
    ]
};

/// See the x86_64 filter. aarch64 has no `fork`, `vfork` or second ABI.
#[cfg(target_arch = "aarch64")]
static FILTER: [libc::sock_filter; 12] = {
    const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
    [
        /* 0 */ statement(LOAD, ARCH),
        /* 1 */ jump(IF_EQUAL, AUDIT_ARCH_AARCH64, 1, 0),
        /* 2 */ statement(RETURN, NO_SUCH_CALL),
        /* 3 */ statement(LOAD, NR),
        /* 4 */ jump(IF_EQUAL, libc::SYS_clone3 as u32, 6, 0),
        /* 5 */ jump(IF_EQUAL, libc::SYS_clone as u32, 1, 0),
        /* 6 */ statement(RETURN, ALLOW),
        /* 7 */ statement(LOAD, ARG0_LOW),
        /* 8 */ jump(IF_ANY_SET, CLONE_THREAD, 0, 1),
        /* 9 */ statement(RETURN, ALLOW),
        /* 10 */ statement(RETURN, NOTIFY),
        /* 11 */ statement(RETURN, NO_SUCH_CALL),
    ]
};

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the no-fork git's filter is written for x86_64 and aarch64");

/// Installs [`FILTER`] on this process and returns its listener
/// (close-on-exec, as the kernel opens it).
fn no_fork_filter() -> io::Result<OwnedFd> {
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let program = libc::sock_fprog {
        len: FILTER.len() as libc::c_ushort,
        filter: FILTER.as_ptr().cast_mut(),
    };
    // SAFETY: `program` points at a static filter the kernel copies.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &raw const program,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a new descriptor this process owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// Sends `line` with `listener` to the test's socket, one datagram.
fn report(socket: &Path, line: &[u8], listener: &OwnedFd) -> io::Result<()> {
    let sender = std::os::unix::net::UnixDatagram::unbound()?;
    sender.connect(socket)?;
    let mut iov = libc::iovec {
        iov_base: line.as_ptr().cast_mut().cast(),
        iov_len: line.len(),
    };
    // SAFETY: CMSG_SPACE computes a size.
    let space = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: a zeroed msghdr is valid; every pointer set below outlives
    // the sendmsg, and the control buffer holds one descriptor's message.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as _;
        libc::CMSG_DATA(header)
            .cast::<libc::c_int>()
            .write_unaligned(listener.as_raw_fd());
        if libc::sendmsg(sender.as_raw_fd(), &raw const message, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
