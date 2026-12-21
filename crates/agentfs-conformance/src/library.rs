//! The shared calls on the real library: a served volume (`Recording`), in
//! this process. File and directory calls are `TreeActor`'s under the
//! volume's lock; a group's member calls (rule 16) are a bound session's
//! (`TreeSession::member`), with the untracked area's file operations between
//! their reports, as a view makes them (docs/trees.md, "Members and points").

use crate::compact_turns::Turns;
use crate::engine_names::EngineNames;
use agentfs_contracts::TreeId as EngineTree;
use agentfs_contracts::caps::{ClientCap, Minter};
use agentfs_contracts::clients::{ClientId, FileOwner, Ordinal};
use agentfs_contracts::meta::{Attrs, Kind as EngineKind, Meta as EngineMeta, Perm};
use agentfs_contracts::name::{ClientLabel, LauncherId, VolumeName, WriterLabel};
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::{SessionAuthority, SessionBinder};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};
use agentfs_engine::session::{MemberAt, Sessions, TreeSession};
use agentfs_engine::tree_actor::{
    self, Error, Recording, RenameMode, TreeActor, UntrackedArea, Upkeep,
};
use agentfs_model::calls::{CallError, Caller, Kind, Meta, Took, TreeCalls, TreeId};
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What a replay's create gives a file: the model's created file's metadata
/// ([`Meta::FILE`]), mode 0644, owned by 0:0.
const ATTRS: Attrs = attrs(&Meta::FILE);

/// The mode and owner of the model's metadata `m`, as the library takes them.
pub(crate) const fn attrs(m: &Meta) -> Attrs {
    Attrs {
        perm: Perm::from_mode(m.mode),
        owner: FileOwner {
            uid: m.uid,
            gid: m.gid,
        },
    }
}

/// The library's metadata of an entry in the model's terms.
pub(crate) fn model_meta(m: &EngineMeta) -> Meta {
    Meta {
        kind: match m.kind {
            EngineKind::File => Kind::File,
            EngineKind::Symlink => Kind::Symlink,
            EngineKind::Dir => Kind::Dir,
        },
        mode: m.mode.bits(),
        uid: m.uid,
        gid: m.gid,
    }
}

/// The model's first commit: files a, b, c and d, each six `-` lines.
pub const SEEDED: [&str; 4] = ["a", "b", "c", "d"];
const SEED_BYTES: &[u8] = b"-\n-\n-\n-\n-\n-\n";

/// Makes the model's first commit in a new volume, in its root `root`. Each file
/// is created under another name and renamed, because a file just created is what
/// an atomic save renames (the model's a to d never are: `fresh`, git-model.md §7).
pub fn seed(volume: &mut TreeActor, root: EngineTree) -> Result<(), Error> {
    let by = writer("agentfs-seed")?;
    for path in SEEDED {
        let new = format!("{path}.new");
        let h = volume.write_open(root, &new, &by, Some(ATTRS))?;
        volume.write(h, 0, SEED_BYTES, false)?;
        volume.close(h)?;
        volume.rename(root, &new, path, RenameMode::Replace, &by)?;
    }
    Ok(())
}

/// A replay's volume: `conformance`, with a fixed id. Its commits carry no pod
/// context: the model has none.
pub fn identity() -> VolumeIdentity {
    VolumeIdentity {
        name: VolumeName::parse("conformance").expect("a safe name"),
        id: VolumeId(uuid::Uuid::from_u128(1)),
    }
}

/// A new volume at `dir`, served with no pod context and `upkeep`.
pub fn create(dir: &Path, upkeep: Upkeep) -> Result<TreeActor, Error> {
    TreeActor::create_with(dir, &identity(), None, &PodContext::default(), upkeep)
}

/// A replay's upkeep: compacted through `turns`, and the model's group
/// byte trigger ([`agentfs_model::groups::POINT_AFTER`]) in place of the
/// engine's 64 MiB, so a trace whose writes reach it replays.
fn upkeep(turns: &Arc<Turns>) -> Upkeep {
    let mut upkeep = Upkeep::gated(turns.clone());
    upkeep.point_after = agentfs_model::groups::POINT_AFTER as u64;
    upkeep
}

