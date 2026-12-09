//! The node plugin's `agentfs-csi` container talks to the API server on
//! every install: its eviction watch (`agentfs_csi::evict`) lists and
//! watches the PersistentVolumes with the pod's token, read under
//! [`SERVICE_ACCOUNT_DIR`]. The pod sets `automountServiceAccountToken:
//! false`, so the token reaches the container only through its `api-token`
//! mount; this test holds deploy/csi and the chart to mounting it there
//! unconditionally, not only with the chart's git server (docs/csi.md
//! "Security").

use std::path::Path;

use agentfs_csi::kube::SERVICE_ACCOUNT_DIR;

fn read(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()))
}

/// The lines of the container `name` in a pod template's `containers:`
/// list (each item at eight spaces), up to the next item or the list's end.
fn container<'a>(file: &str, text: &'a str, name: &str) -> Vec<&'a str> {
    let head = format!("        - name: {name}");
    let mut lines = text.lines().skip_while(|l| *l != head);
    assert!(lines.next().is_some(), "{file} has no container {name}");
    lines
        .take_while(|l| !l.starts_with("        - ") && !l.starts_with("      volumes:"))
        .collect()
}

/// `agentfs-csi` mounts the token at [`SERVICE_ACCOUNT_DIR`], outside any
/// template condition. Mutation: mount it only under `{{- if $homeServer }}`
/// (as before) → red.
fn mounts_the_token(file: &str) {
    let text = read(file);
    let lines = container(file, &text, "agentfs-csi");
    let mount = format!("name: api-token, mountPath: {SERVICE_ACCOUNT_DIR}");
    let at = lines
        .iter()
        .position(|l| l.contains(&mount))
        .unwrap_or_else(|| panic!("{file}: agentfs-csi does not mount {mount:?}"));
    let open: i32 = lines[..at]
        .iter()
        .map(|l| {
            let l = l.trim_start();
            if l.starts_with("{{- if") || l.starts_with("{{- with") || l.starts_with("{{- range") {
                1
            } else if l.starts_with("{{- end") {
                -1
            } else {
                0
            }
        })
        .sum();
    assert_eq!(
        open, 0,
        "{file}: agentfs-csi mounts the token only under a template condition"
    );
}

#[test]
fn the_eviction_watch_has_its_token() {
    mounts_the_token("deploy/csi/node.yaml");
    mounts_the_token("charts/agentfs-csi/templates/node.yaml");
}
