//! The host keeper's protocol (docs/csi.md):
//! what the node plugin's supervisor and the host keeper (`agentfs-csi
//! hosts`, in the hosts pod) say on `<node-state>/run/keeper.sock`. Pure
//! values, no I/O.
//!
//! The wire is one JSON object per line (`'\n'`), as the host protocol's
//! ([`agentfs_contracts::host`]). The keeper writes [`KeeperHello`] first on
//! every connection. The supervisor then writes each [`KeeperRequest`] in an
//! [`Envelope`] with an id of its choosing, unique among its requests in
//! flight; the keeper writes, in any order, each [`KeeperReply`] in an
//! envelope that echoes its id, and a [`HostExited`] for every host that
//! exits while the connection lives ([`FromKeeper`]). An exit while no
//! supervisor is connected is not kept: the next hello does not list the
//! host, and that is how the next supervisor learns of it.
//!
//! The keeper serves one connection at a time and takes the next only once
//! the current one has ended. A keeper of another release is refused by the
//! supervisor on its hello ([`Release`]): the plugin and the hosts are
//! always one release (the owner, 2026-12-09, "Q3. no", in
//! OWNER-GUIDANCE.md).
//!
//! ```text
//! {"release":"5e0c…","hosts":[{"volume":"0123…","generation":7,"control":"/var/lib/agentfs-csi/node/run/hosts/7.sock"}]}
//! {"id":1,"body":{"op":"start","volume":"0123…","name":"apps.data.pvc-1","home":null}}
//! {"reply":{"id":1,"body":{"started":{"volume":"0123…","generation":8,"control":"…/run/hosts/8.sock"}}}}
//! {"exited":{"volume":"0123…","generation":7,"exit":{"signal":9},"recent":["…"]}}
//! ```

use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;

pub use agentfs_contracts::host::Envelope;
use serde::{Deserialize, Serialize};

use crate::hosts::{Generation, HostSpec};
use crate::launcher::Exit;

/// One agentfs release: the hex SHA-256 of the running `agentfs-csi`
/// binary. The plugin and the keeper run one image, so one release has one
/// value; a re-tagged image keeps it, and any rebuilt binary changes it. No
/// build step stamps it, so a local build has one too.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Release(pub String);

impl Release {
    /// This process's release: its executable (`/proc/self/exe`) hashed,
    /// once per process.
    ///
    /// # Errors
    ///
    /// The executable unreadable.
    pub fn of_this_binary() -> io::Result<Self> {
        static RELEASE: OnceLock<Release> = OnceLock::new();
        if let Some(release) = RELEASE.get() {
            return Ok(release.clone());
        }
        let release = Self::of_file(std::path::Path::new("/proc/self/exe"))?;
        Ok(RELEASE.get_or_init(|| release).clone())
    }

    /// The release of the binary at `path`: its hex SHA-256.
    ///
    /// # Errors
    ///
    /// The file unreadable.
    pub fn of_file(path: &std::path::Path) -> io::Result<Self> {
        use sha2::{Digest as _, Sha256};
        use std::io::Read as _;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 16];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(Self(
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        ))
    }
}

/// The keeper's first line on every connection. Unknown fields are allowed
/// and none is required beyond `release`, so a supervisor reads another
/// release's hello and refuses it by its release, not as a malformed line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperHello {
    pub release: Release,
    /// Every host alive now.
    #[serde(default)]
    pub hosts: Vec<RunningHost>,
}

/// A host the keeper runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunningHost {
    /// The volume's handle.
    pub volume: String,
    pub generation: Generation,
    /// Its control socket (`crate::layout::Layout::host_socket`).
    pub control: PathBuf,
}

/// What the supervisor asks the keeper. An unknown op or field is an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum KeeperRequest {
    /// Start the volume's host, or answer the one running.
    Start(HostSpec),
}

/// The keeper's answer to one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperReply {
    /// The host runs: started now, or found running.
    Started(RunningHost),
    Refused(KeeperRefusal),
}

/// A start the keeper did not make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperRefusal {
    pub kind: KeeperRefusalKind,
    pub message: String,
}

/// Why a start was refused. Exhaustive on purpose: the supervisor maps
/// every kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperRefusalKind {
    /// The spec's volume is no valid handle.
    BadHandle,
    /// The control socket not bound, or the process not spawned.
    Spawn,
    /// The keeper is stopping (its pod is being deleted): it starts nothing
    /// more.
    Stopping,
}

/// A host's exit, pushed to the connected supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostExited {
    pub volume: String,
    pub generation: Generation,
    pub exit: Exit,
    /// Its last lines (`crate::launcher::RECENT_LINES`): what the
    /// supervisor tells the CO when a start failed before its hello.
    pub recent: Vec<String>,
}

