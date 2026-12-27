//! The domains' rows over the volume's one tree actor (docs/trees.md, "Rows
//! and event commits"; docs/library/engine.md): the store ports of
//! `agentfs_contracts::ports`. Each write is one journal step, the volume's
//! one commit point, durable before it returns (one group-commit fsync, off
//! the actor's lock); its event commit on the row's chain trails, built with
//! the step's batch. Rows are read from the actor's saved rows, never Git.
//!
//! The audit stamps' one home: a row's first write sets `created` and
//! `changed` to now and its principal; every later write keeps `created`
//! from the chain's current row and sets `changed`. The pod context's one
//! rule: an event carries its caller's; an event by agentfs carries the
//! history service's (`TreeActor::service_at`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agentfs_contracts::audit::{Audited, Principal, Stamp, UnixNanos};
use agentfs_contracts::branch::{BranchEvent, BranchRow, BranchSource, Settled, Told};
use agentfs_contracts::clients::{AttachmentEndReason, ClientId, Ordinal};
use agentfs_contracts::name::{ForkKey, LauncherId};
use agentfs_contracts::patches::{HoldReason, PatchesEvent, PatchesRow, Verdict};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{
    BranchStore, ClientRow, ClientStore, ForkStore, NewClient, PatchStore, QueueFacts, StoreError,
    TreeClients, VolumeStore,
};
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::tree::{ForkId, TreeId};
use agentfs_contracts::trees::{ForkFacts, ForkPhase, ForkSettings};
use agentfs_contracts::volume::{IoKind, VolumeEvent, VolumeState};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::tree_actor::{
    self, Chain, LiveOutcome, LivePatch, LiveRows, LiveWrites, OutsideRows, OutsideTaken,
    Recording, RowDomain, RowEvent, RowWrite, TreeActor,
};

/// The kinds of the events on a fork's Trees chain.
const FORK_CREATED: &str = "ForkCreated";
const FORK_ENDED: &str = "ForkEnded";
const FORK_DROPPED: &str = "ForkDropped";
/// The kinds of the events on a tree's Clients chain.
const ATTACHED: &str = "Attached";
const REBOUND: &str = "Rebound";
const ATTACHMENT_ENDED: &str = "AttachmentEnded";
const LAST_DETACHED: &str = "LastDetached";
const CLAIM_RELEASED: &str = "ClaimReleased";
/// The kinds of the events on the volume's chain.
const VOLUME_STAGED: &str = "VolumeStaged";
const VOLUME_DRAINING: &str = "VolumeDraining";
const VOLUME_RELEASED: &str = "VolumeReleased";

/// The domains' stores over one served volume: Volume's, Trees', Clients'
/// and Patches' rows and the queue facts.
#[derive(Clone)]
pub struct TreeStore {
    recording: Arc<Recording>,
}

impl TreeStore {
    pub fn new(recording: Arc<Recording>) -> Self {
        Self { recording }
    }

    /// One write: under the actor's lock, `step` reads what it needs and runs
    /// its one step; then, unlocked, every record appended is made durable.
    fn write<R>(
        &self,
        step: impl FnOnce(&mut TreeActor, UnixNanos) -> Result<R, tree_actor::Error>,
    ) -> Result<R, StoreError> {
        let written = {
            let mut actor = self.recording.actor().map_err(|e| store_error(&e))?;
            step(&mut actor, now()).map_err(|e| store_error(&e))?
        };
        self.recording.durable_all().map_err(|e| store_error(&e))?;
        Ok(written)
    }

    /// [`TreeStore::write`] with the gate of every group of `tree` held
    /// before the actor's lock: a fork of `tree`, whose point copies them.
    fn write_holding<R>(
        &self,
        tree: TreeId,
        step: impl FnOnce(&mut TreeActor, UnixNanos) -> Result<R, tree_actor::Error>,
    ) -> Result<R, StoreError> {
        let written = {
            let (_gates, mut actor) = self
                .recording
                .actor_holding_groups(tree)
                .map_err(|e| store_error(&e))?;
            step(&mut actor, now()).map_err(|e| store_error(&e))?
        };
        self.recording.durable_all().map_err(|e| store_error(&e))?;
        Ok(written)
    }

