//! How a served volume hears that a patch reached its inbox (docs/patches.md,
//! "Live patches"): each change is one [`Trigger::Inbox`] on the loop's
//! channel, and the loop runs the queue live. Two sources, chosen by the
//! volume's patch remote (`agentfs.patchRemote`):
//!
//! - none: `serve-git` writes `<state>/inbox.git` itself, so its inbox refs'
//!   directory and its `packed-refs` are watched with inotify;
//! - a remote: its ref watch (`agentfs_transport::ref_watch`), held
//!   requests answered when the remote's refs change; a change of its inbox
//!   refs is a trigger that fetches. A remote that offers no watch (a forge,
//!   `ssh://`) is logged once: its live patches land at the next start.
//!
//! A remote-backed volume's home is watched for its `line` too, whichever
//! remote its patches come from: a value the host did not land says the home
//! lost writes, or that another pod took the volume, and an idle host hears
//! of it no other way ([`HomeEvent::HomeLine`]).
//!
//! Each source is a thread of its own, which ends when the loop's channel
//! closes. Both are level-triggered: the first answer, and every change
//! after it, is a trigger, and a run finds the inbox as it is.

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::replication::{CommitId, Prefix, RemoteSpec};
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_service::HomeEvent;
use agentfs_transport::ref_watch::{MAX_WAIT, RefWatch, WatchError, Watched};
use anyhow::{Context as _, Result};

use super::serving::Trigger;

/// The first wait after a failed watch request, doubled after each failure
/// that follows, at most [`BACKOFF_CAP`].
const BACKOFF: Duration = Duration::from_secs(1);
const BACKOFF_CAP: Duration = Duration::from_secs(60);

/// Starts the inbox's watch of the volume `prefix` names, whose state area
/// is `state`, its source chosen by `settings`' patch remote; its changes
/// sent on `sender`. Settings the patch run refuses watch nothing (the boot
/// logged `tree PatchBlocked`).
///
/// # Errors
///
/// The thread's start, or the inbox's directory or inotify for a volume
/// with no patch remote.
pub(super) fn start<T: Send + 'static>(
    state: &Path,
    prefix: &Prefix,
    settings: &OperatorSettings,
    sender: mpsc::Sender<Trigger<T>>,
) -> Result<()> {
    let Ok(patches) = settings.patches() else {
        return Ok(());
    };
    match patches.remote {
        None => local(state, prefix, sender),
        Some(remote) => spawn(remote, prefix, Wants::INBOX, sender),
    }
}

/// Starts the watches of the remote-backed volume `prefix` names: its
/// `home`'s, for the line, and its patch remote's, for the inbox, one watch
/// when they are one remote. Nothing beside its cache writes an `inbox.git`
/// there, so none is watched.
///
/// # Errors
///
/// A thread's start.
pub(super) fn start_home<T: Send + 'static>(
    prefix: &Prefix,
    settings: &OperatorSettings,
    home: &RemoteName,
    sender: mpsc::Sender<Trigger<T>>,
) -> Result<()> {
    let patches = settings.patches().ok().and_then(|patches| patches.remote);
    let one = patches.as_ref().is_some_and(|remote| remote.name == *home);
    if let Some(remote) = patches.filter(|_| !one) {
        spawn(remote, prefix, Wants::INBOX, sender.clone())?;
    }
    let Some(remote) = settings
        .remotes()
        .mirrored
        .into_iter()
        .find(|r| r.name == *home)
    else {
        return Ok(());
    };
    let wants = Wants {
        inbox: one,
        line: true,
    };
    spawn(remote, prefix, wants, sender)
}

/// What a remote's watch looks for in its ref list.
#[derive(Debug, Clone, Copy)]
struct Wants {
    /// The inbox's refs: [`Trigger::Inbox`].
    inbox: bool,
    /// The volume's `line`: [`HomeEvent::HomeLine`].
    line: bool,
}

impl Wants {
    const INBOX: Self = Self {
        inbox: true,
        line: false,
    };
}

fn spawn<T: Send + 'static>(
    remote: RemoteSpec,
    prefix: &Prefix,
    wants: Wants,
    sender: mpsc::Sender<Trigger<T>>,
) -> Result<()> {
    let prefix = prefix.clone();
    std::thread::Builder::new()
        .name("inbox-watch".into())
        .spawn(move || remote_watch(&remote, &prefix, wants, &sender))
        .context("starting the remote's ref watch")?;
    Ok(())
}

