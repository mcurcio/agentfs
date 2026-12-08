//! The Volume domain over its ports: `ensure` (slice S1), `stage` (and
//! `stage_for` a workload pod), `unstage` and the Stop drain (slice S6; docs/trees.md, "Volume lifecycle"). Its
//! invariants' labels (VO1 to VO6) are docs/library/domains.md's.

use agentfs_contracts::audit::Principal;
use agentfs_contracts::caps::{LaunchCap, LaunchScope};
use agentfs_contracts::clients::AttachedLookup;
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{Event, Found, StoreError};
use agentfs_contracts::ports::{EventSink, QueueFacts, StateArea, VolumeStore};
use agentfs_contracts::volume::{
    Blocker, Disposition, Drain, EnsureOutcome, Ensured, ReleaseFacts, ReleaseVerdict, Settlement,
    Volume, VolumeError, VolumeEvent, VolumeSpec, VolumeState,
};
use alloc::vec;

use crate::ensure::{EnsureStep, decide_ensure};
use crate::release::{decide, verdict};

/// One volume's Volume domain. Its state area `A` is also its row store and
/// its queue facts: the volume's one tree actor, which the state area opens at
/// `stage`, holds all three (before it, the row and the queues answer
/// `Stopped`: never a default nobody read). `C` and `A`'s queues are asked at judgement time; the composition
/// root re-judges by [`VolumeService::rejudge`] on each consumed event
/// (`AttachmentEnded`, `LastDetached`, a take). Built before `ensure`, so `C` is
/// a handle the root fills once Clients is restored at `stage`.
pub struct VolumeService<A, C, E> {
    area: A,
    clients: C,
    events: E,
    /// The pod context `stage` was given, its launcher's: the `at` of the
    /// launcher's `unstage`, whose call carries none. Agentfs's own events
    /// (the release) carry the history service's, which the store fills in.
    served_at: PodContext,
}

impl<A, C, E> VolumeService<A, C, E>
where
    A: StateArea + VolumeStore + QueueFacts,
    C: AttachedLookup,
    E: EventSink,
{
    pub fn new(area: A, clients: C, events: E) -> Self {
        Self {
            area,
            clients,
            events,
            served_at: PodContext::default(),
        }
    }

    /// The state area: the composition root reaches the tree actor `stage`
    /// opened through it.
    pub fn area(&self) -> &A {
        &self.area
    }

    /// The lifecycle row's state; `Released(Keep)` before the first stage.
    fn state(&self) -> Result<VolumeState, StoreError> {
        Ok(self
            .area
            .load()?
            .map_or(VolumeState::Released(Disposition::Keep), |row| row.value))
    }

    /// Every judge asked now.
    ///
    /// # Errors
    ///
    /// A queue nobody could read.
    fn facts(&self, state: VolumeState) -> Result<ReleaseFacts, StoreError> {
        Ok(ReleaseFacts {
            state,
            attached: self.clients.attached_any(),
            queued: self.area.queued()?,
            failing: self.area.failing()?,
            settlement: Settlement::NoRemotes,
        })
    }

    /// One step moving the row to `state`, then its event: `by` a launcher,
    /// with its pod context; `by` agentfs, with the history service's.
    fn record(
        &mut self,
        state: VolumeState,
        event: VolumeEvent,
        by: &Principal,
    ) -> Result<VolumeState, VolumeError> {
        let at = match by {
            Principal::Agentfs => None,
            _ => Some(&self.served_at),
        };
        self.area.record(state, &event, by, at)?;
        self.events.publish(Event::Volume(event));
        Ok(state)
    }

    /// While `Draining`: judges now; with nothing blocking, records `Released`
    /// and publishes `VolumeReleased`. Otherwise does nothing. Answers the state.
    ///
    /// # Errors
    ///
    /// `NotDurable`, `Stopped`.
    pub fn rejudge(&mut self) -> Result<VolumeState, VolumeError> {
        let state = self.state()?;
        if !matches!(state, VolumeState::Draining(_)) {
            return Ok(state);
        }
        match decide(&self.facts(state)?) {
            Ok(cleared) => {
                let disposition = cleared.disposition();
                self.record(
                    VolumeState::Released(disposition),
                    VolumeEvent::VolumeReleased(disposition),
                    &Principal::Agentfs,
                )
            }
            Err(_) => Ok(state),
        }
    }

    /// A remote-backed volume's start that takes the line (docs/remotes.md,
    /// "Homes"; `PushTailThenServe`, `LayOut`, `SaveTailThenLayOut`): as
    /// `stage_for`, but `VolumeStaged` is recorded whatever the row holds.
    /// A row laid out from a home whose last holder died is `Staged` for
    /// that holder's pod, and every start for another pod moves the volume
    /// row: that move is what fences the old holder's attempts. A start that
    /// serves its own cache for the same pod (`ServeCache`) uses `stage_for`,
    /// which writes nothing while staged.
    ///
    /// # Errors
    ///
    /// As `stage`.
    pub fn stage_anew(
        &mut self,
        at: &PodContext,
        pod: &PodContext,
        by: &LaunchCap,
    ) -> Result<VolumeState, VolumeError> {
        if by.may() != LaunchScope::Root {
            return Err(VolumeError::NotPermitted);
        }
        self.area.open(at)?;
        self.served_at = pod.clone();
        self.record(
            VolumeState::Staged,
            VolumeEvent::VolumeStaged,
            &Principal::Launcher(by.launcher().clone()),
        )
    }
}

