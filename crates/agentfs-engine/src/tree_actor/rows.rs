//! Rows: the domains' records as event commits beside the trees they concern
//! (docs/trees.md, "Rows and event commits"; git-model §4). The actor knows no
//! domain: the store adapter (`crate::store`) names the chains and writes the
//! rows' text. A row step is one journal record, its commit point; the builder
//! makes each row's commit behind it, as it does a save's. Rows are read from
//! the actor's saved rows, never Git, so they answer while history lags.

use std::collections::BTreeMap;
use std::path::Path;

use agentfs_contracts::pod::PodContext;
use agentfs_contracts::tree::{ForkId, TreeId};

use super::Result;
use super::history::{format, refs};
use super::journal::RowRecord;

/// Which domain's rows a chain holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowDomain {
    Volume,
    Trees,
    Clients,
    Patches,
    Branch,
}

/// One commit chain of rows: `refs/agentfs/volume`, `refs/agentfs/trees/fork/<n>`
/// (kept after the fork's drop), `refs/agentfs/clients/<tree>`,
/// `refs/agentfs/patches` (the patch queue's verdicts) or
/// `refs/agentfs/branch` (the files branch's record).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Chain {
    Volume,
    Trees(ForkId),
    Clients(TreeId),
    Patches,
    Branch,
}

impl Chain {
    /// The domain whose rows the chain holds.
    pub fn domain(self) -> RowDomain {
        match self {
            Self::Volume => RowDomain::Volume,
            Self::Trees(_) => RowDomain::Trees,
            Self::Clients(_) => RowDomain::Clients,
            Self::Patches => RowDomain::Patches,
            Self::Branch => RowDomain::Branch,
        }
    }

    /// The tree an event on this chain concerns, its `Agentfs-Tree`: none for
    /// the volume's chain, the patch queue's and the files branch's.
    pub(in crate::tree_actor) fn tree(self) -> Option<TreeId> {
        match self {
            Self::Volume | Self::Patches | Self::Branch => None,
            Self::Trees(fork) => Some(fork.into()),
            Self::Clients(tree) => Some(tree),
        }
    }

    /// The chain's tip as the bare repository `store` (a volume's
    /// `history.git`) built it, read with no lock: `None` before its first
    /// row is built.
    ///
    /// # Errors
    ///
    /// [`super::Error::Git`] for a store libgit2 cannot read.
    pub(crate) fn tip_built(self, store: &Path) -> Result<Option<git2::Oid>> {
        refs::built_tip(store, &refs::row_chain(self))
    }

    /// The chain's row as the bare repository `store` (a volume's `history.git`)
    /// built it: the `row.json` of its ref's tip, read with libgit2 and no lock,
    /// so another process reads it while the volume is served. `None` before the
    /// chain's first row is built; it trails the journal while history lags.
    ///
    /// # Errors
    ///
    /// [`super::Error::Git`] for a store libgit2 cannot read;
    /// [`super::Error::Format`] for a tip with no `row.json`, or one that is not
    /// UTF-8.
    pub(crate) fn read_built(self, store: &Path) -> Result<Option<String>> {
        let Some(tip) = self.tip_built(store)? else {
            return Ok(None);
        };
        let row = agentfs_git::read_shared(store, |repo| {
            let tree = repo.find_commit(tip)?.tree()?;
            tree.get_name(format::ROW_FILE)
                .map(|entry| Ok(repo.find_blob(entry.id())?.content().to_vec()))
                .transpose()
        })?
        .ok_or(super::Error::Format)?;
        String::from_utf8(row)
            .map(Some)
            .map_err(|_| super::Error::Format)
    }
}

/// One row a step writes: the chain's new `row.json` and the event that moved it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowWrite {
    pub chain: Chain,
    pub row: String,
    pub event: RowEvent,
}

/// What an event commit's message says beyond the shared trailers: its kind
/// (`ForkCreated`), the subject's detail, who caused it (`Agentfs-By`) and
/// where that principal ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowEvent {
    pub kind: &'static str,
    pub detail: String,
    pub by: String,
    pub at: PodContext,
}

