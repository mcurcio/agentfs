//! The restore and revert tests' volume (tests/recover.rs): a fresh volume,
//! content written through a staged volume's bound client, the domains
//! opened or staged as `cli`, and the integrator's capability, each test its
//! own composition root.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{IntegratorCap, LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{Access, ClientId, FileOwner};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{Event, EventSink, StateArea as _};
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::trees::Trees as _;
use agentfs_contracts::volume::{StartPoint, VolumeSpec};
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_engine::session::TreeSession;
use agentfs_engine::state_area::TreeStateArea;
use agentfs_engine::store::TreeStore;
use agentfs_service::{Domains, Launcher, Unstaged, init};
use agentfs_trees::TreesService;

#[expect(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]
fn minter() -> Minter {
    Minter::new()
}

/// The volume's own launcher, `cli`.
fn launcher() -> Launcher {
    let minter = minter();
    let cap = LaunchCap::mint(
        &minter,
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    );
    Launcher::new(minter, cap, PodContext::default())
}

/// The integrator's capability, as the composition root mints it.
pub fn integrator() -> IntegratorCap {
    IntegratorCap::mint(&minter())
}

pub fn label(text: &str) -> ClientLabel {
    ClientLabel::parse(text).unwrap()
}

pub fn key(text: &str) -> ForkKey {
    ForkKey::parse(text).unwrap()
}

/// A fresh volume in its own directory.
pub struct Volume {
    dir: tempfile::TempDir,
}

impl Volume {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let spec = VolumeSpec {
            id: None,
            name: VolumeName::parse("notes").unwrap(),
            start: StartPoint::Empty,
            root_owner: None,
        };
        init(dir.path(), spec, &launcher(), &[]).unwrap();
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// The domains staged as `cli`: the take worker running.
    pub fn stage(&self) -> Domains {
        let settings = OperatorSettings::read(self.dir()).unwrap();
        Domains::stage(self.dir(), launcher(), &settings).unwrap()
    }

    /// The domains opened as `cli`, with nothing serving the volume.
    pub fn open(&self) -> Domains {
        Domains::open(self.dir(), launcher()).unwrap()
    }

    /// Each `(path, bytes)` saved whole on the root by the agent's client
    /// of a staged volume, in order, then the stop's drain: the root's head
    /// after each save.
    pub fn written(&self, saves: &[(&str, &[u8])]) -> Vec<CommitId> {
        let mut domains = self.stage();
        let binding = domains
            .bind(
                TreeId::Root,
                label("agent"),
                Access::ReadWrite,
                PodContext::default(),
            )
            .unwrap();
        let agent = domains.sessions().session(binding.session).unwrap();
        let heads = saves
            .iter()
            .map(|(path, bytes)| {
                save(&agent, path, bytes);
                self.head(&domains)
            })
            .collect();
        assert_eq!(domains.unstage(&[binding.client]), Unstaged::Draining);
        heads
    }

    /// The root's head commit.
    pub fn head(&self, domains: &Domains) -> CommitId {
        domains
            .sessions()
            .recording()
            .head_commit(TreeId::Root)
            .unwrap()
    }

    /// The keyed fork `key` made at `base` by the integrator and left with
    /// no client, as a kill between its create and its writer's attach
    /// leaves it: through Trees on the engine's store.
    pub fn fork_at(&self, key: &ForkKey, base: CommitId) {
        let mut area = TreeStateArea::at(self.dir());
        area.open(&PodContext::default()).unwrap();
        let recording = area.recording().unwrap();
        let mut trees =
            TreesService::restore(TreeStore::new(Arc::clone(&recording)), NoEvents).unwrap();
        trees
            .create_at(key.clone(), base, &integrator(), &PodContext::default())
            .unwrap();
        recording.settle().unwrap();
    }

    /// A read-write client of the integrator attached on the root and left
    /// so, as a restore killed after its attach leaves it: the domains
    /// opened as the integrator's launcher, then dropped.
    pub fn left_integrator_client(&self) -> ClientId {
        let minter = minter();
        let cap = IntegratorCap::mint(&minter).launch().clone();
        let launcher = Launcher::new(minter, cap, PodContext::default());
        let mut domains = Domains::open(self.dir(), launcher).unwrap();
        let binding = domains
            .bind(
                TreeId::Root,
                label("operator"),
                Access::ReadWrite,
                PodContext::default(),
            )
            .unwrap();
        binding.client
    }
}

/// Trees' events, unheard: `fork_at` dispatches nothing.
#[derive(Clone, Default)]
struct NoEvents;

impl EventSink for NoEvents {
    fn publish(&mut self, _: Event) {}
}

/// A read-write client of `cli` on `tree`, labelled `text`: its session.
pub fn writer(domains: &mut Domains, tree: TreeId, text: &str) -> TreeSession {
    let binding = domains
        .bind(tree, label(text), Access::ReadWrite, PodContext::default())
        .unwrap();
    domains.sessions().session(binding.session).unwrap()
}

/// `path` on the root as a reader of `cli` reads it now.
pub fn read(domains: &mut Domains, path: &str) -> Option<Vec<u8>> {
    let binding = domains
        .bind(
            TreeId::Root,
            label("reader"),
            Access::ReadOnly,
            PodContext::default(),
        )
        .unwrap();
    let session = domains.sessions().session(binding.session).unwrap();
    let bytes = session.lock().unwrap().read(path).ok();
    domains.detach_all(&[binding.client]);
    bytes
}

/// `path` written whole as `bytes` and closed.
pub fn save(session: &TreeSession, path: &str, bytes: &[u8]) {
    let file = Attrs {
        perm: Perm::from_mode(0o644),
        owner: FileOwner {
            uid: 1000,
            gid: 1000,
        },
    };
    let handle = {
        let mut guard = session.lock().unwrap();
        let handle = guard.write_open(path, Some(file)).unwrap();
        guard.truncate(handle, 0).unwrap();
        guard.write(handle, 0, bytes, false).unwrap();
        handle
    };
    session.close(handle).unwrap();
}

/// `git` in the volume's store; its stdout, trimmed.
pub fn git(state: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env("GIT_DIR", state.join("history.git"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// The subjects of `tree`'s clients row, newest first.
pub fn clients_row_subjects(state: &Path, tree: TreeId) -> Vec<String> {
    git(
        state,
        &[
            "log",
            "--format=%s",
            &format!("refs/agentfs/clients/{tree}"),
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}
