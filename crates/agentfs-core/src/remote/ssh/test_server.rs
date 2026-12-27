//! Tests only: an in-process russh server that runs the real
//! `git upload-pack` and `git receive-pack`, and answers
//! `git-lfs-authenticate` as told, without sshd; and a client fixture: a
//! repository with one commit, a served bare repository, and a remote's
//! key and known_hosts files. The recording engine's tests over SSH
//! (`remote::ssh`, `lfs::ssh_auth`, `patch::fetch`) share it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::replication::{CredentialFiles, RemoteSpec};
use git2::{Error as GitError, PushOptions, Repository, Signature};
pub use russh::keys::PrivateKey;
use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{Certificate, HashAlg, PublicKey};
use russh::server::{self, Auth, Msg, Session};
use russh::{ChannelId, ChannelMsg, MethodKind, MethodSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::remote::auth::{AuthState, RemoteAuth};

/// A deterministic Ed25519 key.
pub fn ed25519(seed: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
}

/// `key` as an OpenSSH private key file holds it.
pub fn openssh(key: &PrivateKey) -> String {
    key.to_openssh(LineEnding::LF).unwrap().to_string()
}

/// `key`'s SHA256 fingerprint, as the server logs the keys offered.
pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// How the test server behaves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Runs git.
    Git,
    /// Accepts the command and never answers.
    Stall,
}

/// What the server saw.
#[derive(Default)]
pub struct Log {
    /// Fingerprints of the keys offered, in order.
    pub offered: Vec<String>,
    pub accepted: Vec<String>,
    pub commands: Vec<String>,
}

/// How the server answers `git-lfs-authenticate`: exit status, stdout and
/// stderr. By default as git-shell does without the command.
#[derive(Clone)]
pub struct LfsAnswer {
    pub status: u32,
    pub stdout: String,
    pub stderr: String,
}

impl Default for LfsAnswer {
    fn default() -> Self {
        Self {
            status: 128,
            stdout: String::new(),
            stderr: "fatal: unrecognized command 'git-lfs-authenticate'".into(),
        }
    }
}

/// An SSH server on a loopback port, run on its own tokio runtime.
pub struct TestServer {
    pub port: u16,
    pub host_key: PublicKey,
    pub log: Arc<Mutex<Log>>,
    lfs: Arc<Mutex<LfsAnswer>>,
    _runtime: tokio::runtime::Runtime,
}

impl TestServer {
    /// A server on 127.0.0.1 with host key `host`, accepting `authorized`
    /// for user `git`.
    pub fn start(host: PrivateKey, authorized: Vec<PublicKey>, mode: Mode) -> Self {
        Self::start_with_certificates(host, Vec::new(), authorized, mode)
    }

    /// [`TestServer::start`], also presenting host `certificates` to
    /// clients that ask for them.
    pub fn start_with_certificates(
        host: PrivateKey,
        certificates: Vec<Certificate>,
        authorized: Vec<PublicKey>,
        mode: Mode,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let host_key = host.public_key().clone();
        let config = Arc::new(server::Config {
            keys: vec![host],
            certificates,
            methods: MethodSet::from(&[MethodKind::PublicKey][..]),
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::from_millis(1)),
            ..server::Config::default()
        });
        let log = Arc::new(Mutex::new(Log::default()));
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let authorized = Arc::new(authorized);
        let server_log = Arc::clone(&log);
        let lfs = Arc::new(Mutex::new(LfsAnswer::default()));
        let server_lfs = Arc::clone(&lfs);
        runtime.spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let handler = Conn {
                    authorized: Arc::clone(&authorized),
                    log: Arc::clone(&server_log),
                    lfs: Arc::clone(&server_lfs),
                    mode,
                    channels: HashMap::new(),
                };
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(config, socket, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        Self {
            port,
            host_key,
            log,
            lfs,
            _runtime: runtime,
        }
    }

    /// How `git-lfs-authenticate` is answered from now on.
    pub fn answer_lfs(&self, answer: LfsAnswer) {
        *self.lfs.lock().unwrap() = answer;
    }

    /// The git-lfs-authenticate commands run so far.
    pub fn lfs_commands(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| c.starts_with("git-lfs-authenticate"))
            .cloned()
            .collect()
    }

    /// The `ssh://` URL of the repository at `path`.
    pub fn url(&self, path: &Path) -> String {
        format!("ssh://git@127.0.0.1:{}{}", self.port, path.display())
    }

    /// The known_hosts line of the server's host key.
    pub fn known_hosts_line(&self) -> String {
        format!(
            "[127.0.0.1]:{} {}",
            self.port,
            self.host_key.to_openssh().unwrap()
        )
    }

    /// The fingerprints of the keys offered so far.
    pub fn offered(&self) -> Vec<String> {
        self.log.lock().unwrap().offered.clone()
    }
}

struct Conn {
    authorized: Arc<Vec<PublicKey>>,
    log: Arc<Mutex<Log>>,
    lfs: Arc<Mutex<LfsAnswer>>,
    mode: Mode,
    channels: HashMap<ChannelId, russh::Channel<Msg>>,
}

