//! Every name on the chart's git server is built in `server_home`; the
//! chart's templates, its admission rules (CEL), deploy/csi and the
//! server's nginx configuration spell the same names, and this test holds
//! them to it.

use std::path::Path;

use agentfs_csi::server_home::{
    CA_CONFIGMAP, ENSURE_PATH, INSTALL_SECRET, REPOSITORY_ANNOTATION, SECRET_PREFIX, SERVER_REMOTE,
    ServerRepository, secret_name,
};

fn read(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()))
}

fn assert_has(file: &str, text: &str, needle: &str) {
    assert!(text.contains(needle), "{file} does not say {needle:?}");
}

#[test]
fn server_names_match_chart_and_cel() {
    let helpers = read("charts/agentfs-csi/templates/_helpers.tpl");
    let node_publish = secret_name("${pv.name}");
    assert_has(
        "_helpers.tpl",
        &helpers,
        &format!("node-publish-secret-name: {node_publish}"),
    );
    assert_has(
        "_helpers.tpl",
        &helpers,
        &format!("provisioner-secret-name: {INSTALL_SECRET}"),
    );
    assert_has(
        "deploy/csi/home-admission.yaml",
        &read("deploy/csi/home-admission.yaml"),
        &format!("'csi.storage.k8s.io/node-publish-secret-name': '{node_publish}'"),
    );
    let admission = read("charts/agentfs-csi/templates/home-admission.yaml");
    assert_has(
        "home-admission.yaml",
        &admission,
        &format!("'{node_publish}'"),
    );
    assert_has(
        "home-admission.yaml",
        &admission,
        &format!("'{INSTALL_SECRET}'"),
    );
    assert_has(
        "home-admission.yaml",
        &admission,
        &format!("'{CA_CONFIGMAP}'"),
    );
    assert_has(
        "home-admission.yaml",
        &admission,
        &format!("'{REPOSITORY_ANNOTATION}'"),
    );
    assert_has(
        "home-admission.yaml",
        &admission,
        &format!("startsWith('{SECRET_PREFIX}')"),
    );
    assert_has(
        "home-admission.yaml",
        &admission,
        &format!("== '{SERVER_REMOTE}'"),
    );
    for (file, text) in [
        (
            "provisioner-admission.yaml",
            read("charts/agentfs-csi/templates/provisioner-admission.yaml"),
        ),
        (
            "deploy/csi/provisioner-admission.yaml",
            read("deploy/csi/provisioner-admission.yaml"),
        ),
    ] {
        assert_has(
            file,
            &text,
            &format!("'{SECRET_PREFIX}' + pv.metadata.name"),
        );
        assert_has(file, &text, &format!("!= '{SERVER_REMOTE}'"));
    }
    let server = read("charts/agentfs-csi/templates/server.yaml");
    for name in [INSTALL_SECRET, CA_CONFIGMAP] {
        assert_has("server.yaml", &server, name);
    }
    let values = read("charts/agentfs-csi/values.yaml");
    assert_has(
        "values.yaml",
        &values,
        &format!("caConfigMap: {CA_CONFIGMAP}"),
    );
    let classes = read("charts/agentfs-csi/templates/storageclasses.yaml");
    assert_has(
        "storageclasses.yaml",
        &classes,
        &format!("\"{SERVER_REMOTE}\""),
    );

    // nginx: the repository's path and its login file from one capture.
    let nginx = read("examples/docker/git-server/nginx-homes.conf");
    let repo = ServerRepository::parse("east", "apps.data.pvc-1").unwrap();
    assert_eq!(
        repo.url("https://s"),
        "https://s/git/east/apps.data.pvc-1.git"
    );
    assert_eq!(
        repo.login_file(),
        Path::new("east/apps.data.pvc-1"),
        "the login file is <install>/<volume>"
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "auth_basic_user_file /srv/git/logins/$install/$volume;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "fastcgi_param GIT_PROJECT_ROOT /srv/git/repos;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "fastcgi_param PATH_INFO /$install/$volume.git$rest;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        &format!("location = {ENSURE_PATH}"),
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "location ~ ^/git/([a-z0-9][a-z0-9-]*)/([A-Za-z0-9][A-Za-z0-9._-]*)\\.git(/.*)?$",
    );
}
