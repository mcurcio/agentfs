//! The SSH transport against an in-process russh server that runs the real
//! `git upload-pack` and `git receive-pack`, without sshd (no test runs the
//! transport against OpenSSH).

use std::fs;
use std::path::{Path, PathBuf};

use git2::Repository;
use russh::keys::ssh_key::LineEnding;

use super::test_server::{Fixture, Mode, TestServer, ed25519, fingerprint};
use super::*;
use crate::remote::auth::RemoteAuth;
use crate::remote::failure::classify;
use agentfs_contracts::replication::PushFailureKind;

#[test]
fn quoting_and_preference() {
    assert_eq!(shell_quote("/srv/r.git"), "'/srv/r.git'");
    assert_eq!(shell_quote("it's!"), "'it'\\''s'\\!''");
    let listed = ["ssh-rsa".to_owned(), "ecdsa-sha2-nistp256".to_owned()];
    let order = host_key_preference(&listed);
    assert_eq!(
        order[..3],
        [
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512)
            },
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha256)
            },
            Algorithm::Ecdsa {
                curve: russh::keys::EcdsaCurve::NistP256
            },
        ]
    );
    // Everything russh supports follows, once.
    assert_eq!(order.len(), Preferred::DEFAULT.key.len());
    assert_eq!(host_key_preference(&[]), Preferred::DEFAULT.key.to_vec());
    assert_eq!(
        host_key_preference(&["ssh-dss".to_owned(), "junk".to_owned()]),
        Preferred::DEFAULT.key.to_vec()
    );
}

#[test]
fn push_and_fetch_over_ssh() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
    let url = server.url(&f.served);
    let settings = f.remote(&url, &client, &server.known_hosts_line());
    let (result, state) = f.push(&settings);
    result.unwrap();
    assert!(!state.auth_failed());
    assert_eq!(f.served_head(), Some(f.head));
    assert_eq!(server.offered(), [fingerprint(client.public_key())]);
    let commands = server.log.lock().unwrap().commands.clone();
    assert_eq!(
        commands,
        [format!("git-receive-pack '{}'", f.served.display())]
    );

    // Up to date: a second push connects again and sends nothing.
    f.push(&settings).0.unwrap();

    // Fetch it back into another repository.
    let other = Repository::init_bare(f.dir.path().join("other.git")).unwrap();
    let auth = RemoteAuth::new(&settings);
    let state = AuthState::new();
    {
        let _scope = auth.ssh_scope(&state);
        #[expect(clippy::disallowed_methods, reason = "a test's remote")]
        let mut remote = other.remote_anonymous(&url).unwrap();
        let mut options = git2::FetchOptions::new();
        options.remote_callbacks(auth.callbacks(&state));
        remote
            .fetch(&["+refs/heads/*:refs/heads/*"], Some(&mut options), None)
            .unwrap();
    }
    assert_eq!(other.refname_to_id("refs/heads/main").unwrap(), f.head);
}

#[test]
fn scp_like_urls_work() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
    let url = format!("[git@127.0.0.1:{}]:{}", server.port, f.served.display());
    let settings = f.remote(&url, &client, &server.known_hosts_line());
    f.push(&settings).0.unwrap();
    assert_eq!(f.served_head(), Some(f.head));
}

#[test]
fn untrusted_hosts_never_see_the_key() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
    let url = server.url(&f.served);
    let changed = format!(
        "[127.0.0.1]:{} {}",
        server.port,
        ed25519(8).public_key().to_openssh().unwrap()
    );
    let unknown = server.known_hosts_line().replace("127.0.0.1", "otherhost");
    for (known_hosts, says) in [
        (changed, "does not match"),
        (unknown, "is unknown"),
        (String::new(), "is unknown"),
    ] {
        let settings = f.remote(&url, &client, &known_hosts);
        let (result, state) = f.push(&settings);
        let err = result.unwrap_err();
        let why = state.host_key_failure().expect("host key refused");
        assert!(why.contains(says), "{why}");
        assert!(why.contains(&fingerprint(&server.host_key)), "{why}");
        assert!(
            why.contains(&format!("[127.0.0.1]:{}", server.port)),
            "{why}"
        );
        assert_eq!(err.code(), ErrorCode::Certificate, "{err}");
        assert_eq!(classify(&err, false), PushFailureKind::UntrustedHost);
    }
    assert!(server.offered().is_empty(), "{:?}", server.offered());
    assert_eq!(f.served_head(), None);
}