impl<A, C, E> Volume for VolumeService<A, C, E>
where
    A: StateArea + VolumeStore + QueueFacts,
    C: AttachedLookup,
    E: EventSink,
{
    fn ensure(
        &mut self,
        spec: VolumeSpec,
        at: &PodContext,
        by: &LaunchCap,
    ) -> Result<Ensured, VolumeError> {
        if by.may() != LaunchScope::Root {
            return Err(VolumeError::NotPermitted);
        }
        match decide_ensure(&self.area.inspect()?, &spec) {
            EnsureStep::Found(id) => Ok(Ensured {
                id,
                outcome: EnsureOutcome::Found,
            }),
            EnsureStep::Refuse(refused) => Err(refused),
            EnsureStep::Create => {
                let (identity, outcome) =
                    self.area.create(&spec.name, spec.id, spec.root_owner, at)?;
                // Another launcher may have created it since `inspect`: judge
                // what it made by the same rule.
                match outcome {
                    EnsureOutcome::Created => Ok(Ensured {
                        id: identity.id,
                        outcome,
                    }),
                    EnsureOutcome::Found => match decide_ensure(&Found::Volume(identity), &spec) {
                        EnsureStep::Found(id) => Ok(Ensured { id, outcome }),
                        EnsureStep::Refuse(refused) => Err(refused),
                        EnsureStep::Create => Err(VolumeError::OtherFormat),
                    },
                }
            }
        }
    }

    /// A crash while staged leaves it staged: nothing is written.
    fn stage(&mut self, at: &PodContext, by: &LaunchCap) -> Result<VolumeState, VolumeError> {
        self.stage_for(at, at, by)
    }

    /// The launcher's row steps carry `pod` from here on.
    fn stage_for(
        &mut self,
        at: &PodContext,
        pod: &PodContext,
        by: &LaunchCap,
    ) -> Result<VolumeState, VolumeError> {
        if by.may() != LaunchScope::Root {
            return Err(VolumeError::NotPermitted);
        }
        self.area.open(at)?;
        self.served_at = pod.clone();
        match self.state()? {
            VolumeState::Staged => Ok(VolumeState::Staged),
            VolumeState::Released(_) | VolumeState::Draining(_) => self.record(
                VolumeState::Staged,
                VolumeEvent::VolumeStaged,
                &Principal::Launcher(by.launcher().clone()),
            ),
        }
    }

    fn unstage(&mut self, by: &LaunchCap) -> Result<VolumeState, VolumeError> {
        if by.may() != LaunchScope::Root {
            return Err(VolumeError::NotPermitted);
        }
        match self.state()? {
            VolumeState::Staged => {
                self.record(
                    VolumeState::Draining(Drain::Stop),
                    VolumeEvent::VolumeDraining(Drain::Stop),
                    &Principal::Launcher(by.launcher().clone()),
                )?;
                self.rejudge()
            }
            state => Ok(state),
        }
    }

    /// A row or a queue that cannot be read (a volume not served, a stopped
    /// actor) is judged staged: never a release on facts nobody read.
    fn release_verdict(&self) -> ReleaseVerdict {
        match self.state().and_then(|state| self.facts(state)) {
            Ok(facts) => verdict(&decide(&facts)),
            Err(_) => ReleaseVerdict::Wait(vec![Blocker::Staged]),
        }
    }
}

