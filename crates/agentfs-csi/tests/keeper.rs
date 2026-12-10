//! The host keeper, `agentfs-csi hosts`, as the node plugin reaches it
//! (docs/csi.md): the real binary,
//! started on a node state of its own, its `agentfs` a shell script that
//! stands in for a host (it sleeps, or prints its last words and exits 7
//! when its volume is `crash`), and the plugin's [`KeeperClient`]. Without
//! root.

use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use agentfs_contracts::name::VolumeName;
use agentfs_csi::hosts::{Generation, HostSpec, Hosts as _};
use agentfs_csi::keeper_client::{KeeperClient, KeeperClientError};
use agentfs_csi::keeper_protocol::{KeeperHello, Release};
use agentfs_csi::launcher::{Exit, recent};
use agentfs_csi::layout::Layout;

/// The stand-in host: it holds its control socket and sleeps; as volume
/// `crash`, it prints its last words and exits 7.
const HOST: &str = r#"#!/bin/sh
case " $* " in
  *" --volume crash "*) echo "last words of crash" >&2; exit 7 ;;
esac
exec sleep 600
"#;

struct Node {
    dir: tempfile::TempDir,
    layout: Layout,
    keeper: Option<Child>,
}

impl Node {
    /// A node and its keeper, started.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            base: dir.path().join("base"),
            node_state: dir.path().join("node"),
            profiles: dir.path().join("profiles"),
        };
        let host = dir.path().join("agentfs");
        std::fs::write(&host, HOST).unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut node = Self {
            dir,
            layout,
            keeper: None,
        };
        node.keeper = Some(node.keeper());
        node
    }

    fn keeper(&self) -> Child {
        Command::new(env!("CARGO_BIN_EXE_agentfs-csi"))
            .arg("--node-id=node-1")
            .arg("--base-path")
            .arg(&self.layout.base)
            .arg("--node-state")
            .arg(&self.layout.node_state)
            .arg("--agentfs-bin")
            .arg(self.dir.path().join("agentfs"))
            .arg("hosts")
            .env_remove("NODE_NAME")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// The keeper's own release: its binary's.
    fn release() -> Release {
        Release::of_file(Path::new(env!("CARGO_BIN_EXE_agentfs-csi"))).unwrap()
    }

    async fn client(&self) -> (KeeperClient, Vec<agentfs_csi::hosts::KeptHost>) {
        within(
            "the keeper's connection",
            KeeperClient::connect(&self.layout, &Self::release()),
        )
        .await
        .unwrap()
    }

    /// The keeper's socket, raw: its hello, read.
    fn raw(&self) -> BufReader<UnixStream> {
        let stream = UnixStream::connect(self.layout.keeper_socket()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        BufReader::new(stream)
    }

    /// SIGTERM to the keeper, and its exit status.
    fn stop(&mut self) -> std::process::ExitStatus {
        let mut keeper = self.keeper.take().unwrap();
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(keeper.id() as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        keeper.wait().unwrap()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(mut keeper) = self.keeper.take() {
            let _ = keeper.kill();
            let _ = keeper.wait();
        }
    }
}

fn spec(volume: &str) -> HostSpec {
    HostSpec {
        volume: volume.into(),
        name: VolumeName::parse(volume).unwrap(),
        home: None,
    }
}

/// `f`, failing the test rather than hanging.
async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish"))
}

fn hello(reader: &mut BufReader<UnixStream>) -> KeeperHello {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

/// A host started on one connection is in the next connection's hello, its
/// control socket under the run directory; a start of its volume again
/// answers it (safe to repeat).
///
/// Mutation: the hello lists none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hello_lists_a_host_started_on_an_earlier_connection() {
    let node = Node::new();
    let (client, running) = node.client().await;
    assert!(running.is_empty());
    let host = within("the start", client.start(spec("v1"))).await.unwrap();
    assert_eq!(host.generation, Generation(1));
    assert_eq!(host.control, node.layout.host_socket(Generation(1)));
    let again = within("the start again", client.start(spec("v1")))
        .await
        .unwrap();
    assert_eq!(again.generation, host.generation, "the running host");
    drop(client);
    let (_client, running) = node.client().await;
    let listed: Vec<(String, Generation, PathBuf)> = running
        .into_iter()
        .map(|h| (h.volume, h.generation, h.control))
        .collect();
    assert_eq!(listed, [("v1".to_owned(), Generation(1), host.control)]);
}

/// The keeper serves one connection at a time: a second gets its hello
/// only once the first has ended.
///
/// Mutation: the keeper accepts every connection at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_connection_is_served_after_the_first_ends() {
    let node = Node::new();
    let (first, _) = node.client().await;
    let mut second = node.raw();
    second
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut line = String::new();
    assert!(
        second.read_line(&mut line).is_err(),
        "a hello while the first connection lives: {line}"
    );
    drop(first);
    second
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    assert_eq!(hello(&mut second).release, Node::release());
}