#[test]
fn a_refused_key_is_an_auth_failure_offered_once() {
    let f = Fixture::new();
    let wrong = ed25519(2);
    let server = TestServer::start(ed25519(9), vec![ed25519(1).public_key().clone()], Mode::Git);
    let settings = f.remote(&server.url(&f.served), &wrong, &server.known_hosts_line());
    let (result, state) = f.push(&settings);
    let err = result.unwrap_err();
    assert!(state.auth_failed());
    assert_eq!(classify(&err, false), PushFailureKind::Auth);
    assert!(err.message().contains("rejected the SSH key"), "{err}");
    assert!(
        err.message().contains(&fingerprint(wrong.public_key())),
        "{err}"
    );
    assert_eq!(server.offered(), [fingerprint(wrong.public_key())]);
    assert_eq!(f.served_head(), None);
}

#[test]
fn an_unreadable_key_is_an_auth_failure_without_connecting() {
    let f = Fixture::new();
    let server = TestServer::start(ed25519(9), vec![], Mode::Git);
    let settings = f.remote(
        &server.url(&f.served),
        &ed25519(1),
        &server.known_hosts_line(),
    );
    fs::write(
        settings.files.ssh_key.as_ref().unwrap(),
        "ssh-ed25519 AAAA x\n",
    )
    .unwrap();
    let (result, state) = f.push(&settings);
    let err = result.unwrap_err();
    assert!(state.auth_failed());
    assert!(err.message().contains("no private key"), "{err}");
    assert!(server.offered().is_empty());
    assert!(server.log.lock().unwrap().commands.is_empty());
}

#[test]
fn a_missing_repository_reports_the_server_error() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
    let missing = f.dir.path().join("missing.git");
    let settings = f.remote(&server.url(&missing), &client, &server.known_hosts_line());
    let err = f.push(&settings).0.unwrap_err();
    assert!(err.message().contains("git-receive-pack"), "{err}");
    assert_eq!(classify(&err, false), PushFailureKind::Unreachable);
}

#[test]
fn a_stalled_server_times_out_as_unreachable() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Stall);
    let settings = f.remote(&server.url(&f.served), &client, &server.known_hosts_line());
    set_io_timeout_for_this_thread(Some(Duration::from_millis(500)));
    let started = std::time::Instant::now();
    let err = f.push(&settings).0.unwrap_err();
    set_io_timeout_for_this_thread(None);
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(err.message().contains("no data from"), "{err}");
    assert_eq!(classify(&err, false), PushFailureKind::Unreachable);
}

#[test]
fn connections_outside_a_remote_scope_fail_closed() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
    let url = server.url(&f.served);
    // No scope at all.
    #[expect(clippy::disallowed_methods, reason = "a test's remote")]
    let mut remote = f.repo.remote_anonymous(&url).unwrap();
    let err = remote
        .push(&["refs/heads/main:refs/heads/main"], None)
        .unwrap_err();
    assert!(err.message().contains("no remote's SSH settings"), "{err}");
    // A scope for another host or port.
    let settings = f.remote(&url, &client, &server.known_hosts_line());
    let other = server.url(&f.served).replace("127.0.0.1", "localhost");
    let auth = RemoteAuth::new(&settings);
    let state = AuthState::new();
    {
        let _scope = auth.ssh_scope(&state);
        #[expect(clippy::disallowed_methods, reason = "a test's remote")]
        let mut remote = f.repo.remote_anonymous(&other).unwrap();
        let err = remote
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap_err();
        assert!(err.message().contains("nothing is offered"), "{err}");
    }
    // A local path with ':' reaches the SSH transport in libgit2; it is
    // refused there.
    let colon = f.dir.path().join("a:b.git");
    Repository::init_bare(&colon).unwrap();
    {
        let _scope = auth.ssh_scope(&state);
        #[expect(clippy::disallowed_methods, reason = "a test's remote")]
        let mut remote = f
            .repo
            .remote_anonymous(&colon.display().to_string())
            .unwrap();
        let err = remote
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap_err();
        assert!(err.message().contains("not an SSH URL"), "{err}");
    }
    assert!(server.offered().is_empty());
    assert_eq!(f.served_head(), None);
}

