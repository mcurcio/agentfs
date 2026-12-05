//! The patch queue's run on a tree volume (M6 slice S3c; docs/patches.md
//! once it lands): at a mount's or a host's boot, after the stage and
//! before any view is bound, and for `patch apply` on a stopped volume. The
//! inbox is fetched from the patch remote into `<state>/inbox.git`, the
//! root's queue taken until quiet, then the Patches domain names each next
//! action: each patch it takes is an integrator's change on the keyed fork
//! `patch/<n>/<tip>` made at the patch's parent ([`Domains::integrate`]),
//! and each verdict is one row step on `refs/agentfs/patches`. The run
//! never fails a boot.

use std::path::Path;

use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::patches::{PatchNumber, QueueCounts, QueueStop, Verdict};
use agentfs_engine::operator_settings::PatchSettings;
use agentfs_transport::git_remote::FetchedInbox;

use crate::domains::Domains;
use crate::error::ServiceError;

/// What the run's fetch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetch {
    /// No patch remote, or `agentfs.patchFetchTimeout` off.
    Skipped,
    Fetched(FetchedInbox),
    /// Logged as `tree PatchFetchFailed`; the run went on with what the
    /// inbox held.
    Failed(String),
}

/// One run of the queue: the fetch, each verdict recorded, in order, and
/// where it stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRun {
    pub fetch: Fetch,
    pub verdicts: Vec<(PatchNumber, Verdict)>,
    pub stopped: Option<QueueStop>,
    /// How the queue stands after the run (`agentfs_patches::counts` of
    /// the row and the inbox): what the patch gauges read.
    pub counts: QueueCounts,
}

impl QueueRun {
    /// Whether a patch is held or the run stopped: `patch apply` exits 1.
    pub fn held_or_stopped(&self) -> bool {
        self.stopped.is_some()
            || self
                .verdicts
                .iter()
                .any(|(_, verdict)| matches!(verdict, Verdict::Held { .. }))
    }
}

impl Domains {
    /// One run of the queue of the volume at `state` (the state area these
    /// domains opened: nothing ties the two) with `settings`, as the
    /// integrator `by`: [`Domains::finish_integrations`], the fetch, the
    /// root's queue taken until quiet (a failing take stops the run,
    /// `failed`), then each action the Patches domain names, each verdict
    /// recorded before the next is asked.
    ///
    /// # Errors
    ///
    /// [`ServiceError`] only for a row that could not be read or recorded,
    /// or an inbox that could not be opened; every other failure is the
    /// run's stop, recorded.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3c; its body lands with the slice"
    )]
    pub fn run_patches(
        &mut self,
        by: &IntegratorCap,
        state: &Path,
        settings: &PatchSettings,
    ) -> Result<QueueRun, ServiceError> {
        unimplemented!("M6 slice S3c: Domains::run_patches")
    }
}