    /// One step of one row alone on `chain`, stamped over its current row.
    fn write_row<T: Serialize + DeserializeOwned>(
        &self,
        chain: Chain,
        value: T,
        event: (&'static str, String),
        by: &Principal,
        at: Option<&PodContext>,
    ) -> Result<Audited<T>, StoreError> {
        self.write(|actor, now| {
            let previous = actor.row(chain);
            let audited = stamped(previous.as_deref(), value, by, now)?;
            let at = event_at(actor, at);
            let write = row_write(chain, &audited, event, by, &at)?;
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|_| Ok(vec![write]))?;
            Ok(audited)
        })
    }

    /// Every row of `domain`, parsed.
    fn load<T: DeserializeOwned>(&self, domain: RowDomain) -> Result<Vec<Audited<T>>, StoreError> {
        self.load_rows(domain)
    }

    /// Every row of `domain`, parsed as the row type itself (no outer stamps).
    fn load_rows<T: DeserializeOwned>(&self, domain: RowDomain) -> Result<Vec<T>, StoreError> {
        let rows = self
            .recording
            .actor()
            .map_err(|e| store_error(&e))?
            .rows(domain);
        rows.iter()
            .map(|(chain, row)| {
                serde_json::from_str(row)
                    .map_err(|e| StoreError::Damaged(format!("{chain:?}'s row: {e}")))
            })
            .collect()
    }
}

/// The pod context an event carries: its caller's, or for an event by
/// agentfs (`None`), the history service's.
fn event_at(actor: &TreeActor, at: Option<&PodContext>) -> PodContext {
    at.unwrap_or_else(|| actor.service_at()).clone()
}

/// Now, as the audit stamps write it.
pub(crate) fn now() -> UnixNanos {
    UnixNanos(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
    )
}

/// The audit stamps' one home: `value` with `created` kept from its previous
/// write, or now and `by` on its first; `changed` now and `by`.
fn stamp<T>(created: Option<&Stamp>, value: T, by: &Principal, now: UnixNanos) -> Audited<T> {
    let changed = Stamp {
        at: now,
        by: by.clone(),
    };
    Audited {
        value,
        created: created.cloned().unwrap_or_else(|| changed.clone()),
        changed,
    }
}

/// `value` as a chain's next row, stamped over `previous`, the chain's
/// current row (none on its first write).
fn stamped<T>(
    previous: Option<&str>,
    value: T,
    by: &Principal,
    now: UnixNanos,
) -> Result<Audited<T>, tree_actor::Error> {
    #[derive(serde::Deserialize)]
    struct Created {
        created: Stamp,
    }
    let created = previous
        .map(serde_json::from_str::<Created>)
        .transpose()?
        .map(|row| row.created);
    Ok(stamp(created.as_ref(), value, by, now))
}

/// A tree's Clients row as the journal leaves it; an empty one before its
/// first attach.
fn clients_row(actor: &TreeActor, tree: TreeId) -> Result<TreeClients, tree_actor::Error> {
    Ok(match actor.row(Chain::Clients(tree)) {
        Some(row) => serde_json::from_str(&row)?,
        None => TreeClients {
            tree,
            attached: Vec::new(),
            writer_claim: None,
        },
    })
}

/// `fork`'s row moved to `phase`, stamped over its current row, as the write
/// of its event `kind`. [`tree_actor::Error::NotFound`] for no such row.
fn fork_phase(
    actor: &TreeActor,
    fork: ForkId,
    phase: ForkPhase,
    kind: &'static str,
    (by, at, now): (&Principal, &PodContext, UnixNanos),
) -> Result<RowWrite, tree_actor::Error> {
    let chain = Chain::Trees(fork);
    let previous = actor.row(chain).ok_or(tree_actor::Error::NotFound)?;
    let row: Audited<ForkFacts> = serde_json::from_str(&previous)?;
    let facts = ForkFacts { phase, ..row.value };
    let audited = stamp(Some(&row.created), facts, by, now);
    row_write(
        chain,
        &audited,
        (kind, TreeId::from(fork).to_string()),
        by,
        at,
    )
}

/// A principal as an event commit's `Agentfs-By` names it.
fn principal(by: &Principal) -> String {
    match by {
        Principal::Client(client) => format!("client {client}"),
        Principal::Launcher(launcher) => format!("launcher {launcher}"),
        Principal::Agentfs => "agentfs".to_owned(),
    }
}

