//! A remote-backed volume made on its home (docs/remotes.md, "Homes"):
//! `init_on_home` makes the volume in a scratch state area, as `init`
//! does, then creates it on the home by Rule L (`HomeLease::create` over
//! the transport's `GitProgram`): its tips and a `line` naming them, in one
//! atomic push, each expected absent. A prefix whose line names the same
//! volume id is adopted: a retried create, on any node. The host of a
//! node's cache of it is [`crate::HomeHost`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentfs_contracts::name::{Label, RemoteName};
use agentfs_contracts::ports::StateArea as _;
use agentfs_contracts::replication::{Prefix, RemoteSpec, StepWriter};
use agentfs_contracts::volume::{VolumeError, VolumeId, VolumeIdentity, VolumeSpec};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_replication::HomeLease;
use agentfs_transport::program::GitProgram;
use agentfs_transport::stop::PushStop;

use crate::domains::served;
use crate::error::ServiceError;
use crate::launch::Launcher;

/// The home's spec among `settings`' remotes: it must be a remote the
/// settings mirror (every one binds).
///
/// # Errors
///
/// [`ServiceError::NoHome`].
pub fn home_spec(
    settings: &OperatorSettings,
    home: &RemoteName,
) -> Result<RemoteSpec, ServiceError> {
    settings
        .remotes()
        .mirrored
        .into_iter()
        .find(|spec| spec.name == *home)
        .ok_or_else(|| ServiceError::NoHome(home.clone()))
}

/// The hold a create's lease writes as: a create's line names no hold.
const CREATE_HOLD: &str = "create";

/// Volume's `ensure` as `launcher` at `state` (as [`crate::init`] makes it),
/// then the volume made on its `home`, a remote of the settings `includes`
/// give it, by Rule L (`HomeLease::create`): every built tip and a `line`
/// naming them in one atomic push, each expected absent. A prefix whose
/// line names the create's volume id (`spec.id`, as a retried create gives
/// it) is adopted alike, nothing sent. Its id answered. The caller removes
/// `state` after: the home is the create's record, never the node.
///
/// # Errors
///
/// As [`crate::init`]; [`ServiceError::Settings`],
/// [`ServiceError::NoHome`], [`ServiceError::HomeProgram`],
/// [`ServiceError::HomeCreate`] (`NoAtomic`, another volume's line, refs
/// no volume wrote, no result reached).
pub fn init_on_home(
    state: &Path,
    spec: VolumeSpec,
    launcher: &Launcher,
    includes: &[PathBuf],
    home: &RemoteName,
) -> Result<VolumeId, ServiceError> {
    let name = spec.name.clone();
    let ensured = crate::init(state, spec, launcher, includes)?;
    let settings = OperatorSettings::read(state)?;
    let home_spec = home_spec(&settings, home)?;
    let mut area = launcher.area(state);
    area.open(&launcher.at)?;
    let recording = served(&area);
    let source = BuiltRefs::new(&recording);
    let tips = source
        .built_all()
        .map_err(|e| ServiceError::Volume(VolumeError::Unreadable(e.to_string())))?;
    let objects = state.join("history.git");
    let kept = state.join("remotes").join(format!("{home}.git"));
    let hold = Label::parse(CREATE_HOLD).map_err(|e| {
        ServiceError::Volume(VolumeError::Unreadable(format!("the create's hold: {e}")))
    })?;
    let program = GitProgram::bind(&home_spec, &kept, &objects, Arc::new(PushStop::default()))?
        .with_steps(Prefix::of(&name).steps(StepWriter::Hold(&hold)));
    let identity = VolumeIdentity {
        name,
        id: ensured.id,
    };
    let mut lease = HomeLease::new(program, identity, hold);
    let created = lease.create(&tips).map_err(ServiceError::HomeCreate);
    drop(lease);
    drop(recording);
    drop(area);
    created.map(|_| ensured.id)
}