#[test]
fn scopes_nest_and_restore() {
    let f = Fixture::new();
    let settings = f.remote("ssh://git@h/r.git", &ed25519(1), "");
    let auth = RemoteAuth::new(&settings);
    let (a, b) = (AuthState::new(), AuthState::new());
    let current = || CURRENT.with(|c| c.borrow().as_ref().map(|c| Arc::as_ptr(&c.state)));
    assert_eq!(current(), None);
    let outer = auth.ssh_scope(&a);
    assert_eq!(current(), Some(Arc::as_ptr(&a)));
    {
        let _inner = auth.ssh_scope(&b);
        assert_eq!(current(), Some(Arc::as_ptr(&b)));
    }
    assert_eq!(current(), Some(Arc::as_ptr(&a)));
    drop(outer);
    assert_eq!(current(), None);
}

/// Test-only randomness for key encryption: a counter, not random.
struct CounterRng(u64);

impl russh::keys::ssh_key::rand_core::TryRng for CounterRng {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        self.try_next_u64().map(|v| v as u32)
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        Ok(self.0)
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        for b in dst {
            *b = self.try_next_u64()? as u8;
        }
        Ok(())
    }
}

impl russh::keys::ssh_key::rand_core::TryCryptoRng for CounterRng {}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A host certificate of `host`'s key for `principal`, signed by `ca`.
fn host_cert(
    host: &PrivateKey,
    ca: &PrivateKey,
    principal: &str,
    after: u64,
    before: u64,
) -> Certificate {
    use russh::keys::ssh_key::certificate::{Builder, CertType};
    let mut builder = Builder::new(
        [7u8; 16].to_vec(),
        host.public_key().key_data().clone(),
        after,
        before,
    )
    .unwrap();
    builder.cert_type(CertType::Host).unwrap();
    builder.key_id("test host").unwrap();
    builder.valid_principal(principal).unwrap();
    builder.sign(ca).unwrap()
}