/// A host's exit reaches the connected plugin as its exit, with its
/// generation's host and its last lines.
///
/// Mutation: the event omits `recent` or the generation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosts_exit_arrives_with_its_last_lines() {
    let node = Node::new();
    let (client, _) = node.client().await;
    let host = within("the start", client.start(spec("crash")))
        .await
        .unwrap();
    let mut exited = host.exited.clone();
    let exit = *within("the exit", exited.wait_for(Option::is_some))
        .await
        .unwrap();
    assert_eq!(exit, Some(Exit::Code(7)));
    assert!(
        recent(&host.recent_log).contains("last words of crash"),
        "{}",
        recent(&host.recent_log)
    );
    // A start after it: a new host, of the next generation.
    let next = within("the next start", client.start(spec("crash")))
        .await
        .unwrap();
    assert_eq!(next.generation, Generation(2));
}

/// A plugin of another release refuses the keeper, naming both.
///
/// Mutation: the release check skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keeper_of_another_release_is_refused() {
    let node = Node::new();
    let other = Release("0".repeat(64));
    let refused = within(
        "the connection",
        KeeperClient::connect(&node.layout, &other),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, KeeperClientError::OtherRelease { keeper, plugin, hosts: 0 }
            if *keeper == Node::release().0 && *plugin == other.0),
        "{refused:?}"
    );
}

/// A plugin that starts before its keeper waits for the keeper's socket
/// (an event, not a poll), and connects once it is there. `lost` resolves
/// once the keeper ends; its SIGTERM ends every host and then itself, 0.
///
/// Mutation: `lost` never resolves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_plugin_waits_for_its_keeper_and_learns_its_loss() {
    let mut node = Node::new();
    drop(node.client().await);
    let first = node.stop();
    assert!(first.success(), "{first}");
    let waiting = {
        let layout = node.layout.clone();
        tokio::spawn(async move { KeeperClient::connect(&layout, &Node::release()).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "connected with no keeper");
    node.keeper = Some(node.keeper());
    let (client, _) = within("the connection", waiting).await.unwrap().unwrap();
    let host = within("the start", client.start(spec("v1"))).await.unwrap();
    let lost = client.lost();
    let status = node.stop();
    assert!(status.success(), "{status}");
    within("the loss", lost).await;
    assert_eq!(host.generation, Generation(1));
    assert!(
        within("a start after the loss", client.start(spec("v2")))
            .await
            .is_err()
    );
}

/// A second node plugin on one node waits for the node lock before it
/// reaches its keeper or binds its CSI socket, and serves once the lock is
/// free: the real binary, the lock held by this test as a first plugin
/// would hold it.
///
/// Mutation: `main.rs` without its `take_run_lock` (the plugin serves while
/// the lock is held) → red.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_plugin_waits_for_the_node_lock() {
    let node = Node::new();
    let first = within(
        "the node lock",
        agentfs_csi::hosts::take_run_lock(&node.layout.supervisor_lock()),
    )
    .await
    .unwrap();
    std::fs::create_dir_all(&node.layout.profiles).unwrap();
    let socket = node.dir.path().join("csi.sock");
    let mut plugin = Command::new(env!("CARGO_BIN_EXE_agentfs-csi"))
        .arg(format!("--endpoint=unix://{}", socket.display()))
        .arg("--node-id=node-1")
        .arg("--profiles-dir")
        .arg(&node.layout.profiles)
        .arg("--base-path")
        .arg(&node.layout.base)
        .arg("--node-state")
        .arg(&node.layout.node_state)
        .arg("--agentfs-bin")
        .arg(node.dir.path().join("agentfs"))
        .env_remove("NODE_NAME")
        .env_remove("CSI_ENDPOINT")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let stderr = plugin.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = Vec::new();
    let mut until = async |needle: &str| {
        while let Some(line) = lines.recv().await {
            let found = line.contains(needle);
            seen.push(line);
            if found {
                return true;
            }
        }
        false
    };
    let waited = within("the plugin's wait", until("is held by another process")).await;
    assert!(waited, "the plugin never waited for the node lock");
    assert!(
        !socket.exists(),
        "the CSI socket was bound under a held lock"
    );
    drop(first);
    let served = within("the plugin's start", until("serving on")).await;
    let _ = plugin.kill();
    let _ = plugin.wait();
    assert!(served, "the plugin never served: {seen:#?}");
}
