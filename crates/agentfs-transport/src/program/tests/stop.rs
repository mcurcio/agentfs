//! The stop over the git program's children: a call not started is
//! refused, a push to a path runs to its end, and a network push is killed
//! with its whole group.

use std::process::Command;

use super::*;

fn probe() -> RemoteRef {
    Prefix::of(&agentfs_contracts::name::VolumeName::parse("vol").unwrap()).atomic_probe()
}

/// Every `.lock` file under `dir`, recursively.
fn locks(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(locks(&path));
        } else if path.extension().is_some_and(|e| e == "lock") {
            found.push(path);
        }
    }
    found
}

/// Once the stop is cancelled no child starts: the call is `Cancelled` and
/// nothing ran. Mutation: spawn after a cancel (drop the check in
/// `PushStop::run`) → the file is made, red.
#[test]
fn a_push_not_started_is_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let stop = PushStop::default();
    stop.cancel();
    let made = dir.path().join("ran");
    let mut command = Command::new("/bin/sh");
    command.args(["-c", &format!("touch {}", shell_quoted(&made))]);
    assert!(matches!(
        stop.run(command, true),
        Err(ChildError::Cancelled)
    ));
    assert!(!made.exists());
    assert!(stop.stopped_an_attempt());
    // A program's push after the cancel: refused, the home untouched.
    let home = TestHome::new().unwrap();
    let node = Node::new();
    let mut program = node.open(&home.url());
    let to = a_commit(&program, "one");
    program.stop.cancel();
    assert_eq!(
        program.push(&[RefUpdate::forward(probe(), to)], false),
        Err(RemoteFailure::Cancelled)
    );
    assert!(home.refs().unwrap().is_empty());
}

/// A push to a path home held in `pre-receive` when the stop cancels runs
/// to its end: it lands, and no ref lock is left. Mutation: kill local
/// children too → the push dies in its hook, red.
#[test]
fn a_path_push_runs_to_its_end_on_a_stop() {
    let home = TestHome::new().unwrap();
    let node = Node::new();
    let mut program = node.open(&home.url());
    let to = a_commit(&program, "one");
    let stop = Arc::clone(&program.stop);
    let pause = home.pause_in_pre_receive().unwrap();
    stop.begin_attempt();
    let (sent, pushed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(program.push(&[RefUpdate::forward(probe(), to)], false));
    });
    pause.arrived().unwrap();
    assert!(stop.cancel().must_wait(), "the update is waited for");
    // Released on a thread of its own: a hook killed with its push never
    // reads the release.
    std::thread::spawn(move || pause.release());
    let pushed = pushed
        .recv_timeout(Duration::from_secs(30))
        .expect("the push ended");
    assert_eq!(pushed, Ok(Pushed::Landed));
    assert_eq!(
        home.refs().unwrap().get(probe().as_str()),
        Some(&to.to_string())
    );
    assert!(locks(home.path()).is_empty(), "{:?}", locks(home.path()));
}

/// `git-remote-http` processes still running for `url`.
fn remote_helpers(url: &str) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        if cmdline.contains("remote-http") && cmdline.contains(url) {
            let state = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
            // A zombie is gone, only not yet reaped by its parent.
            if !state
                .rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with('Z')
            {
                found.push(cmdline);
            }
        }
    }
    found
}

/// A push over HTTP held in the home's `pre-receive` when the stop cancels
/// is killed with its whole group: no `git-remote-http` of the call is left.
/// Mutation: kill only the direct child (`kill` the pid, not the group) →
/// the helper waits on the home, red.
#[test]
fn a_network_push_is_killed_with_its_group() {
    let home = TestHome::new().unwrap();
    let front = home.http(None).unwrap();
    let node = Node::new();
    let mut program = GitProgram::open(
        &spec(front.url(), None),
        &node.dir.path().join("remotes/home.git"),
        &node.dir.path().join("state"),
        Arc::new(PushStop::default()),
    )
    .unwrap();
    let to = a_commit(&program, "one");
    let stop = Arc::clone(&program.stop);
    let pause = home.pause_in_pre_receive().unwrap();
    let (sent, pushed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(program.push(&[RefUpdate::forward(probe(), to)], false));
    });
    pause.arrived().unwrap();
    assert!(!remote_helpers(front.url()).is_empty(), "the helper runs");
    assert!(
        !stop.cancel().must_wait(),
        "a network push is not waited for"
    );
    let killed = pushed
        .recv_timeout(Duration::from_secs(30))
        .expect("the killed push returned");
    assert!(
        matches!(killed, Err(RemoteFailure::Unknown { .. })),
        "{killed:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !remote_helpers(front.url()).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        remote_helpers(front.url()).is_empty(),
        "{:?}",
        remote_helpers(front.url())
    );
    pause.release().unwrap();
}
