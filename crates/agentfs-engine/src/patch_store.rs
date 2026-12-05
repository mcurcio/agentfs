//! The Patches domain's row as `history.git` holds it (docs/patches.md): the
//! chain `refs/agentfs/patches` (`Chain::Patches`), read with no lock, as
//! `patch status` reads it. Its store port, one row step per judgement,
//! stamped as every row is, is `impl PatchStore for TreeStore` in
//! `crate::store`, beside the other domains' rows.

use std::path::Path;

use agentfs_contracts::audit::Audited;
use agentfs_contracts::patches::PatchesRow;
use agentfs_contracts::ports::StoreError;

use crate::tree_actor::{self, Chain};

/// The row as `history.git` holds it at `refs/agentfs/patches`, read with no
/// lock and no write, as `patch status` reads it: the last row built, which
/// trails the journal while history lags.
///
/// # Errors
///
/// `Damaged` for a row that does not parse; `NotDurable` for a store that
/// cannot be read.
pub fn read_built(state: &Path) -> Result<Option<Audited<PatchesRow>>, StoreError> {
    let row = Chain::Patches
        .read_built(&state.join("history.git"))
        .map_err(|e| match e {
            tree_actor::Error::Format => StoreError::Damaged(format!("the patches row: {e}")),
            other => StoreError::NotDurable(crate::store::io_kind(&other)),
        })?;
    row.map(|row| {
        serde_json::from_str(&row).map_err(|e| StoreError::Damaged(format!("the patches row: {e}")))
    })
    .transpose()
}
