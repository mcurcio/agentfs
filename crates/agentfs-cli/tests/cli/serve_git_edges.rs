//! Edges of `agentfs serve-git` on a tree volume (docs/patches.md,
//! "Serving the queue over git"): which updates its `pre-receive` admits
//! beyond a plain create (a replacement of a patch not landed, a barrier,
//! an empty patch), which it refuses (a landed number, a delete, a ref
//! outside the inbox), and what an unlisted ref does not hide.
//!
//! The real binary serves the volume on 127.0.0.1 with `git http-backend`
//! behind it; the real `git` pushes to it. Skipped, with a message, when
//! `git` is not installed.

use std::process::Command;

use crate::cli_patch::PRODUCER;
use crate::cli_restore::A0;
use crate::cli_serve_git::{Setup, have_git, inbox, text};

/// A held patch's number may be replaced; a landed one's may not, and a
/// replacement of a barrier needs `barrier` as offering one does.
#[test]
fn replacing_needs_a_number_not_landed_and_a_barrier_needs_its_right() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    s.pusher("plain", &["offer"]);
    let served = s.serve();
    let (iac, plain) = (served.url("iac"), served.url("plain"));
    let p = s.producer("producer", &iac);
    let one = s.commit(&p, "a", PRODUCER, "one");
    s.git_ok(
        &p,
        &["push", "--quiet", &iac, &format!("{one}:{}", inbox(1))],
    );
    let out = s.agentfs(&["patch", "apply"]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    // Patch 1 has landed: its number is not used again.
    s.git_ok(&p, &["checkout", "--quiet", "-b", "two", &s.heads[0]]);
    let two = s.commit(&p, "a", "a1\na2\na3\nP4\n", "two");
    let out = s.git(
        &p,
        &["push", "--force", &iac, &format!("{two}:{}", inbox(1))],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("patch 0000000001 has landed: its number is not used again"),
        "{}",
        text(&out.stderr)
    );

    // A barrier needs `barrier`, offered or replaced.
    s.git_ok(
        &p,
        &[
            "commit",
            "--quiet",
            "--amend",
            "-m",
            "two\n\nAgentfs-Barrier: yes",
        ],
    );
    let barrier = s.git_ok(&p, &["rev-parse", "HEAD"]);
    let out = s.git(&p, &["push", &plain, &format!("{barrier}:{}", inbox(2))]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("may not offer or replace barrier patch 0000000002"),
        "{}",
        text(&out.stderr)
    );
    s.git_ok(
        &p,
        &["push", "--quiet", &iac, &format!("{barrier}:{}", inbox(2))],
    );
    let out = s.git(
        &p,
        &["push", "--force", &plain, &format!("{two}:{}", inbox(2))],
    );
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("may not offer or replace barrier patch 0000000002"),
        "{}",
        text(&out.stderr)
    );
    // A patch not landed is replaced, here by an empty one (a skip).
    let tree = s.git_ok(&p, &["rev-parse", &format!("{}^{{tree}}", s.heads[0])]);
    let skip = s.git_ok(&p, &["commit-tree", &tree, "-p", &s.heads[0], "-m", "skip"]);
    s.git_ok(
        &p,
        &[
            "push",
            "--quiet",
            "--force",
            &iac,
            &format!("{skip}:{}", inbox(2)),
        ],
    );
    assert!(s.inbox_refs().contains(&format!("{} {skip}", inbox(2))));
}

/// A delete and a ref outside the inbox are refused, the whole push with
/// them; a ref name that is no patch number is outside the inbox.
#[test]
fn deletes_and_other_refs_are_refused_whole() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);
    let one = s.commit(&p, "a", PRODUCER, "one");
    s.git_ok(
        &p,
        &["push", "--quiet", &url, &format!("{one}:{}", inbox(1))],
    );
    let before = s.inbox_refs();
    for (refspec, why) in [
        (format!(":{}", inbox(1)), "deleting"),
        (
            format!("{one}:refs/heads/root"),
            "refs/heads/root is not a ref producers write",
        ),
        (
            format!("{one}:refs/agentfs/notes/v0/inbox/1"),
            "is not a ref producers write",
        ),
    ] {
        let out = s.git(
            &p,
            &["push", &url, &format!("{one}:{}", inbox(2)), &refspec],
        );
        assert!(!out.status.success(), "{refspec}");
        assert!(
            text(&out.stderr).contains(why),
            "{refspec}: {}",
            text(&out.stderr)
        );
        assert_eq!(s.inbox_refs(), before, "{refspec}");
    }
    // Nothing reached history.git: only the engine writes it.
    let root = text(
        &s.in_repo("history.git", &["rev-parse", "refs/heads/root"])
            .stdout,
    );
    assert_eq!(root.trim(), s.heads[0]);
}

/// A fetch's list names refs and does not limit objects: protocol v2's
/// upload-pack serves any object a client names by id (gitnamespaces(7)
/// SECURITY), here a fork's head the fetch does not list, which its scratch
/// repository reads from `history.git` through an alternate. This pins what
/// the docs say the list gives.
#[test]
fn hidden_refs_hide_names_not_objects() {
    if !have_git() {
        return;
    }
    let s = Setup::new(&[("a", A0)]);
    let served = s.serve();
    let url = served.url("iac");
    let p = s.producer("producer", &url);
    let tip = s.commit(&p, "a", PRODUCER, "one");
    s.git_ok(
        &p,
        &["push", "--quiet", &url, &format!("{tip}:{}", inbox(1))],
    );
    // The patch's fork leaves its branch and rows in history.git, unlisted.
    let out = s.agentfs(&["patch", "apply"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let refs = text(
        &s.in_repo(
            "history.git",
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .stdout,
    );
    let (hidden_ref, hidden) = refs
        .lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(name, _)| name.starts_with("refs/agentfs/trees/"))
        .unwrap_or_else(|| panic!("no fork row: {refs}"));
    let listed = s.git_ok(&p, &["ls-remote", &url]);
    assert!(!listed.contains(hidden_ref), "{listed}");

    let fetched = s.dir_for("fetched");
    let out = Command::new("git")
        .args(["init", "--quiet", "--bare"])
        .arg(&fetched)
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = s.git(
        &fetched,
        &["-c", "protocol.version=2", "fetch", &url, hidden],
    );
    assert!(out.status.success(), "v2 serves it: {}", text(&out.stderr));
    assert!(
        s.git(&fetched, &["cat-file", "-e", hidden])
            .status
            .success(),
        "the hidden ref's commit was fetched by id"
    );
}