/// The row write of `row` on `chain`, with its event (kind, detail).
fn row_write<T: Serialize>(
    chain: Chain,
    row: &T,
    (kind, detail): (&'static str, String),
    by: &Principal,
    at: &PodContext,
) -> Result<RowWrite, tree_actor::Error> {
    Ok(RowWrite {
        chain,
        row: serde_json::to_string(row)?,
        event: RowEvent {
            kind,
            detail,
            by: principal(by),
            at: at.clone(),
        },
    })
}

/// The one home of a tree actor failure's kind, for every adapter's word.
pub(crate) fn io_kind(error: &tree_actor::Error) -> IoKind {
    match error.errno() {
        libc::ENOSPC => IoKind::NoSpace,
        errno => IoKind::Other(errno),
    }
}

/// The ports' word for a tree actor's failure.
fn store_error(error: &tree_actor::Error) -> StoreError {
    use tree_actor::Error as E;
    match error {
        E::Stopped => StoreError::Stopped,
        // Unknown whether the step survived: the reopen decides.
        E::Durable(_) => StoreError::Stopped,
        E::Format | E::CorruptJournal(_) | E::MissingObject { .. } | E::Json(_) => {
            StoreError::Damaged(error.to_string())
        }
        E::NotFound | E::Busy | E::PointerMoved { .. } => StoreError::Refused(error.to_string()),
        // Nothing recorded.
        other => StoreError::NotDurable(io_kind(other)),
    }
}

impl ForkStore for TreeStore {
    fn load(&self) -> Result<Vec<Audited<ForkFacts>>, StoreError> {
        TreeStore::load(self, RowDomain::Trees)
    }

    fn create(
        &mut self,
        upstream: TreeId,
        key: Option<ForkKey>,
        settings: ForkSettings,
        created_by: &LauncherId,
        at: &PodContext,
    ) -> Result<Audited<ForkFacts>, StoreError> {
        let by = Principal::Launcher(created_by.clone());
        self.write_holding(upstream, |actor, now| {
            let mut created = None;
            #[expect(clippy::disallowed_methods, reason = "the store's own fork step")]
            actor.fork_with(upstream, |fork, _| {
                let id = fork.fork().ok_or(tree_actor::Error::Format)?;
                let facts = ForkFacts {
                    fork: id,
                    upstream,
                    created_by: created_by.clone(),
                    key,
                    settings,
                    phase: ForkPhase::Open,
                };
                // A fork's chain is new: fork numbers are never reused.
                let audited = stamped(None, facts, &by, now)?;
                let write = row_write(
                    Chain::Trees(id),
                    &audited,
                    (FORK_CREATED, format!("{fork} of {upstream}")),
                    &by,
                    at,
                )?;
                created = Some(audited);
                Ok(vec![write])
            })?;
            created.ok_or(tree_actor::Error::Format)
        })
    }

    /// The root's first-parent line as built, after a settle
    /// (`Recording::on_line`).
    fn on_line(&self, commit: CommitId) -> Result<bool, StoreError> {
        self.recording.on_line(commit).map_err(|e| store_error(&e))
    }

    /// `TreeActor::fork_at_with`: the fork's row as `create` writes it, its
    /// key set, its launcher `created_by` and automatic landing.
    fn create_at(
        &mut self,
        key: ForkKey,
        base: CommitId,
        created_by: &LauncherId,
        at: &PodContext,
    ) -> Result<Audited<ForkFacts>, StoreError> {
        let by = Principal::Launcher(created_by.clone());
        let base = git2::Oid::from_bytes(base.as_bytes())
            .map_err(|e| StoreError::Refused(e.to_string()))?;
        self.write_holding(TreeId::Root, |actor, now| {
            let mut created = None;
            actor.fork_at_with(base, |fork, _| {
                let id = fork.fork().ok_or(tree_actor::Error::Format)?;
                let facts = ForkFacts {
                    fork: id,
                    upstream: TreeId::Root,
                    created_by: created_by.clone(),
                    key: Some(key),
                    settings: ForkSettings {
                        landing: agentfs_contracts::trees::Landing::Automatic,
                    },
                    phase: ForkPhase::Open,
                };
                let audited = stamped(None, facts, &by, now)?;
                let write = row_write(
                    Chain::Trees(id),
                    &audited,
                    (FORK_CREATED, format!("{fork} of {}", TreeId::Root)),
                    &by,
                    at,
                )?;
                created = Some(audited);
                Ok(vec![write])
            })?;
            created.ok_or(tree_actor::Error::Format)
        })
    }

    fn end(
        &mut self,
        fork: ForkId,
        by: &Principal,
        at: Option<&PodContext>,
    ) -> Result<(), StoreError> {
        self.write(|actor, now| {
            let at = event_at(actor, at);
            let write = fork_phase(actor, fork, ForkPhase::Ended, FORK_ENDED, (by, &at, now))?;
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|_| Ok(vec![write]))?;
            Ok(())
        })
    }

    /// The branch, its queue and the row's `Dropped` are one step
    /// (`TreeActor::drop_fork`): the actor, the one judge, refuses it,
    /// `Busy`, while anything holds the fork, a member write-open among
    /// them. Then, unlocked, its groups take no more member calls.
    fn drop_fork(&mut self, fork: ForkId) -> Result<(), StoreError> {
        self.write(|actor, now| {
            let at = event_at(actor, None);
            let by = &Principal::Agentfs;
            let write = fork_phase(
                actor,
                fork,
                ForkPhase::Dropped,
                FORK_DROPPED,
                (by, &at, now),
            )?;
            #[expect(clippy::disallowed_methods, reason = "the store's own drop step")]
            actor.drop_fork(fork.into(), |_| Ok(vec![write]))
        })?;
        self.recording.close_groups(fork.into());
        Ok(())
    }
}