impl RowWrite {
    /// The record the step's journal entry holds.
    pub(in crate::tree_actor) fn record(self) -> RowRecord {
        RowRecord {
            chain: refs::row_chain(self.chain),
            row: self.row,
            kind: self.event.kind.to_owned(),
            detail: self.event.detail,
            by: self.event.by,
            at: self.event.at,
        }
    }
}

/// Each chain's current row, as the journal's records leave them: the one
/// apply the call and the replay share.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::tree_actor) struct SavedRows(BTreeMap<Chain, String>, BTreeMap<Chain, LastEvent>);

/// A chain's last event: its kind (`VolumeStaged`, ...) and the pod
/// context it carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tree_actor) struct LastEvent {
    pub(in crate::tree_actor) kind: String,
    pub(in crate::tree_actor) at: PodContext,
}

impl SavedRows {
    /// The rows of one step, in order: each chain's last is its row.
    ///
    /// # Errors
    ///
    /// [`super::Error::Format`] for a record naming no row chain.
    pub fn apply(&mut self, rows: &[RowRecord]) -> Result<()> {
        for row in rows {
            let chain = refs::chain_of_row(&row.chain).ok_or(super::Error::Format)?;
            self.0.insert(chain, row.row.clone());
            self.1.insert(
                chain,
                LastEvent {
                    kind: row.kind.clone(),
                    at: row.at.clone(),
                },
            );
        }
        Ok(())
    }

    /// One chain's row as built: what a start reads from each built chain's tip.
    pub fn insert(&mut self, chain: Chain, row: String) {
        self.0.insert(chain, row);
    }

    /// One chain's last event as built: what a start reads from the chain's
    /// tip commit.
    pub fn insert_event(&mut self, chain: Chain, event: LastEvent) {
        self.1.insert(chain, event);
    }

    /// One chain's last event, as the journal's records leave it.
    pub fn event(&self, chain: Chain) -> Option<&LastEvent> {
        self.1.get(&chain)
    }

    pub fn get(&self, chain: Chain) -> Option<String> {
        self.0.get(&chain).cloned()
    }

    /// Every chain of `domain` with its row, in chain order.
    pub fn of(&self, domain: RowDomain) -> Vec<(Chain, String)> {
        self.0
            .iter()
            .filter(|(chain, _)| chain.domain() == domain)
            .map(|(chain, row)| (*chain, row.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(chain: Chain, row: &str) -> RowRecord {
        RowWrite {
            chain,
            row: row.to_owned(),
            event: RowEvent {
                kind: "ForkCreated",
                detail: String::new(),
                by: "agentfs".to_owned(),
                at: PodContext::default(),
            },
        }
        .record()
    }

    #[test]
    fn a_chains_last_row_in_a_step_is_its_row() {
        let mut rows = SavedRows::default();
        let fork = Chain::Trees(ForkId(3));
        rows.apply(&[
            record(fork, "one"),
            record(Chain::Volume, "v"),
            record(fork, "two"),
        ])
        .unwrap();
        assert_eq!(rows.get(fork).as_deref(), Some("two"));
        assert_eq!(rows.of(RowDomain::Trees), [(fork, "two".to_owned())]);
        assert_eq!(
            rows.of(RowDomain::Volume),
            [(Chain::Volume, "v".to_owned())]
        );
        assert!(rows.of(RowDomain::Clients).is_empty());
        rows.apply(&[record(Chain::Patches, "p")]).unwrap();
        assert_eq!(
            rows.of(RowDomain::Patches),
            [(Chain::Patches, "p".to_owned())]
        );
        assert_eq!(Chain::Patches.tree(), None);
    }

    #[test]
    fn a_record_naming_no_chain_is_damaged() {
        let mut bad = record(Chain::Volume, "v");
        bad.chain = "refs/heads/root".to_owned();
        assert!(matches!(
            SavedRows::default().apply(&[bad]),
            Err(super::super::Error::Format)
        ));
    }
}
