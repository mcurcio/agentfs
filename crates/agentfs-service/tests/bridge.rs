//! The files bridge's volume side against a real volume and a local home
//! (docs/library/service.md, "The files bridge"): a staged volume whose
//! root and Patches row are published to a bare home as a remote carrying
//! the volume would hold them, a bare forge holding the files branch and
//! the requests' heads, and the bridge's own bare repository. Each tip the
//! bridge submits reaches the volume as a live patch through the home, the
//! inbox fetched by the queue's live run.

#[path = "support/recover.rs"]
#[expect(
    dead_code,
    reason = "the restore tests' support: this program uses part of it"
)]
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use agentfs_contracts::TreeId;
use agentfs_contracts::bridge::{
    EntryKind, PreviewAsk, Previewed, Refusal, RequestId, Slot, VolumeSide,
};
use agentfs_contracts::clients::{Access, FileOwner};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::patches::{HoldReason, PatchNumber, Verdict};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::{CommitId, Prefix};
use agentfs_engine::inbox::producer_refs;
use agentfs_engine::operator_settings::{OperatorSettings, PatchSettings};
use agentfs_engine::session::TreeSession;
use agentfs_rules::{RuleTexts, SQLITE_GROUP_ATTRIBUTES};
use agentfs_service::bridge::{BridgeSettings, Identity, VolumeBridge};
use agentfs_service::{Domains, QueueRun};
use support::{Volume, integrator, label, read, save};

const VOLUME_ID: &str = "4a8f2b4e-0d7c-4b65-9a39-6a3f51c3d001";

/// `git` with `args`; its stdout, trimmed.
fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .env("GIT_AUTHOR_NAME", "author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "author")
        .env("GIT_COMMITTER_EMAIL", "author@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// `git --git-dir <repo> args`, `stdin` fed to it.
fn git_dir(repo: &Path, args: &[&str], index: Option<&Path>, stdin: &[u8]) -> String {
    use std::io::Write as _;
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "author")
        .env("GIT_COMMITTER_EMAIL", "author@example.invalid")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn n(number: u64) -> PatchNumber {
    PatchNumber::new(number).unwrap()
}

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("notes").unwrap())
}

/// The volume's rules as the bridge reads them: `cfg/secret.env` excluded,
/// SQLite files database members.
fn rules() -> RuleTexts {
    RuleTexts {
        exclude: b"cfg/secret.env\n".to_vec(),
        attributes: SQLITE_GROUP_ATTRIBUTES.as_bytes().to_vec(),
    }
}