/// Each tree's row on `refs/agentfs/clients/<tree>`: its attached clients and
/// a fork's writer claim, each entry stamped. One step per call.
impl ClientStore for TreeStore {
    fn load(&self) -> Result<Vec<TreeClients>, StoreError> {
        self.load_rows(RowDomain::Clients)
    }

    fn attach(
        &mut self,
        client: &NewClient,
        claim: bool,
        by: &Principal,
    ) -> Result<ClientId, StoreError> {
        let tree = client.grant.tree();
        self.write(|actor, now| {
            let mut row = clients_row(actor, tree)?;
            let mut attached = None;
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|step| {
                // Its ordinal is its attach's step: unique, never reused.
                let id = ClientId {
                    launcher: client.launcher.clone(),
                    tree,
                    label: client.label.clone(),
                    n: Ordinal(step.get()),
                };
                let entry = ClientRow {
                    id: id.clone(),
                    grant: client.grant.clone(),
                    at: client.at.clone(),
                };
                row.attached.push(stamp(None, entry, by, now));
                if claim {
                    row.writer_claim = Some(stamp(None, id.clone(), by, now));
                }
                let write = row_write(
                    Chain::Clients(tree),
                    &row,
                    (ATTACHED, id.to_string()),
                    by,
                    &client.at,
                )?;
                attached = Some(id);
                Ok(vec![write])
            })?;
            attached.ok_or(tree_actor::Error::Format)
        })
    }

    fn rebind(
        &mut self,
        client: &ClientId,
        at: &PodContext,
        by: &Principal,
    ) -> Result<(), StoreError> {
        self.write(|actor, now| {
            let mut row = clients_row(actor, client.tree)?;
            let entry = row
                .attached
                .iter_mut()
                .find(|entry| entry.value.id == *client)
                .ok_or(tree_actor::Error::NotFound)?;
            let value = ClientRow {
                at: at.clone(),
                ..entry.value.clone()
            };
            *entry = stamp(Some(&entry.created), value, by, now);
            let write = row_write(
                Chain::Clients(client.tree),
                &row,
                (REBOUND, client.to_string()),
                by,
                at,
            )?;
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|_| Ok(vec![write]))?;
            Ok(())
        })
    }

    fn end(
        &mut self,
        ended: &[(ClientId, AttachmentEndReason)],
        emptied: &[TreeId],
        by: &Principal,
        at: &PodContext,
    ) -> Result<(), StoreError> {
        if ended.is_empty() && emptied.is_empty() {
            return Ok(());
        }
        self.write(|actor, _| {
            let mut rows = BTreeMap::new();
            for tree in ended
                .iter()
                .map(|(c, _)| c.tree)
                .chain(emptied.iter().copied())
            {
                if let std::collections::btree_map::Entry::Vacant(row) = rows.entry(tree) {
                    row.insert(clients_row(actor, tree)?);
                }
            }
            let mut writes = Vec::with_capacity(ended.len() + emptied.len());
            for (client, why) in ended {
                let row = rows
                    .get_mut(&client.tree)
                    .ok_or(tree_actor::Error::Format)?;
                let before = row.attached.len();
                row.attached.retain(|entry| entry.value.id != *client);
                if row.attached.len() == before {
                    return Err(tree_actor::Error::NotFound);
                }
                writes.push(row_write(
                    Chain::Clients(client.tree),
                    &*row,
                    (ATTACHMENT_ENDED, format!("{client} {why:?}")),
                    by,
                    at,
                )?);
            }
            for tree in emptied {
                let row = rows.get(tree).ok_or(tree_actor::Error::Format)?;
                writes.push(row_write(
                    Chain::Clients(*tree),
                    row,
                    (LAST_DETACHED, tree.to_string()),
                    by,
                    at,
                )?);
            }
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|_| Ok(writes))?;
            Ok(())
        })
    }

    /// Writes nothing for a fork with no claim (never written, or released
    /// already): idempotent, as Clients' reconcile needs. By agentfs, with
    /// the history service's pod context.
    fn release_claim(&mut self, fork: ForkId) -> Result<(), StoreError> {
        let tree = TreeId::from(fork);
        self.write(|actor, _| {
            let mut row = clients_row(actor, tree)?;
            let Some(claim) = row.writer_claim.take() else {
                return Ok(());
            };
            let at = event_at(actor, None);
            let write = row_write(
                Chain::Clients(tree),
                &row,
                (CLAIM_RELEASED, claim.value.to_string()),
                &Principal::Agentfs,
                &at,
            )?;
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|_| Ok(vec![write]))?;
            Ok(())
        })
    }
}

