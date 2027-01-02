//! The chart's git server's gate on real repositories: the real
//! `agentfs server-gate` over real git, and the image's hooks that keep a
//! push's promise (docs/csi.md, "The git server").

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const NAME: &str = "home/01010101-0101-4101-8101-010101010101";

struct Server {
    dir: tempfile::TempDir,
}

fn run(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Server {
    /// A server's directories, with one empty repository.
    fn new() -> Self {
        let server = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for dir in ["shared", "gate"] {
            fs::create_dir(server.dir.path().join(dir)).unwrap();
        }
        fs::create_dir_all(server.repo()).unwrap();
        server.git(&["init", "--quiet", "--bare", "--initial-branch=main"]);
        server.git(&["config", "http.receivepack", "true"]);
        // As the server's system config says (homes.gitconfig).
        server.git(&["config", "core.logAllRefUpdates", "always"]);
        server
    }

    /// One whose repository holds two commits on `main`, the first packed.
    fn with_history() -> Self {
        let server = Self::new();
        server.commit("one", "first");
        server.git(&["repack", "-qad"]);
        server.commit("two", "second");
        server
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repos").join(format!("{NAME}.git"))
    }

    fn git_with(&self, args: &[&str], input: &[u8]) -> String {
        let out = run(
            Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .arg("--git-dir")
                .arg(self.repo())
                .args(args),
            input,
        );
        assert!(out.status.success(), "git {args:?}: {out:?}");
        text(&out.stdout).trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_with(args, b"")
    }

    /// `main` moved to a commit of one file holding `content`: its blob.
    fn commit(&self, message: &str, content: &str) -> String {
        let blob = self.git_with(&["hash-object", "-w", "--stdin"], content.as_bytes());
        let tree = self.git_with(&["mktree"], format!("100644 blob {blob}\tf\n").as_bytes());
        let mut args = vec!["commit-tree", &tree, "-m", message];
        let was = run(
            Command::new("git").arg("--git-dir").arg(self.repo()).args([
                "rev-parse",
                "--verify",
                "-q",
                "refs/heads/main",
            ]),
            b"",
        );
        let was = text(&was.stdout).trim().to_owned();
        if !was.is_empty() {
            args.extend(["-p", &was]);
        }
        let commit = self.git(&args);
        self.git(&["update-ref", "refs/heads/main", &commit]);
        blob
    }

    fn loose(&self, id: &str) -> PathBuf {
        self.repo().join("objects").join(&id[..2]).join(&id[2..])
    }

    fn agentfs(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentfs"));
        command.args(args);
        command
    }

    fn gate(&self, command: &str) -> Command {
        let mut gate = self.agentfs(&["server-gate", command]);
        for (flag, dir) in [
            ("--repos", "repos"),
            ("--gate", "gate"),
            ("--shared", "shared"),
        ] {
            gate.arg(flag).arg(self.dir.path().join(dir));
        }
        gate
    }

    fn check(&self) -> Output {
        run(self.gate("check").arg(NAME), b"")
    }

    /// The front's answer to one request, its header lines first.
    fn ask(&self, rest: &str, query: &str, version: &str, body: &[u8]) -> String {
        let backend = Command::new("git").arg("--exec-path").output().unwrap();
        let backend = Path::new(text(&backend.stdout).trim()).join("git-http-backend");
        let out = run(
            self.gate("front")
                .arg("--backend")
                .arg(backend)
                .env("GIT_PROJECT_ROOT", self.dir.path().join("repos"))
                .env("GIT_HTTP_EXPORT_ALL", "")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("REMOTE_USER", "writer")
                .env("PATH_INFO", format!("/{NAME}.git/{rest}"))
                .env("QUERY_STRING", query)
                .env(
                    "REQUEST_METHOD",
                    if body.is_empty() { "GET" } else { "POST" },
                )
                .env("CONTENT_TYPE", "application/x-git-upload-pack-request")
                .env("CONTENT_LENGTH", body.len().to_string())
                .env("HTTP_GIT_PROTOCOL", version),
            body,
        );
        text(&out.stdout)
    }

    fn list_for_a_push(&self) -> String {
        self.ask("info/refs", "service=git-receive-pack", "", b"")
    }

    fn close(&self) {
        fs::write(self.dir.path().join("shared/closed"), "it lost a write\n").unwrap();
    }
}

const LS_REFS: &[u8] = b"0014command=ls-refs\n0000";

#[test]
fn a_repository_is_served_only_once_found_whole() {
    let server = Server::with_history();
    let answer = server.list_for_a_push();
    assert!(answer.starts_with("Status: 503"), "{answer}");
    assert!(answer.contains("Retry-After:"), "{answer}");
    let out = server.check();
    assert!(out.status.success(), "{out:?}");
    assert!(server.list_for_a_push().contains("refs/heads/main"));
    // Protocol 2, whose list is a request of its own.
    let fetch = "service=git-upload-pack";
    let offered = server.ask("info/refs", fetch, "version=2", b"");
    assert!(offered.contains("ls-refs"), "{offered}");
    let list = server.ask("git-upload-pack", "", "version=2", LS_REFS);
    assert!(list.contains("refs/heads/main"), "{list}");
}

#[test]
fn a_new_repository_needs_no_check() {
    let server = Server::new();
    let answer = server.list_for_a_push();
    assert!(!answer.contains("503"), "{answer}");
    assert!(answer.contains("receive-pack"), "{answer}");
}

#[test]
fn a_repository_that_lost_its_refs_is_damaged() {
    let server = Server::with_history();
    fs::remove_file(server.repo().join("refs/heads/main")).unwrap();
    let out = server.check();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("agentfs: repository damaged: home/"));
    assert!(server.list_for_a_push().starts_with("Status: 503"));
}