#[test]
fn host_certificates_are_checked_against_cert_authorities() {
    let f = Fixture::new();
    let client = ed25519(1);
    let (host, ca, other_ca) = (ed25519(9), ed25519(20), ed25519(21));
    let ca_line = |ca: &PrivateKey, port: u16| {
        format!(
            "@cert-authority [127.0.0.1]:{port} {}",
            ca.public_key().to_openssh().unwrap()
        )
    };

    // A valid certificate, with only the CA in known_hosts.
    let server = TestServer::start_with_certificates(
        host.clone(),
        vec![host_cert(
            &host,
            &ca,
            "127.0.0.1",
            now() - 300,
            now() + 7200,
        )],
        vec![client.public_key().clone()],
        Mode::Git,
    );
    let settings = f.remote(&server.url(&f.served), &client, &ca_line(&ca, server.port));
    let (result, state) = f.push(&settings);
    result.unwrap();
    assert!(state.host_key_failure().is_none());
    assert_eq!(f.served_head(), Some(f.head));
    // A CA from another line is unknown.
    let settings = f.remote(
        &server.url(&f.served),
        &client,
        &ca_line(&other_ca, server.port),
    );
    let (result, state) = f.push(&settings);
    let err = result.unwrap_err();
    assert_eq!(classify(&err, false), PushFailureKind::UntrustedHost);
    let why = state.host_key_failure().unwrap();
    assert!(why.contains("no @cert-authority line"), "{why}");
    assert!(why.contains(&fingerprint(ca.public_key())), "{why}");
    // A @revoked CA.
    let revoked = format!(
        "{}\n@revoked * {}\n",
        ca_line(&ca, server.port),
        ca.public_key().to_openssh().unwrap()
    );
    let settings = f.remote(&server.url(&f.served), &client, &revoked);
    let (_, state) = f.push(&settings);
    assert!(
        state.host_key_failure().unwrap().contains("@revoked"),
        "{:?}",
        state.host_key_failure()
    );
    // A plain key line still works when the server has a certificate too.
    let settings = f.remote(&server.url(&f.served), &client, &server.known_hosts_line());
    f.push(&settings).0.unwrap();
    assert_eq!(server.offered().len(), 2, "{:?}", server.offered());

    // Expired, and for another host.
    for (cert, says) in [
        (
            host_cert(&host, &ca, "127.0.0.1", now() - 7200, now() - 3600),
            "expired",
        ),
        (
            host_cert(&host, &ca, "otherhost", now() - 300, now() + 7200),
            "is for otherhost, not 127.0.0.1",
        ),
    ] {
        let server = TestServer::start_with_certificates(
            host.clone(),
            vec![cert],
            vec![client.public_key().clone()],
            Mode::Git,
        );
        let settings = f.remote(&server.url(&f.served), &client, &ca_line(&ca, server.port));
        let (result, state) = f.push(&settings);
        let err = result.unwrap_err();
        assert_eq!(err.code(), ErrorCode::Certificate, "{err}");
        assert_eq!(classify(&err, false), PushFailureKind::UntrustedHost);
        let why = state.host_key_failure().unwrap();
        assert!(why.contains(says), "{why}");
        assert!(why.contains("ssh-keygen -L -f"), "{why}");
        assert!(server.offered().is_empty(), "{:?}", server.offered());
    }
}

#[test]
fn encrypted_keys_are_decrypted_with_their_passphrase() {
    let f = Fixture::new();
    let client = ed25519(1);
    let server = TestServer::start(ed25519(9), vec![client.public_key().clone()], Mode::Git);
    let mut settings = f.remote(&server.url(&f.served), &client, &server.known_hosts_line());
    let key_path = settings.files.ssh_key.clone().unwrap();
    let openssh = client
        .encrypt(&mut CounterRng(1), "two words")
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap()
        .to_string();
    let mut pkcs8 = Vec::new();
    russh::keys::encode_pkcs8_pem_encrypted(&client, b"two words", 16, &mut pkcs8).unwrap();
    let pass = f.dir.path().join("passphrase");
    for text in [openssh.into_bytes(), pkcs8] {
        fs::write(&key_path, &text).unwrap();
        let offered = server.offered().len();
        // Without a passphrase: refused before connecting.
        settings.files.ssh_key_passphrase = None;
        let (result, state) = f.push(&settings);
        let err = result.unwrap_err();
        assert!(state.auth_failed());
        assert!(err.message().contains("agentfsSshKeyPassphrase"), "{err}");
        // A wrong passphrase: refused before connecting.
        fs::write(&pass, "wrong\n").unwrap();
        settings.files.ssh_key_passphrase = Some(pass.clone());
        let (result, state) = f.push(&settings);
        let err = result.unwrap_err();
        assert!(state.auth_failed());
        assert_eq!(classify(&err, false), PushFailureKind::Auth);
        assert!(err.message().contains("cannot decrypt"), "{err}");
        assert_eq!(server.offered().len(), offered, "{:?}", server.offered());
        // The right one.
        fs::write(&pass, "two words\n").unwrap();
        f.push(&settings).0.unwrap();
    }
    assert_eq!(f.served_head(), Some(f.head));
    assert_eq!(
        server.offered(),
        [
            fingerprint(client.public_key()),
            fingerprint(client.public_key())
        ]
    );
}