/// The operator's rules of a replay whose trace makes group calls: the model's
/// groups (`q.db`, `r.db`) are SQLite groups, each `-shm` untracked.
pub const GROUP_RULES: &str = "*.db* agentfs.commit=fsync agentfs.group=sqlite\n";

/// Whether a free name the rules place in the untracked area: a group's
/// `-shm` under [`GROUP_RULES`].
fn untracked_by_rules(path: &str) -> bool {
    path.contains(".db") && path.ends_with("-shm")
}

/// `label` as a writer with no pod context: the model's labels (`c3`) as they are.
pub(crate) fn writer(label: &str) -> Result<WriterAt, Error> {
    Ok(WriterAt {
        writer: WriterLabel::parse(label).map_err(|_| Error::Name)?,
        at: PodContext::default(),
    })
}

pub(crate) fn fail(e: Error) -> CallError {
    CallError {
        errno: Some(e.errno()),
        message: e.to_string(),
    }
}

/// One member open of the harness (or a `-shm`'s, which is no member): the
/// area's descriptor, the engine's handle, and the names a view queues its
/// calls by.
struct MemberOpen {
    caller: Caller,
    file: File,
    /// The engine's handle; none for a `-shm`.
    handle: Option<u64>,
    /// The name it was opened at, and its name now (none once unlinked or
    /// renamed over): a view queues its calls by the inode's path, else by
    /// the name it was opened at.
    opened_at: String,
    path: Option<String>,
}

impl MemberOpen {
    fn name(&self) -> &str {
        self.path.as_deref().unwrap_or(&self.opened_at)
    }
}

/// Where a name lives in a tree, as a view's `half` decides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Half {
    Tracked,
    Untracked,
    Member,
}

/// A served volume and its state directory. The volume compacts at every
/// built event, and its compactor is parked at each gap in turn while a
/// replayed call runs ([`Turns`]).
pub struct Library {
    volume: Option<Arc<Recording>>,
    /// The open volume's compaction gate, ended before the volume is dropped.
    turns: Arc<Turns>,
    dir: PathBuf,
    names: EngineNames,
    owners: BTreeMap<u64, Caller>,
    /// The sessions of the open volume, and each caller's bound one, made at
    /// its first member call.
    sessions: Option<Sessions>,
    bound: BTreeMap<Caller, TreeSession>,
    /// A reading session per tree, for which names are members.
    readers: std::cell::RefCell<BTreeMap<EngineTree, TreeSession>>,
    members: BTreeMap<u64, MemberOpen>,
    next_member: u64,
}

impl Drop for Library {
    fn drop(&mut self) {
        // Before the volume's shutdown joins its compactor.
        self.turns.end();
        self.bound.clear();
        self.readers.borrow_mut().clear();
        self.sessions = None;
    }
}

impl Library {
    /// A new volume at `dir`, seeded, its trees named by `names`.
    pub fn new(dir: &Path, names: EngineNames) -> Result<Self, CallError> {
        Self::created(dir, names, None, false)
    }

    /// [`Library::new`] with [`GROUP_RULES`] in its git directory, for a
    /// trace that makes group calls: the volume is made and seeded, then
    /// opened again under the rules, which a volume reads when it opens.
    pub fn grouped(dir: &Path, names: EngineNames) -> Result<Self, CallError> {
        Self::created(dir, names, None, true)
    }

    /// [`Library::new`], its root directory owned by `root_owner` rather
    /// than by the process that creates it, so its trees are the same
    /// whoever runs the replay.
    pub fn with_root_owner(
        dir: &Path,
        names: EngineNames,
        root_owner: FileOwner,
    ) -> Result<Self, CallError> {
        Self::created(dir, names, Some(root_owner), false)
    }

