//! A tree volume's mirrors through the `agentfs` binary's launchers, without
//! FUSE (docs/configuration.md, "Tree volumes: the operator settings
//! file"): `agentfs host` driven over its control socket, and `mount`
//! refused at boot. A local bare remote gets the volume's prefix and the
//! branch `agentfsRootBranch` names, and keeps the old branch when the name
//! changes; the boot logs a mirrored remote's url as `alarms` and warns of
//! a remote left out; a view where a mirrored remote's credential file is
//! refused by both launchers; the stop's last push brings the remote the
//! last record.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;

use agentfs_contracts::host::{
    Envelope, Hello, Refusal, RefusalKind, Reply, Request, TreeRef, ViewRequest,
};
use agentfs_contracts::name::{ClientLabel, ForkKey};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::MAJOR;
use agentfs_contracts::trees::{ForkSettings, Landing};

use super::fork_setup::{have_git, text};

/// A tree volume `t` made by `agentfs init --include <dir>/operator.conf`,
/// whose include this test rewrites between boots.
struct Volume {
    dir: tempfile::TempDir,
}

impl Volume {
    fn new(settings: &str) -> Self {
        let v = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        v.settings(settings);
        let out = v
            .command()
            .args(["init", "--volume", "t", "--include"])
            .arg(v.p("operator.conf"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        v
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// Replaces the operator settings include: read at the next boot.
    fn settings(&self, settings: &str) {
        std::fs::write(self.p("operator.conf"), settings).unwrap();
    }

    /// The binary, its OTEL and AGENTFS variables removed, at the state.
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentfs"));
        for (name, _) in std::env::vars_os() {
            let n = name.to_string_lossy();
            if n.starts_with("OTEL_") || n.starts_with("AGENTFS_") {
                cmd.env_remove(name);
            }
        }
        cmd.arg("--state").arg(self.p("state"));
        cmd
    }

    /// `agentfs host --launcher csi --volume t [EXTRA]`, its standard input
    /// a listening control socket this test connects to.
    fn host(&self, extra: &[&str]) -> Host {
        let socket = self.p("host.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = agentfs_os::listening_socket::Listener::bind(&socket)
            .unwrap()
            .hand_over()
            .unwrap();
        let mut child = self
            .command()
            .args(["host", "--launcher", "csi", "--volume", "t"])
            .args(extra)
            .stdin(Stdio::from(listener))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (logging, logged) = mpsc::channel();
        let log = std::thread::spawn(move || {
            let mut all = String::new();
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                all.push_str(&line);
                all.push('\n');
                let _ = logging.send(line);
            }
            all
        });
        let stdout = child.stdout.take().unwrap();
        let ours = UnixStream::connect(&socket).unwrap();
        let mut host = Host {
            child,
            reader: BufReader::new(ours.try_clone().unwrap()),
            control: Some(ours),
            stdout: Some(stdout),
            log: Some(log),
            logged,
            next: 1,
        };
        let line = host.line().unwrap_or_else(|| {
            let (code, out, log) = host.stop();
            panic!("the host wrote no hello: {code:?}: {out}{log}")
        });
        let _: Hello = serde_json::from_str(&line).unwrap();
        host
    }

    /// The bare repository `name.git` beside the volume, made now.
    fn remote(&self, name: &str) -> PathBuf {
        let path = self.p(&format!("{name}.git"));
        git(&["init", "--quiet", "--bare"], &path);
        path
    }
}

/// A running host and this test's end of its control channel.
struct Host {
    child: Child,
    control: Option<UnixStream>,
    reader: BufReader<UnixStream>,
    stdout: Option<ChildStdout>,
    log: Option<JoinHandle<String>>,
    /// Each stderr line as the host logs it.
    logged: mpsc::Receiver<String>,
    next: u64,
}

impl Host {
    /// The next line; `None` at EOF or a reset.
    fn line_or_end(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(n) if n > 0 => Some(line),
            _ => None,
        }
    }

    fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        (n > 0).then_some(line)
    }

    /// Sends `request` and reads its reply.
    fn ask(&mut self, request: Request) -> Reply {
        let id = self.next;
        self.next += 1;
        let line = serde_json::to_string(&Envelope { id, body: request }).unwrap();
        writeln!(self.control.as_mut().unwrap(), "{line}").unwrap();
        let line = self.line().expect("the host ended before it replied");
        let reply: Envelope<Reply> = serde_json::from_str(&line).unwrap();
        assert_eq!(reply.id, id);
        reply.body
    }

    /// Returns once the host has logged a line holding `wanted`; panics if
    /// its log ends first.
    fn wait_for(&self, wanted: &str) {
        assert!(
            self.logged.iter().any(|line| line.contains(wanted)),
            "the host never logged {wanted:?}"
        );
    }