#[cfg(test)]
mod tests {
    use agentfs_contracts::audit::{Audited, Stamp, UnixNanos};
    use agentfs_contracts::caps::Minter;
    use agentfs_contracts::clients::FileOwner;
    use agentfs_contracts::clients::{ClientId, ClientSet, Ordinal};
    use agentfs_contracts::name::{ClientLabel, LauncherId, VolumeName};
    use agentfs_contracts::tree::TreeId;
    use agentfs_contracts::volume::{SpecField, StartPoint, VolumeEvent, VolumeId, VolumeIdentity};

    use super::*;

    /// A state area in memory: what it holds, how many creates wrote, its
    /// lifecycle row once opened, every row step, and the queued trees.
    #[derive(Default)]
    struct Area {
        held: Option<VolumeIdentity>,
        other: bool,
        creates: u32,
        /// Each create's root owner.
        root_owners: Vec<Option<FileOwner>>,
        opened: bool,
        row: Option<VolumeState>,
        steps: Vec<(VolumeState, VolumeEvent)>,
        /// Each step's `at`.
        ats: Vec<Option<PodContext>>,
        queued: Vec<TreeId>,
        /// The queued trees whose take is failing.
        failing: Vec<TreeId>,
        /// The actor stopped: the queues cannot be read.
        stopped: bool,
    }

    impl StateArea for Area {
        fn inspect(&self) -> Result<Found, VolumeError> {
            Ok(match (&self.held, self.other) {
                (_, true) => Found::Other,
                (Some(identity), false) => Found::Volume(identity.clone()),
                (None, false) => Found::Nothing,
            })
        }

        fn create(
            &mut self,
            name: &VolumeName,
            id: Option<VolumeId>,
            root_owner: Option<FileOwner>,
            _: &PodContext,
        ) -> Result<(VolumeIdentity, EnsureOutcome), VolumeError> {
            if let Some(identity) = &self.held {
                return Ok((identity.clone(), EnsureOutcome::Found));
            }
            self.creates += 1;
            self.root_owners.push(root_owner);
            let identity = VolumeIdentity {
                name: name.clone(),
                id: id.unwrap_or(VolumeId(uuid::Uuid::from_u128(u128::from(self.creates)))),
            };
            self.held = Some(identity.clone());
            Ok((identity, EnsureOutcome::Created))
        }

        fn open(&mut self, _: &PodContext) -> Result<VolumeIdentity, VolumeError> {
            self.opened = true;
            self.held.clone().ok_or(VolumeError::NotCreated)
        }
    }

    impl VolumeStore for Area {
        fn load(&self) -> Result<Option<Audited<VolumeState>>, StoreError> {
            if !self.opened {
                return Err(StoreError::Stopped);
            }
            let stamp = Stamp {
                at: UnixNanos(0),
                by: Principal::Agentfs,
            };
            Ok(self.row.map(|value| Audited {
                value,
                created: stamp.clone(),
                changed: stamp,
            }))
        }

        fn record(
            &mut self,
            state: VolumeState,
            event: &VolumeEvent,
            _: &Principal,
            at: Option<&PodContext>,
        ) -> Result<(), StoreError> {
            assert!(self.opened, "the row is written only once staged");
            self.row = Some(state);
            self.steps.push((state, event.clone()));
            self.ats.push(at.cloned());
            Ok(())
        }
    }

    impl QueueFacts for Area {
        fn queued(&self) -> Result<Vec<TreeId>, StoreError> {
            if !self.opened || self.stopped {
                return Err(StoreError::Stopped);
            }
            Ok(self.queued.clone())
        }

        fn failing(&self) -> Result<Vec<TreeId>, StoreError> {
            if !self.opened || self.stopped {
                return Err(StoreError::Stopped);
            }
            Ok(self.failing.clone())
        }
    }

    /// The clients attached, as Clients would answer.
    #[derive(Default)]
    struct Attached(ClientSet);