/// Its objects are moved in, then the hook syncs, then its refs move: a server
/// killed in between told nobody anything.
/// Mutation: objects and no ref are damage → red.
#[test]
fn a_repository_whose_first_push_was_cut_opens() {
    let server = Server::new();
    let cut = |lock: &str| {
        server.git_with(&["hash-object", "-w", "--stdin"], b"pushed");
        fs::write(server.repo().join(lock), "").unwrap();
        let out = server.check();
        assert!(out.status.success(), "{out:?}");
        fs::remove_dir_all(server.dir.path().join("gate/home")).unwrap();
    };
    cut("refs/heads/main.lock");
    // Killed later: the reflog is written, and the ref still locked.
    fs::create_dir_all(server.repo().join("logs/refs/heads")).unwrap();
    fs::write(server.repo().join("logs/refs/heads/main"), "moved\n").unwrap();
    cut("refs/heads/main.lock");
    // Not locked, it had moved.
    assert_eq!(server.check().status.code(), Some(1));
}

/// Mutation: any repository with nothing in it opens → red.
#[test]
fn an_empty_repository_that_lost_its_head_stays_closed() {
    let server = Server::new();
    fs::write(server.repo().join("HEAD"), "").unwrap();
    assert!(server.list_for_a_push().starts_with("Status: 503"));
    assert_eq!(server.check().status.code(), Some(1));
}

/// Git keeps a file it finds under an object's name: left there, a bad one
/// would stand for the object a later push sends again.
/// Mutation: leave it in place → red.
#[test]
fn a_bad_object_does_not_outlive_the_check() {
    let server = Server::with_history();
    let id = server.git_with(&["hash-object", "-w", "--stdin"], b"sent again");
    fs::remove_file(server.loose(&id)).unwrap();
    fs::write(server.loose(&id), "").unwrap();
    assert!(server.check().status.success());
    assert!(server.repo().join("agentfs-damaged").join(&id).exists());
    server.git_with(&["hash-object", "-w", "--stdin"], b"sent again");
    assert_eq!(server.git(&["cat-file", "-p", &id]), "sent again");
}

/// A clean-up cut between its pack and the loose files it replaces.
/// Mutation: a bad loose file a ref's id names is damage → red.
#[test]
fn a_bad_copy_of_a_packed_object_is_no_damage() {
    let server = Server::with_history();
    let blob = server.commit("three", "third");
    server.git(&["repack", "-qa"]);
    assert!(server.loose(&blob).exists());
    fs::remove_file(server.loose(&blob)).unwrap();
    fs::write(server.loose(&blob), "").unwrap();
    let out = server.check();
    assert!(out.status.success(), "{out:?}");
}

