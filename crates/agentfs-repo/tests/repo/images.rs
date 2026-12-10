//! The CSI driver's shipped manifests name the agentfs image by the
//! repository's version, never by a tag that moves: the node plugin and the
//! hosts pod must run one build (docs/helm.md "Upgrades"), and a restart
//! that resolves a moving tag such as `latest` again can pull another.

use crate::root;

/// The version `key:` holds in charts/agentfs-csi/Chart.yaml.
fn chart_field(key: &str) -> String {
    let text = std::fs::read_to_string(root().join("charts/agentfs-csi/Chart.yaml")).unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{key}:")))
        .map(|value| value.trim().trim_matches('"').to_string())
        .unwrap_or_else(|| panic!("charts/agentfs-csi/Chart.yaml has no {key}:"))
}

/// The `newTag` and `digest` of `image` in deploy/csi/kustomization.yaml's
/// `images:`.
fn kustomize_pin(image: &str) -> (Option<String>, Option<String>) {
    let text = std::fs::read_to_string(root().join("deploy/csi/kustomization.yaml")).unwrap();
    let (mut tag, mut digest) = (None, None);
    let mut in_image = false;
    for line in text.lines() {
        let line = line.trim();
        let value = |v: &str| Some(v.trim().trim_matches('"').to_string());
        if let Some(name) = line.strip_prefix("- name:") {
            in_image = name.trim() == image;
        } else if in_image && let Some(v) = line.strip_prefix("newTag:") {
            tag = value(v);
        } else if in_image && let Some(v) = line.strip_prefix("digest:") {
            digest = value(v);
        }
    }
    (tag, digest)
}

#[test]
fn shipped_agentfs_images_pin_the_version() {
    let version = chart_field("version");
    let mut problems = Vec::new();
    let app_version = chart_field("appVersion");
    if app_version != version {
        problems.push(format!(
            "charts/agentfs-csi/Chart.yaml: appVersion {app_version}, not the version {version}"
        ));
    }
    // The version, or a digest (which pins the content; a tag beside it is
    // then informational, as the sidecars' are).
    match kustomize_pin("ghcr.io/mcurcio/agentfs") {
        (_, Some(digest)) if digest.starts_with("sha256:") => {}
        (_, Some(digest)) => problems.push(format!(
            "deploy/csi/kustomization.yaml: ghcr.io/mcurcio/agentfs digest {digest} is not sha256:<hex>"
        )),
        (Some(tag), None) if tag == version => {}
        (Some(tag), None) => problems.push(format!(
            "deploy/csi/kustomization.yaml: ghcr.io/mcurcio/agentfs newTag {tag}, not the version {version}"
        )),
        (None, None) => problems.push(
            "deploy/csi/kustomization.yaml: neither newTag nor digest for ghcr.io/mcurcio/agentfs"
                .into(),
        ),
    }
    // No moving tag in what the driver ships: its manifests and the
    // chart's defaults.
    let mut files = vec![
        root().join("charts/agentfs-csi/Chart.yaml"),
        root().join("charts/agentfs-csi/values.yaml"),
    ];
    crate::files_under(&root().join("deploy/csi"), &mut files);
    crate::files_under(&root().join("charts/agentfs-csi/templates"), &mut files);
    for path in files {
        if !path.extension().is_some_and(|e| e == "yaml" || e == "tpl") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.split('#').next().unwrap_or("");
            let moving = code.contains(":latest")
                || code
                    .split_once(':')
                    .is_some_and(|(_, v)| v.trim().trim_matches('"') == "latest");
            if moving {
                problems.push(format!(
                    "{}:{}: names the moving tag latest",
                    path.strip_prefix(root()).unwrap().display(),
                    n + 1
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
