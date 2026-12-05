//! The Patches domain's row as `history.git` holds it (M6 slice S3b): the
//! chain `refs/agentfs/patches` (`Chain::Patches`), read with no lock, as
//! `patch status` reads it. Its store port, one row step per judgement,
//! stamped as every row is, is `impl PatchStore for TreeStore` in
//! `crate::store`, beside the other domains' rows.

use std::path::Path;

use agentfs_contracts::audit::Audited;
use agentfs_contracts::patches::PatchesRow;
use agentfs_contracts::ports::StoreError;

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
