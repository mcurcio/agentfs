//! A claim's identity record (docs/target-architecture/future/remote-backed-rework.md,
//! "The identity record"): the one volume-context key, `identity`, that
//! CreateVolume (or an operator's static PV) writes and every node call
//! reads back through one parser, [`parse`]. The CSI handle is the volume id
//! for every volume, node-homed or remote-backed. Also the names the chart's
//! git server gives a volume: its repository (`<install>/<id>.git`, one per
//! volume, with one [`Role`]) and its logins (`<id>-<kind>.<generation>`,
//! [`LoginUser`]), which the provisioner, the node plugin, the server's admin
//! and its `pre-receive` hook all read through this module.
//!
//! The interface is frozen by milestone 2's interface commit; slice S4 writes
//! the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "milestone 2's interface commit froze the interface; slice S4 writes the bodies"
)]

use std::collections::BTreeMap;
use std::fmt;

use crate::volume::{VolumeHome, VolumeId, VolumeIdentity};

/// The volume-context key the identity record is written under.
pub const IDENTITY_KEY: &str = "identity";

/// The identity record's version this build writes and reads.
pub const IDENTITY_VERSION: u32 = 1;

/// The namespace of every claim's volume id (RFC 9562 version 5): fixed for
/// good, so a retried CreateVolume of one request name names one volume.
pub const CLAIM_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x6e0e_9209_c0de_4306_914e_0c70_3487_26c1);

/// The volume id of the CSI request `request_name` (csi-provisioner's PV
/// name, `pvc-<claim uid>`): UUIDv5 of [`CLAIM_NAMESPACE`] over its bytes.
/// A retried create keeps its id; a claim made again gets a new one, so a
/// new repository.
pub fn claim_id(request_name: &str) -> VolumeId {
    todo!()
}

/// What a claim is: written once at create, the same on every node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimIdentity {
    /// [`IDENTITY_VERSION`].
    pub version: u32,
    /// The volume's name and id; the id is the CSI handle.
    pub volume: VolumeIdentity,
    /// Where its history lives for good.
    pub home: VolumeHome,
    /// The chart's git server as a plain follower of a volume homed
    /// elsewhere (a mirror and its published branch); never the home's own
    /// repository.
    pub server_mirror: Option<ServerRepo>,
}

impl ClaimIdentity {
    /// The record's one text form, the value of [`IDENTITY_KEY`]: JSON with
    /// `version`, `volume` (`name`, `id`), `home` (`kind` `node`, `remote`
    /// with `remote`, or `server` with `install`, `path` and `role`) and
    /// `serverMirror`. [`parse`] reads exactly what this writes.
    pub fn to_context(&self) -> String {
        todo!()
    }
}

/// Why a volume context does not name a claim.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    /// The context has no [`IDENTITY_KEY`].
    #[error(
        "the volume context has no `{IDENTITY_KEY}` key: the claim was not made by this driver's CreateVolume"
    )]
    Missing,
    /// A version this build does not read.
    #[error(
        "identity record version {found} is not read by this build, which reads {IDENTITY_VERSION}"
    )]
    Version { found: u32 },
    /// The value does not parse as the record.
    #[error("the identity record does not parse: {why}")]
    Malformed { why: String },
    /// The CSI handle is not the record's volume id.
    #[error("the volume handle {handle:?} is not the claim's volume id {id}")]
    HandleNotId { handle: String, id: String },
    /// An install name that is not a DNS label.
    #[error(
        "install name {0:?} is not a DNS label (lowercase letters, digits and `-`, at most 63 bytes, a letter or digit at each end)"
    )]
    Install(String),
    /// A repository path that is not `<install>/<id>.git`.
    #[error("{0:?} is not a repository of the chart's git server (<install>/<volume id>.git)")]
    Path(String),
    /// A role that is not `home` or `plain`.
    #[error("{0:?} is not a repository role (home, plain)")]
    Role(String),
    /// A login user that is not `<id>-<kind>.<generation>`.
    #[error("{0:?} is not a volume's login (<volume id>-writer.<n> or <volume id>-producer.<n>)")]
    User(String),
}