    /// The one path of [`Library::new`], [`Library::grouped`] and
    /// [`Library::with_root_owner`].
    fn created(
        dir: &Path,
        names: EngineNames,
        root_owner: Option<FileOwner>,
        grouped: bool,
    ) -> Result<Self, CallError> {
        // Every streamed landing of a replay is checked against the judge's
        // whole reading (docs/library/engine.md, "Test builds").
        agentfs_engine::tree_actor::oracle::arm();
        let turns = Turns::new();
        let mut volume = Recording::create_with(
            dir,
            &identity(),
            root_owner,
            &PodContext::default(),
            upkeep(&turns),
        )
        .map_err(fail)?;
        seed(
            &mut *volume.actor().map_err(fail)?,
            names.name(TreeId::ROOT)?,
        )
        .map_err(fail)?;
        volume.settle().map_err(fail)?;
        let mut turns = turns;
        if grouped {
            turns.end();
            drop(volume);
            let info = dir.join("history.git/info");
            std::fs::create_dir_all(&info)
                .and_then(|()| std::fs::write(info.join("attributes"), GROUP_RULES))
                .map_err(|e| CallError::new(format!("the group rules: {e}")))?;
            turns = Turns::new();
            volume =
                Recording::open_with(dir, &PodContext::default(), upkeep(&turns)).map_err(fail)?;
            volume.settle().map_err(fail)?;
        }
        Ok(Self {
            sessions: Some(Sessions::new(Arc::clone(&volume))),
            volume: Some(volume),
            turns,
            dir: dir.to_owned(),
            names,
            owners: BTreeMap::new(),
            bound: BTreeMap::new(),
            readers: std::cell::RefCell::default(),
            members: BTreeMap::new(),
            next_member: 0,
        })
    }

    /// The bare repository the invariants read.
    pub fn repo(&self) -> PathBuf {
        self.dir.join("history.git")
    }

    fn rec(&self) -> Result<&Arc<Recording>, CallError> {
        self.volume
            .as_ref()
            .ok_or_else(|| CallError::new("the volume is down"))
    }

    /// The volume's actor, locked for one call.
    fn v(&self) -> Result<impl std::ops::DerefMut<Target = TreeActor> + '_, CallError> {
        self.rec()?.actor().map_err(fail)
    }

    /// `result`, once history is built through every record so far: the
    /// invariants read git after each call, and the builder makes history
    /// behind the call path.
    fn settled<T>(&self, result: Result<T, CallError>) -> Result<T, CallError> {
        // A replayed call ended: a compactor parked for it goes on.
        self.turns.call_ended();
        let value = result?;
        self.rec()?.settle().map_err(fail)?;
        Ok(value)
    }

    /// The tree and writer label of a caller, owned: calls take `&mut self`.
    fn who(&self, c: &Caller) -> Result<(EngineTree, WriterAt), CallError> {
        let (tree, label) = match c {
            Caller::Root(n) => (self.names.name(TreeId::ROOT)?, n.clone()),
            Caller::Fork(f) => (self.names.name(*f)?, format!("c{f}")),
        };
        Ok((tree, writer(&label).map_err(fail)?))
    }

    fn open(&mut self, c: &Caller, path: &str, create: bool) -> Result<u64, CallError> {
        let (tree, writer) = self.who(c)?;
        let h = self
            .v()?
            .write_open(tree, path, &writer, create.then_some(ATTRS))
            .map_err(fail);
        let h = self.settled(h)?;
        self.owners.insert(h, c.clone());
        Ok(h)
    }
}

/// `e`, an error of the untracked area's file calls, as a program reads it.
fn io_fail(what: &str, e: &std::io::Error) -> CallError {
    CallError {
        errno: e.raw_os_error(),
        message: format!("{what}: {e}"),
    }
}

/// An errno a view or the kernel answers before any engine call.
fn refused(what: &str, path: &str, errno: i32) -> CallError {
    CallError {
        errno: Some(errno),
        message: format!("{what} of {path}: errno {errno}"),
    }
}

