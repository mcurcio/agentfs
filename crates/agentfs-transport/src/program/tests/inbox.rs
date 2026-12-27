//! The patch queue's fetch of a home's inbox through the git program.

use agentfs_contracts::name::VolumeName;

use super::*;

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("vol").unwrap())
}

/// A commit made in `repo` (bare) with `message`, on `parent`.
fn commit(repo: &Path, parent: Option<&str>, message: &str) -> String {
    let tree =
        agentfs_test_home::git(repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]).unwrap();
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    agentfs_test_home::git(repo, &args).unwrap()
}

fn refs(repo: &Path) -> BTreeMap<String, String> {
    agentfs_test_home::git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(n, h)| (n.to_owned(), h.to_owned()))
        .collect()
}

/// Over a `file://` home: the inbox gets each numbered `inbox/` ref and
/// nothing else, `updated` names the refs that moved, a second fetch moves
/// none, a replaced patch moves its ref, and the state area is never
/// written. Mutation: fetch every listed name, numbered or not → red.
#[test]
fn fetches_inbox_refs_into_the_inbox_only() {
    let home = TestHome::new().unwrap();
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    let one = commit(home.path(), None, "one");
    let two = commit(home.path(), Some(&one), "two");
    let n1 = PatchNumber::new(1).unwrap();
    let n2 = PatchNumber::new(2).unwrap();
    for (name, tip) in [
        (prefix().inbox(n1).as_str().to_owned(), &one),
        (prefix().inbox(n2).as_str().to_owned(), &two),
        (format!("{}notanumber", prefix().inbox_refs()), &two),
        (format!("{}0000000003/x", prefix().inbox_refs()), &two),
        ("refs/heads/main".to_owned(), &two),
    ] {
        home.operator_write(&name, tip).unwrap();
    }
    let mut program = node.open(&home.url());
    let fetched = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_secs(30), None)
        .unwrap();
    let id = |hex: &str| hex.parse::<CommitId>().unwrap();
    assert_eq!(fetched.updated, [(n1, id(&one)), (n2, id(&two))]);
    assert_eq!(
        refs(&inbox),
        [
            (prefix().inbox(n1).as_str().to_owned(), one.clone()),
            (prefix().inbox(n2).as_str().to_owned(), two.clone()),
        ]
        .into_iter()
        .collect()
    );
    assert!(refs(&node.dir.path().join("state")).is_empty());
    let again = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_secs(30), None)
        .unwrap();
    assert_eq!(again, FetchedInbox::default());
    let three = commit(home.path(), Some(&one), "replaced");
    home.operator_write(prefix().inbox(n2).as_str(), &three)
        .unwrap();
    let moved = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_secs(30), None)
        .unwrap();
    assert_eq!(moved.updated, [(n2, id(&three))]);
}

/// An unreachable home is a failure, and the inbox's refs stay as they
/// were.
#[test]
fn a_failed_fetch_leaves_the_inbox_as_it_was() {
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    let tip = commit(&inbox, None, "kept");
    let name = prefix().inbox(PatchNumber::FIRST);
    agentfs_test_home::git(&inbox, &["update-ref", name.as_str(), &tip]).unwrap();
    let missing = format!("file://{}", node.dir.path().join("missing.git").display());
    let mut program = node.open(&missing);
    let failed = program.fetch_inbox(&inbox, &prefix(), Duration::from_secs(30), None);
    assert!(
        matches!(failed, Err(RemoteFailure::NotSent { .. })),
        "{failed:?}"
    );
    assert_eq!(refs(&inbox).get(name.as_str()), Some(&tip));
}

/// A home that does not answer within the timeout fails the fetch as
/// `Unreachable`, naming the timeout. Mutation: no limit on the child →
/// the fetch waits on the silent front, red.
#[test]
fn a_fetch_past_its_timeout_fails() {
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    // A front that accepts and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://127.0.0.1:{}/home.git",
        silent.local_addr().unwrap().port()
    );
    let mut program = GitProgram::open(
        &spec(&url, None),
        &node.dir.path().join("remotes/home.git"),
        &node.dir.path().join("state"),
        Arc::new(PushStop::default()),
    )
    .unwrap();
    let started = Instant::now();
    let failed = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_millis(500), None)
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(
        matches!(
            &failed,
            RemoteFailure::NotSent { label: AlarmLabel::Unreachable, message } if message.contains("patchFetchTimeout")
        ),
        "{failed:?}"
    );
}

/// The timeout bounds the home's answer, not the transfer: a home that
/// lists its inbox at once and then takes longer than the timeout to send
/// the patches is fetched whole. Mutation: bound the fetch by the deadline
/// too → the slow pack is killed past the timeout, red.
#[test]
fn a_slow_transfer_after_an_answer_is_fetched_whole() {
    let home = TestHome::new().unwrap();
    let front = home.http(None).unwrap();
    home.slow_packs(Duration::from_secs(2)).unwrap();
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    let tip = commit(home.path(), None, "one");
    let n1 = PatchNumber::FIRST;
    home.operator_write(prefix().inbox(n1).as_str(), &tip)
        .unwrap();
    let mut program = node.open(front.url());
    let started = Instant::now();
    let fetched = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_millis(1500), None)
        .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(fetched.updated, [(n1, tip.parse::<CommitId>().unwrap())]);
}