/// The inbox refs' directory of `<state>/inbox.git` and the repository's
/// own directory (its `packed-refs`), watched with inotify.
fn local<T: Send + 'static>(
    state: &Path,
    prefix: &Prefix,
    sender: mpsc::Sender<Trigger<T>>,
) -> Result<()> {
    use rustix::fs::inotify;
    let repo = state.join("inbox.git");
    let refs = repo.join(prefix.inbox_refs());
    std::fs::create_dir_all(&refs).with_context(|| format!("making {}", refs.display()))?;
    let fd = inotify::init(inotify::CreateFlags::CLOEXEC).context("starting inotify")?;
    let flags = inotify::WatchFlags::MOVED_TO
        | inotify::WatchFlags::CLOSE_WRITE
        | inotify::WatchFlags::CREATE
        | inotify::WatchFlags::DELETE;
    let watch = |dir: &Path| {
        inotify::add_watch(&fd, dir, flags).with_context(|| format!("watching {}", dir.display()))
    };
    watch(&repo)?;
    let mut refs_watch = watch(&refs)?;
    // A patch written before the watch began: the queue runs once now.
    let _ = sender.send(Trigger::Inbox { fetch: false });
    std::thread::Builder::new()
        .name("inbox-watch".into())
        .spawn(move || {
            let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
            let mut reader = inotify::Reader::new(&fd, &mut buf);
            loop {
                let (changed, gone) = match reader.next() {
                    Ok(event) => (
                        triggers(
                            event.file_name().and_then(|n| n.to_str().ok()),
                            event.events(),
                        ),
                        event.wd() == refs_watch
                            && event.events().contains(inotify::ReadFlags::IGNORED),
                    ),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => {
                        eprintln!(
                            "tree PatchWatchFailed: inotify on {}: {e}; live patches land at \
                             the next start",
                            refs.display()
                        );
                        return;
                    }
                };
                if gone {
                    // The inbox refs' directory was removed (git prunes
                    // empty ref directories): made again and watched.
                    let again = std::fs::create_dir_all(&refs)
                        .map_err(|e| e.to_string())
                        .and_then(|()| {
                            inotify::add_watch(&fd, &refs, flags).map_err(|e| e.to_string())
                        });
                    match again {
                        Ok(wd) => refs_watch = wd,
                        Err(e) => {
                            eprintln!(
                                "tree PatchWatchFailed: watching {} again: {e}; live patches \
                                 land at the next start",
                                refs.display()
                            );
                            return;
                        }
                    }
                }
                if (changed || gone) && sender.send(Trigger::Inbox { fetch: false }).is_err() {
                    return;
                }
            }
        })
        .context("starting the inbox's watch")?;
    Ok(())
}

/// Whether an inotify event is a trigger: a changed name that may be a
/// ref, or the kernel's queue overflowing (`IN_Q_OVERFLOW`), which drops
/// events and names none, so any of them may have been a ref.
fn triggers(name: Option<&str>, events: rustix::fs::inotify::ReadFlags) -> bool {
    is_ref(name) || events.contains(rustix::fs::inotify::ReadFlags::QUEUE_OVERFLOW)
}

/// Whether a changed name may be a ref: a ref's own name, or `packed-refs`;
/// never git's `*.lock` files.
fn is_ref(name: Option<&str>) -> bool {
    name.is_some_and(|n| !n.ends_with(".lock"))
}