/// One name a request writes, with its mode and bytes, or removes.
type Change<'a> = (&'a str, Option<(u32, &'a [u8])>);

/// A volume, its home, the forge and the bridge.
struct World {
    v: Volume,
    dir: tempfile::TempDir,
    domains: Domains,
    agent: TreeSession,
    bridge: VolumeBridge,
    settings: PatchSettings,
}

impl World {
    fn new() -> Self {
        let v = Volume::new();
        let mut domains = v.stage();
        let binding = domains
            .bind(
                TreeId::Root,
                label("agent"),
                Access::ReadWrite,
                PodContext::default(),
            )
            .unwrap();
        let agent = domains.sessions().session(binding.session).unwrap();
        let attrs = Attrs {
            perm: Perm::from_mode(0o755),
            owner: FileOwner {
                uid: 1000,
                gid: 1000,
            },
        };
        agent.lock().unwrap().mkdir("cfg", attrs).unwrap();
        agent.lock().unwrap().mkdir("other", attrs).unwrap();
        for (path, bytes) in [
            ("cfg/a.yaml", b"a: 1\n".as_slice()),
            ("cfg/b.yaml", b"b: 1\n"),
            ("cfg/secret.env", b"TOKEN=x\n"),
            ("cfg/db.sqlite", b"not really a database\n"),
            ("other/x", b"x\n"),
        ] {
            save(&agent, path, bytes);
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home.git");
        let forge = dir.path().join("forge.git");
        git(&["init", "-q", "--bare", home.to_str().unwrap()]);
        git(&["init", "-q", "--bare", forge.to_str().unwrap()]);
        std::fs::write(
            home.join("objects/info/alternates"),
            format!("{}\n", v.dir().join("history.git/objects").display()),
        )
        .unwrap();
        // The volume fetches its inbox from the home, and takes live patches.
        std::fs::write(
            v.dir().join("config"),
            format!(
                "[remote \"origin\"]\n\turl = file://{}\n\tagentfsRootBranch = main\n",
                home.display()
            ),
        )
        .unwrap();
        let mut settings = OperatorSettings::read(v.dir()).unwrap().patches().unwrap();
        settings.live = true;
        let bridge = bridge_at(&dir.path().join("bridge.git"), &home);
        let mut world = Self {
            v,
            dir,
            domains,
            agent,
            bridge,
            settings,
        };
        world.publish();
        world.bridge.refs().unwrap();
        // The files branch starts at the root's projection.
        let root = world.root();
        let first = world.bridge.project(root, None, None).unwrap();
        world.push_files(first);
        world
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home.git")
    }

    fn forge(&self) -> PathBuf {
        self.dir.path().join("forge.git")
    }

    /// The volume's root and Patches row as built, set on the home, as a
    /// mirror of the volume would push them; its inbox is the home's own.
    fn publish(&self) {
        self.domains.sessions().recording().settle().unwrap();
        let inbox = prefix().inbox_refs();
        for (name, oid) in producer_refs(self.v.dir(), &prefix()).unwrap() {
            if !name.as_str().starts_with(&inbox) {
                git_dir(
                    &self.home(),
                    &["update-ref", name.as_str(), &oid.to_string()],
                    None,
                    b"",
                );
            }
        }
    }

    /// The root's head as the bridge last fetched it.
    fn root(&self) -> CommitId {
        self.bridge.resolve("refs/bridge/root").unwrap()
    }

    /// The files branch's tip on the forge.
    fn files_tip(&self) -> CommitId {
        git_dir(&self.forge(), &["rev-parse", "refs/heads/files"], None, b"")
            .parse()
            .unwrap()
    }

    /// The files branch on the forge set to `to`, pushed from the bridge's
    /// repository.
    fn push_files(&self, to: CommitId) {
        git(&[
            "-C",
            self.bridge.dir().to_str().unwrap(),
            "push",
            "-q",
            "--force",
            self.forge().to_str().unwrap(),
            &format!("{to}:refs/heads/files"),
        ]);
    }

    /// A request: one commit on the files branch's tip writing (or, for
    /// `None`, removing) each name, its branch `pr-<id>` on the forge, then
    /// fetched into the bridge's repository.
    fn request(&self, id: u64, on: CommitId, changes: &[(&str, Option<&[u8]>)]) -> CommitId {
        let changes: Vec<Change<'_>> = changes
            .iter()
            .map(|(name, bytes)| (*name, bytes.map(|b| (0o100644, b))))
            .collect();
        self.request_modes(id, on, &changes)
    }

    /// [`World::request`] with each entry's mode: a blob of the bytes, or
    /// for a gitlink (`160000`) the bytes as the commit id it names.
    fn request_modes(&self, id: u64, on: CommitId, changes: &[Change<'_>]) -> CommitId {
        let forge = self.forge();
        let index = self.dir.path().join("forge-index");
        let _ = std::fs::remove_file(&index);
        git_dir(&forge, &["read-tree", &on.to_string()], Some(&index), b"");
        let mut info = String::new();
        for (name, entry) in changes {
            match entry {
                Some((0o160000, id)) => {
                    let id = std::str::from_utf8(id).unwrap();
                    info.push_str(&format!("160000 {id}\t{name}\n"));
                }
                Some((mode, bytes)) => {
                    let blob = git_dir(&forge, &["hash-object", "-w", "--stdin"], None, bytes);
                    info.push_str(&format!("{mode:o} {blob}\t{name}\n"));
                }
                None => info.push_str(&format!("0 {}\t{name}\n", "0".repeat(40))),
            }
        }
        git_dir(
            &forge,
            &["update-index", "--index-info"],
            Some(&index),
            info.as_bytes(),
        );
        let tree = git_dir(&forge, &["write-tree"], Some(&index), b"");
        let head = git_dir(
            &forge,
            &[
                "commit-tree",
                &tree,
                "-p",
                &on.to_string(),
                "-m",
                "a change",
            ],
            None,
            b"",
        );
        git_dir(
            &forge,
            &["update-ref", &format!("refs/heads/pr-{id}"), &head],
            None,
            b"",
        );
        self.fetch_forge();
        head.parse().unwrap()
    }

    fn fetch_forge(&self) {
        self.bridge
            .fetch(
                self.forge().to_str().unwrap(),
                &["+refs/heads/*:refs/forge/*"],
            )
            .unwrap();
    }

    /// The preview of request `id` at `head` on the root's head now.
    fn preview(&mut self, id: u64, head: CommitId) -> Result<Previewed, Refusal> {
        self.publish();
        self.bridge.refs().unwrap();
        let ask = PreviewAsk {
            request: RequestId(id),
            head,
            files_tip: self.files_tip(),
            root: self.root(),
        };
        self.bridge.preview(&ask).unwrap()
    }

    /// One live run of the volume's queue, its inbox fetched from the home.
    fn live_run(&mut self) -> QueueRun {
        let run = self
            .domains
            .run_patches_live(&integrator(), self.v.dir(), &self.settings, true)
            .unwrap();
        self.publish();
        self.bridge.refs().unwrap();
        run
    }

    fn read(&mut self, path: &str) -> Option<Vec<u8>> {
        read(&mut self.domains, path)
    }
}

/// A bridge over the repository `dir`, its volume's remote `home`.
fn bridge_at(dir: &Path, home: &Path) -> VolumeBridge {
    VolumeBridge::open(
        dir,
        BridgeSettings {
            volume: VolumeName::parse("notes").unwrap(),
            volume_id: VOLUME_ID.to_owned(),
            remote: home.to_str().unwrap().to_owned(),
            path: Some(agentfs_contracts::paths::TreeName::new("cfg").unwrap()),
            identity: Identity {
                name: "agentfs-bridge".to_owned(),
                email: "bridge@example.invalid".to_owned(),
            },
        },
        Some(Box::new(agentfs_rules::RuleSet::build(&rules()).unwrap())),
    )
    .unwrap()
}

/// The names and blob of a tree's entries, `git ls-tree -r`.
fn names(repo: &Path, tree: &str) -> Vec<String> {
    git(&[
        "-C",
        repo.to_str().unwrap(),
        "ls-tree",
        "-r",
        "--name-only",
        tree,
    ])
    .lines()
    .map(str::to_owned)
    .collect()
}

/// A request's tip lands live as a fast-forward of the root: the tip is
/// `H` with only the touched `files/` entry written, its trailers name the
/// request, its head and R, the landed root's `files/` tree is R, and the
/// projection of the landed root shows the request merged.
#[test]
fn a_requests_tip_lands_live_as_a_fast_forward() {
    let mut w = World::new();
    let head = w.request(1, w.files_tip(), &[("a.yaml", Some(b"a: 2\n"))]);
    let previewed = w.preview(1, head).unwrap();
    let h = w.root();
    assert_eq!(previewed.root, h);
    let bridge = w.bridge.dir().to_path_buf();
    let message = git(&[
        "-C",
        bridge.to_str().unwrap(),
        "log",
        "-1",
        "--format=%B",
        &previewed.tip.to_string(),
    ]);
    assert!(message.contains("Agentfs-Bridge-Request: 1"), "{message}");
    assert!(
        message.contains(&format!("Agentfs-Bridge-Commit: {head}")),
        "{message}"
    );
    assert!(
        message.contains(&format!("Agentfs-Bridge-Bound: {}", previewed.bound)),
        "{message}"
    );
    assert!(agentfs_contracts::patches::is_live(&message), "{message}");
    let parent = git(&[
        "-C",
        bridge.to_str().unwrap(),
        "rev-parse",
        &format!("{}^", previewed.tip),
    ]);
    assert_eq!(parent, h.to_string());
    // Only the one `files/` entry differs from `H`: no `dirs/` record.
    let changed = git(&[
        "-C",
        bridge.to_str().unwrap(),
        "diff-tree",
        "-r",
        "--name-only",
        "--no-commit-id",
        &h.to_string(),
        &previewed.tip.to_string(),
    ]);
    assert_eq!(changed.lines().count(), 1, "{changed}");
    assert!(
        changed.starts_with("files/") && changed.ends_with("/cfg/a.yaml"),
        "{changed}"
    );
    // The binding names the touched file, from H's bytes to the head's.
    let [(name, bound)] = previewed.binding.names.iter().collect::<Vec<_>>()[..] else {
        panic!("{:?}", previewed.binding);
    };
    assert_eq!(name.as_str(), "cfg/a.yaml");
    assert_eq!(bound.after.unwrap().kind, EntryKind::File);
    assert_ne!(bound.before, bound.after);
    assert!(
        previewed.diff.contains("-a: 1") && previewed.diff.contains("+a: 2"),
        "{}",
        previewed.diff
    );
    assert!(previewed.diff.contains("a/a.yaml"), "{}", previewed.diff);

    let number = w.bridge.submit(previewed.tip, Slot::Next).unwrap().0;
    assert_eq!(number, n(1));
    // The same tip again is not queued twice.
    assert_eq!(w.bridge.submit(previewed.tip, Slot::Next).unwrap().0, n(1));
    let run = w.live_run();
    let [(landed_number, Verdict::Landed { at })] = run.verdicts.as_slice() else {
        panic!("{run:?}");
    };
    assert_eq!(*landed_number, n(1));
    assert_eq!(w.read("cfg/a.yaml").unwrap(), b"a: 2\n");
    assert_eq!(
        w.bridge.verdict(n(1), previewed.tip).unwrap(),
        Some(Verdict::Landed { at: *at })
    );
    // R is the landed tree.
    let landed_files = git(&[
        "-C",
        bridge.to_str().unwrap(),
        "rev-parse",
        &format!("{}:files", w.root()),
    ]);
    assert_eq!(landed_files, previewed.bound.to_string());
    // The landed root projected with the head as its second parent.
    let files = w.files_tip();
    let projected = w.bridge.project(w.root(), Some(files), Some(head)).unwrap();
    let parents = git(&[
        "-C",
        bridge.to_str().unwrap(),
        "log",
        "-1",
        "--format=%P",
        &projected.to_string(),
    ]);
    assert_eq!(parents, format!("{files} {head}"));
    assert_eq!(
        w.bridge.projection_tree(w.root()).unwrap(),
        previewed.key.input.0,
        "the check input is the landed root's projection"
    );
    assert_eq!(w.bridge.moved_in_a_row().unwrap(), 0);
}

/// A root that moves under a queued tip gets it held `moved`; a new preview
/// on the new root binds the same change (no new review needed) with a new
/// check input, and `--replace N` of it lands. A save to the touched file
/// itself refuses the request instead.
#[test]
fn a_moved_root_holds_the_tip_then_a_replace_lands_it() {
    let mut w = World::new();
    let head = w.request(1, w.files_tip(), &[("a.yaml", Some(b"a: 2\n"))]);
    let first = w.preview(1, head).unwrap();
    let number = w.bridge.submit(first.tip, Slot::Next).unwrap().0;
    // The workload saves another projected file before the live run.
    save(&w.agent, "cfg/b.yaml", b"b: 2\n");
    let run = w.live_run();
    let [
        (
            _,
            Verdict::Held {
                reason: HoldReason::Moved,
                ..
            },
        ),
    ] = run.verdicts.as_slice()
    else {
        panic!("{run:?}");
    };
    assert!(matches!(
        w.bridge.verdict(number, first.tip).unwrap(),
        Some(Verdict::Held {
            reason: HoldReason::Moved,
            ..
        })
    ));
    assert_eq!(w.bridge.moved_in_a_row().unwrap(), 1);
    let second = w.preview(1, head).unwrap();
    assert_eq!(
        second.key.binding, first.key.binding,
        "the same change bound"
    );
    assert_ne!(second.key.input, first.key.input, "a new check input");
    assert_ne!(second.tip, first.tip);
    assert_eq!(
        w.bridge
            .submit(second.tip, Slot::Replace(number))
            .unwrap()
            .0,
        number
    );
    let run = w.live_run();
    assert!(
        matches!(run.verdicts.as_slice(), [(_, Verdict::Landed { .. })]),
        "{run:?}"
    );
    assert_eq!(w.read("cfg/a.yaml").unwrap(), b"a: 2\n");
    assert_eq!(
        w.read("cfg/b.yaml").unwrap(),
        b"b: 2\n",
        "the workload's save kept"
    );
    assert_eq!(w.bridge.moved_in_a_row().unwrap(), 0);

    // A save to a file a request touches refuses it: no merge.
    let head = w.request(2, w.files_tip(), &[("b.yaml", Some(b"b: 3\n"))]);
    save(&w.agent, "cfg/b.yaml", b"b: workload\n");
    let refused = w.preview(2, head).unwrap_err();
    assert!(
        matches!(&refused, Refusal::VolumeChanged { paths } if paths.len() == 1 && paths[0].as_str() == "cfg/b.yaml"),
        "{refused:?}"
    );
}

/// A withdrawal after the patch landed: the skip is pushed and the queue
/// keeps the landing, so the withdrawn tip reads landed ("landed before
/// withdrawal"). A withdrawal before the run: the live skip is judged
/// `skipped`, and the withdrawn tip has no verdict.
#[test]
fn a_withdrawal_after_landing_reads_landed_before_withdrawal() {
    let mut w = World::new();
    let head = w.request(1, w.files_tip(), &[("a.yaml", Some(b"a: 2\n"))]);
    let previewed = w.preview(1, head).unwrap();
    let number = w.bridge.submit(previewed.tip, Slot::Next).unwrap().0;
    let run = w.live_run();
    assert!(
        matches!(run.verdicts.as_slice(), [(_, Verdict::Landed { .. })]),
        "{run:?}"
    );
    // Withdrawn after it landed.
    w.bridge.submit(previewed.tip, Slot::Skip(number)).unwrap();
    w.live_run();
    assert!(
        matches!(
            w.bridge.verdict(number, previewed.tip).unwrap(),
            Some(Verdict::Landed { .. })
        ),
        "landed before withdrawal"
    );
    assert_eq!(w.read("cfg/a.yaml").unwrap(), b"a: 2\n");

    // Withdrawn before any run judged it.
    let files = w
        .bridge
        .project(w.root(), Some(w.files_tip()), Some(head))
        .unwrap();
    w.push_files(files);
    let head = w.request(2, w.files_tip(), &[("b.yaml", Some(b"b: 2\n"))]);
    let previewed = w.preview(2, head).unwrap();
    let number = w.bridge.submit(previewed.tip, Slot::Next).unwrap().0;
    assert_eq!(number, n(2), "the skip replaced 1");
    w.bridge.submit(previewed.tip, Slot::Skip(number)).unwrap();
    let run = w.live_run();
    assert!(
        matches!(run.verdicts.as_slice(), [(_, Verdict::Skipped)]),
        "{run:?}"
    );
    assert_eq!(w.bridge.verdict(number, previewed.tip).unwrap(), None);
    assert_eq!(w.read("cfg/b.yaml").unwrap(), b"b: 1\n", "never landed");
}

/// The projection is deterministic: the same root gives the same commit,
/// from another repository too, holding only projected names (no excluded
/// file, no database member, nothing outside the path), with its trailers.
#[test]
fn the_projection_is_deterministic() {
    let w = World::new();
    let root = w.root();
    let mut other = bridge_at(&w.dir.path().join("other.git"), &w.home());
    other.refs().unwrap();
    let mut bridge = bridge_at(w.bridge.dir(), &w.home());
    let one = bridge.project(root, None, None).unwrap();
    assert_eq!(bridge.project(root, None, None).unwrap(), one);
    assert_eq!(other.project(root, None, None).unwrap(), one);
    assert_eq!(one, w.files_tip(), "the files branch's first projection");
    assert_eq!(
        names(w.bridge.dir(), &one.to_string()),
        ["a.yaml", "b.yaml"]
    );
    let message = git(&[
        "-C",
        w.bridge.dir().to_str().unwrap(),
        "log",
        "-1",
        "--format=%B",
        &one.to_string(),
    ]);
    assert!(
        message.contains(&format!("Agentfs-Root: {root}")),
        "{message}"
    );
    assert!(
        message.contains(&format!("Agentfs-Volume-Id: {VOLUME_ID}")),
        "{message}"
    );
}

/// The preview's refusals: a commit touching a name that is not projected
/// (an excluded file, a database member, a workflow), a base that is no
/// projection (a merged request's own commit), a head sharing no history,
/// and rules that could not be read.
#[test]
fn a_preview_refuses_what_the_bridge_does_not_project() {
    let mut w = World::new();
    let tip = w.files_tip();
    for name in ["secret.env", "db.sqlite", ".github/workflows/ci.yml"] {
        let head = w.request(1, tip, &[(name, Some(b"x\n"))]);
        let refused = w.preview(1, head).unwrap_err();
        assert!(
            matches!(&refused, Refusal::NotProjected { commit, paths } if *commit == head && paths == &[name.to_owned()]),
            "{name}: {refused:?}"
        );
    }
    // A bad intermediate commit, put right later, still refuses.
    let bad = w.request(1, tip, &[("secret.env", Some(b"x\n"))]);
    let fixed = w.request(1, bad, &[("secret.env", None), ("a.yaml", Some(b"a: 3\n"))]);
    assert!(
        matches!(w.preview(1, fixed), Err(Refusal::NotProjected { commit, .. }) if commit == bad)
    );
    // A head on a merged request's commit: its merge base is no projection.
    let merged = w.request(2, tip, &[("a.yaml", Some(b"a: 2\n"))]);
    let projection = w.bridge.project(w.root(), Some(tip), Some(merged)).unwrap();
    w.push_files(projection);
    let continued = w.request(3, merged, &[("b.yaml", Some(b"b: 2\n"))]);
    assert_eq!(w.preview(3, continued), Err(Refusal::BaseNotProjection));
    // A head that shares no history with the files branch.
    let forge = w.forge();
    let tree = git_dir(&forge, &["mktree"], None, b"");
    let orphan = git_dir(&forge, &["commit-tree", &tree, "-m", "orphan"], None, b"");
    git_dir(
        &forge,
        &["update-ref", "refs/heads/orphan", &orphan],
        None,
        b"",
    );
    w.fetch_forge();
    assert_eq!(
        w.preview(4, orphan.parse().unwrap()),
        Err(Refusal::NoProjection)
    );
    // Rules that cannot be read: every request refused.
    let mut blind = VolumeBridge::open(
        &w.dir.path().join("blind.git"),
        BridgeSettings {
            volume: VolumeName::parse("notes").unwrap(),
            volume_id: VOLUME_ID.to_owned(),
            remote: w.home().to_str().unwrap().to_owned(),
            path: Some(agentfs_contracts::paths::TreeName::new("cfg").unwrap()),
            identity: Identity {
                name: "agentfs-bridge".to_owned(),
                email: "bridge@example.invalid".to_owned(),
            },
        },
        None,
    )
    .unwrap();
    let ask = PreviewAsk {
        request: RequestId(5),
        head: continued,
        files_tip: w.files_tip(),
        root: w.root(),
    };
    assert_eq!(blind.preview(&ask).unwrap(), Err(Refusal::RulesUnreadable));
}

/// The preview's cost on a large root, from history objects only: a root
/// of `AGENTFS_BRIDGE_PREVIEW_FILES` files (2,000 by default; the figure in
/// docs/library/service.md is for 120,000) laid out as the volume's
/// history lays them out, one file changed by a request. Printed, not
/// judged.
#[test]
fn the_previews_cost_on_a_large_root() {
    let files: usize = std::env::var("AGENTFS_BRIDGE_PREVIEW_FILES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(2_000);
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home.git");
    git(&["init", "-q", "--bare", home.to_str().unwrap()]);
    // A root commit: `files/<aa>/<bb>/cfg/d<k>/f<i>.yaml`, each its own blob,
    // written by one `git fast-import` into one pack.
    let mut stream = String::new();
    for i in 0..files {
        let bytes = format!("v: {i}\n");
        stream.push_str(&format!(
            "blob\nmark :{}\ndata {}\n{bytes}\n",
            i + 1,
            bytes.len()
        ));
    }
    stream.push_str("commit refs/heads/root\ncommitter root <root@example.invalid> 1700000000 +0000\ndata 4\nroot\n");
    for i in 0..files {
        let name =
            agentfs_contracts::paths::TreeName::new(format!("cfg/d{}/f{i}.yaml", i % 100)).unwrap();
        let entry = agentfs_engine::layout::file_entry(&name).unwrap();
        stream.push_str(&format!("M 100644 :{} {entry}\n", i + 1));
    }
    stream.push('\n');
    git_dir(&home, &["fast-import", "--quiet"], None, stream.as_bytes());
    let root = git_dir(&home, &["rev-parse", "refs/heads/root"], None, b"");
    let root_ref = prefix().carried(agentfs_contracts::replication::CarriedRef::Root);
    git_dir(&home, &["update-ref", root_ref.as_str(), &root], None, b"");
    let forge = dir.path().join("forge.git");
    git(&["init", "-q", "--bare", forge.to_str().unwrap()]);

    let mut bridge = bridge_at(&dir.path().join("bridge.git"), &home);
    bridge.refs().unwrap();
    let root: CommitId = root.parse().unwrap();
    let started = Instant::now();
    let files_tip = bridge.project(root, None, None).unwrap();
    let projected = started.elapsed();
    git(&[
        "-C",
        bridge.dir().to_str().unwrap(),
        "push",
        "-q",
        forge.to_str().unwrap(),
        &format!("{files_tip}:refs/heads/files"),
    ]);
    // A request changing one file, made on the forge.
    let index = dir.path().join("forge-index");
    git_dir(
        &forge,
        &["read-tree", &files_tip.to_string()],
        Some(&index),
        b"",
    );
    let blob = git_dir(
        &forge,
        &["hash-object", "-w", "--stdin"],
        None,
        b"v: changed\n",
    );
    git_dir(
        &forge,
        &["update-index", "--index-info"],
        Some(&index),
        format!("100644 {blob}\td7/f7.yaml\n").as_bytes(),
    );
    let tree = git_dir(&forge, &["write-tree"], Some(&index), b"");
    let head = git_dir(
        &forge,
        &[
            "commit-tree",
            &tree,
            "-p",
            &files_tip.to_string(),
            "-m",
            "one",
        ],
        None,
        b"",
    );
    git_dir(&forge, &["update-ref", "refs/heads/pr-1", &head], None, b"");
    bridge
        .fetch(forge.to_str().unwrap(), &["+refs/heads/*:refs/forge/*"])
        .unwrap();
    let ask = PreviewAsk {
        request: RequestId(1),
        head: head.parse().unwrap(),
        files_tip,
        root,
    };
    // The first preview on `H`, from a bridge that has not listed it yet,
    // then a second request's on the same `H`, which starts from the
    // projection kept.
    let mut cold = bridge_at(bridge.dir(), &home);
    let started = Instant::now();
    let previewed = cold.preview(&ask).unwrap().unwrap();
    let first = started.elapsed();
    assert_eq!(previewed.binding.names.len(), 1);
    let started = Instant::now();
    let again = cold.preview(&ask).unwrap().unwrap();
    let warm = started.elapsed();
    assert_eq!(again, previewed);
    println!(
        "bridge preview on a root of {files} files: the first on its root {:.2} s, another on \
         the same root {:.2} s (the projection alone {:.2} s)",
        first.as_secs_f64(),
        warm.as_secs_f64(),
        projected.as_secs_f64()
    );
}

/// The files branch's names and modes of `root`'s projection.
fn projected_modes(w: &World, root: CommitId) -> Vec<(String, String)> {
    let tree = w.bridge.projection_tree(root).unwrap();
    git(&[
        "-C",
        w.bridge.dir().to_str().unwrap(),
        "ls-tree",
        "-r",
        &tree.to_string(),
    ])
    .lines()
    .map(|line| {
        let (meta, name) = line.split_once('\t').unwrap();
        (name.to_owned(), meta.split(' ').next().unwrap().to_owned())
    })
    .collect()
}

/// A request that deletes a file, adds a symlink and sets an executable
/// bit lands each live, as the volume's history then holds it.
#[test]
fn a_deletion_a_symlink_and_an_exec_bit_land() {
    let mut w = World::new();
    let head = w.request_modes(
        1,
        w.files_tip(),
        &[
            ("b.yaml", None),
            ("link", Some((0o120000, b"a.yaml".as_slice()))),
            ("a.yaml", Some((0o100755, b"a: 1\n".as_slice()))),
        ],
    );
    let previewed = w.preview(1, head).unwrap();
    let kinds: Vec<_> = previewed
        .binding
        .names
        .iter()
        .map(|(name, bound)| (name.as_str(), bound.after.map(|e| e.kind)))
        .collect();
    assert_eq!(
        kinds,
        [
            ("cfg/a.yaml", Some(EntryKind::Executable)),
            ("cfg/b.yaml", None),
            ("cfg/link", Some(EntryKind::Link)),
        ]
    );
    w.bridge.submit(previewed.tip, Slot::Next).unwrap();
    let run = w.live_run();
    assert!(
        matches!(run.verdicts.as_slice(), [(_, Verdict::Landed { .. })]),
        "{run:?}"
    );
    assert_eq!(w.read("cfg/b.yaml"), None, "deleted");
    assert_eq!(
        projected_modes(&w, w.root()),
        [
            ("a.yaml".to_owned(), "100755".to_owned()),
            ("link".to_owned(), "120000".to_owned()),
        ]
    );
    assert_eq!(
        w.bridge.projection_tree(w.root()).unwrap(),
        previewed.key.input.0,
        "the check input is the landed root's projection"
    );
}

/// A gitlink, in a commit between the base and the head or in the head
/// itself, refuses the request: the volume holds no such entry. Read as
/// missing it would have deleted the file.
#[test]
fn a_gitlink_refuses_the_request() {
    let mut w = World::new();
    let gitlink = Some((
        0o160000,
        b"0123456789012345678901234567890123456789".as_slice(),
    ));
    let head = w.request_modes(1, w.files_tip(), &[("a.yaml", gitlink)]);
    let refused = w.preview(1, head).unwrap_err();
    assert_eq!(
        refused,
        Refusal::UnsupportedEntry {
            commit: head,
            paths: vec!["a.yaml".to_owned()]
        }
    );
    // Put right by a later commit: the earlier one still refuses.
    let fixed = w.request(1, head, &[("a.yaml", Some(b"a: 9\n"))]);
    assert!(
        matches!(w.preview(1, fixed), Err(Refusal::UnsupportedEntry { commit, .. }) if commit == head)
    );
}

/// More commits between the base and the head than the bridge checks one
/// by one refuses the request before any is read.
#[test]
fn too_many_commits_refuse_the_request() {
    let mut w = World::new();
    let mut head = w.files_tip();
    let forge = w.forge();
    let tree = git_dir(
        &forge,
        &["rev-parse", &format!("{head}^{{tree}}")],
        None,
        b"",
    );
    for _ in 0..=agentfs_contracts::bridge::MAX_REQUEST_COMMITS {
        head = git_dir(
            &forge,
            &["commit-tree", &tree, "-p", &head.to_string(), "-m", "empty"],
            None,
            b"",
        )
        .parse()
        .unwrap();
    }
    git_dir(
        &forge,
        &["update-ref", "refs/heads/pr-1", &head.to_string()],
        None,
        b"",
    );
    w.fetch_forge();
    assert_eq!(
        w.preview(1, head),
        Err(Refusal::TooManyCommits {
            commits: agentfs_contracts::bridge::MAX_REQUEST_COMMITS as u64 + 1
        })
    );
}

/// A request's tip is the same commit from another repository, whatever
/// either repository's git configuration says.
#[test]
fn the_tip_is_deterministic_across_repositories() {
    let mut w = World::new();
    let head = w.request(1, w.files_tip(), &[("a.yaml", Some(b"a: 2\n"))]);
    let one = w.preview(1, head).unwrap();
    // A user's configuration that would change a commit made with it: an
    // `encoding` header.
    let global = w.dir.path().join("gitconfig");
    std::fs::write(&global, "[i18n]\n\tcommitEncoding = ISO-8859-1\n").unwrap();
    // SAFETY: nextest runs each test in its own process, and this one
    // starts no thread that reads the environment.
    unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &global) };
    let mut other = bridge_at(&w.dir.path().join("other.git"), &w.home());
    other.refs().unwrap();
    other
        .fetch(w.forge().to_str().unwrap(), &["+refs/heads/*:refs/forge/*"])
        .unwrap();
    let ask = PreviewAsk {
        request: RequestId(1),
        head,
        files_tip: w.files_tip(),
        root: w.root(),
    };
    let two = other.preview(&ask).unwrap().unwrap();
    assert_eq!(two.tip, one.tip);
    assert_eq!(two.key, one.key);
    assert_eq!(two.bound, one.bound);
}