/// The volume's lifecycle row on `refs/agentfs/volume`: one step per move,
/// the row alone, its event's detail the drain or disposition.
impl VolumeStore for TreeStore {
    fn load(&self) -> Result<Option<Audited<VolumeState>>, StoreError> {
        Ok(TreeStore::load(self, RowDomain::Volume)?.into_iter().next())
    }

    fn record(
        &mut self,
        state: VolumeState,
        event: &VolumeEvent,
        by: &Principal,
        at: Option<&PodContext>,
    ) -> Result<(), StoreError> {
        let event = match event {
            VolumeEvent::VolumeStaged => (VOLUME_STAGED, String::new()),
            VolumeEvent::VolumeDraining(drain) => (VOLUME_DRAINING, format!("{drain:?}")),
            VolumeEvent::VolumeReleased(disposition) => {
                (VOLUME_RELEASED, format!("{disposition:?}"))
            }
        };
        let released = event.0 == VOLUME_RELEASED;
        self.write_row(Chain::Volume, state, event, by, at)?;
        if released {
            self.log_left();
        }
        Ok(())
    }
}

/// The Patches domain's row on `refs/agentfs/patches` (`Chain::Patches`):
/// one step per judgement or stop, the row alone, stamped as every row is;
/// `crate::patch_store::read_built` reads what history built of it.
impl PatchStore for TreeStore {
    fn load(&self) -> Result<Option<Audited<PatchesRow>>, StoreError> {
        Ok(TreeStore::load(self, RowDomain::Patches)?
            .into_iter()
            .next())
    }

    /// `event` applied to the row the actor holds, read and written under
    /// its lock (as the live take's step writes its verdict), so neither
    /// writer's record is lost; `PatchJudged`, `QueueStopped` or
    /// `QueueCleared` as the event commit's kind, its detail the number,
    /// tip and verdict, or the stop. No step for a superseded judgement.
    fn record(
        &mut self,
        event: &PatchesEvent,
        by: &Principal,
        at: &PodContext,
    ) -> Result<Option<Audited<PatchesRow>>, StoreError> {
        let damaged = |e: serde_json::Error| StoreError::Damaged(format!("the patches event: {e}"));
        let kind = patches_event(event).map_err(damaged)?;
        self.write(|actor, now| {
            let previous = actor.row(Chain::Patches);
            let mut row: PatchesRow = match &previous {
                Some(text) => serde_json::from_str::<Audited<PatchesRow>>(text)?.value,
                None => PatchesRow::default(),
            };
            if !row.apply(event) {
                return Ok(None);
            }
            let audited = stamped(previous.as_deref(), row, by, now)?;
            let at = event_at(actor, Some(at));
            let write = row_write(Chain::Patches, &audited, kind, by, &at)?;
            #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
            actor.record_rows(|_| Ok(vec![write]))?;
            Ok(Some(audited))
        })
    }
}

