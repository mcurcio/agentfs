//! The chart's git server's clean-up as the image runs it: a push, under the
//! server's git and settings (`examples/docker/git-server/homes.gitconfig`),
//! ends by asking the real `hooks/pre-auto-gc`, which runs the real
//! `agentfs`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agentfs_git::geometry::LARGE_BYTES;

fn image() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/docker/git-server")
}

/// The git the server's image runs, where CI builds it
/// (.github/actions/server-git); `AGENTFS_SERVER_GIT` names another place.
fn server_git() -> PathBuf {
    let git = std::env::var_os("AGENTFS_SERVER_GIT")
        .map_or_else(|| "/opt/agentfs-server-git/bin/git".into(), PathBuf::from);
    assert!(
        git.exists(),
        "no {}: build it with `ci/install-git.sh /opt/agentfs-server-git \
         examples/docker/git-server/git-release`, or set AGENTFS_SERVER_GIT",
        git.display()
    );
    git
}

/// What the server's git prints on the repository `dir`, which must succeed.
fn git_in(dir: &Path, path: String, args: &[&str], input: &str) -> String {
    use std::io::Write as _;
    let mut child = Command::new(server_git())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("PATH", path)
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A repository of the server, with the directory the server's processes
/// share and the log the hook writes.
struct Server {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl Server {
    /// A clean-up is due at `loose` loose objects, and the push waits for it.
    fn new(loose: i32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo.git");
        let bin = dir.path().join("bin");
        for made in [&repo, &bin, &dir.path().join("shared")] {
            std::fs::create_dir_all(made).unwrap();
        }
        std::fs::write(dir.path().join("log"), "").unwrap();
        let agentfs = bin.join("agentfs");
        std::fs::write(
            &agentfs,
            format!(
                "#!/bin/sh\nexec '{}' \"$@\" --shared '{shared}' --log '{log}'\n",
                env!("CARGO_BIN_EXE_agentfs"),
                shared = dir.path().join("shared").display(),
                log = dir.path().join("log").display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agentfs, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The image's hook names the container's log: here, the shim does.
        let hooks = dir.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let hook = std::fs::read_to_string(image().join("hooks/pre-auto-gc")).unwrap();
        assert!(hook.contains(" --log /proc/1/fd/2\n"), "{hook}");
        let hook = hook.replace(" --log /proc/1/fd/2\n", "\n");
        std::fs::write(hooks.join("pre-auto-gc"), hook).unwrap();
        std::fs::set_permissions(
            hooks.join("pre-auto-gc"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let server = Self { dir, repo };
        server.ok(&["init", "--quiet", "--bare"], "");
        let mut config = std::fs::read_to_string(server.repo.join("config")).unwrap();
        config.push_str(&format!(
            "[include]\n\tpath = {}\n[core]\n\thooksPath = {}\n\
             [maintenance]\n\tautoDetach = false\n\
             [maintenance \"geometric-repack\"]\n\tauto = {loose}\n",
            image().join("homes.gitconfig").display(),
            hooks.display(),
        ));
        std::fs::write(server.repo.join("config"), config).unwrap();
        server
    }

    /// The `PATH` that finds this build's `agentfs` before any other.
    fn path(&self) -> String {
        let path = std::env::var("PATH").unwrap_or_default();
        format!("{}:{path}", self.dir.path().join("bin").display())
    }

    fn ok(&self, args: &[&str], input: &str) -> String {
        git_in(&self.repo, self.path(), args, input)
    }

    /// Pushes a commit to a branch of its own, and waits for the clean-up.
    fn push(&self, name: &str) {
        let work = self.dir.path().join(format!("{name}.git"));
        std::fs::create_dir(&work).unwrap();
        let work = |args: &[&str], input| git_in(&work, self.path(), args, input);
        work(&["init", "--quiet", "--bare"], "");
        let tree = work(&["mktree"], "");
        let commit = work(&["commit-tree", &tree, "-m", name], "");
        let to = format!("{commit}:refs/heads/{name}");
        work(&["push", "--quiet", self.repo.to_str().unwrap(), &to], "");
    }

    fn blob(&self, text: &str) -> String {
        self.ok(&["hash-object", "-w", "--stdin"], text)
    }

    /// A pack of `count` blobs of its own: the pack's file, and the blobs.
    fn pack(&self, name: &str, count: u32) -> (PathBuf, Vec<String>) {
        let blobs: Vec<String> = (0..count)
            .map(|n| self.blob(&format!("{name} {n}")))
            .collect();
        (self.pack_of(&blobs), blobs)
    }

    /// Writes `objects` into a pack of their own.
    fn pack_of(&self, objects: &[String]) -> PathBuf {
        let base = self.store().join("pack");
        let args = ["pack-objects", "-q", base.to_str().unwrap()];
        let hash = self.ok(&args, &(objects.join("\n") + "\n"));
        self.ok(&["prune-packed", "-q"], "");
        self.store().join(format!("pack-{hash}.pack"))
    }

    fn loose(&self, object: &str) -> PathBuf {
        self.repo
            .join("objects")
            .join(&object[..2])
            .join(&object[2..])
    }

    /// The objects of the one pack that is not in `known`.
    fn objects_of_the_new_pack(&self, known: &[&PathBuf]) -> String {
        let new: Vec<PathBuf> = self
            .packs()
            .into_iter()
            .filter(|pack| !known.contains(&pack))
            .collect();
        assert_eq!(new.len(), 1, "{new:?}\n{}", self.log());
        let idx = new[0].with_extension("idx");
        self.ok(&["verify-pack", "-v", idx.to_str().unwrap()], "")
    }

    fn store(&self) -> PathBuf {
        self.repo.join("objects/pack")
    }

    fn packs(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.store())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
            .collect()
    }

    fn graphs(&self) -> PathBuf {
        self.repo.join("objects/info/commit-graphs")
    }

    /// How many commits the commit-graph's layers hold, each found whole by
    /// git: the count that ends a layer's fanout table.
    fn commits_indexed(&self) -> u32 {
        self.ok(&["commit-graph", "verify", "--no-progress"], "");
        let chain = std::fs::read_to_string(self.graphs().join("commit-graph-chain"))
            .unwrap_or_else(|e| panic!("{e}: {}", self.log()));
        chain
            .lines()
            .map(|hash| {
                let layer = self.graphs().join(format!("graph-{hash}.graph"));
                let bytes = std::fs::read(layer).unwrap();
                // The chunk table follows the 8-byte header, 12 bytes each.
                let entry = bytes[8..].chunks(12).find(|e| e.starts_with(b"OIDF"));
                let at = u64::from_be_bytes(entry.unwrap()[4..].try_into().unwrap());
                let end = usize::try_from(at).unwrap() + 256 * 4;
                u32::from_be_bytes(bytes[end - 4..end].try_into().unwrap())
            })
            .sum()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap()
    }
}

/// Makes `pack` a file of `size` bytes, using no space: its objects where
/// they were, its checksum, which git reads on opening a pack, at the end.
fn grow(pack: &Path, size: u64) {
    use std::os::unix::fs::FileExt as _;
    let bytes = std::fs::read(pack).unwrap();
    std::fs::set_permissions(pack, std::fs::Permissions::from_mode(0o644)).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(pack).unwrap();
    file.set_len(size).unwrap();
    let checksum = &bytes[bytes.len() - 20..];
    file.write_all_at(checksum, size - 20).unwrap();
}

/// The small packs and the loose objects become one pack, whether or not the
/// repository turns git's own gc off. Nothing unreachable is dropped, however
/// old, no reflog entry expires, and the git agentfs runs reads the result.
/// Mutations: drop `maintenance.auto` or the `geometric-repack` section of
/// homes.gitconfig → red.
#[test]
fn small_packs_and_loose_objects_become_one_pack() {
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for gc_off in [false, true] {
        let server = Server::new(1);
        server.ok(&["config", "maintenance.reflog-expire.auto", "-1"], "");
        if gc_off {
            server.ok(&["config", "gc.auto", "0"], "");
        }
        let (one, mut blobs) = server.pack("one", 1);
        let (two, more) = server.pack("two", 1);
        blobs.extend(more);
        let (big, _) = server.pack("big", 100);
        let loose = server.blob("loose");
        let file = server.loose(&loose);
        for path in [&one, &two, &file] {
            let file = std::fs::File::open(path).unwrap();
            file.set_modified(old).unwrap();
        }
        blobs.push(loose);
        let tree = server.ok(&["mktree"], "");
        let commit = server.ok(&["commit-tree", &tree, "-m", "t"], "");
        server.ok(&["update-ref", "refs/heads/main", &commit], "");
        let zero = "0".repeat(40);
        let reflog = server.repo.join("logs/refs/heads/main");
        let entry = format!("{zero} {commit} t <t@example.invalid> 1000000000 +0000\tpush\n");
        std::fs::write(&reflog, &entry).unwrap();

        server.push("push-0");
        let log = server.log();
        assert!(!one.exists() && !two.exists() && !file.exists(), "{log}");
        assert!(big.exists(), "a pack of over twice their objects: {log}");
        let new = server.objects_of_the_new_pack(&[&big]);
        assert!(blobs.iter().all(|blob| new.contains(blob)), "{new}");
        assert_eq!(std::fs::read_to_string(&reflog).unwrap(), entry);
        let read = Command::new("git")
            .arg("--git-dir")
            .arg(&server.repo)
            .args(["fsck", "--strict"])
            .output()
            .unwrap();
        assert!(read.status.success(), "{read:?}");
        assert!(log.contains("clean-up started: 2 packs of "), "{log}");
        let rest = " and 4 loose objects into one, 1 packs left alone";
        assert!(log.contains(rest), "{log}");
        assert!(log.contains("clean-up ended after "), "{log}");
    }
}

/// A large pack is never merged, though the small ones hold more objects,
/// which has git merge everything; nor is one a `.keep` holds. Both are named
/// to git, which leaves their objects out of the new pack.
/// Mutations: weigh the large pack with the others; name none → red.
#[test]
fn a_large_pack_is_never_merged() {
    let server = Server::new(1000);
    let held = server.blob("large 0");
    let file = server.loose(&held);
    let bytes = std::fs::read(&file).unwrap();
    let (large, _) = server.pack("large", 10);
    grow(&large, LARGE_BYTES);
    let (kept, _) = server.pack("kept", 2);
    std::fs::write(kept.with_extension("keep"), "").unwrap();
    let (one, mut blobs) = server.pack("one", 9);
    let (two, more) = server.pack("two", 9);
    blobs.extend(more);
    // A second copy of an object the large pack holds.
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, bytes).unwrap();

    server.push("push-1");
    let log = server.log();
    assert!(large.exists() && kept.exists(), "{log}");
    assert!(!one.exists() && !two.exists() && !file.exists(), "{log}");
    let new = server.objects_of_the_new_pack(&[&large, &kept]);
    assert!(blobs.iter().all(|blob| new.contains(blob)), "{new}");
    assert!(!new.contains(&held), "{new}");

    // git weighs the large pack too, so it asks again at every push: with
    // nothing to merge, nothing is written or said.
    let packs = server.packs();
    server.push("push-2");
    assert_eq!(server.log(), log);
    assert_eq!(server.packs(), packs);
}

/// Where git asks but a large pack leaves nothing to merge, the repository
/// gets its first commit-graph, and no other: git asks at every push.
/// Mutations: write none; write at each → red.
#[test]
fn a_repository_with_nothing_to_merge_gets_one_commit_graph() {
    let server = Server::new(1000);
    let (large, _) = server.pack("large", 10);
    grow(&large, LARGE_BYTES);
    server.pack("small", 10);
    for push in ["push-1", "push-2"] {
        server.push(push);
        assert_eq!(server.commits_indexed(), 1);
        assert_eq!(server.log(), "");
    }
}

/// Each clean-up adds the new commits to the commit-graph, which git then
/// answers fetches from; what a killed write left goes, and a damaged graph
/// is written anew.
/// Mutations: write none; skip the check of it → red.
#[test]
fn a_clean_up_keeps_the_commit_graph() {
    // Each clean-up runs however few objects wait.
    let server = Server::new(-1);
    server.push("push-1");
    assert_eq!(server.commits_indexed(), 1, "{}", server.log());

    let left = ["tmp_graph_x", "commit-graph-chain.lock"].map(|name| server.graphs().join(name));
    for file in &left {
        std::fs::write(file, "x").unwrap();
    }
    server.push("push-2");
    assert!(left.iter().all(|file| !file.exists()));
    assert_eq!(server.commits_indexed(), 2, "{}", server.log());
    assert!(!server.log().contains("commit-graph"), "{}", server.log());

    let chain = server.graphs().join("commit-graph-chain");
    let zeros = vec![0; std::fs::read(&chain).unwrap().len()];
    std::fs::remove_file(&chain).unwrap();
    std::fs::write(&chain, zeros).unwrap();
    server.push("push-3");
    let log = server.log();
    assert!(log.contains("removed a damaged commit-graph\n"), "{log}");
    assert_eq!(server.commits_indexed(), 3, "{log}");
}

/// The index git's own clean-ups left names packs that go: it goes first, so
/// every object reads, with agentfs's git too, one of a merged pack and a
/// pack left alone included.
/// Mutation: leave the index → red.
#[test]
fn the_index_of_gits_own_clean_ups_goes() {
    let server = Server::new(1000);
    let (_, held) = server.pack("big", 100);
    let mut both = vec![held[0].clone()];
    both.push(server.blob("one"));
    let one = server.pack_of(&both);
    server.pack("two", 2);
    // As git's task writes it; the object of two packs is found in `one`.
    let preferred = one.file_name().unwrap().to_str().unwrap();
    let preferred = format!("--preferred-pack={preferred}");
    server.ok(&["multi-pack-index", "write", &preferred], "");
    let index = server.store().join("multi-pack-index");
    assert!(index.exists());

    server.push("push");
    assert!(!one.exists() && !index.exists(), "{}", server.log());
    for git in [server_git(), "git".into()] {
        let read = |args: &[&str]| {
            let mut git = Command::new(&git);
            let out = git.arg("--git-dir").arg(&server.repo).args(args);
            let out = out.output().unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        for object in held.iter().chain(&both) {
            read(&["cat-file", "blob", object]);
        }
        read(&["fsck", "--strict"]);
    }
}

/// Nothing goes before the disk is synced, so a clean-up stopped there keeps
/// every pack and loose object; the next one finishes its work.
/// Mutation: remove the packs before the sync → red.
#[test]
fn nothing_goes_until_the_disk_holds_the_new_pack() {
    let server = Server::new(1);
    let (one, mut blobs) = server.pack("one", 1);
    let (two, more) = server.pack("two", 1);
    blobs.extend(more);
    let loose = server.blob("loose");
    let file = server.loose(&loose);
    blobs.push(loose);
    let closed = server.dir.path().join("shared/closed");
    std::fs::write(&closed, "a write was lost").unwrap();
    server.push("push-3");
    let log = server.log();
    assert!(one.exists() && two.exists() && file.exists(), "{log}");
    assert!(log.contains("clean-up failed: "), "{log}");
    assert!(log.contains("a write was lost"), "{log}");
    assert_eq!(server.packs().len(), 3, "{log}");

    std::fs::remove_file(&closed).unwrap();
    server.push("push-4");
    let log = server.log();
    assert!(!one.exists() && !two.exists() && !file.exists(), "{log}");
    let missing = server.ok(&["cat-file", "--batch-check"], &blobs.join("\n"));
    assert!(!missing.contains("missing"), "{missing}");
}

/// An interrupted clean-up's files go, and a clean-up runs only with room
/// for what it packs, never counting a large pack it leaves alone.
/// Mutations: drop the sweep; count every pack; compare nothing → red.
#[test]
fn a_clean_up_without_room_is_skipped() {
    // Larger than any disk these tests run on.
    const HUGE: u64 = 1 << 43;
    let server = Server::new(1000);
    let (large, _) = server.pack("large", 20);
    grow(&large, HUGE);
    server.pack("one", 1);
    server.pack("two", 1);
    let left = ["tmp_pack_x", ".tmp-1-pack-x.pack", "multi-pack-index.lock"];
    for name in left {
        std::fs::write(server.store().join(name), "x").unwrap();
    }
    server.push("push-5");
    let log = server.log();
    for name in left {
        assert!(!server.store().join(name).exists(), "{name}");
        assert!(log.contains(&format!("removed {name}")), "{log}");
    }
    assert!(log.contains("clean-up ended after "), "{log}");

    let (three, _) = server.pack("three", 3);
    let loose = server.loose(&server.blob("loose"));
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&loose)
        .unwrap();
    file.set_len(HUGE).unwrap();
    server.push("push-6");
    let log = server.log();
    assert!(log.contains("clean-up skipped: it needs "), "{log}");
    assert!(three.exists() && loose.exists(), "{log}");
}

/// A file's version record after `saves` saves, as history keeps it: an
/// entry per save, the versions of files saved together close to each other.
fn record(file: usize, saves: usize) -> String {
    let version = |n: usize| 1_000_000 + 97 * n + 7 * file;
    (1..saves)
        .map(|n| {
            format!(
                "{{\"version\":\"{}:1\",\"count\":1,\"over\":\"{}:1\"}},",
                version(n),
                version(n - 1)
            )
        })
        .collect()
}

/// Two files saved together, push after push, each push of over 100
/// objects: once cleaned up, every version of a file's record but the first
/// few is a delta of that record, never of the other file's.
/// Mutation: drop `receive.unpackLimit` → red.
#[test]
fn records_pushed_together_are_deltas_of_their_own() {
    const PUSHES: usize = 12;
    const FILES: [&str; 2] = ["ab/cd/state/a.heartbeat", "12/34/cron/b_heartbeat"];
    // Each clean-up runs however few objects wait.
    let server = Server::new(-1);
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work.git");
    let work = |args: &[&str], input: &str| git_in(&work, server.path(), args, input);
    work(&["init", "--quiet", "--bare"], "");
    let mut records: Vec<Vec<String>> = vec![Vec::new(); FILES.len()];
    for push in 0..PUSHES {
        let mut save = format!(
            "commit refs/heads/main\ncommitter t <t@example.invalid> {} +0000\ndata 0\n",
            1_000_000_000 + push
        );
        if push > 0 {
            save.push_str("from refs/heads/main^0\n");
        }
        let mut file = |path: &str, text: &str| {
            save.push_str(&format!(
                "M 100644 inline {path}\ndata {}\n{text}\n",
                text.len()
            ));
        };
        for (n, path) in FILES.iter().enumerate() {
            file(&format!("files/{path}"), &format!("{push}"));
            file(&format!("lines/{path}"), &record(n, 2000 + push));
        }
        for name in 0..100 {
            file(&format!("names/{push}/{name}"), &format!("{push} {name}"));
        }
        work(&["fast-import", "--quiet"], &save);
        let due = if push % 4 == 3 { "true" } else { "false" };
        server.ok(&["config", "maintenance.auto", due], "");
        work(
            &["push", "--quiet", server.repo.to_str().unwrap(), "main"],
            "",
        );
        for (n, path) in FILES.iter().enumerate() {
            let record = format!("main:lines/{path}");
            records[n].push(work(&["rev-parse", &record], ""));
        }
    }
    let cleaned = server.log().matches("clean-up ended after ").count();
    assert_eq!(cleaned, PUSHES / 4, "{}", server.log());
    for own in &records {
        let format = "--batch-check=%(deltabase)";
        let bases = server.ok(&["cat-file", format], &own.join("\n"));
        let deltas = bases
            .lines()
            .filter(|base| own.iter().any(|o| o == base))
            .count();
        // One each clean-up may start a chain anew.
        assert!(deltas >= PUSHES - 3, "{deltas} of {PUSHES}: {bases}");
    }
}
