//! SSH through OpenSSH, against `agentfs_test_home::ssh`: the host key
//! checked before any key is offered, a passphrase through askpass, a
//! stall ended by the connect timeout, and only agentfs's own files.

use agentfs_test_home::ssh::{SshClient, SshHome};

use super::*;

/// An SSH remote's spec: its key (and passphrase) and a known_hosts file of
/// `known_hosts`, written in `dir`.
fn ssh_spec(dir: &Path, url: &str, client: &SshClient, known_hosts: &str) -> RemoteSpec {
    let file = dir.join("known_hosts");
    std::fs::write(&file, format!("{known_hosts}\n")).unwrap();
    RemoteSpec {
        name: RemoteName::parse("home").unwrap(),
        push_url: url.to_owned(),
        published: None,
        branch: None,
        push_interval: None,
        max_blob: None,
        max_push: None,
        files: CredentialFiles {
            ssh_key: Some(client.key_file().to_path_buf()),
            ssh_key_passphrase: client.passphrase_file().map(Path::to_path_buf),
            known_hosts: Some(file),
            ..CredentialFiles::default()
        },
        proxy: None,
    }
}

fn bind(node: &Node, spec: &RemoteSpec) -> GitProgram {
    GitProgram::bind(
        spec,
        &node.dir.path().join("remotes/home.git"),
        &node.dir.path().join("state"),
        Arc::new(PushStop::default()),
    )
    .unwrap()
}

/// `key`'s algorithm and blob, without a comment.
fn bare_key(key: &str) -> String {
    key.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

/// A home reached over SSH lists, fetches and takes a push.
#[test]
fn a_home_over_ssh_lists_and_takes_a_push() {
    let home = TestHome::new().unwrap();
    let client = SshClient::new(None).unwrap();
    let front = home.ssh(&client).unwrap();
    let node = Node::new();
    let spec = ssh_spec(
        node.dir.path(),
        front.url(),
        &client,
        front.known_hosts_line(),
    );
    let mut program = bind(&node, &spec);
    assert!(program.list(&["refs/*"]).unwrap().is_empty());
    let commit = a_commit(&program, "one");
    let name =
        Prefix::of(&agentfs_contracts::name::VolumeName::parse("vol").unwrap()).atomic_probe();
    let pushed = program
        .push(&[RefUpdate::forward(name.clone(), commit)], false)
        .unwrap();
    assert_eq!(pushed, Pushed::Landed);
    assert_eq!(
        program.list(&[name.as_str()]).unwrap().get(name.as_str()),
        Some(&commit)
    );
    let offered = front.offered();
    assert!(!offered.is_empty());
    assert!(
        offered.iter().all(|k| *k == bare_key(client.public())),
        "only the remote's key: {offered:?}"
    );
}

/// A host the known_hosts file does not name, or names with another key,
/// is refused before any key is offered: `UntrustedHost`, and the server
/// saw no key. Mutation: `StrictHostKeyChecking=accept-new` → the unknown
/// host is trusted and the key offered, red.
#[test]
fn ssh_host_key_checked_before_authentication() {
    let home = TestHome::new().unwrap();
    let client = SshClient::new(None).unwrap();
    let front = home.ssh(&client).unwrap();
    let other = SshClient::new(None).unwrap();
    let port = front
        .known_hosts_line()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    for known_hosts in [
        format!("[127.0.0.9]:22 {}", bare_key(other.public())),
        format!("{port} {}", bare_key(other.public())),
    ] {
        let node = Node::new();
        let spec = ssh_spec(node.dir.path(), front.url(), &client, &known_hosts);
        let refused = bind(&node, &spec).list(&["refs/*"]).unwrap_err();
        assert!(
            matches!(
                refused,
                RemoteFailure::NotSent {
                    label: AlarmLabel::UntrustedHost,
                    ..
                }
            ),
            "{known_hosts}: {refused:?}"
        );
        assert!(front.offered().is_empty(), "{known_hosts}");
    }
}

/// A key with a passphrase is opened through askpass, the passphrase read
/// from its file. Mutation: drop `SSH_ASKPASS_REQUIRE` → ssh has no
/// terminal and no display to ask on, red.
#[test]
fn ssh_key_with_a_passphrase() {
    let home = TestHome::new().unwrap();
    let client = SshClient::new(Some("open sesame")).unwrap();
    let front = home.ssh(&client).unwrap();
    let node = Node::new();
    let mut spec = ssh_spec(
        node.dir.path(),
        front.url(),
        &client,
        front.known_hosts_line(),
    );
    // Where `agentfs.loginDir` says, and nothing beside the repository.
    let copies = node.dir.path().join("node/logins");
    spec.files.copies = Some(copies.clone());
    let mut program = bind(&node, &spec);
    program.list(&["refs/*"]).unwrap();
    let beside = node.dir.path().join("remotes/home.git").join(SSH_DIR);
    assert!(!beside.exists());
    let ssh = copies.join("remotes-home.git").join(SSH_DIR);
    for (file, mode) in [("key", 0o600), ("passphrase", 0o400), ("askpass", 0o500)] {
        let found = std::fs::metadata(ssh.join(file))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(found & 0o777, mode, "{file}");
    }
}

/// A server that accepts and never answers ends the call within the
/// connect limit, as `Unreachable`. Mutation: drop `ConnectTimeout` and
/// `ServerAliveInterval` → the call hangs past the bound, red.
#[test]
fn a_stall_ends_the_call() {
    let front = SshHome::stalling().unwrap();
    let client = SshClient::new(None).unwrap();
    let node = Node::new();
    let spec = ssh_spec(
        node.dir.path(),
        front.url(),
        &client,
        front.known_hosts_line(),
    );
    let mut program = bind(&node, &spec);
    program.stall.connect = Duration::from_secs(2);
    let stop = Arc::clone(&program.stop);
    let (sent, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(program.list(&["refs/*"]));
    });
    let answered = answer.recv_timeout(Duration::from_secs(30));
    // A hung call is killed, so the test leaves no child behind.
    stop.cancel();
    let failed = answered.expect("the stall ended the call").unwrap_err();
    assert!(
        matches!(
            failed,
            RemoteFailure::NotSent {
                label: AlarmLabel::Unreachable,
                ..
            }
        ),
        "{failed:?}"
    );
}