/// One line the keeper writes after its hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FromKeeper {
    Reply(Envelope<KeeperReply>),
    Exited(HostExited),
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::name::VolumeName;

    use super::*;

    fn pinned<T>(value: &T, line: &str)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_string(value).unwrap(), line);
        assert_eq!(&serde_json::from_str::<T>(line).unwrap(), value);
    }

    fn running(generation: u64) -> RunningHost {
        RunningHost {
            volume: "pvc-1".into(),
            generation: Generation(generation),
            control: PathBuf::from(format!("/n/run/hosts/{generation}.sock")),
        }
    }

    /// Every line of the keeper's protocol, pinned.
    #[test]
    fn every_line_is_pinned() {
        pinned(
            &KeeperHello {
                release: Release("5e0c".into()),
                hosts: vec![running(7)],
            },
            r#"{"release":"5e0c","hosts":[{"volume":"pvc-1","generation":7,"control":"/n/run/hosts/7.sock"}]}"#,
        );
        pinned(
            &Envelope {
                id: 1,
                body: KeeperRequest::Start(HostSpec {
                    volume: "pvc-1".into(),
                    name: VolumeName::parse("apps.data.pvc-1").unwrap(),
                    home: None,
                    disk: None,
                    dropped: Vec::new(),
                }),
            },
            r#"{"id":1,"body":{"op":"start","volume":"pvc-1","name":"apps.data.pvc-1","home":null}}"#,
        );
        pinned(
            &Envelope {
                id: 2,
                body: KeeperRequest::Start(HostSpec {
                    volume: "pvc-1".into(),
                    name: VolumeName::parse("apps.data.pvc-1").unwrap(),
                    home: None,
                    disk: None,
                    dropped: vec![
                        "backup=missing"
                            .parse::<agentfs_contracts::host::DroppedRemote>()
                            .unwrap(),
                    ],
                }),
            },
            r#"{"id":2,"body":{"op":"start","volume":"pvc-1","name":"apps.data.pvc-1","home":null,"dropped":[{"remote":"backup","kind":"missing"}]}}"#,
        );
        pinned(
            &FromKeeper::Reply(Envelope {
                id: 1,
                body: KeeperReply::Started(running(8)),
            }),
            r#"{"reply":{"id":1,"body":{"started":{"volume":"pvc-1","generation":8,"control":"/n/run/hosts/8.sock"}}}}"#,
        );
        pinned(
            &FromKeeper::Reply(Envelope {
                id: 2,
                body: KeeperReply::Refused(KeeperRefusal {
                    kind: KeeperRefusalKind::Stopping,
                    message: "m".into(),
                }),
            }),
            r#"{"reply":{"id":2,"body":{"refused":{"kind":"stopping","message":"m"}}}}"#,
        );
        pinned(
            &FromKeeper::Exited(HostExited {
                volume: "pvc-1".into(),
                generation: Generation(7),
                exit: Exit::Signal(9),
                recent: vec!["last".into()],
            }),
            r#"{"exited":{"volume":"pvc-1","generation":7,"exit":{"signal":9},"recent":["last"]}}"#,
        );
        for (kind, text) in [
            (KeeperRefusalKind::BadHandle, "bad_handle"),
            (KeeperRefusalKind::Spawn, "spawn"),
            (KeeperRefusalKind::Stopping, "stopping"),
        ] {
            pinned(&kind, &format!("\"{text}\""));
        }
    }

    /// An unknown op or field of a request is an error; another release's
    /// hello, with fields this one does not know, is read.
    #[test]
    fn unknown_requests_are_refused_and_other_hellos_read() {
        for line in [
            r#"{"id":1,"body":{"op":"stop","volume":"pvc-1"}}"#,
            r#"{"id":1,"body":{"op":"start","volume":"pvc-1","name":"n","home":null,"x":1}}"#,
        ] {
            assert!(
                serde_json::from_str::<Envelope<KeeperRequest>>(line).is_err(),
                "{line}"
            );
        }
        let hello: KeeperHello =
            serde_json::from_str(r#"{"release":"other","more":[1],"protocol":9}"#).unwrap();
        assert_eq!(hello.release, Release("other".into()));
        assert!(hello.hosts.is_empty());
    }

    /// A release is the binary's SHA-256: equal for equal bytes, whatever
    /// the file's name.
    #[test]
    fn a_release_is_the_binarys_hash() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.path().join(name), b"same").unwrap();
        }
        std::fs::write(dir.path().join("c"), b"other").unwrap();
        let of = |name| Release::of_file(&dir.path().join(name)).unwrap();
        assert_eq!(of("a"), of("b"));
        assert_ne!(of("a"), of("c"));
        assert_eq!(of("a").0.len(), 64);
        assert_eq!(
            Release::of_this_binary().unwrap(),
            Release::of_this_binary().unwrap()
        );
    }
}