impl server::Handler for Conn {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        self.log.lock().unwrap().offered.push(fingerprint(key));
        Ok(Auth::Accept)
    }

    async fn auth_publickey(&mut self, user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        let known = self
            .authorized
            .iter()
            .any(|k| k.key_data() == key.key_data());
        if user == "git" && known {
            self.log.lock().unwrap().accepted.push(fingerprint(key));
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: russh::Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.log.lock().unwrap().commands.push(command.clone());
        let Some(channel) = self.channels.remove(&id) else {
            return Ok(());
        };
        session.channel_success(id)?;
        if command.starts_with("git-lfs-authenticate ") {
            let answer = self.lfs.lock().unwrap().clone();
            tokio::spawn(async move {
                let (_read, write) = channel.split();
                if !answer.stdout.is_empty() {
                    let _ = write.data(answer.stdout.as_bytes()).await;
                }
                if !answer.stderr.is_empty() {
                    let _ = write.extended_data(1, answer.stderr.as_bytes()).await;
                }
                let _ = write.exit_status(answer.status).await;
                let _ = write.eof().await;
                let _ = write.close().await;
            });
            return Ok(());
        }
        if self.mode == Mode::Stall {
            tokio::spawn(async move {
                let _keep = channel;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            });
            return Ok(());
        }
        tokio::spawn(run_git(channel, command));
        Ok(())
    }
}

/// `git-upload-pack '<path>'` as `git upload-pack <path>`, piped through
/// the channel, as sshd and git-shell run it.
async fn run_git(channel: russh::Channel<Msg>, command: String) {
    let (verb, quoted) = command.split_once(' ').unwrap();
    let path = quoted
        .strip_prefix('\'')
        .and_then(|p| p.strip_suffix('\''))
        .unwrap()
        .replace("'\\''", "'");
    let mut child = tokio::process::Command::new("git")
        .arg(verb.strip_prefix("git-").unwrap())
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (mut read, write) = channel.split();
    let input = tokio::spawn(async move {
        while let Some(msg) = read.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if stdin.write_all(&data).await.is_err() {
                        break;
                    }
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
    });
    let mut out = vec![0u8; 32 << 10];
    loop {
        let n = stdout.read(&mut out).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        if write.data(&out[..n]).await.is_err() {
            break;
        }
    }
    let mut err = Vec::new();
    let _ = stderr.read_to_end(&mut err).await;
    if !err.is_empty() {
        let _ = write.extended_data(1, &err[..]).await;
    }
    let status = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1);
    input.abort();
    let _ = write.exit_status(status as u32).await;
    let _ = write.eof().await;
    let _ = write.close().await;
}

/// A client side: a repository with one commit, the remote's settings and
/// a bare repository the server serves.
pub struct Fixture {
    pub dir: tempfile::TempDir,
    pub repo: Repository,
    pub head: git2::Oid,
    pub served: PathBuf,
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

impl Fixture {
    pub fn new() -> Self {
        crate::remote::init();
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(dir.path().join("local.git")).unwrap();
        let blob = repo.blob(b"hello\n").unwrap();
        let head = {
            let mut builder = repo.treebuilder(None).unwrap();
            builder.insert("a.txt", blob, 0o100644).unwrap();
            let tree = repo.find_tree(builder.write().unwrap()).unwrap();
            let sig = Signature::now("t", "t@example.com").unwrap();
            repo.commit(Some("refs/heads/main"), &sig, &sig, "one", &tree, &[])
                .unwrap()
        };
        let served = dir.path().join("served.git");
        Repository::init_bare(&served).unwrap();
        Self {
            dir,
            repo,
            head,
            served,
        }
    }

    /// The remote `origin` at `url` with `key` and `known_hosts` lines,
    /// each written to a file of the fixture.
    pub fn remote(&self, url: &str, key: &PrivateKey, known_hosts: &str) -> RemoteSpec {
        let key_path = self.dir.path().join("id");
        fs::write(&key_path, openssh(key)).unwrap();
        let kh = self.dir.path().join("known_hosts");
        fs::write(&kh, known_hosts).unwrap();
        RemoteSpec {
            name: RemoteName::parse("origin").unwrap(),
            push_url: url.into(),
            published: None,
            branch: None,
            push_interval: None,
            max_blob: None,
            max_push: None,
            files: CredentialFiles {
                ssh_key: Some(key_path),
                known_hosts: Some(kh),
                ..CredentialFiles::default()
            },
            proxy: None,
        }
    }

    /// Pushes `main` to `spec`'s push URL in its scope.
    pub fn push(&self, spec: &RemoteSpec) -> (Result<(), GitError>, Arc<AuthState>) {
        let auth = RemoteAuth::new(spec);
        let state = AuthState::new();
        let _scope = auth.ssh_scope(&state);
        let result = (|| {
            #[expect(clippy::disallowed_methods, reason = "a test's remote")]
            let mut remote = self.repo.remote_anonymous(&spec.push_url)?;
            let mut options = PushOptions::new();
            options.remote_callbacks(auth.callbacks(&state));
            remote.push(&["refs/heads/main:refs/heads/main"], Some(&mut options))
        })();
        (result, state)
    }

    /// `refs/heads/main` of the served repository.
    pub fn served_head(&self) -> Option<git2::Oid> {
        let served = Repository::open_bare(&self.served).unwrap();
        served.refname_to_id("refs/heads/main").ok()
    }
}