/// A Patches event's kind and detail on its event commit: `PatchJudged`
/// with the number, tip and verdict, `QueueStopped` with the stop, or
/// `QueueCleared`.
fn patches_event(event: &PatchesEvent) -> Result<(&'static str, String), serde_json::Error> {
    /// The kinds of the events on the patch queue's chain.
    const PATCH_JUDGED: &str = "PatchJudged";
    const QUEUE_STOPPED: &str = "QueueStopped";
    const QUEUE_CLEARED: &str = "QueueCleared";
    Ok(match event {
        PatchesEvent::PatchJudged {
            number,
            tip,
            verdict,
        } => {
            let verdict = serde_json::to_string(verdict)?;
            (PATCH_JUDGED, format!("{number} {tip} {verdict}"))
        }
        PatchesEvent::QueueStopped(stop) => (QUEUE_STOPPED, serde_json::to_string(stop)?),
        PatchesEvent::QueueCleared => (QUEUE_CLEARED, String::new()),
    })
}

/// The store adapter's half of a live patch's take (ledger R19.4): the
/// verdict applied to the Patches row as the actor holds it, as
/// `PatchStore::record` applies a judgement (`PatchesRow::apply`: the record
/// replaced, the stop cleared), and the fork's end on its Trees row, both by
/// agentfs with the history service's pod context.
struct PatchVerdicts;

/// What every tree actor's root take asks of a live patch.
pub(crate) fn live_rows() -> Arc<dyn LiveRows> {
    Arc::new(PatchVerdicts)
}

impl LiveRows for PatchVerdicts {
    /// A number whose record is `landed` for another tip keeps it: a
    /// superseded tip's take never overwrites a landing (the admission's
    /// "a landed number is never used again" reads it), and its fork still
    /// ends. A fork with no row (no Trees domain made it) has none to end.
    fn verdict(
        &self,
        actor: &TreeActor,
        fork: TreeId,
        patch: LivePatch,
        outcome: &LiveOutcome,
    ) -> Result<LiveWrites, tree_actor::Error> {
        let verdict = match outcome {
            LiveOutcome::Landed { at } => Verdict::Landed { at: *at },
            LiveOutcome::Moved { head } => Verdict::Held {
                reason: HoldReason::Moved,
                paths: Vec::new(),
                head: Some(*head),
            },
            LiveOutcome::NotFastForward { paths } => Verdict::Held {
                reason: HoldReason::NotFastForward,
                paths: paths
                    .iter()
                    .filter_map(|path| agentfs_contracts::paths::TreeName::new(path).ok())
                    .collect(),
                head: None,
            },
        };
        let by = Principal::Agentfs;
        let at = actor.service_at().clone();
        let now = now();
        let mut writes = Vec::new();
        if let Some(id) = fork.fork()
            && let Some(row) = actor.row(Chain::Trees(id))
            && serde_json::from_str::<Audited<ForkFacts>>(&row)?
                .value
                .phase
                == ForkPhase::Open
        {
            writes.push(fork_phase(
                actor,
                id,
                ForkPhase::Ended,
                FORK_ENDED,
                (&by, &at, now),
            )?);
        }
        let previous = actor.row(Chain::Patches);
        let mut row: PatchesRow = match &previous {
            Some(text) => serde_json::from_str::<Audited<PatchesRow>>(text)?.value,
            None => PatchesRow::default(),
        };
        let judged = PatchesEvent::PatchJudged {
            number: patch.number,
            tip: patch.tip,
            verdict,
        };
        if !row.apply(&judged) {
            eprintln!(
                "tree LivePatchSuperseded: patch={} tip={}: the number landed at another tip; \
                 its verdict is kept",
                patch.number, patch.tip
            );
            return Ok(LiveWrites {
                rows: writes,
                recorded: false,
            });
        }
        let audited = stamped(previous.as_deref(), row, &by, now)?;
        let event = patches_event(&judged)?;
        writes.push(row_write(Chain::Patches, &audited, event, &by, &at)?);
        Ok(LiveWrites {
            rows: writes,
            recorded: true,
        })
    }
}

