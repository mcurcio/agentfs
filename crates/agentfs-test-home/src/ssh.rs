//! Tests only: a home over SSH. An in-process russh server on a loopback
//! port runs the real `git upload-pack` and `git receive-pack` on the home's
//! repository and logs each key a client offers, so a test sees that the
//! host key was checked before any authentication; a stalling server accepts
//! and never answers. The client side is a key the test makes with
//! `ssh-keygen` (OpenSSH, as the transport's clients use), with a passphrase
//! or without. No sshd is needed.

use std::collections::HashMap;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use russh::keys::PublicKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, Msg, Session};
use russh::{ChannelId, ChannelMsg, MethodKind, MethodSet};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::TestHome;

/// The user every SSH home accepts.
const USER: &str = "git";

/// A client's key pair, written for OpenSSH.
pub struct SshClient {
    _dir: tempfile::TempDir,
    key: PathBuf,
    passphrase: Option<PathBuf>,
    public: String,
}

impl SshClient {
    /// A new ed25519 key, encrypted with `passphrase` when given (its file
    /// written beside it, 0400).
    ///
    /// # Errors
    ///
    /// `ssh-keygen` is missing or failed.
    pub fn new(passphrase: Option<&str>) -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let key = dir.path().join("id_ed25519");
        let out = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-C", "agentfs-test", "-N"])
            .arg(passphrase.unwrap_or(""))
            .arg("-f")
            .arg(&key)
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "ssh-keygen: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let public = std::fs::read_to_string(key.with_extension("pub"))?
            .trim()
            .to_owned();
        let passphrase = match passphrase {
            None => None,
            Some(text) => {
                let file = dir.path().join("passphrase");
                std::fs::write(&file, format!("{text}\n"))?;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400))?;
                Some(file)
            }
        };
        Ok(Self {
            _dir: dir,
            key,
            passphrase,
            public,
        })
    }

    /// The private key's file (0600).
    pub fn key_file(&self) -> &Path {
        &self.key
    }

    /// The passphrase's file, when the key has one.
    pub fn passphrase_file(&self) -> Option<&Path> {
        self.passphrase.as_deref()
    }

    /// The public key, OpenSSH's one-line form.
    pub fn public(&self) -> &str {
        &self.public
    }
}

/// What a server runs on.
enum Serving {
    /// The russh server's runtime: dropped, it stops.
    Git(#[allow(dead_code, reason = "held: dropped, the server stops")] tokio::runtime::Runtime),
    /// A listener that accepts and never answers.
    Stalling {
        stopping: Arc<AtomicBool>,
        port: u16,
        accept: Option<JoinHandle<()>>,
    },
}

/// An SSH front over a [`TestHome`]; stopped on drop.
pub struct SshHome {
    url: String,
    known_hosts: String,
    offered: Arc<Mutex<Vec<String>>>,
    serving: Serving,
}

/// The host key every SSH home presents: fixed, so a known_hosts line
/// written for one home names no other port's.
fn host_key() -> russh::keys::PrivateKey {
    russh::keys::PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))
}

/// `key` in OpenSSH's one-line form, without a comment.
fn openssh(key: &PublicKey) -> String {
    key.to_openssh().unwrap_or_default()
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl TestHome {
    /// An SSH front over this home that accepts only `client`'s key.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn ssh(&self, client: &SshClient) -> io::Result<SshHome> {
        let authorized = PublicKey::from_openssh(client.public()).map_err(other)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let host = host_key();
        let host_public = host.public_key().clone();
        let config = Arc::new(server::Config {
            keys: vec![host],
            methods: MethodSet::from(&[MethodKind::PublicKey][..]),
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::from_millis(1)),
            ..server::Config::default()
        });
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let port = listener.local_addr()?.port();
        let offered = Arc::new(Mutex::new(Vec::new()));
        let root = self.dir.path().to_path_buf();
        {
            let offered = Arc::clone(&offered);
            runtime.spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let handler = Conn {
                        authorized: authorized.clone(),
                        offered: Arc::clone(&offered),
                        root: root.clone(),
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
        }
        Ok(SshHome {
            url: format!("ssh://{USER}@127.0.0.1:{port}/{}", crate::REPO),
            known_hosts: format!("[127.0.0.1]:{port} {}", openssh(&host_public)),
            offered,
            serving: Serving::Git(runtime),
        })
    }
}