/// The options ssh runs with, as it reads them (`ssh -G`), name only
/// agentfs's files: the known hosts, the one identity, no agent, no proxy,
/// strict checking. Mutation: drop `GlobalKnownHostsFile=/dev/null` or the
/// `UserKnownHostsFile` → ssh's own files, red. (`-F /dev/null` keeps the
/// user's and the system's configuration out; ssh finds `~` in the password
/// database, not `HOME`, so a test cannot plant a `~/.ssh/config` without
/// writing the account's home.)
#[test]
fn ssh_reads_no_home_ssh() {
    let client = SshClient::new(None).unwrap();
    let node = Node::new();
    let spec = ssh_spec(
        node.dir.path(),
        "ssh://127.0.0.1:2222/home.git",
        &client,
        "[127.0.0.1]:2222 ssh-ed25519 AAAA",
    );
    let program = bind(&node, &spec);
    let Some(ssh) = &program.ssh else {
        panic!("an ssh remote binds ssh");
    };
    let command = format!("{} -G 127.0.0.1", program.ssh_command(ssh));
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", &command])
        .env_clear()
        .env("PATH", agentfs_git::git_cli::GIT_PATH)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let config = String::from_utf8_lossy(&out.stdout).into_owned();
    let has = |line: &str| config.lines().any(|l| l == line);
    let kept = node.dir.path().join("remotes/home.git").join(SSH_DIR);
    for line in [
        format!(
            "userknownhostsfile {}",
            node.dir.path().join("known_hosts").display()
        ),
        "globalknownhostsfile /dev/null".to_owned(),
        "stricthostkeychecking true".to_owned(),
        "identitiesonly yes".to_owned(),
        format!("identityfile {}", kept.join("key").display()),
        "identityagent none".to_owned(),
        "passwordauthentication no".to_owned(),
        "kbdinteractiveauthentication no".to_owned(),
        "user git".to_owned(),
    ] {
        assert!(has(&line), "{line}:\n{config}");
    }
    assert!(!config.lines().any(|l| l.starts_with("proxycommand ")));
}