    impl AttachedLookup for Attached {
        fn attached_any(&self) -> ClientSet {
            self.0.clone()
        }
    }

    struct Events(Vec<Event>);

    impl EventSink for Events {
        fn publish(&mut self, event: Event) {
            self.0.push(event);
        }
    }

    fn service(area: Area) -> VolumeService<Area, Attached, Events> {
        VolumeService::new(area, Attached::default(), Events(Vec::new()))
    }

    fn spec(name: &str) -> VolumeSpec {
        VolumeSpec {
            id: None,
            name: VolumeName::parse(name).unwrap(),
            start: StartPoint::Empty,
            root_owner: None,
        }
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "a test is its own composition root"
    )]
    fn cap(may: LaunchScope) -> LaunchCap {
        LaunchCap::mint(&Minter::new(), LauncherId::parse("cli").unwrap(), may)
    }

    /// A created volume, staged.
    fn staged() -> VolumeService<Area, Attached, Events> {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        volume
            .ensure(spec("t"), &PodContext::default(), &root)
            .unwrap();
        assert_eq!(
            volume.stage(&PodContext::default(), &root),
            Ok(VolumeState::Staged)
        );
        volume
    }

    fn client() -> ClientId {
        ClientId {
            launcher: LauncherId::parse("cli").unwrap(),
            tree: TreeId::Root,
            label: ClientLabel::parse("root-client").unwrap(),
            n: Ordinal(2),
        }
    }

    fn volume_events(volume: &VolumeService<Area, Attached, Events>) -> Vec<VolumeEvent> {
        volume
            .events
            .0
            .iter()
            .filter_map(|event| match event {
                Event::Volume(event) => Some(event.clone()),
                _ => None,
            })
            .collect()
    }

    /// `stage` moves a released volume to `Staged`; a crash while staged
    /// leaves it staged, with nothing written; a fork launcher may not.
    #[test]
    fn stage_records_once_and_a_crash_while_staged_writes_nothing() {
        let mut volume = staged();
        assert_eq!(
            volume.area.steps,
            [(VolumeState::Staged, VolumeEvent::VolumeStaged)]
        );
        assert_eq!(volume_events(&volume), [VolumeEvent::VolumeStaged]);
        let root = cap(LaunchScope::Root);
        assert_eq!(
            volume.stage(&PodContext::default(), &root),
            Ok(VolumeState::Staged)
        );
        assert_eq!(volume.area.steps.len(), 1, "nothing written");
        assert_eq!(
            volume.stage(&PodContext::default(), &cap(LaunchScope::ForksItCreates)),
            Err(VolumeError::NotPermitted)
        );
        assert_eq!(
            volume.unstage(&cap(LaunchScope::ForksItCreates)),
            Err(VolumeError::NotPermitted)
        );
        let mut nothing = service(Area::default());
        assert_eq!(
            nothing.stage(&PodContext::default(), &root),
            Err(VolumeError::NotCreated)
        );
    }

    /// VO1: never `Released` while a client is attached; the end of the last
    /// one, re-judged, releases.
    #[test]
    fn released_needs_no_client_attached() {
        let mut volume = staged();
        volume.clients.0.insert(client());
        let root = cap(LaunchScope::Root);
        assert_eq!(
            volume.unstage(&root),
            Ok(VolumeState::Draining(Drain::Stop))
        );
        assert_eq!(
            volume.release_verdict(),
            ReleaseVerdict::Wait(vec![Blocker::Attached(ClientSet::from([client()]))])
        );
        assert_eq!(volume.rejudge(), Ok(VolumeState::Draining(Drain::Stop)));
        assert!(!volume_events(&volume).contains(&VolumeEvent::VolumeReleased(Disposition::Keep)));
        volume.clients.0.clear();
        assert_eq!(
            volume.release_verdict(),
            ReleaseVerdict::Release(Disposition::Keep)
        );
        assert_eq!(
            volume.rejudge(),
            Ok(VolumeState::Released(Disposition::Keep))
        );
        assert_eq!(
            volume_events(&volume),
            [
                VolumeEvent::VolumeStaged,
                VolumeEvent::VolumeDraining(Drain::Stop),
                VolumeEvent::VolumeReleased(Disposition::Keep),
            ]
        );
        // Released: idempotent, nothing more written.
        assert_eq!(
            volume.unstage(&root),
            Ok(VolumeState::Released(Disposition::Keep))
        );
        assert_eq!(
            volume.rejudge(),
            Ok(VolumeState::Released(Disposition::Keep))
        );
        assert_eq!(volume.area.steps.len(), 3);
    }

    /// A queued entry holds the release, and a staged volume is never
    /// judged: `rejudge` writes nothing while `Staged`.
    #[test]
    fn a_queued_entry_holds_the_drain() {
        let mut volume = staged();
        volume.area.queued = vec![TreeId::Root];
        assert_eq!(volume.rejudge(), Ok(VolumeState::Staged));
        assert_eq!(
            volume.release_verdict(),
            ReleaseVerdict::Wait(vec![
                Blocker::Staged,
                Blocker::QueuesNotEmpty(vec![TreeId::Root])
            ])
        );
        let root = cap(LaunchScope::Root);
        assert_eq!(
            volume.unstage(&root),
            Ok(VolumeState::Draining(Drain::Stop))
        );
        volume.area.queued.clear();
        assert_eq!(
            volume.rejudge(),
            Ok(VolumeState::Released(Disposition::Keep))
        );
    }

    /// Facts nobody read are never a release: before `stage` the row and
    /// the queues answer `Stopped`, and with the actor stopped the queues
    /// do; each is judged `Staged`, and `rejudge` records nothing.
    #[test]
    fn unread_facts_are_judged_staged() {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        volume
            .ensure(spec("t"), &PodContext::default(), &root)
            .unwrap();
        assert_eq!(
            volume.release_verdict(),
            ReleaseVerdict::Wait(vec![Blocker::Staged]),
            "not staged: the row is unread"
        );
        let mut draining = staged();
        draining.area.queued = vec![TreeId::Root];
        draining.unstage(&root).unwrap();
        draining.area.stopped = true;
        draining.area.queued.clear();
        assert_eq!(
            draining.release_verdict(),
            ReleaseVerdict::Wait(vec![Blocker::Staged]),
            "the queues are unread"
        );
        assert_eq!(draining.rejudge(), Err(VolumeError::Stopped));
        assert_eq!(draining.area.steps.len(), 2, "no release recorded");
    }

    /// A launcher's step carries its pod context; agentfs's release carries
    /// none of a caller (the store fills in the history service's).
    #[test]
    fn a_launchers_step_carries_its_pod_and_agentfs_its_own() {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        let pod = PodContext {
            pod: Some(agentfs_contracts::name::Label::parse("p").unwrap()),
            ..PodContext::default()
        };
        volume.ensure(spec("t"), &pod, &root).unwrap();
        volume.stage(&pod, &root).unwrap();
        volume.unstage(&root).unwrap();
        assert_eq!(volume.area.ats, [Some(pod.clone()), Some(pod), None]);
    }

    /// `stage_for` a workload pod: the launcher's steps carry the pod, not
    /// the history service's context.
    #[test]
    fn a_stage_for_a_pod_carries_the_pods_context() {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        let label = |text| Some(agentfs_contracts::name::Label::parse(text).unwrap());
        let service_at = PodContext {
            pod: label("plugin"),
            ..PodContext::default()
        };
        let workload = PodContext {
            pod: label("w-0"),
            pod_uid: label("u-1"),
            ..PodContext::default()
        };
        volume.ensure(spec("t"), &service_at, &root).unwrap();
        assert_eq!(
            volume.stage_for(&service_at, &workload, &root),
            Ok(VolumeState::Staged)
        );
        volume.unstage(&root).unwrap();
        assert_eq!(
            volume.area.ats,
            [Some(workload.clone()), Some(workload), None]
        );
        assert_eq!(
            service(Area::default()).stage_for(
                &service_at,
                &PodContext::default(),
                &cap(LaunchScope::ForksItCreates)
            ),
            Err(VolumeError::NotPermitted)
        );
    }

    /// `stage_anew`: a start that takes a remote-backed volume's line moves
    /// the row even while it is staged (laid out from a holder that died
    /// staged), its step carrying the new pod; a fork launcher may not.
    #[test]
    fn a_start_that_takes_the_line_records_its_stage_while_staged() {
        let mut volume = staged();
        let root = cap(LaunchScope::Root);
        let pod = PodContext {
            pod_uid: Some(agentfs_contracts::name::Label::parse("u-2").unwrap()),
            ..PodContext::default()
        };
        assert_eq!(
            volume.stage_anew(&PodContext::default(), &pod, &root),
            Ok(VolumeState::Staged)
        );
        assert_eq!(
            volume.area.steps,
            [
                (VolumeState::Staged, VolumeEvent::VolumeStaged),
                (VolumeState::Staged, VolumeEvent::VolumeStaged)
            ]
        );
        assert_eq!(volume.area.ats.last(), Some(&Some(pod.clone())));
        assert_eq!(
            volume.stage_anew(
                &PodContext::default(),
                &pod,
                &cap(LaunchScope::ForksItCreates)
            ),
            Err(VolumeError::NotPermitted)
        );
        assert_eq!(volume.area.steps.len(), 2);
    }

    /// docs/trees.md, "Volume lifecycle": `stage` during a Stop drain cancels it, `Staged` again
    /// with `VolumeStaged`, and nothing releases while staged.
    #[test]
    fn stage_during_a_stop_drain_cancels_it() {
        let mut volume = staged();
        volume.clients.0.insert(client());
        let root = cap(LaunchScope::Root);
        assert_eq!(
            volume.unstage(&root),
            Ok(VolumeState::Draining(Drain::Stop))
        );
        assert_eq!(
            volume.stage(&PodContext::default(), &root),
            Ok(VolumeState::Staged)
        );
        volume.clients.0.clear();
        assert_eq!(volume.rejudge(), Ok(VolumeState::Staged));
        assert_eq!(
            volume_events(&volume),
            [
                VolumeEvent::VolumeStaged,
                VolumeEvent::VolumeDraining(Drain::Stop),
                VolumeEvent::VolumeStaged,
            ]
        );
    }

    #[test]
    fn ensure_three_times_gives_one_id() {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        let at = PodContext::default();
        let first = volume.ensure(spec("t"), &at, &root).unwrap();
        assert_eq!(first.outcome, EnsureOutcome::Created);
        for _ in 0..2 {
            let again = volume.ensure(spec("t"), &at, &root).unwrap();
            assert_eq!(again.id, first.id);
            assert_eq!(again.outcome, EnsureOutcome::Found);
        }
        assert_eq!(volume.area.creates, 1);
    }

    /// The root owner reaches the create; a found volume is never compared
    /// on it and nothing is written.
    #[test]
    fn the_root_owner_is_used_only_at_create() {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        let at = PodContext::default();
        let owned = |uid, gid| VolumeSpec {
            root_owner: Some(FileOwner { uid, gid }),
            ..spec("t")
        };
        let first = volume.ensure(owned(10, 20), &at, &root).unwrap();
        assert_eq!(first.outcome, EnsureOutcome::Created);
        assert_eq!(
            volume.area.root_owners,
            [Some(FileOwner { uid: 10, gid: 20 })]
        );
        let again = volume.ensure(owned(30, 40), &at, &root).unwrap();
        assert_eq!((again.id, again.outcome), (first.id, EnsureOutcome::Found));
        assert_eq!(volume.area.creates, 1);
    }

    #[test]
    fn another_name_or_format_is_refused_without_a_create() {
        let mut volume = service(Area::default());
        let root = cap(LaunchScope::Root);
        let at = PodContext::default();
        volume.ensure(spec("t"), &at, &root).unwrap();
        assert_eq!(
            volume.ensure(spec("u"), &at, &root),
            Err(VolumeError::SpecMismatch(SpecField::Name))
        );
        let mut other = service(Area {
            other: true,
            ..Area::default()
        });
        assert_eq!(
            other.ensure(spec("t"), &at, &root),
            Err(VolumeError::OtherFormat)
        );
        assert_eq!(other.area.creates, 0);
    }

    #[test]
    fn a_fork_launcher_cannot_ensure() {
        let mut volume = service(Area::default());
        assert_eq!(
            volume.ensure(
                spec("t"),
                &PodContext::default(),
                &cap(LaunchScope::ForksItCreates)
            ),
            Err(VolumeError::NotPermitted)
        );
        assert_eq!(volume.area.creates, 0);
    }
}