impl SshHome {
    /// A server that accepts each connection and never answers: a stall.
    ///
    /// # Errors
    ///
    /// The listener could not be bound.
    pub fn stalling() -> io::Result<SshHome> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let stopping = Arc::new(AtomicBool::new(false));
        let accept = {
            let stopping = Arc::clone(&stopping);
            std::thread::spawn(move || {
                let mut held = Vec::new();
                for stream in listener.incoming() {
                    if stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    // Held open, never answered.
                    held.extend(stream.ok());
                }
            })
        };
        Ok(SshHome {
            url: format!("ssh://{USER}@127.0.0.1:{port}/{}", crate::REPO),
            known_hosts: format!("[127.0.0.1]:{port} {}", openssh(host_key().public_key())),
            offered: Arc::new(Mutex::new(Vec::new())),
            serving: Serving::Stalling {
                stopping,
                port,
                accept: Some(accept),
            },
        })
    }

    /// `ssh://git@127.0.0.1:<port>/home.git`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The known_hosts line of this server's host key (`[127.0.0.1]:<port>
    /// ssh-ed25519 ...`).
    pub fn known_hosts_line(&self) -> &str {
        &self.known_hosts
    }

    /// Every public key a client offered, in order (OpenSSH's one-line
    /// form, without a comment); empty when no client reached
    /// authentication.
    pub fn offered(&self) -> Vec<String> {
        self.offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for SshHome {
    fn drop(&mut self) {
        if let Serving::Stalling {
            stopping,
            port,
            accept,
        } = &mut self.serving
        {
            stopping.store(true, Ordering::SeqCst);
            // Wakes the accepting thread, which then sees the stop.
            let _ = TcpStream::connect(("127.0.0.1", *port));
            if let Some(accept) = accept.take() {
                let _ = accept.join();
            }
        }
    }
}

/// One connection to an SSH home.
struct Conn {
    authorized: PublicKey,
    offered: Arc<Mutex<Vec<String>>>,
    /// The directory the home's repository is in.
    root: PathBuf,
    channels: HashMap<ChannelId, russh::Channel<Msg>>,
}

impl server::Handler for Conn {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        self.offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(openssh(key));
        Ok(Auth::Accept)
    }

    async fn auth_publickey(&mut self, user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        if user == USER && key.key_data() == self.authorized.key_data() {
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
        let Some(channel) = self.channels.remove(&id) else {
            return Ok(());
        };
        session.channel_success(id)?;
        tokio::spawn(run_git(channel, command, self.root.clone()));
        Ok(())
    }
}

/// `git-upload-pack '<path>'` as `git upload-pack <root>/<path>`, piped
/// through the channel, as sshd and git-shell run it; any other command
/// fails.
async fn run_git(channel: russh::Channel<Msg>, command: String, root: PathBuf) {
    let parsed = command.split_once(' ').and_then(|(verb, quoted)| {
        let verb = verb.strip_prefix("git-")?;
        let path = quoted
            .strip_prefix('\'')?
            .strip_suffix('\'')?
            .replace("'\\''", "'");
        matches!(verb, "upload-pack" | "receive-pack")
            .then(|| (verb.to_owned(), root.join(path.trim_start_matches('/'))))
    });
    match parsed {
        Some((verb, path)) => serve_git(channel, verb, path).await,
        None => {
            let _ = channel.exit_status(127).await;
            let _ = channel.close().await;
        }
    }
}

/// `git <verb> <path>` piped through `channel`.
async fn serve_git(channel: russh::Channel<Msg>, verb: String, path: PathBuf) {
    let child = tokio::process::Command::new("git")
        .arg(&verb)
        .arg(&path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let (mut read, write) = channel.split();
    let Ok(mut child) = child else {
        let _ = write.exit_status(127).await;
        let _ = write.close().await;
        return;
    };
    let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return;
    };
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
    let _ = write.exit_status(u32::try_from(status).unwrap_or(1)).await;
    let _ = write.eof().await;
    let _ = write.close().await;
}