/// The files branch's row, as a take of a change made outside settles it.
struct BranchVerdicts;

/// What every tree actor asks of a change made outside.
pub(crate) fn outside_rows() -> Arc<dyn OutsideRows> {
    Arc::new(BranchVerdicts)
}

impl OutsideRows for BranchVerdicts {
    fn follows(&self, actor: &TreeActor, source: &BranchSource) -> Result<bool, tree_actor::Error> {
        let row = branch_row(actor)?;
        Ok(row.settled.is_some()
            && row
                .place
                .is_some_and(|place| place.remote == source.remote.as_str()))
    }

    fn settled(
        &self,
        actor: &TreeActor,
        taken: &OutsideTaken,
    ) -> Result<Vec<RowWrite>, tree_actor::Error> {
        // Recorded only while the branch is followed: the change was judged
        // on the commit settled before it.
        let on = branch_row(actor)?
            .settled
            .ok_or(tree_actor::Error::Format)?
            .commit;
        let commit = taken.source.commit;
        let event = BranchEvent::Settled {
            settled: Settled {
                commit,
                beneath: taken.change,
            },
            told: Some(Told {
                commit,
                also: taken.source.also.clone(),
                on,
                verdict: taken.verdict.clone(),
            }),
        };
        Ok(branch_write(actor, &event)?.into_iter().collect())
    }
}

/// The files branch's row as the actor holds it; an empty one before its
/// first event.
fn branch_row(actor: &TreeActor) -> Result<BranchRow, tree_actor::Error> {
    Ok(match actor.row(Chain::Branch) {
        Some(text) => serde_json::from_str::<Audited<BranchRow>>(&text)?.value,
        None => BranchRow::default(),
    })
}

/// `event` applied to the files branch's row, as the row step it takes, by
/// agentfs with the history service's pod context; none where it changes
/// nothing.
fn branch_write(
    actor: &TreeActor,
    event: &BranchEvent,
) -> Result<Option<RowWrite>, tree_actor::Error> {
    let mut row = branch_row(actor)?;
    if !row.apply(event) {
        return Ok(None);
    }
    let detail = match event {
        BranchEvent::Placed(place) => {
            ("BranchPlaced", format!("{} {}", place.remote, place.branch))
        }
        BranchEvent::Sending(publish) => ("BranchSending", publish.commit.to_string()),
        BranchEvent::Confirmed => ("BranchConfirmed", String::new()),
        BranchEvent::Dropped => ("BranchDropped", String::new()),
        BranchEvent::Settled { settled, told } => {
            let verdict = match told {
                Some(told) => format!(" {}", serde_json::to_string(&told.verdict)?),
                None => String::new(),
            };
            ("BranchSettled", format!("{}{verdict}", settled.commit))
        }
        BranchEvent::StartedOver => ("BranchStartedOver", String::new()),
    };
    let previous = actor.row(Chain::Branch);
    let audited = stamped(previous.as_deref(), row, &Principal::Agentfs, now())?;
    row_write(
        Chain::Branch,
        &audited,
        detail,
        &Principal::Agentfs,
        actor.service_at(),
    )
    .map(Some)
}

/// The files branch's row on `refs/agentfs/branch` (`Chain::Branch`).
impl BranchStore for TreeStore {
    fn load(&self) -> Result<Option<BranchRow>, StoreError> {
        Ok(TreeStore::load(self, RowDomain::Branch)?
            .into_iter()
            .next()
            .map(|row: Audited<BranchRow>| row.value))
    }

    fn record(&mut self, event: &BranchEvent) -> Result<(), StoreError> {
        self.write(|actor, _| {
            if let Some(write) = branch_write(actor, event)? {
                #[expect(clippy::disallowed_methods, reason = "the store's own row step")]
                actor.record_rows(|_| Ok(vec![write]))?;
            }
            Ok(())
        })
    }
}

impl TreeStore {
    /// Names each failing entry a release left queued, one
    /// `tree DrainLeft` line each: the next start decides it again
    /// (docs/trees.md, "Volume lifecycle").
    fn log_left(&self) {
        let Ok(actor) = self.recording.actor() else {
            return;
        };
        for (entry, tree, error) in actor.take_failures().failing() {
            eprintln!(
                "tree DrainLeft: tree={tree} entry={entry}: {error}; it stays queued and is decided again at the next start"
            );
        }
    }
}