    /// `stop` (its reply read when the host still answers): the host
    /// drains and exits. Its exit code, stdout and stderr.
    fn stop(&mut self) -> (Option<i32>, String, String) {
        if let Some(mut control) = self.control.take() {
            let line = serde_json::to_string(&Envelope {
                id: self.next,
                body: Request::Stop,
            })
            .unwrap();
            if writeln!(control, "{line}").is_ok() {
                let _ = self.line_or_end();
            }
        }
        let mut out = String::new();
        if let Some(mut stdout) = self.stdout.take() {
            stdout.read_to_string(&mut out).unwrap();
        }
        let status = self.child.wait().unwrap();
        let log = self.log.take().unwrap().join().unwrap();
        (status.code(), out, log)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.log.is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn git(args: &[&str], at: &Path) -> Output {
    let out = Command::new("git")
        .args(args)
        .arg(at)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", at.parent().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    out
}

/// Every ref of the bare repository at `remote`, name to commit.
fn refs(remote: &Path) -> std::collections::BTreeMap<String, String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(remote)
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
        .collect()
}

/// `refs/agentfs/t/v<MAJOR>/<rest>`.
fn prefixed(rest: &str) -> String {
    format!("refs/agentfs/t/v{MAJOR}/{rest}")
}

fn origin(remote: &Path, root_branch: Option<&str>) -> String {
    let mut text = format!(
        "[remote \"origin\"]\n\turl = {}\n\tagentfsPushInterval = 0\n",
        remote.display()
    );
    if let Some(branch) = root_branch {
        text.push_str(&format!("\tagentfsRootBranch = {branch}\n"));
    }
    text
}

/// A local bare remote with `agentfsRootBranch = main` gets the prefix's
/// root and `main` at the same commit, and the boot logs its url as
/// `alarms`; a second boot with `trunk` adds `trunk` and leaves `main`
/// where it was: a new name never deletes or moves the old branch.
#[test]
fn a_remote_gets_the_prefix_and_keeps_the_old_branch() {
    if !have_git() {
        return;
    }
    let v = Volume::new("");
    let remote = v.remote("origin");
    v.settings(&origin(&remote, Some("main")));
    let mut host = v.host(&[]);
    let (code, out, log) = host.stop();
    assert_eq!(code, Some(0), "{log}");
    assert!(
        log.contains("not built: remote.origin.url (alarms): pushes run"),
        "{log}"
    );
    assert!(out.contains("final push: origin: "), "{out}");
    let first = refs(&remote);
    let root = first
        .get(&prefixed("root"))
        .unwrap_or_else(|| panic!("no prefix root: {first:?}"))
        .clone();
    assert_eq!(first.get("refs/heads/main"), Some(&root), "{first:?}");

    v.settings(&origin(&remote, Some("trunk")));
    let mut host = v.host(&[]);
    let (code, _, log) = host.stop();
    assert_eq!(code, Some(0), "{log}");
    let second = refs(&remote);
    assert_eq!(second.get("refs/heads/main"), Some(&root), "{second:?}");
    assert_eq!(second.get("refs/heads/trunk"), Some(&root), "{second:?}");
    assert_eq!(second.get(&prefixed("root")), Some(&root), "{second:?}");
}

/// The stop's last push: a remote that failed the first attempt (it did
/// not exist yet) is retried only at its schedule's end, so a fork created
/// meanwhile reaches it only through the stop, which prints `final push:
/// origin: pushed`; the remote then holds the root and the fork's row.
#[test]
fn the_stop_pushes_the_last_record() {
    if !have_git() {
        return;
    }
    let v = Volume::new("");
    let remote = v.p("origin.git");
    v.settings(&origin(&remote, None));
    let mut host = v.host(&[]);
    host.wait_for("tree PushFailed: origin: ");
    v.remote("origin");
    let forked = host.ask(Request::ForkCreate {
        upstream: TreeRef::Root,
        key: ForkKey::parse("k").unwrap(),
        settings: ForkSettings {
            landing: Landing::Automatic,
        },
    });
    let Reply::Forked { tree } = forked else {
        panic!("not forked: {forked:?}")
    };
    let (code, out, log) = host.stop();
    assert_eq!(code, Some(0), "{log}");
    assert!(out.contains("final push: origin: pushed"), "{out}{log}");
    let held = refs(&remote);
    assert!(held.contains_key(&prefixed("root")), "{held:?}");
    assert!(
        held.contains_key(&prefixed(&format!("rows/trees/{tree}"))),
        "{held:?}"
    );
}

/// A remote whose `agentfsRootBranch`, `agentfsPush` or proxy is refused is
/// left out, warned of with the key, value (no password) and why, and its
/// url logged `push`; the volume serves, and the mirrored remote beside it
/// is pushed to.
#[test]
fn refused_remotes_are_left_out() {
    if !have_git() {
        return;
    }
    let v = Volume::new("");
    let good = v.remote("origin");
    let bad = v.remote("bad");
    let cl = v.remote("cl");
    let px = v.remote("px");
    v.settings(&format!(
        "{}[remote \"bad\"]\n\turl = {}\n\tagentfsRootBranch = agentfs/x\n\
         [remote \"cl\"]\n\turl = {}\n\tagentfsPush = changeLine\n\
         [remote \"px\"]\n\turl = {}\n\tproxy = http://alice:s3cret@proxy.invalid:3128\n\
         [remote \"s\"]\n\turl = ssh://git@127.0.0.1:9/x.git\n\
         [remote \"sec\"]\n\turl = https://127.0.0.1:9/x.git\n",
        origin(&good, None),
        bad.display(),
        cl.display(),
        px.display()
    ));
    let mut host = v.host(&["--push-grace", "0s"]);
    let (code, _, log) = host.stop();
    assert_eq!(code, Some(0), "{log}");
    for warning in [
        "warning: remote bad is left out: remote.bad.agentfsRootBranch = \"agentfs/x\": ",
        "warning: remote cl is left out: remote.cl.agentfsPush = \"changeLine\": ",
        "warning: remote px is left out: remote.px.proxy = \"http://***@proxy.invalid:3128\": ",
    ] {
        assert!(log.contains(warning), "{warning}\n{log}");
    }
    // Each warning names its key once; a missing key is named, not its
    // section.
    let s_line = "warning: remote s is left out: remote.s.agentfsSshKey: must be set for an ssh \
                  remote, or else remote.s.agentfsSshAgent: an absolute path\n";
    assert!(log.contains(s_line), "{log}");
    // Tree volumes reach https remotes through the `git` program in every
    // build: the `https` feature is the recording engine's.
    assert!(!log.contains("remote sec is left out"), "{log}");
    assert!(!log.contains("s3cret"), "{log}");
    for name in ["bad", "cl", "px"] {
        assert!(
            log.contains(&format!("not built: remote.{name}.url (push): ")),
            "{log}"
        );
    }
    assert!(
        log.contains("not built: remote.origin.url (alarms): "),
        "{log}"
    );
    for remote in [&bad, &cl, &px] {
        assert!(refs(remote).is_empty(), "a remote left out got refs");
    }
}

/// A mirrored remote's credential file under a view's mount point: `mount`
/// exits 1 at boot naming the remote, key and path, before any mirror
/// starts (no push attempted, no `final push:` line), and a host refuses the
/// open (`mount_failed`) with the same, mounting nothing. The remote is
/// https: a login over http:// is never sent, so that remote is left out
/// and its credentials never read.
#[test]
fn a_view_over_a_remotes_credentials_is_refused() {
    let v = Volume::new("");
    let view = v.p("view");
    std::fs::create_dir(&view).unwrap();
    let credentials = view.join("secrets/origin");
    v.settings(&format!(
        "[remote \"origin\"]\n\turl = https://127.0.0.1:9/history.git\n\
         \tagentfsCredentials = {}\n",
        credentials.display()
    ));
    let named = format!(
        "remote origin's agentfsCredentials {} is under the mount point",
        credentials.display()
    );

    let out = v
        .command()
        .args(["mount", "--push-grace", "0s"])
        .arg(&view)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains(&named), "{}", text(&out.stderr));
    // Refused before the mirrors start: no thread, so no attempt and no
    // last-push line, whatever a thread would have reached.
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(!stdout.contains("final push:"), "{stdout}{stderr}");
    assert!(!stderr.contains("PushFailed"), "{stdout}{stderr}");
    assert!(
        !v.p("state/replication").exists(),
        "a remote was bound: {stdout}{stderr}"
    );

    let mut host = v.host(&["--push-grace", "0s"]);
    let reply = host.ask(Request::Open(ViewRequest {
        tree: TreeRef::Root,
        at: view.clone(),
        label: ClientLabel::parse("w").unwrap(),
        read_only: false,
        pod: PodContext::default(),
    }));
    match &reply {
        Reply::Refused(Refusal { kind, message }) => {
            assert_eq!(*kind, RefusalKind::MountFailed, "{reply:?}");
            assert!(message.contains(&named), "{message}");
        }
        other => panic!("not refused: {other:?}"),
    }
    let (code, _, log) = host.stop();
    assert_eq!(code, Some(0), "{log}");
    assert!(
        agentfs_fuse::stale::mount_state(&view).unwrap()
            == agentfs_fuse::stale::MountState::NotMounted
    );
}