/// The record in `context` of the volume whose CSI handle is `handle`: the
/// one parser of a claim's identity.
///
/// # Errors
///
/// [`IdentityError`]: no record, an unknown version, a record that does not
/// parse, or a handle that is not its volume id.
pub fn parse(
    handle: &str,
    context: &BTreeMap<String, String>,
) -> Result<ClaimIdentity, IdentityError> {
    todo!()
}

/// An install's name on the chart's git server: its install login's user. A
/// DNS label, so one path component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstallId(String);

impl InstallId {
    /// # Errors
    ///
    /// [`IdentityError::Install`] for anything but a DNS label.
    pub fn parse(text: &str) -> Result<Self, IdentityError> {
        todo!()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InstallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A repository's path under the server's repositories:
/// `<install>/<volume id>.git`, so a claim made again never meets the old
/// claim's repository.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerPath {
    install: InstallId,
    volume: VolumeId,
}

impl ServerPath {
    pub fn of(install: InstallId, volume: VolumeId) -> Self {
        Self { install, volume }
    }

    /// # Errors
    ///
    /// [`IdentityError::Path`] for anything but `<install>/<id>.git`.
    pub fn parse(text: &str) -> Result<Self, IdentityError> {
        todo!()
    }

    pub fn install(&self) -> &InstallId {
        &self.install
    }

    pub fn volume(&self) -> VolumeId {
        self.volume
    }
}

/// `<install>/<id>.git`, the id hyphenated and lower-case.
impl fmt::Display for ServerPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!()
    }
}

/// What a repository on the chart's git server is, set by its admin when it
/// makes it and never changed: what its `pre-receive` admits from a writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// A volume's home: Rule L (`agentfs_replication::admit::home`).
    Home,
    /// A follower of a volume homed elsewhere
    /// (`agentfs_replication::admit::plain`).
    Plain,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Plain => "plain",
        }
    }

    /// # Errors
    ///
    /// [`IdentityError::Role`].
    pub fn parse(text: &str) -> Result<Self, IdentityError> {
        todo!()
    }
}

/// One volume's repository on the chart's git server.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerRepo {
    path: ServerPath,
    role: Role,
}

impl ServerRepo {
    pub fn new(path: ServerPath, role: Role) -> Self {
        Self { path, role }
    }

    pub fn install(&self) -> &InstallId {
        self.path.install()
    }

    pub fn path(&self) -> &ServerPath {
        &self.path
    }

    pub fn role(&self) -> Role {
        self.role
    }
}

/// What a login of a volume may do on its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LoginKind {
    /// The volume's own host: its role's writes.
    Writer,
    /// A producer of patches: only `inbox/<n>`, judged by the inbox's one
    /// judge (`agentfs_patches::admit::inbox`).
    Producer,
}

impl LoginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::Producer => "producer",
        }
    }
}

/// A login's user on the chart's git server: `<id>-<kind>.<generation>`.
/// Random 256-bit passwords are made per volume and kind; a rotation adds
/// the next generation, and both are valid until it finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LoginUser {
    pub volume: VolumeId,
    pub kind: LoginKind,
    /// From 1.
    pub generation: u32,
}

impl LoginUser {
    /// The first login of `volume` of `kind`.
    pub fn first(volume: VolumeId, kind: LoginKind) -> Self {
        Self {
            volume,
            kind,
            generation: 1,
        }
    }

    /// # Errors
    ///
    /// [`IdentityError::User`] for anything but `<id>-<kind>.<generation>`
    /// with a generation from 1.
    pub fn parse(text: &str) -> Result<Self, IdentityError> {
        todo!()
    }

    /// The same login's next generation.
    pub fn next(&self) -> Self {
        todo!()
    }
}

/// `<id>-<kind>.<generation>`.
impl fmt::Display for LoginUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!()
    }
}