/// An in-process ssh-agent on a Unix socket in `dir`, holding `keys`.
struct TestAgent {
    socket: PathBuf,
    runtime: Option<tokio::runtime::Runtime>,
}

#[derive(Clone)]
struct AllowAll;

impl russh::keys::agent::server::Agent for AllowAll {}

impl TestAgent {
    fn start(dir: &Path, keys: &[PrivateKey]) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let socket = dir.join(format!("agent-{}.sock", keys.len()));
        let _ = fs::remove_file(&socket);
        let connections = {
            let _guard = runtime.enter();
            agentfs_os::listening_socket::Listener::bind(&socket)
                .unwrap()
                .into_async()
                .unwrap()
        };
        runtime.spawn(russh::keys::agent::server::serve(
            Box::pin(connections),
            AllowAll,
        ));
        let socket_path = socket.clone();
        let keys = keys.to_vec();
        runtime.block_on(async move {
            let mut client = AgentClient::connect_uds(&socket_path).await.unwrap();
            for key in &keys {
                client.add_identity(key, &[]).await.unwrap();
            }
        });
        Self {
            socket,
            runtime: Some(runtime),
        }
    }

    fn stop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl Drop for TestAgent {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
fn an_agent_offers_each_identity_once() {
    let f = Fixture::new();
    let (wrong, right) = (ed25519(2), ed25519(1));
    let server = TestServer::start(ed25519(9), vec![right.public_key().clone()], Mode::Git);
    let mut settings = f.remote(&server.url(&f.served), &right, &server.known_hosts_line());
    settings.files.ssh_key = None;

    // The identity the server authorizes is accepted.
    let mut agent = TestAgent::start(f.dir.path(), &[wrong.clone(), right.clone()]);
    settings.files.ssh_agent = Some(agent.socket.clone());
    let (result, state) = f.push(&settings);
    result.unwrap();
    assert!(!state.auth_failed());
    assert_eq!(f.served_head(), Some(f.head));
    // The test agent keeps its keys in a hash map, so their order varies:
    // offered once each, up to the accepted one.
    let offered = server.offered();
    assert_eq!(
        offered.last(),
        Some(&fingerprint(right.public_key())),
        "{offered:?}"
    );
    let wrong_first = [
        fingerprint(wrong.public_key()),
        fingerprint(right.public_key()),
    ];
    assert!(
        offered == wrong_first[1..] || offered == wrong_first,
        "{offered:?}"
    );
    agent.stop();

    // Only a refused identity: auth, naming what was offered.
    let only_wrong = TestAgent::start(f.dir.path(), std::slice::from_ref(&wrong));
    settings.files.ssh_agent = Some(only_wrong.socket.clone());
    let (result, state) = f.push(&settings);
    let err = result.unwrap_err();
    assert!(state.auth_failed());
    assert_eq!(classify(&err, false), PushFailureKind::Auth);
    assert!(err.message().contains("rejected every identity"), "{err}");
    assert!(
        err.message().contains(&fingerprint(wrong.public_key())),
        "{err}"
    );

    // An empty agent, and a dead socket: auth, naming the socket.
    let empty = TestAgent::start(f.dir.path(), &[]);
    let dead = f.dir.path().join("dead.sock");
    for (socket, says) in [
        (empty.socket.clone(), "holds no identity"),
        (dead.clone(), "ssh-agent at"),
    ] {
        settings.files.ssh_agent = Some(socket.clone());
        let before = server.offered().len();
        let (result, state) = f.push(&settings);
        let err = result.unwrap_err();
        assert!(state.auth_failed());
        assert_eq!(classify(&err, false), PushFailureKind::Auth);
        assert!(err.message().contains(says), "{err}");
        assert!(
            err.message().contains(&socket.display().to_string()),
            "{err}"
        );
        assert_eq!(server.offered().len(), before);
    }
}