/// What a check keeps for the next one closes nothing when it cannot be kept.
#[test]
fn a_check_whose_note_cannot_be_written_opens_all_the_same() {
    let server = Server::with_history();
    fs::create_dir(server.repo().join("agentfs-gate.json")).unwrap();
    let out = server.check();
    assert!(out.status.success(), "{out:?}");
}

/// Each way a power cut leaves a repository, and the check's word for it.
#[test]
fn what_a_power_cut_takes_is_damage() {
    type Harm = fn(&Server);
    let harms: [(&str, Harm); 7] = [
        ("an empty ref", |s| {
            fs::write(s.repo().join("refs/heads/main"), "").unwrap();
        }),
        ("a ref to nothing", |s| {
            fs::write(s.repo().join("refs/heads/main"), format!("{:040}\n", 7)).unwrap();
        }),
        ("a missing blob", |s| {
            let blob = s.commit("three", "third");
            fs::remove_file(s.loose(&blob)).unwrap();
        }),
        ("an empty blob", |s| {
            let blob = s.commit("three", "third");
            fs::remove_file(s.loose(&blob)).unwrap();
            fs::write(s.loose(&blob), "").unwrap();
        }),
        ("another object's bytes", |s| {
            let blob = s.commit("three", "third");
            let other = s.git_with(&["hash-object", "-w", "--stdin"], b"other");
            fs::remove_file(s.loose(&blob)).unwrap();
            fs::copy(s.loose(&other), s.loose(&blob)).unwrap();
        }),
        ("an empty commit", |s| {
            let commit = s.git(&["rev-parse", "main"]);
            fs::remove_file(s.loose(&commit)).unwrap();
            fs::write(s.loose(&commit), "").unwrap();
        }),
        ("a changed pack", |s| {
            let packs = s.repo().join("objects/pack");
            let pack = fs::read_dir(packs)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.extension().is_some_and(|e| e == "pack"))
                .unwrap();
            let mut bytes = fs::read(&pack).unwrap();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
            fs::remove_file(&pack).unwrap();
            fs::write(&pack, bytes).unwrap();
        }),
    ];
    for (what, harm) in harms {
        let server = Server::with_history();
        harm(&server);
        let out = server.check();
        assert_eq!(out.status.code(), Some(1), "{what}: {out:?}");
        assert!(
            server.list_for_a_push().starts_with("Status: 503"),
            "{what}"
        );
    }
}

#[test]
fn what_no_ref_needs_does_not_close_a_repository() {
    let server = Server::with_history();
    // A push cut before its refs moved.
    let stray = server.git_with(&["hash-object", "-w", "--stdin"], b"stray");
    fs::remove_file(server.loose(&stray)).unwrap();
    fs::write(server.loose(&stray), "").unwrap();
    // A clean-up cut before its pack had an index: git does not see it.
    fs::write(server.repo().join("objects/pack/pack-1.pack"), "PACK").unwrap();
    // A push cut while its refs moved.
    let locks = ["refs/heads/main.lock", "packed-refs.lock"].map(|l| server.repo().join(l));
    for lock in &locks {
        fs::write(lock, "").unwrap();
    }
    let out = server.check();
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains(&stray), "{out:?}");
    assert!(locks.iter().all(|lock| !lock.exists()));
    assert!(server.list_for_a_push().contains("refs/heads/main"));
}

/// A repository opens with a commit-graph, without waiting for a push.
/// Mutation: write none → red.
#[test]
fn a_repository_opens_with_a_commit_graph() {
    let server = Server::with_history();
    let chain = "objects/info/commit-graphs/commit-graph-chain";
    let chain = server.repo().join(chain);
    assert!(!chain.exists());
    assert!(server.check().status.success());
    assert!(chain.exists());
    server.git(&["commit-graph", "verify"]);
}

