//! Ending what a program leaves behind (docs/library/core.md, "Locks and
//! sockets"). A program started as the leader of a session
//! (`setsid`) shares that session with every process it starts, whichever
//! process group each is in, so when the leader is killed the others can
//! still be found by it and ended.

use std::io;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};

/// How long between two looks at the processes just killed.
const LOOK: Duration = Duration::from_millis(5);

/// SIGKILL to every process of `leader`'s session but the leader, again
/// until none is left, for at most `limit`: a process waiting on a stalled
/// disk ends only once the disk answers. Answers how many are left. The
/// caller guarantees `leader` led a session of its own and is not reaped
/// before this returns, so its id names no other session.
///
/// # Errors
///
/// `/proc` could not be listed.
pub fn end(leader: Pid, limit: Duration) -> io::Result<usize> {
    let until = Instant::now() + limit;
    loop {
        let left = members(leader)?;
        for pid in &left {
            // One that has just exited has nothing left to kill.
            let _ = rustix::process::kill_process(*pid, Signal::KILL);
        }
        if left.is_empty() || Instant::now() >= until {
            return Ok(left.len());
        }
        std::thread::sleep(LOOK);
    }
}

/// The processes of `leader`'s session that have not exited, the leader
/// left out.
fn members(leader: Pid) -> io::Result<Vec<Pid>> {
    let mut members = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        // Gone between the listing and here: not a member.
        let Ok(stat) = std::fs::read(format!("/proc/{}/stat", pid.as_raw_nonzero())) else {
            continue;
        };
        if pid != leader && live_session(&stat) == Some(leader.as_raw_nonzero().get()) {
            members.push(pid);
        }
    }
    Ok(members)
}

/// The session of a `/proc/<pid>/stat` line (proc(5)); none for a process
/// that has exited. The name, in parentheses, may hold anything.
fn live_session(stat: &[u8]) -> Option<i32> {
    let after = stat.iter().rposition(|b| *b == b')')? + 1;
    let mut fields = std::str::from_utf8(&stat[after..]).ok()?.split_whitespace();
    let state = fields.next()?;
    let session = fields.nth(2)?.parse().ok()?;
    (!matches!(state, "Z" | "X")).then_some(session)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn a_stat_line_names_its_session_past_any_name() {
        assert_eq!(live_session(b"12 (a) R (b) S 1 12 34 0 -1"), Some(34));
        assert_eq!(live_session(b"12 (git) Z 1 12 34 0 -1"), None);
        assert_eq!(live_session(b"12 (git"), None);
    }

    /// Runs `script` as a session's leader and answers it once it has
    /// printed a line.
    fn leader(script: &str) -> std::process::Child {
        use std::io::BufRead as _;
        let mut command = Command::new("sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        // SAFETY: setsid is one system call, and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        child
    }

    #[test]
    fn a_killed_leaders_children_end_in_whichever_group() {
        // `set -m`: the background job gets a process group of its own.
        let mut killed = leader("set -m; sleep 600 & sleep 600 & echo up; wait");
        let mut other = leader("sleep 600 & echo up; wait");
        let (of, others) = (Pid::from_child(&killed), Pid::from_child(&other));
        killed.kill().unwrap();
        crate::inherited_lock::exited(killed.id()).unwrap();
        assert_eq!(members(of).unwrap().len(), 2);
        assert_eq!(end(of, Duration::from_secs(20)).unwrap(), 0);
        assert_eq!(members(of).unwrap(), []);
        assert_eq!(members(others).unwrap().len(), 1, "another session's stay");
        killed.wait().unwrap();
        other.kill().unwrap();
        end(others, Duration::from_secs(20)).unwrap();
        other.wait().unwrap();
    }
}
