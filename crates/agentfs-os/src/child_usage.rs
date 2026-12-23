//! What an exited child process used, read before it is reaped
//! ([`of_exited`]): its processor time and the bytes it had the kernel
//! write. The one home of the raw `waitid` that returns them, which neither
//! `std` nor rustix offers.

use std::io;
use std::time::Duration;

/// What a child used, the children it waited for itself included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChildUsage {
    /// Processor time, its own and the kernel's for it.
    pub cpu: Duration,
    /// Bytes it made the page cache write to a disk (`ru_oublock`). A write
    /// to a filesystem in memory is none.
    pub written: u64,
}

/// Waits until the child `pid` has exited and answers what it used, leaving
/// it unreaped (`WNOWAIT`), so the caller's [`std::process::Child::wait`]
/// still finds its status. The caller guarantees `pid` is a child of this
/// process that nothing reaps before this returns.
///
/// Its peak memory is left out: `ru_maxrss` starts at this process's own
/// resident memory at the child's start, so it would report that.
///
/// # Errors
///
/// `pid` reaped already or not a child (`ECHILD`); `EINTR` is retried.
pub fn of_exited(pid: u32) -> io::Result<ChildUsage> {
    // SAFETY: both are plain C structures for which zeros are a value.
    let (mut info, mut usage) = unsafe { std::mem::zeroed::<(libc::siginfo_t, libc::rusage)>() };
    loop {
        // SAFETY: the two pointers are to live, writable structures of the
        // types the system call fills.
        let done = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PID,
                libc::c_ulong::from(pid),
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
                &raw mut usage,
            )
        };
        if done == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec.try_into().unwrap_or(0))
            + Duration::from_micros(t.tv_usec.try_into().unwrap_or(0))
    };
    Ok(ChildUsage {
        cpu: time(usage.ru_utime) + time(usage.ru_stime),
        // The kernel counts blocks of 512 bytes, whatever the filesystem's.
        written: u64::try_from(usage.ru_oublock).unwrap_or(0) * 512,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// A child that burns processor time and exits 7: the time is seen, and
    /// its status is still there to reap.
    #[test]
    fn an_exited_child_is_measured_and_still_reaped_by_its_owner() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done; exit 7",
            ])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let usage = of_exited(child.id()).unwrap();
        assert!(usage.cpu > Duration::from_millis(1), "{usage:?}");
        assert_eq!(child.wait().unwrap().code(), Some(7));
        let gone = of_exited(child.id()).unwrap_err();
        assert_eq!(gone.raw_os_error(), Some(libc::ECHILD));
    }

    /// The bytes a child writes to a disk are seen, its own child's included.
    #[test]
    fn a_childs_writes_are_measured_with_its_own_childrens() {
        let dir = {
            // Beside the test program: a temporary directory may be in memory.
            let program = std::env::current_exe().unwrap();
            tempfile::tempdir_in(program.parent().unwrap()).unwrap()
        };
        let mut child = Command::new("sh")
            .args([
                "-c",
                "head -c 1048576 /dev/zero > here; (head -c 1048576 /dev/zero > there); exit 0",
            ])
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let usage = of_exited(child.id()).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(
            (2 << 20..3 << 20).contains(&usage.written),
            "{usage:?} for 2 MiB"
        );
    }
}
