//! The Patches domain's store adapter (M6 slice S3b): its row on the chain
//! `refs/agentfs/patches` (`Chain::Patches`), one row step per judgement,
//! stamped as every row is (`crate::store`).

use std::path::Path;

use agentfs_contracts::audit::{Audited, Principal};
use agentfs_contracts::patches::{PatchesEvent, PatchesRow};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{PatchStore, StoreError};

use crate::store::TreeStore;

/// The row as `history.git` holds it at `refs/agentfs/patches`, read with no
/// lock and no write, as `patch status` reads it: the last row built, which
/// trails the journal while history lags.
///
/// # Errors
///
/// `Damaged` for a row that does not parse; `NotDurable` for a store that
/// cannot be read.
#[expect(
    unused_variables,
    reason = "the interface of M6 slice S3b; its body lands with the slice"
)]
pub fn read_built(state: &Path) -> Result<Option<Audited<PatchesRow>>, StoreError> {
    unimplemented!("M6 slice S3b: patch_store::read_built")
}

impl PatchStore for TreeStore {
    fn load(&self) -> Result<Option<Audited<PatchesRow>>, StoreError> {
        unimplemented!("M6 slice S3b: PatchStore::load")
    }

    /// `PatchJudged` or `QueueStopped` as the event commit's kind; its
    /// detail the number, tip and verdict, or the stop.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3b; its body lands with the slice"
    )]
    fn record(
        &mut self,
        row: PatchesRow,
        event: &PatchesEvent,
        by: &Principal,
        at: &PodContext,
    ) -> Result<Audited<PatchesRow>, StoreError> {
        unimplemented!("M6 slice S3b: PatchStore::record")
    }
}