impl Library {
    /// Tree `t`'s tracked files and their objects: a group's members are the
    /// untracked area's, and a view lists them there, not as tracked files.
    fn tracked(&self, t: TreeId) -> Result<Vec<(String, u64)>, CallError> {
        let files: Vec<(String, u64)> = self
            .v()?
            .files(self.names.name(t)?)
            .map_err(fail)?
            .into_iter()
            .map(|(path, object, _)| (path, object))
            .collect();
        let members = self.members_among(t, files.iter().map(|(p, _)| p.as_str()))?;
        Ok(files
            .into_iter()
            .filter(|(p, _)| !members.contains(p))
            .collect())
    }

    /// Which of `paths` are member names in `t`, asked through a reading
    /// session as a view asks.
    fn members_among<'p>(
        &self,
        t: TreeId,
        paths: impl Iterator<Item = &'p str>,
    ) -> Result<std::collections::BTreeSet<String>, CallError> {
        let tree = self.names.name(t)?;
        let mut readers = self.readers.borrow_mut();
        let reader = match readers.get(&tree) {
            Some(r) => r.clone(),
            None => {
                let sessions = self
                    .sessions
                    .clone()
                    .ok_or_else(|| CallError::new("the volume is down"))?;
                let id = sessions.open();
                let mut binder = sessions.clone();
                binder.bind(id, SessionAuthority::Read(tree));
                let reader = sessions
                    .session(id)
                    .ok_or_else(|| CallError::new("a session bound and gone"))?;
                readers.insert(tree, reader.clone());
                reader
            }
        };
        drop(readers);
        let v = reader.lock().map_err(fail)?;
        Ok(paths
            .filter(|p| v.is_member(p))
            .map(str::to_owned)
            .collect())
    }

    /// `c`'s session, bound at its first member call as Clients binds a
    /// client's: writing `c`'s tree as `c`'s writer.
    fn session(&mut self, c: &Caller) -> Result<TreeSession, CallError> {
        if let Some(s) = self.bound.get(c) {
            return Ok(s.clone());
        }
        let (tree, writes_as) = self.who(c)?;
        let sessions = self
            .sessions
            .clone()
            .ok_or_else(|| CallError::new("the volume is down"))?;
        let bad = |e: agentfs_contracts::name::NameError| CallError::new(e.to_string());
        let client = ClientId {
            launcher: LauncherId::parse("conformance").map_err(bad)?,
            tree,
            label: ClientLabel::parse("member").map_err(bad)?,
            n: Ordinal(self.bound.len() as u64 + 1),
        };
        #[allow(
            clippy::disallowed_methods,
            reason = "the replay is its own composition root"
        )]
        let minter = Minter::new();
        let cap = ClientCap::mint(&minter, client, tree, writes_as);
        let id = sessions.open();
        let mut binder = sessions.clone();
        binder.bind(id, SessionAuthority::Write(cap));
        let session = sessions
            .session(id)
            .ok_or_else(|| CallError::new("a session bound and gone"))?;
        self.bound.insert(c.clone(), session.clone());
        Ok(session)
    }

    fn area(session: &TreeSession) -> Result<UntrackedArea, CallError> {
        session.untracked_area().map_err(fail)
    }

    /// Where `path` lives, as a view's `half` decides it: a member's name is
    /// a member's, present or free; a tracked entry wins its name; then the
    /// area's file; a free name where the rules put it.
    fn half(session: &TreeSession, area: &UntrackedArea, path: &str) -> Result<Half, CallError> {
        let v = session.lock().map_err(fail)?;
        if v.is_member(path) {
            return Ok(Half::Member);
        }
        if v.node(path).is_ok() {
            return Ok(Half::Tracked);
        }
        drop(v);
        if Self::in_area(area, path)? || untracked_by_rules(path) {
            Ok(Half::Untracked)
        } else {
            Ok(Half::Tracked)
        }
    }

    fn in_area(area: &UntrackedArea, path: &str) -> Result<bool, CallError> {
        Ok(area.stat(path).map_err(|e| io_fail("stat", &e))?.is_some())
    }

    /// Whether `path` is there in the session's tree: a tracked entry or an
    /// area file.
    fn there(session: &TreeSession, area: &UntrackedArea, path: &str) -> Result<bool, CallError> {
        let tracked = session.lock().map_err(fail)?.node(path).is_ok();
        Ok(tracked || Self::in_area(area, path)?)
    }

    fn member(&self, h: u64) -> Result<&MemberOpen, CallError> {
        self.members
            .get(&h)
            .ok_or_else(|| CallError::new(format!("no member open {h}")))
    }

    /// Runs `run` with member open `h`'s call held: its group's gate, by the
    /// name a view queues it by. A `-shm`'s open runs `run` with no call.
    fn member_call(
        &mut self,
        h: u64,
        run: impl FnOnce(
            Option<(&mut agentfs_engine::session::MemberCall<'_>, u64)>,
            &File,
        ) -> Result<(), CallError>,
    ) -> Result<(), CallError> {
        let open = self.member(h)?;
        let caller = open.caller.clone();
        let session = self.session(&caller)?;
        let open = self.member(h)?;
        let result = match open.handle {
            Some(handle) => {
                let mut call = session.member(MemberAt::Name(open.name())).map_err(fail)?;
                run(Some((&mut call, handle)), &open.file)
            }
            None => run(None, &open.file),
        };
        self.settled(result)
    }
}