/// git would take a commit's parents and tree from the graph: a damaged graph
/// fails a whole repository, and a whole one hides a commit that is gone.
/// Mutations: leave the damaged graph; read commits from the graph → red.
#[test]
fn a_commit_graph_neither_closes_nor_vouches_for_a_repository() {
    let write = ["commit-graph", "write", "--reachable", "--split"];
    let server = Server::with_history();
    server.git(&write);
    let graphs = server.repo().join("objects/info/commit-graphs");
    let chain = fs::read_to_string(graphs.join("commit-graph-chain")).unwrap();
    let layer = graphs.join(format!("graph-{}.graph", chain.trim()));
    let mut bytes = fs::read(&layer).unwrap();
    let end = bytes.len() - 20;
    bytes[end - 40..end].fill(0x5a);
    fs::remove_file(&layer).unwrap();
    fs::write(&layer, bytes).unwrap();
    let out = server.check();
    assert!(out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("damaged commit-graph"),
        "{out:?}"
    );
    server.git(&["commit-graph", "verify"]);

    let server = Server::with_history();
    let commit = server.git(&["rev-parse", "main"]);
    server.commit("three", "third");
    server.git(&write);
    fs::remove_file(server.loose(&commit)).unwrap();
    let out = server.check();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn a_repair_opens_a_damaged_repository() {
    let server = Server::with_history();
    let blob = server.commit("three", "third");
    let kept = fs::read(server.loose(&blob)).unwrap();
    fs::remove_file(server.loose(&blob)).unwrap();
    assert_eq!(server.check().status.code(), Some(1));
    fs::write(server.loose(&blob), kept).unwrap();
    assert!(server.check().status.success());
    assert!(server.list_for_a_push().contains("refs/heads/main"));
}

#[test]
fn a_pack_is_read_whole_once() {
    let server = Server::with_history();
    let read = |out: &Output| {
        text(&out.stderr)
            .lines()
            .find(|l| l.contains("whole and open"))
            .unwrap()
            .to_owned()
    };
    assert!(read(&server.check()).contains("1 new packs"));
    // The next start.
    fs::remove_dir_all(server.dir.path().join("gate")).unwrap();
    assert!(read(&server.check()).contains("0 new packs"));
}

#[test]
fn every_whole_repository_opens_at_a_start() {
    let server = Server::with_history();
    let out = run(&mut server.gate("open-all"), b"");
    assert!(out.status.success(), "{out:?}");
    assert!(server.list_for_a_push().contains("refs/heads/main"));
}

/// A list is read, then synced: with nothing to sync by, it is not given.
/// Mutation: answer without the sync → red.
#[test]
fn a_ref_list_waits_for_the_disk() {
    let server = Server::with_history();
    assert!(server.check().status.success());
    fs::remove_dir(server.dir.path().join("shared")).unwrap();
    assert!(server.list_for_a_push().starts_with("Status: 503"));
    let list = server.ask("git-upload-pack", "", "version=2", LS_REFS);
    assert!(list.starts_with("Status: 503"), "{list}");
    // What names no ref needs no sync.
    let fetch = "service=git-upload-pack";
    let offered = server.ask("info/refs", fetch, "version=2", b"");
    assert!(offered.contains("ls-refs"), "{offered}");
}

/// Mutation: a hook that does not sync → red.
#[test]
fn a_closed_server_names_no_ref_and_moves_none() {
    let server = Server::with_history();
    assert!(server.check().status.success());
    server.close();
    assert!(server.list_for_a_push().starts_with("Status: 503"));
    let list = server.ask("git-upload-pack", "", "version=2", LS_REFS);
    assert!(list.starts_with("Status: 503"), "{list}");
    let shared = server.dir.path().join("shared");
    let hook = |args: &[&str], input: &[u8]| {
        run(
            server
                .agentfs(&["server-hook"])
                .args(args)
                .arg("--shared")
                .arg(&shared)
                .env("GIT_DIR", server.repo()),
            input,
        )
    };
    let report = b"unpack ok\nok refs/heads/main\n";
    assert!(
        !hook(&["reference-transaction", "prepared"], b"")
            .status
            .success()
    );
    assert!(
        hook(&["reference-transaction", "aborted"], b"")
            .status
            .success()
    );
    let out = hook(&["receive-report"], report);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "nothing is said to have landed");
    fs::remove_file(shared.join("closed")).unwrap();
    assert!(
        hook(&["reference-transaction", "prepared"], b"")
            .status
            .success()
    );
    assert_eq!(hook(&["receive-report"], report).stdout, report);
}
