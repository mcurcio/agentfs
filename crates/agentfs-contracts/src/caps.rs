//! Capabilities and their minter (docs/target-architecture/system.md, "Authority:
//! who mints what"). Fields are private: a capability exists only because the
//! composition root, or the one domain it lends a [`Minter`] to, made it.

use crate::clients::ClientId;
use crate::name::{Label, LauncherId};
use crate::pod::WriterAt;
use crate::tree::TreeId;

/// The one source of capabilities. Built only in a composition root (the
/// `agentfs` binary's `main`); `clippy.toml` bans `Minter::new` elsewhere from
/// slice S1, so a stray construction fails the build.
#[derive(Debug)]
pub struct Minter(());

impl Minter {
    /// Only a composition root calls this.
    #[allow(
        clippy::new_without_default,
        reason = "a Default would be a second, unbanned way to mint"
    )]
    pub fn new() -> Self {
        Self(())
    }
}

/// What a launcher may do (docs/library/domains.md, C2 and VO6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaunchScope {
    /// The volume's own launcher: ensure, stage, unstage, attach anywhere.
    Root,
    /// Only forks it created; never the root, the volume or another's fork.
    ForksItCreates,
    /// The integrator's ([`IntegratorCap`], its one user): the forks it
    /// created, and a client on the root (a restore's write, on a stopped
    /// volume); never the volume or another's fork.
    Integrator,
}

/// A launcher's capability. Until view profiles are built every launcher's
/// view profiles are all of them, so it holds none.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LaunchCap {
    launcher: LauncherId,
    may: LaunchScope,
}

impl LaunchCap {
    pub fn mint(_: &Minter, launcher: LauncherId, may: LaunchScope) -> Self {
        Self { launcher, may }
    }

    pub fn launcher(&self) -> &LauncherId {
        &self.launcher
    }

    pub fn may(&self) -> LaunchScope {
        self.may
    }
}

/// The integrator launcher's capability (launcher `integrator`): the
/// launcher of every integrator's client, a restore's, a revert's and a
/// patch's, minted by the composition root beside its own launcher's
/// (docs/library/service.md). Only it may create a keyed fork at a commit
/// ([`crate::trees::Trees::create_at`]), so no view's launcher can make one.
/// Its launcher's scope is [`LaunchScope::Integrator`]: its clients attach
/// on the forks it created and on the root (a restore's writer), never on
/// another launcher's fork, and it never stages or unstages the volume.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IntegratorCap {
    launch: LaunchCap,
}

impl IntegratorCap {
    /// The integrator's launcher id; no other launcher may take it (the
    /// `agentfs host --launcher` flag refuses it).
    pub const LAUNCHER: &'static str = "integrator";

    pub fn mint(minter: &Minter) -> Self {
        let launcher = LauncherId::parse(Self::LAUNCHER)
            .expect("`integrator` is a safe launcher name (LauncherId::parse's rule)");
        Self {
            launch: LaunchCap::mint(minter, launcher, LaunchScope::Integrator),
        }
    }

    /// As a launcher: what its clients attach, detach and end keyed forks with.
    pub fn launch(&self) -> &LaunchCap {
        &self.launch
    }
}

/// A read-write client's authority to write its own tree, as its own writer
/// (docs/library/domains.md, C1 and C5). Minted only by Clients' `attach`, with the
/// [`Minter`] the composition root lends it, and handed straight to the
/// session it binds; a read-only client has none.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientCap {
    client: ClientId,
    tree: TreeId,
    writes_as: WriterAt,
}

impl ClientCap {
    pub fn mint(_: &Minter, client: ClientId, tree: TreeId, writes_as: WriterAt) -> Self {
        Self {
            client,
            tree,
            writes_as,
        }
    }

    pub fn client(&self) -> &ClientId {
        &self.client
    }

    pub fn tree(&self) -> TreeId {
        self.tree
    }

    /// The `Agentfs-Writer` text and pod context every commit of this client carries.
    pub fn writes_as(&self) -> &WriterAt {
        &self.writes_as
    }
}

/// A host's right to turn the plugin's Publish requests into take grants
/// (docs/target-architecture/future/remote-backed-rework.md, "Rule L"):
/// minted once by the host's composition root, beside its launcher's, and
/// handed to the one host of a remote-backed volume's cache, which mints a
/// [`TakeGrant::attached`] on each Publish it receives. Neither `Clone` nor
/// serialised: one per host, never read back from disk or a command line.
///
/// No publish capability exists without a [`Minter`]:
///
/// ```compile_fail
/// use agentfs_contracts::caps::PublishCap;
/// let _ = PublishCap(());
/// ```
#[derive(Debug)]
pub struct PublishCap(());

impl PublishCap {
    pub fn mint(_: &Minter) -> Self {
        Self(())
    }
}

/// The right to take a remote-backed volume's line
/// (docs/target-architecture/future/remote-backed-rework.md, "Rule L"). Minted
/// only from an event: the host mints one on the plugin's Publish message
/// (with its [`PublishCap`]), and an operator's command mints one naming the
/// hold it takes from. Never serialised, so it is never read back from disk
/// or a command line.
///
/// No grant exists without a [`PublishCap`] or a [`Minter`]:
///
/// ```compile_fail
/// use agentfs_contracts::caps::{GrantKind, TakeGrant};
/// use agentfs_contracts::name::Label;
/// let pod = Label::parse("pod-b").unwrap();
/// let _ = TakeGrant(GrantKind::Attached { pod });
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TakeGrant(GrantKind);

/// What a [`TakeGrant`] grants.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GrantKind {
    /// Kubernetes attached the volume to this node for `pod`: the node that
    /// held it was detached, normally or forced. Takes a line held by
    /// anyone.
    Attached { pod: Label },
    /// An operator's command, naming the hold `from` it takes the line
    /// from. Takes a line released, or held by `from` only.
    Operator { from: Label },
}

impl TakeGrant {
    /// The plugin's Publish for `pod`, minted by the host that received it.
    pub fn attached(_: &PublishCap, pod: Label) -> Self {
        Self(GrantKind::Attached { pod })
    }

    /// An operator's command taking the line from `from`.
    pub fn operator(_: &Minter, from: Label) -> Self {
        Self(GrantKind::Operator { from })
    }

    pub fn kind(&self) -> &GrantKind {
        &self.0
    }
}