impl TreeCalls for Library {
    type Open = u64;

    /// A fork with no row: this replay is the bare tree actor, below the
    /// store adapter (the mounted replay forks through it).
    #[allow(
        clippy::disallowed_methods,
        reason = "the library replay forks the bare tree actor"
    )]
    fn fork(&mut self) -> Result<TreeId, CallError> {
        let name = self
            .v()?
            .fork_with(EngineTree::Root, |_, _| Ok(Vec::new()))
            .map_err(fail);
        let name = self.settled(name)?;
        self.names.forked(name)
    }

    fn open_write(&mut self, c: &Caller, path: &str) -> Result<u64, CallError> {
        self.open(c, path, false)
    }

    fn open_trunc(&mut self, c: &Caller, path: &str) -> Result<u64, CallError> {
        let h = self.open(c, path, false)?;
        self.v()?.truncate(h, 0).map_err(fail)?;
        Ok(h)
    }

    /// `O_CREAT | O_EXCL`, as the view makes it.
    fn create(&mut self, c: &Caller, path: &str) -> Result<u64, CallError> {
        let (tree, _) = self.who(c)?;
        if self.v()?.read(tree, path).is_ok() {
            return Err(fail(Error::Exists));
        }
        self.open(c, path, true)
    }

    fn pwrite(&mut self, h: u64, offset: u64, bytes: &[u8]) -> Result<(), CallError> {
        self.v()?.write(h, offset, bytes, false).map_err(fail)
    }

    fn append(&mut self, h: u64, bytes: &[u8]) -> Result<(), CallError> {
        self.v()?.write(h, 0, bytes, true).map_err(fail)
    }

    fn truncate(&mut self, h: u64, size: u64) -> Result<(), CallError> {
        self.v()?.truncate(h, size).map_err(fail)
    }

    fn close(&mut self, h: u64) -> Result<(), CallError> {
        self.owners.remove(&h);
        let closed = self.v()?.close(h).map(|_| ()).map_err(fail);
        self.settled(closed)
    }

    fn unlink(&mut self, c: &Caller, path: &str) -> Result<(), CallError> {
        let (tree, writer) = self.who(c)?;
        let unlinked = self.v()?.unlink(tree, path, &writer).map_err(fail);
        self.settled(unlinked)
    }

    fn rename(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError> {
        let (tree, writer) = self.who(c)?;
        let renamed = self
            .v()?
            .rename(tree, from, to, RenameMode::Replace, &writer)
            .map_err(fail);
        self.settled(renamed)
    }

    fn end_client(&mut self, c: &Caller) -> Result<(), CallError> {
        let mine: Vec<u64> = self
            .owners
            .iter()
            .filter(|(_, o)| *o == c)
            .map(|(h, _)| *h)
            .collect();
        for h in mine {
            TreeCalls::close(self, h)?;
        }
        // Its member opens close too, each on its group's worker in a view
        // (`Sessions::unbind`): here in the order they were opened.
        let members: Vec<u64> = self
            .members
            .iter()
            .filter(|(_, o)| o.caller == *c)
            .map(|(h, _)| *h)
            .collect();
        for h in members {
            TreeCalls::close_member(self, h)?;
        }
        Ok(())
    }

    fn take_next(&mut self, t: TreeId) -> Result<Took, CallError> {
        let tree = self.names.name(t)?;
        let took = self.rec()?.take_next(tree).map_err(fail);
        Ok(match self.settled(took)? {
            tree_actor::Took::Taken => Took::Taken,
            tree_actor::Took::Waiting => Took::Waiting,
            tree_actor::Took::Empty => Took::Empty,
        })
    }

    /// Kill the volume and open it again: no stop's point is made, so the
    /// open recovers every group (named by the volume); recovery closes
    /// every open once, and every member open ends with its descriptor.
    fn crash(&mut self) -> Result<(), CallError> {
        if let Some(volume) = &self.volume {
            volume.kill();
        }
        self.turns.end();
        self.bound.clear();
        self.readers.borrow_mut().clear();
        self.sessions = None;
        self.members.clear();
        self.volume = None;
        self.owners.clear();
        self.turns = Turns::new();
        let upkeep = upkeep(&self.turns);
        let volume =
            Recording::open_with(&self.dir, &PodContext::default(), upkeep).map_err(fail)?;
        // Open never waits for history; the invariants read it after each call.
        volume.settle().map_err(fail)?;
        self.sessions = Some(Sessions::new(Arc::clone(&volume)));
        self.volume = Some(volume);
        Ok(())
    }

    fn mkdir(&mut self, c: &Caller, path: &str, meta: &Meta) -> Result<(), CallError> {
        let (tree, writer) = self.who(c)?;
        let made = self
            .v()?
            .mkdir(tree, path, attrs(meta), &writer)
            .map(drop)
            .map_err(fail);
        self.settled(made)
    }

    fn rmdir(&mut self, c: &Caller, path: &str) -> Result<(), CallError> {
        let (tree, writer) = self.who(c)?;
        let removed = self.v()?.rmdir(tree, path, &writer).map_err(fail);
        self.settled(removed)
    }

    fn set_meta(&mut self, c: &Caller, path: &str, meta: &Meta) -> Result<(), CallError> {
        let (tree, writer) = self.who(c)?;
        let set = self
            .v()?
            .set_meta(tree, path, attrs(meta), &writer)
            .map_err(fail);
        self.settled(set)
    }

    fn symlink(
        &mut self,
        c: &Caller,
        path: &str,
        target: &str,
        meta: &Meta,
    ) -> Result<(), CallError> {
        let (tree, writer) = self.who(c)?;
        let linked = self
            .v()?
            .symlink(tree, path, target, attrs(meta).owner, &writer)
            .map(drop)
            .map_err(fail);
        self.settled(linked)
    }

    fn read(&self, t: TreeId, path: &str) -> Result<Option<Vec<u8>>, CallError> {
        match self.v()?.read(self.names.name(t)?, path) {
            Ok(b) => Ok(Some(b.to_vec())),
            Err(Error::NotFound) => Ok(None),
            Err(e) => Err(fail(e)),
        }
    }

    fn paths(&self, t: TreeId) -> Result<Vec<String>, CallError> {
        let mut paths: Vec<String> = self.tracked(t)?.into_iter().map(|(p, _)| p).collect();
        paths.sort();
        Ok(paths)
    }

    /// Every entry under the root directory, walked through its listings.
    fn entries(&self, t: TreeId) -> Result<Vec<(String, Meta)>, CallError> {
        let (v, tree) = (self.v()?, self.names.name(t)?);
        let (mut out, mut dirs) = (Vec::new(), vec![String::new()]);
        while let Some(dir) = dirs.pop() {
            for child in v.children(tree, &dir, 0, usize::MAX).map_err(fail)? {
                let path = if dir.is_empty() {
                    child.name
                } else {
                    format!("{dir}/{}", child.name)
                };
                let meta = model_meta(&v.node(tree, &path).map_err(fail)?.meta);
                if meta.kind == Kind::Dir {
                    dirs.push(path.clone());
                }
                out.push((path, meta));
            }
        }
        drop(v);
        let members = self.members_among(t, out.iter().map(|(p, _)| p.as_str()))?;
        out.retain(|(p, _)| !members.contains(p));
        Ok(out)
    }
    /// `O_CREAT | O_RDWR`, as a view's create or open of a member makes it:
    /// a free name by the member call's `create`, a member there by its
    /// `opened`; a `-shm` in the untracked area, no member.
    fn open_member(&mut self, c: &Caller, path: &str) -> Result<u64, CallError> {
        let session = self.session(c)?;
        let area = Self::area(&session)?;
        let (file, handle) = match Self::half(&session, &area, path)? {
            Half::Member => {
                let mut call = session.member(MemberAt::Name(path)).map_err(fail);
                let opened = match &mut call {
                    Ok(call) if Self::in_area(&area, path)? => {
                        let handle = call.opened().map_err(fail)?;
                        File::options()
                            .read(true)
                            .write(true)
                            .open(area.path().join(path))
                            .map(|f| (f, Some(handle)))
                            .map_err(|e| io_fail("open", &e))
                    }
                    Ok(call) => {
                        let owner = attrs(&Meta::FILE).owner;
                        call.create(0o644, owner)
                            .map(|(fd, handle)| (File::from(fd), Some(handle)))
                            .map_err(fail)
                    }
                    Err(e) => Err(e.clone()),
                };
                drop(call);
                self.settled(opened)?
            }
            Half::Untracked => {
                let _writing = area.writing();
                let file = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(area.path().join(path))
                    .map_err(|e| io_fail("open", &e))?;
                (file, None)
            }
            Half::Tracked => return Err(CallError::new(format!("{path} is no group's name"))),
        };
        self.next_member += 1;
        let h = self.next_member;
        self.members.insert(
            h,
            MemberOpen {
                caller: c.clone(),
                file,
                handle,
                opened_at: path.to_owned(),
                path: Some(path.to_owned()),
            },
        );
        Ok(h)
    }

    /// `writing`, the area's `pwrite`, as a view's WRITE.
    fn member_write(&mut self, h: u64, at: u64, bytes: &[u8]) -> Result<(), CallError> {
        let session = self.session(&self.member(h)?.caller.clone())?;
        let area = Self::area(&session)?;
        self.member_call(h, |mut call, file| {
            if let Some((call, handle)) = call.as_mut() {
                call.writing(*handle, at..at + bytes.len() as u64)
                    .map_err(fail)?;
            }
            {
                let _writing = area.writing();
                file.write_all_at(bytes, at)
                    .map_err(|e| io_fail("pwrite", &e))?;
            }
            if let Some((call, handle)) = call {
                call.wrote(handle, at == 0 && bytes.first() == Some(&0))
                    .map_err(fail)?;
            }
            Ok(())
        })
    }

    /// `truncating`, the area's `ftruncate`, `truncated`, as a view's
    /// setattr with a size.
    fn member_truncate(&mut self, h: u64, len: u64) -> Result<(), CallError> {
        let session = self.session(&self.member(h)?.caller.clone())?;
        let area = Self::area(&session)?;
        self.member_call(h, |call, file| {
            let cut = |file: &File| {
                let _writing = area.writing();
                file.set_len(len).map_err(|e| io_fail("ftruncate", &e))
            };
            match call {
                Some((call, handle)) => {
                    call.truncating(handle, len).map_err(fail)?;
                    cut(file)?;
                    call.truncated(handle, len).map_err(fail)
                }
                None => cut(file),
            }
        })
    }

    /// The area's `fsync`, then `synced`; answered once every record is
    /// durable, as a view answers it.
    fn member_fsync(&mut self, h: u64) -> Result<(), CallError> {
        let session = self.session(&self.member(h)?.caller.clone())?;
        self.member_call(h, |call, file| {
            file.sync_all().map_err(|e| io_fail("fsync", &e))?;
            if let Some((call, handle)) = call {
                call.synced(handle).map_err(fail)?;
            }
            Ok(())
        })?;
        session.durable_all().map_err(fail)
    }

    /// RELEASE: `closed`, then the descriptor goes.
    fn close_member(&mut self, h: u64) -> Result<(), CallError> {
        let closed = self.member_call(h, |call, _| match call {
            Some((call, handle)) => call.closed(handle).map_err(fail),
            None => Ok(()),
        });
        self.members.remove(&h);
        closed
    }

    /// A member's unlink by its call; a `-shm`'s the area's.
    fn unlink_member(&mut self, c: &Caller, path: &str) -> Result<(), CallError> {
        let session = self.session(c)?;
        let area = Self::area(&session)?;
        let unlinked = match Self::half(&session, &area, path)? {
            Half::Member => {
                let unlinked = session
                    .member(MemberAt::Name(path))
                    .and_then(|mut call| call.unlink())
                    .map_err(fail);
                self.settled(unlinked)
            }
            Half::Untracked => {
                let _writing = area.writing();
                std::fs::remove_file(area.path().join(path)).map_err(|e| io_fail("unlink", &e))
            }
            Half::Tracked => return Err(CallError::new(format!("{path} is no group's name"))),
        };
        if unlinked.is_ok() {
            for open in self.members.values_mut() {
                if open.path.as_deref() == Some(path) {
                    open.path = None;
                }
            }
        }
        unlinked
    }

    /// The kernel's `ENOENT` for no `from`; across forms a view's `EXDEV`;
    /// between members their call; between untracked names the area's.
    fn rename_member(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError> {
        let session = self.session(c)?;
        let area = Self::area(&session)?;
        if !Self::there(&session, &area, from)? {
            return Err(refused("rename", from, libc::ENOENT));
        }
        let renamed = match (
            Self::half(&session, &area, from)?,
            Self::half(&session, &area, to)?,
        ) {
            (Half::Member, Half::Member) => {
                let renamed = session
                    .member(MemberAt::Rename { from, to })
                    .and_then(|mut call| call.rename())
                    .map_err(fail);
                self.settled(renamed)
            }
            (Half::Untracked, Half::Untracked) => {
                let _writing = area.writing();
                std::fs::rename(area.path().join(from), area.path().join(to))
                    .map_err(|e| io_fail("rename", &e))
            }
            (Half::Tracked, Half::Tracked) => {
                return Err(CallError::new(format!("{from} and {to}: no group's name")));
            }
            _ => return Err(refused("rename", from, libc::EXDEV)),
        };
        if renamed.is_ok() {
            for open in self.members.values_mut() {
                if open.path.as_deref() == Some(to) {
                    open.path = None;
                } else if open.path.as_deref() == Some(from) {
                    open.path = Some(to.to_owned());
                }
            }
        }
        renamed
    }

    /// The kernel's `ENOENT` and `EEXIST`, else a view's `EXDEV`: a member
    /// never takes a second name.
    fn link_member(&mut self, c: &Caller, from: &str, to: &str) -> Result<(), CallError> {
        let tree = match c {
            Caller::Root(_) => Caller::Root("link".to_owned()),
            Caller::Fork(f) => Caller::Fork(*f),
        };
        let session = self.session(&tree)?;
        let area = Self::area(&session)?;
        let errno = if !Self::there(&session, &area, from)? {
            libc::ENOENT
        } else if Self::there(&session, &area, to)? {
            libc::EEXIST
        } else {
            libc::EXDEV
        };
        Err(refused("link", from, errno))
    }
}

impl crate::Objects for Library {
    fn objects(&self, t: TreeId) -> Result<Vec<(String, u64)>, CallError> {
        self.tracked(t)
    }
}