/// The actor's queue facts, from the journal's pointers and its failed
/// takes: never a wait for history. A stopped actor answers `Stopped`, never
/// an empty queue.
impl QueueFacts for TreeStore {
    fn queued(&self) -> Result<Vec<TreeId>, StoreError> {
        Ok(self
            .recording
            .actor()
            .map_err(|e| store_error(&e))?
            .queued())
    }

    fn failing(&self) -> Result<Vec<TreeId>, StoreError> {
        let actor = self.recording.actor().map_err(|e| store_error(&e))?;
        let mut trees: Vec<TreeId> = actor
            .take_failures()
            .failing()
            .into_iter()
            .map(|(_, tree, _)| tree)
            .collect();
        trees.sort_unstable();
        trees.dedup();
        Ok(trees)
    }
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::name::VolumeName;
    use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

    use super::*;
    use crate::tree_actor::test_support::{compacted_through, compacting};

    fn identity() -> VolumeIdentity {
        VolumeIdentity {
            name: VolumeName::parse("test").unwrap(),
            id: VolumeId(uuid::Uuid::from_u128(1)),
        }
    }

    fn launcher(name: &str) -> Principal {
        Principal::Launcher(LauncherId::parse(name).unwrap())
    }

    /// `created` is set once, by the first write, and kept by every later
    /// write, through a compaction and a reopen.
    #[test]
    fn created_survives_a_change_and_a_compaction() {
        let tmp = tempfile::tempdir().unwrap();
        let recording = Recording::create_with(
            tmp.path(),
            &identity(),
            None,
            &PodContext::default(),
            compacting(),
        )
        .unwrap();
        let store = TreeStore::new(Arc::clone(&recording));
        let at = PodContext::default();
        let first = store
            .write_row(
                Chain::Volume,
                "staged".to_owned(),
                ("VolumeStaged", String::new()),
                &launcher("first"),
                Some(&at),
            )
            .unwrap();
        let second = store
            .write_row(
                Chain::Volume,
                "draining".to_owned(),
                ("VolumeDraining", String::new()),
                &launcher("second"),
                Some(&at),
            )
            .unwrap();
        assert_eq!(second.created, first.created);
        assert_eq!(second.changed.by, launcher("second"));
        // The change built and compacted: the reopen starts from a
        // checkpoint at or past its step.
        let settled = recording.settle().unwrap();
        let checkpoint = compacted_through(&recording.actor().unwrap(), settled);
        assert!(checkpoint.built >= settled);
        drop(store);
        drop(recording);
        let recording = Recording::open(tmp.path(), &PodContext::default()).unwrap();
        let rows: Vec<Audited<String>> = TreeStore::new(recording).load(RowDomain::Volume).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, "draining");
        assert_eq!(rows[0].created, first.created);
        assert_eq!(rows[0].changed, second.changed);
        assert_eq!(rows[0].created.by, launcher("first"));
    }

    #[test]
    fn each_failure_has_its_ports_word() {
        use tree_actor::Error as E;
        assert_eq!(store_error(&E::Stopped), StoreError::Stopped);
        assert!(matches!(store_error(&E::Format), StoreError::Damaged(_)));
        assert!(matches!(
            store_error(&E::CorruptJournal(3)),
            StoreError::Damaged(_)
        ));
        assert!(matches!(store_error(&E::NotFound), StoreError::Refused(_)));
        assert!(matches!(store_error(&E::Busy), StoreError::Refused(_)));
        assert_eq!(
            store_error(&E::Io(std::io::Error::from_raw_os_error(libc::ENOSPC))),
            StoreError::NotDurable(IoKind::NoSpace)
        );
        assert_eq!(
            store_error(&E::Io(std::io::Error::from_raw_os_error(libc::EIO))),
            StoreError::NotDurable(IoKind::Other(libc::EIO))
        );
    }

    #[test]
    fn a_principal_is_its_by_trailers_text() {
        assert_eq!(principal(&launcher("cli")), "launcher cli");
        assert_eq!(principal(&Principal::Agentfs), "agentfs");
    }
}