/// A home that lists its inbox at once, then sends the patches only after
/// 30 s: its front, the node, its program with `stop`, and its inbox.
fn slow_home(stop: Arc<PushStop>) -> (TestHome, HttpHome, Node, GitProgram, PathBuf) {
    let home = TestHome::new().unwrap();
    let front = home.http(None).unwrap();
    home.slow_packs(Duration::from_secs(30)).unwrap();
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    let tip = commit(home.path(), None, "one");
    home.operator_write(prefix().inbox(PatchNumber::FIRST).as_str(), &tip)
        .unwrap();
    let program = GitProgram::open(
        &spec(front.url(), None),
        &node.dir.path().join("remotes/home.git"),
        &node.dir.path().join("state"),
        stop,
    )
    .unwrap();
    (home, front, node, program, inbox)
}

/// A start no remote may hold bounds the transfer too: given up at the
/// limit, no ref written. Mutation: the limit left off the transfer → the
/// slow pack is waited for, red on the elapsed time.
#[test]
fn a_fetch_held_to_a_limit_is_given_up_in_the_transfer() {
    let (_home, _front, _node, mut program, inbox) = slow_home(Arc::default());
    let started = Instant::now();
    let failed = program
        .fetch_inbox(
            &inbox,
            &prefix(),
            Duration::from_secs(30),
            Some(Duration::from_secs(2)),
        )
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(
        matches!(
            &failed,
            RemoteFailure::NotSent { label: AlarmLabel::Unreachable, message }
                if message.contains("did not send every patch within 2s")
        ),
        "{failed:?}"
    );
    assert!(refs(&inbox).is_empty());
}

/// The stop ends a transfer at once.
#[test]
fn a_cancel_ends_a_running_transfer() {
    let stop = Arc::new(PushStop::default());
    let (_home, _front, _node, mut program, inbox) = slow_home(Arc::clone(&stop));
    let started = Instant::now();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        stop.cancel();
    });
    let failed = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_secs(30), None)
        .unwrap_err();
    cancel.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(matches!(failed, RemoteFailure::Cancelled), "{failed:?}");
}

/// A front on a loopback port that holds its first connection open and
/// silent (a connection lost on the way: a dropped handshake, a stalled
/// proxy) and passes every later one to `to`'s port. It runs until the
/// test ends.
fn losing_first_connection(to: &str) -> String {
    use std::io::copy;
    use std::net::{TcpListener, TcpStream};
    let to = to
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .map(|(addr, path)| (addr.to_owned(), path.to_owned()))
        .unwrap();
    let front = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/{}", front.local_addr().unwrap(), to.1);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for client in front.incoming() {
            let Ok(client) = client else { return };
            if held.is_empty() {
                held.push(client);
                continue;
            }
            let Ok(server) = TcpStream::connect(&to.0) else {
                return;
            };
            let (mut c_in, mut s_out) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = copy(&mut c_in, &mut s_out);
                let _ = s_out.shutdown(std::net::Shutdown::Write);
            });
            let (mut s_in, mut c_out) = (server, client);
            std::thread::spawn(move || {
                let _ = copy(&mut s_in, &mut c_out);
                let _ = c_out.shutdown(std::net::Shutdown::Write);
            });
        }
    });
    url
}

/// One lost connection does not spend the whole timeout: a listing that
/// has not answered by a third of it is asked again beside it, on a
/// connection of its own, and the first answer wins. Mutation: one listing
/// only → the held connection spends the timeout, `Unreachable`, red.
#[test]
fn a_lost_listing_is_asked_again_within_the_timeout() {
    let home = TestHome::new().unwrap();
    let back = home.http(None).unwrap();
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    let tip = commit(home.path(), None, "one");
    let n1 = PatchNumber::FIRST;
    home.operator_write(prefix().inbox(n1).as_str(), &tip)
        .unwrap();
    let mut program = node.open(&losing_first_connection(back.url()));
    let fetched = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_secs(6), None)
        .unwrap();
    assert_eq!(fetched.updated, [(n1, tip.parse::<CommitId>().unwrap())]);
}

/// A listing the remote answers with a refusal is final: no listing is
/// asked again, and the refusal is the failure, at once. Mutation: ask
/// again after a refusal → the fetch waits for the next listing, red on
/// the elapsed time.
#[test]
fn a_refused_listing_is_not_asked_again() {
    let home = TestHome::new().unwrap();
    let front = home.http(Some(("someone", "else"))).unwrap();
    let node = Node::new();
    let inbox = node.dir.path().join("inbox.git");
    agentfs_test_home::git(node.dir.path(), &["init", "--quiet", "--bare", "inbox.git"]).unwrap();
    let mut program = node.open(front.url());
    let started = Instant::now();
    let failed = program
        .fetch_inbox(&inbox, &prefix(), Duration::from_secs(30), None)
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(
        !matches!(&failed, RemoteFailure::NotSent { message, .. } if message.contains("patchFetchTimeout")),
        "{failed:?}"
    );
    assert_eq!(front.logins_seen().len(), 1, "{:?}", front.logins_seen());
}
