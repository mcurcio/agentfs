//! Every name on the chart's git server is built in `server_home`; the
//! CSI chart's templates, its admission rules (CEL), deploy/csi, the remote
//! chart's class and the server's nginx configuration spell the same
//! names, and this test holds them to it.

use std::path::Path;

use std::collections::BTreeMap;

use agentfs_contracts::identity::{
    self, ClaimIdentity, IDENTITY_KEY, IDENTITY_VERSION, InstallId, LoginKind, Role, SERVER_REMOTE,
    ServerPath, ServerRepo, claim_id,
};
use agentfs_contracts::name::{RemoteName, VolumeName};
use agentfs_contracts::volume::{VolumeHome, VolumeIdentity};
use agentfs_csi::server_admin::ServerRoot;
use agentfs_csi::server_home::{
    CA_CONFIGMAP, COMMIT_PATH, ENSURE_PATH, INSTALL_SECRET, REPOSITORY_ANNOTATION, REVOKE_PATH,
    SECRET_PREFIX, repo_url, secret_name,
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
    // charts/agentfs-remote's class on the server spells the same four
    // secret parameters.
    let remote_class = read("charts/agentfs-remote/templates/storageclass.yaml");
    for needle in [
        format!("homeRemote: {SERVER_REMOTE}"),
        format!("provisioner-secret-name: {INSTALL_SECRET}"),
        format!("node-publish-secret-name: {node_publish}"),
    ] {
        assert_has("agentfs-remote storageclass.yaml", &remote_class, &needle);
    }

    // nginx: the repository's path and its login file from one capture.
    let nginx = read("examples/docker/git-server/nginx-homes.conf");
    let id = claim_id("pvc-1");
    let path = ServerPath::of(InstallId::parse("east").unwrap(), id);
    let id = id.0.hyphenated();
    assert_eq!(
        repo_url("https://s", &path),
        format!("https://s/git/east/{id}.git")
    );
    let root = ServerRoot("/srv/git".into());
    assert_eq!(
        root.login_file(&path, LoginKind::Writer),
        Path::new(&format!("/srv/git/logins/east/{id}.writer")),
        "the writers' login file is <install>/<id>.writer"
    );
    assert_eq!(
        root.login_file(&path, LoginKind::Producer),
        Path::new(&format!("/srv/git/logins/east/{id}.producer")),
        "the producers' login file is <install>/<id>.producer"
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "auth_basic_user_file /srv/git/logins/$install/$id.writer;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "auth_basic_user_file /srv/git/logins/$install/$id.producer;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "location ~ ^/inbox/([a-z0-9][a-z0-9-]*)/([A-Za-z0-9][A-Za-z0-9._-]*)\\.git(/.*)?$",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "fastcgi_param GIT_PROJECT_ROOT /srv/git/repos;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "fastcgi_param PATH_INFO /$install/$id.git$rest;",
    );
    for path in [ENSURE_PATH, COMMIT_PATH, REVOKE_PATH] {
        assert_has(
            "nginx-homes.conf",
            &nginx,
            &format!(
                "location = {path} {{\n      proxy_pass http://unix:/run/git-server/admin/admin.sock:{path};"
            ),
        );
    }
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "location ~ ^/git/([a-z0-9][a-z0-9-]*)/([A-Za-z0-9][A-Za-z0-9._-]*)\\.git(/.*)?$",
    );
}

/// One claim of each home, with and without the server as a mirror.
fn every_home() -> Vec<(&'static str, ClaimIdentity)> {
    let id = claim_id("pvc-1");
    let repo = |role| ServerRepo::new(ServerPath::of(InstallId::parse("east").unwrap(), id), role);
    let claim = |home, server_mirror| ClaimIdentity {
        version: IDENTITY_VERSION,
        volume: VolumeIdentity {
            name: VolumeName::parse("apps.data.pvc-1").unwrap(),
            id,
        },
        home,
        server_mirror,
    };
    let origin = || VolumeHome::Remote(RemoteName::parse("origin").unwrap());
    vec![
        ("node", claim(VolumeHome::Node, None)),
        (
            "node mirrored",
            claim(VolumeHome::Node, Some(repo(Role::Plain))),
        ),
        ("remote", claim(origin(), None)),
        ("remote mirrored", claim(origin(), Some(repo(Role::Plain)))),
        ("server", claim(VolumeHome::Server(repo(Role::Home)), None)),
    ]
}

/// The CEL `matches` patterns (raw strings, `r'...'`) of a template, with
/// the handle spliced in where the rule splices it.
fn cel_patterns(text: &str, handle: &str) -> Vec<regex::Regex> {
    let text = text.replace("' + pv.spec.csi.volumeHandle + r'", handle);
    text.split(".matches(r'")
        .skip(1)
        .map(|rest| {
            let pattern = &rest[..rest.find("')").expect("a closed pattern")];
            regex::Regex::new(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"))
        })
        .collect()
}

/// The admission rules read the identity by `matches` on its pinned JSON
/// form: the handle's pattern, the remote-backed pattern (a remote or the
/// server as home, its id the handle) and the server's (its home or its
/// mirror), each held against [`ClaimIdentity::to_context`] of every home.
/// Mutation: change a pattern's home kind (`(remote|server)` to
/// `(remote|node)`).
#[test]
fn the_chart_reads_the_pinned_identity() {
    let id = claim_id("pvc-1");
    let handle = id.0.hyphenated().to_string();
    for file in [
        "charts/agentfs-csi/templates/provisioner-admission.yaml",
        "deploy/csi/provisioner-admission.yaml",
    ] {
        let patterns = cel_patterns(&read(file), &handle);
        let [uuid, remote_backed, on_server] = patterns.as_slice() else {
            panic!("{file}: three matches patterns, found {}", patterns.len());
        };
        assert!(uuid.is_match(&handle), "{file}: the handle's pattern");
        assert!(!uuid.is_match("pvc-1"), "{file}: the handle's pattern");
        for (home, claim) in every_home() {
            let text = claim.to_context();
            // The text the rules read is the one the parser reads back.
            let context = BTreeMap::from([(IDENTITY_KEY.to_owned(), text.clone())]);
            assert_eq!(identity::parse(&handle, &context).unwrap(), claim);
            assert_eq!(
                remote_backed.is_match(&text),
                !matches!(claim.home, VolumeHome::Node),
                "{file}: the remote-backed pattern on a {home} claim: {text}"
            );
            assert_eq!(
                on_server.is_match(&text),
                matches!(claim.home, VolumeHome::Server(_)) || claim.server_mirror.is_some(),
                "{file}: the server's pattern on a {home} claim: {text}"
            );
        }
        // Another volume's identity is not this handle's.
        let other = every_home()[2]
            .1
            .to_context()
            .replace(&handle, &claim_id("pvc-2").0.hyphenated().to_string());
        assert!(!remote_backed.is_match(&other), "{file}: another id");
    }
}
