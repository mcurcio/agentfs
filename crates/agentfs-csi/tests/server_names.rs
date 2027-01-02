//! Every name on the chart's git server is built in `server_home`; the
//! charts' one home of the names they share (`charts/agentfs-common`),
//! deploy/csi's admission rules (CEL) and the server's nginx configuration
//! spell the same names, and this test holds them to it, and the charts'
//! templates to that one home.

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
    CA_CONFIGMAP, COMMIT_PATH, ENSURE_PATH, INSTALL_SECRET, PRODUCER_SECRET_PREFIX,
    REPOSITORY_ANNOTATION, REVOKE_PATH, SECRET_PREFIX, producer_secret_name, repo_url, secret_name,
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
    // The one home of the names both charts use: the driver, the node
    // plugin's account, the server's remote name and its two logins.
    let common = read("charts/agentfs-common/templates/_names.tpl");
    let node_publish = secret_name("${pv.name}");
    for (helper, value) in [
        ("agentfs-common.serverRemote", SERVER_REMOTE.to_owned()),
        ("agentfs-common.installSecret", INSTALL_SECRET.to_owned()),
        ("agentfs-common.volumeSecret", node_publish.clone()),
    ] {
        assert_has(
            "agentfs-common _names.tpl",
            &common,
            &format!("{{{{- define \"{helper}\" -}}}}\n{value}\n{{{{- end }}}}"),
        );
    }
    for key in [
        "csi.storage.k8s.io/provisioner-secret-name\" (include \"agentfs-common.installSecret\"",
        "csi.storage.k8s.io/node-publish-secret-name\" (include \"agentfs-common.volumeSecret\"",
        "csi.storage.k8s.io/provisioner-secret-namespace\" $ns",
        "csi.storage.k8s.io/node-publish-secret-namespace\" $ns",
    ] {
        assert_has("agentfs-common _names.tpl", &common, key);
    }
    // Each chart takes them from there and spells none itself.
    for (file, needles) in [
        (
            "charts/agentfs-csi/templates/home-admission.yaml",
            &[
                "include \"agentfs-common.homeSecretParametersCel\"",
                "== '{{ include \"agentfs-common.serverRemote\" . }}'",
                "object.metadata.name == '{{ include \"agentfs-common.installSecret\" . }}'",
            ][..],
        ),
        (
            "charts/agentfs-csi/templates/storageclasses.yaml",
            &[
                "include \"agentfs-common.homeSecretParameters\"",
                "(include \"agentfs-common.serverRemote\" $)",
                // The shared class (remoteClass).
                "homeRemote: {{ include \"agentfs-common.serverRemote\" $ }}",
                &format!("mirrors: \"{}\"", agentfs_csi::params::CLAIM_NAMESPACE),
                &format!("patchRemote: \"{}\"", agentfs_csi::params::CLAIM_NAMESPACE),
            ][..],
        ),
    ] {
        let text = read(file);
        for needle in needles {
            assert_has(file, &text, needle);
        }
        for name in [INSTALL_SECRET, node_publish.as_str()] {
            assert!(
                !text.contains(name),
                "{file} spells {name}: take it from charts/agentfs-common"
            );
        }
    }
    assert_has(
        "deploy/csi/home-admission.yaml",
        &read("deploy/csi/home-admission.yaml"),
        &format!("'csi.storage.k8s.io/node-publish-secret-name': '{node_publish}'"),
    );
    let admission = read("charts/agentfs-csi/templates/home-admission.yaml");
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
    for (file, text) in [
        ("home-admission.yaml", admission.clone()),
        (
            "deploy/csi/home-admission.yaml",
            read("deploy/csi/home-admission.yaml"),
        ),
    ] {
        for prefix in [SECRET_PREFIX, PRODUCER_SECRET_PREFIX] {
            assert_has(file, &text, &format!("startsWith('{prefix}')"));
        }
    }
    assert_eq!(
        producer_secret_name("pvc-1"),
        format!("{PRODUCER_SECRET_PREFIX}pvc-1")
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

    // nginx: the repository's path and its login file from one capture.
    let nginx = read("examples/docker/git-server/nginx-homes.conf");
    let repository = read("examples/docker/git-server/homes-git.conf");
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
        "map $door $door_role {\n    git writer;\n    inbox producer;\n  }",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "auth_basic_user_file /srv/git/logins/$install/$id.$door_role;",
    );
    assert_has(
        "nginx-homes.conf",
        &nginx,
        "location ~ ^/inbox/([a-z0-9][a-z0-9-]*)/([A-Za-z0-9][A-Za-z0-9._-]*)\\.git(/.*)?$",
    );
    assert_has(
        "homes-git.conf",
        &repository,
        "fastcgi_param GIT_PROJECT_ROOT /srv/git/repos;",
    );
    assert_has(
        "homes-git.conf",
        &repository,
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
        ("disk", claim(VolumeHome::Disk, None)),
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
/// server as home, its id the handle), the handle's again and the disk's and the server's (its home or its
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
        let [uuid, remote_backed, disk_uuid, on_disk, on_server] = patterns.as_slice() else {
            panic!("{file}: five matches patterns, found {}", patterns.len());
        };
        for uuid in [uuid, disk_uuid] {
            assert!(uuid.is_match(&handle), "{file}: the handle's pattern");
            assert!(!uuid.is_match("pvc-1"), "{file}: the handle's pattern");
        }
        for (home, claim) in every_home() {
            let text = claim.to_context();
            // The text the rules read is the one the parser reads back.
            let context = BTreeMap::from([(IDENTITY_KEY.to_owned(), text.clone())]);
            assert_eq!(identity::parse(&handle, &context).unwrap(), claim);
            assert_eq!(
                remote_backed.is_match(&text),
                !matches!(claim.home, VolumeHome::Node | VolumeHome::Disk),
                "{file}: the remote-backed pattern on a {home} claim: {text}"
            );
            assert_eq!(
                on_disk.is_match(&text),
                matches!(claim.home, VolumeHome::Disk),
                "{file}: the disk's pattern on a {home} claim: {text}"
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