/// The ref watch of `remote`, until the loop's channel closes or the
/// remote offers none: a trigger that fetches at the first answer and at
/// each change of the inbox refs under `prefix`, and the line's value at
/// each change of it and each time the remote comes back, as `wants` asks. A busy answer is asked
/// again after its `Retry-After`, else the backoff. A failed request, or a
/// `404` (no repository there yet), is asked again after a backoff, the
/// watch bound again first, so a rotated `agentfsCAInfo` is read anew.
fn remote_watch<T>(
    remote: &RemoteSpec,
    prefix: &Prefix,
    wants: Wants,
    sender: &mpsc::Sender<Trigger<T>>,
) {
    let name = remote.name.as_str();
    let mut watch = match RefWatch::bind(remote) {
        Ok(watch) => Some(watch),
        Err(e @ (WatchError::Unsupported | WatchError::NoTls)) => return unwatched(name, &e),
        Err(e) => {
            eprintln!("tree PatchWatchFailed: remote={name}: {e}; asked again in {BACKOFF:?}");
            None
        }
    };
    let inbox = prefix.inbox_refs();
    let mut etag: Option<String> = None;
    let mut seen: Option<Vec<(String, String)>> = None;
    let line = prefix.line();
    let mut line_at: Option<CommitId> = None;
    let mut backoff = BACKOFF;
    let mut absent_logged = false;
    loop {
        let answer = match &watch {
            Some(watch) => watch.wait(etag.as_deref(), MAX_WAIT),
            None => RefWatch::bind(remote).and_then(|bound| {
                let answer = bound.wait(etag.as_deref(), MAX_WAIT);
                watch = Some(bound);
                answer
            }),
        };
        match answer {
            Ok(Watched::Changed { etag: next, refs }) => {
                etag = Some(next);
                backoff = BACKOFF;
                let at = refs
                    .iter()
                    .find(|r| r.name == line.as_str())
                    .and_then(|r| r.oid.parse::<CommitId>().ok());
                if wants.line
                    && let Some(at) = at
                    && line_at.replace(at) != Some(at)
                    && sender.send(Trigger::Home(HomeEvent::HomeLine(at))).is_err()
                {
                    return;
                }
                let now: Vec<(String, String)> = refs
                    .into_iter()
                    .filter(|r| r.name.starts_with(&inbox))
                    .map(|r| (r.name, r.oid))
                    .collect();
                if wants.inbox && seen.as_ref() != Some(&now) {
                    seen = Some(now);
                    if sender.send(Trigger::Inbox { fetch: true }).is_err() {
                        return;
                    }
                }
            }
            Ok(Watched::Unchanged) => backoff = BACKOFF,
            Err(e @ (WatchError::Unsupported | WatchError::NoTls)) => return unwatched(name, &e),
            Err(e @ WatchError::Absent) => {
                if !absent_logged {
                    absent_logged = true;
                    eprintln!(
                        "tree PatchWatch: remote={name}: {e}; asked again, at most every {}s",
                        BACKOFF_CAP.as_secs()
                    );
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(BACKOFF_CAP);
            }
            Err(e @ WatchError::Busy { retry_after, .. }) => {
                let pause = busy_pause(retry_after, backoff);
                eprintln!(
                    "tree PatchWatchFailed: remote={name}: {e}; asked again in {}s",
                    pause.as_secs()
                );
                std::thread::sleep(pause);
                if retry_after.is_none() {
                    backoff = (backoff * 2).min(BACKOFF_CAP);
                }
            }
            Err(WatchError::Failed(why)) => {
                eprintln!(
                    "tree PatchWatchFailed: remote={name}: {why}; asked again in {}s",
                    backoff.as_secs()
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(BACKOFF_CAP);
                // Bound again at the next request: its CA file is read anew.
                watch = None;
                // A home that comes back may hold less than it did: asked
                // whole, and its line told again though it is the one seen.
                etag = None;
                line_at = None;
            }
        }
    }
}

/// How long a busy answer waits before the watch asks again: its
/// `Retry-After` (at most a minute, `ref_watch::MAX_RETRY_AFTER`), else the
/// backoff.
fn busy_pause(retry_after: Option<Duration>, backoff: Duration) -> Duration {
    retry_after.unwrap_or(backoff)
}

/// The line of a remote whose inbox is not watched.
fn unwatched(name: &str, why: &WatchError) {
    eprintln!("tree PatchWatch: remote={name}: {why}: its live patches land at the next start");
}

/// The inbox repository of a state area, for tests.
#[cfg(test)]
fn inbox_refs(state: &Path, prefix: &Prefix) -> std::path::PathBuf {
    state.join("inbox.git").join(prefix.inbox_refs())
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::name::VolumeName;

    use super::*;

    /// A ref moved into the inbox's directory is a trigger; a lock file is
    /// not; a removed directory is made again and still watched.
    #[test]
    fn a_ref_written_into_the_inbox_is_a_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = Prefix::of(&VolumeName::parse("v").unwrap());
        let (sender, triggers) = mpsc::channel::<Trigger<()>>();
        local(dir.path(), &prefix, sender).unwrap();
        let refs = inbox_refs(dir.path(), &prefix);
        let next = || triggers.recv_timeout(Duration::from_secs(10)).unwrap();
        // The first run, for a patch written before the watch began.
        assert!(matches!(next(), Trigger::Inbox { fetch: false }));
        std::fs::write(refs.join("1.lock"), "x\n").unwrap();
        std::fs::rename(refs.join("1.lock"), refs.join("1")).unwrap();
        assert!(matches!(next(), Trigger::Inbox { fetch: false }));
        while triggers.try_recv().is_ok() {}
        std::fs::remove_file(refs.join("1")).unwrap();
        assert!(matches!(next(), Trigger::Inbox { fetch: false }));
        std::fs::remove_dir(&refs).unwrap();
        // The directory's removal, then its watch again.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !refs.exists() {
            assert!(std::time::Instant::now() < deadline, "made again");
            let _ = triggers.recv_timeout(Duration::from_millis(100));
        }
        while triggers.try_recv().is_ok() {}
        std::fs::write(refs.join("2"), "x\n").unwrap();
        assert!(matches!(next(), Trigger::Inbox { fetch: false }));
    }

    /// A queue overflow names no file, and any dropped event may have been
    /// a ref: it is a trigger.
    #[test]
    fn a_queue_overflow_is_a_trigger() {
        use rustix::fs::inotify::ReadFlags;
        assert!(triggers(None, ReadFlags::QUEUE_OVERFLOW));
        assert!(!triggers(None, ReadFlags::empty()));
        assert!(!triggers(Some("1.lock"), ReadFlags::MOVED_TO));
        assert!(triggers(Some("1"), ReadFlags::MOVED_TO));
    }

    /// A watch answered `404` (no repository there yet) is asked again,
    /// never given up: the list that follows is a trigger.
    #[test]
    fn a_watch_answered_404_is_asked_again() {
        use std::io::{BufRead as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/git/east/v.git", listener.local_addr().unwrap());
        let prefix = Prefix::of(&VolumeName::parse("v").unwrap());
        let at = "ab".repeat(20);
        let line = prefix.line();
        let body = format!("aaaa {}1\n{at} {}\n", prefix.inbox_refs(), line.as_str());
        let listed = format!(
            "HTTP/1.1 200 OK\r\nETag: \"t1\"\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n{body}",
            body.len()
        );
        let status = |status: &str| {
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        };
        // Absent, there, down, and there again as it was.
        let answers = vec![
            status("404 Not Found"),
            listed.clone(),
            status("500 Internal Server Error"),
            listed,
        ];
        std::thread::spawn(move || {
            for answer in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                (&stream).write_all(answer.as_bytes()).unwrap();
            }
        });
        let remote = RemoteSpec {
            name: agentfs_contracts::name::RemoteName::parse("home").unwrap(),
            push_url: url,
            published: None,
            branch: None,
            push_interval: None,
            max_blob: None,
            max_push: None,
            files: agentfs_contracts::replication::CredentialFiles::default(),
            proxy: None,
        };
        let (sender, triggers) = mpsc::channel::<Trigger<()>>();
        let wants = Wants {
            inbox: true,
            line: true,
        };
        std::thread::spawn(move || remote_watch(&remote, &prefix, wants, &sender));
        // The line's value for the host, and the inbox's change.
        let next = || triggers.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(
            next(),
            Trigger::Home(HomeEvent::HomeLine(line)) if line.to_string() == at
        ));
        assert!(matches!(next(), Trigger::Inbox { fetch: true }));
        // Mutation: the line is told only when it changes → red.
        assert!(matches!(
            next(),
            Trigger::Home(HomeEvent::HomeLine(line)) if line.to_string() == at
        ));
    }

    /// A busy answer waits its `Retry-After`, longer or shorter than the
    /// backoff; with none, the backoff.
    /// Mutation: ignore `Retry-After` → red.
    #[test]
    fn a_busy_watch_waits_its_retry_after() {
        let backoff = Duration::from_secs(4);
        assert_eq!(
            busy_pause(Some(Duration::from_secs(5)), backoff),
            Duration::from_secs(5)
        );
        assert_eq!(
            busy_pause(Some(Duration::from_secs(1)), backoff),
            Duration::from_secs(1)
        );
        assert_eq!(busy_pause(None, backoff), backoff);
    }

    #[test]
    fn lock_files_are_no_refs() {
        assert!(is_ref(Some("3")));
        assert!(is_ref(Some("packed-refs")));
        assert!(!is_ref(Some("3.lock")));
        assert!(!is_ref(None));
    }
}
