//! The `agentfs-csi` binary's flags (docs/configuration.md, "The CSI
//! driver"): what it refuses before it serves anything.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A node plugin (no `--controller-only`) needs its node's name: an empty
/// `--node-id` is refused before anything is served, and no socket is made.
#[test]
fn a_node_plugin_refuses_an_empty_node_id() {
    let dir = tempfile::tempdir().unwrap();
    let profiles = dir.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    let socket = dir.path().join("csi.sock");
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentfs-csi"))
        .arg(format!("--endpoint=unix://{}", socket.display()))
        .arg("--node-id=")
        .arg("--profiles-dir")
        .arg(&profiles)
        .arg("--base-path")
        .arg(dir.path().join("volumes"))
        .arg("--node-state")
        .arg(dir.path().join("node"))
        .env_remove("NODE_NAME")
        .env_remove("CSI_ENDPOINT")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A plugin that took the empty id would serve until stopped: wait for
    // its exit for a bounded time, then stop it and fail.
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            let out = child.wait_with_output().unwrap();
            panic!(
                "it served with an empty node id: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "it served: {stderr}");
    assert!(
        stderr.contains("agentfs-csi: --node-id (or NODE_NAME) is required"),
        "{stderr}"
    );
    assert!(!socket.exists(), "a socket was made");
    assert!(
        !dir.path().join("volumes").exists(),
        "the base path was made"
    );
}
