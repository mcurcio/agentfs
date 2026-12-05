//! Sessions: the history service's side of each attached client
//! (docs/library/engine.md, "Sessions"; docs/trees.md, "Clients"). Clients
//! binds a client's authority to a session, a `ClientCap` for a read-write
//! client or its tree for a read-only one; a view reaches its tree only
//! through its session, so its calls name no tree and no writer (C5), a
//! read-only session cannot write (C3) and a session reaches only its own
//! client's opens (the labels are docs/library/domains.md's).
//!
//! Lock order: the tree actor's lock, then the bindings'.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use agentfs_contracts::clients::{FileOwner, SessionId};
use agentfs_contracts::forms::Serving;
use agentfs_contracts::pod::WriterAt;
use agentfs_contracts::ports::{SessionAuthority, SessionBinder};

use crate::tree_actor::{
    ActorGuard, Closing, DirEntry, Error, FileMap, Node, OpenContent, PathStep, RecordNo,
    Recording, RenameMode, SavePending, Saved, SetTime, Then, TreeActor, UntrackedArea,
    WriteOpenStart,
};
use agentfs_contracts::TreeId;
use agentfs_contracts::meta::Attrs;
use agentfs_rules::{NewKind, PathFacts, Placement};

type Result<T> = std::result::Result<T, Error>;

/// Every session of one served volume, and what each may do. Cheap to
/// clone: every clone shares the bindings.
#[derive(Clone)]
pub struct Sessions {
    recording: Arc<Recording>,
    bound: Arc<Mutex<BTreeMap<SessionId, SessionAuthority>>>,
    next: Arc<AtomicU64>,
}

impl Sessions {
    pub fn new(recording: Arc<Recording>) -> Self {
        Self {
            recording,
            bound: Arc::default(),
            next: Arc::new(AtomicU64::new(1)),
        }
    }

    /// The volume served: what the take worker and the view host's metrics read.
    pub fn recording(&self) -> &Arc<Recording> {
        &self.recording
    }

    /// A new session's number, unique per process run. It may do nothing
    /// until Clients binds it.
    pub fn open(&self) -> SessionId {
        SessionId(self.next.fetch_add(1, Ordering::Relaxed))
    }

    /// The session, while it is bound.
    pub fn session(&self, id: SessionId) -> Option<TreeSession> {
        let tree = match self.bindings().get(&id)? {
            SessionAuthority::Write(cap) => cap.tree(),
            SessionAuthority::Read(tree) => *tree,
        };
        Some(TreeSession {
            sessions: self.clone(),
            id,
            tree,
        })
    }

    fn bindings(&self) -> MutexGuard<'_, BTreeMap<SessionId, SessionAuthority>> {
        self.bound.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SessionBinder for Sessions {
    fn bind(&mut self, session: SessionId, authority: SessionAuthority) {
        self.bindings().insert(session, authority);
    }

    /// Under the actor's lock the binding goes and every open of its writer
    /// closes as a save. No program waits on a client's death, so nothing
    /// waits for the disk here: the saves' records are durable at the next
    /// fsync, builder batch or shutdown (docs/trees.md, "Recording and
    /// durability"). A failure is logged: an unsaved close stays pending,
    /// saved at its tree's next step or at restart. Then, unlocked, each of
    /// its member write-opens is closed by a job on its group's worker,
    /// which makes the group's point when it was the last.
    fn unbind(&mut self, session: SessionId) {
        let actor = self.recording.actor();
        let authority = self.bindings().remove(&session);
        let Some(SessionAuthority::Write(cap)) = authority else {
            return;
        };
        let mut actor = match actor {
            Ok(actor) => actor,
            Err(e) => {
                eprintln!("tree SaveFailed: client {}'s opens: {e}", cap.client());
                return;
            }
        };
        #[expect(clippy::disallowed_methods, reason = "the session's own unbind")]
        let closed = actor.close_writer(cap.tree(), &cap.writes_as().writer);
        drop(actor);
        if let Err(e) = closed {
            eprintln!("tree SaveFailed: client {}'s opens: {e}", cap.client());
        }
        self.recording.end_member_opens(cap.tree(), cap.writes_as());
    }
}

/// One bound session: a view's way to its tree.
#[derive(Clone)]
pub struct TreeSession {
    sessions: Sessions,
    id: SessionId,
    tree: TreeId,
}

impl TreeSession {
    pub fn tree(&self) -> TreeId {
        self.tree
    }

    /// The actor, locked, with this session's binding read under the lock:
    /// after `unbind`, its writes answer [`Error::ReadOnly`].
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped.
    pub fn lock(&self) -> Result<SessionGuard<'_>> {
        self.lock_retrying(None)
    }

    /// [`TreeSession::lock`] for the retry of a call `refused` was given
    /// ([`SessionGuard::unlink`] and the other refused calls): the guard
    /// refuses a call again only for a save begun before that first
    /// refusal, so a save begun after it never keeps the call waiting.
    /// None is a first call's guard, [`TreeSession::lock`].
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped.
    pub fn lock_retrying(&self, refused: Option<SavePending>) -> Result<SessionGuard<'_>> {
        let actor = self.sessions.recording.actor()?;
        let writes_as = self.writes_as();
        Ok(SessionGuard {
            actor,
            tree: self.tree,
            writes_as,
            retrying: refused.map(|r| r.before()),
        })
    }

    /// The session's writer, read from its binding: none once unbound or
    /// for a read-only session.
    fn writes_as(&self) -> Option<WriterAt> {
        match self.sessions.bindings().get(&self.id) {
            Some(SessionAuthority::Write(cap)) => Some(cap.writes_as().clone()),
            _ => None,
        }
    }

    /// RELEASE of this session's open `handle` ([`Recording::close_with`]):
    /// checked as the session's own under the lock, decided with the lock
    /// released, so the volume's other views go on meanwhile. Saved before
    /// it returns.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for an open that is not this session's; as
    /// [`TreeActor::close`]. Unbound, [`Saved::Unchanged`], as
    /// [`TreeSession::start_close`].
    pub fn close(&self, handle: u64) -> Result<Saved> {
        let ended = Cell::new(false);
        let saved = self
            .sessions
            .recording
            .close_with(handle, |actor| self.own_or_ended(actor, handle, &ended));
        match saved {
            Err(Error::NotFound) if ended.get() => Ok(Saved::Unchanged),
            saved => saved,
        }
    }

    /// RELEASE's first half for this session's open `handle`
    /// ([`Recording::start_close_with`]): checked as the session's own under
    /// the lock; a [`Closing::Decide`] goes to the view's save worker. The
    /// view answers the kernel on return.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for an open that is not this session's; as
    /// [`Recording::start_close_with`]. Once the session is unbound, its
    /// client's end has closed every open of it as a save
    /// ([`Sessions::unbind`]): a RELEASE the kernel sends after that (as
    /// at a mount's stop) has nothing to save, and answers
    /// [`Saved::Unchanged`].
    pub fn start_close(&self, handle: u64) -> Result<Closing> {
        let ended = Cell::new(false);
        let begun = self
            .sessions
            .recording
            .start_close_with(handle, |actor| self.own_or_ended(actor, handle, &ended));
        match begun {
            Err(Error::NotFound) if ended.get() => Ok(Closing::Saved(Saved::Unchanged)),
            begun => begun,
        }
    }

    /// `handle` checked as this session's open under the actor's lock;
    /// `ended` set when the session is unbound, whose end closed its opens.
    fn own_or_ended(&self, actor: &TreeActor, handle: u64, ended: &Cell<bool>) -> Result<()> {
        if !self.sessions.bindings().contains_key(&self.id) {
            ended.set(true);
            return Err(Error::NotFound);
        }
        own(actor, self.tree, self.writes_as().as_ref(), handle)
    }

    /// Runs `then`, the retry of a refused path call, once every save of
    /// `pending`'s file begun before the refusal has landed or failed
    /// ([`Recording::when_saved_then`]); the retry takes its guard with
    /// [`TreeSession::lock_retrying`].
    pub fn when_saved_then(&self, pending: SavePending, then: Then) {
        self.sessions.recording.when_saved_then(pending, then);
    }

    /// The operator's rules ([`Recording::rules`]).
    pub fn rules(&self) -> &Arc<agentfs_rules::RuleSet> {
        self.sessions.recording.rules()
    }

    /// This session's tree's untracked area ([`Recording::untracked_area`]):
    /// a view reaches no other tree's.
    ///
    /// # Errors
    ///
    /// As [`Recording::untracked_area`].
    pub fn untracked_area(&self) -> Result<UntrackedArea> {
        self.sessions.recording.untracked_area(self.tree)
    }

    /// This tree's lag gate ([`Recording::admit_then`]).
    pub fn admit_then(&self, then: Then) {
        self.sessions.recording.admit_then(self.tree, then);
    }

    /// An open's records made durable ([`Recording::durable_then`]).
    pub fn durable_then(&self, handle: u64, then: Then) {
        self.sessions.recording.durable_then(handle, then);
    }

    /// Every record made durable ([`Recording::durable_all_then`]).
    pub fn durable_all_then(&self, then: Then) {
        self.sessions.recording.durable_all_then(then);
    }

    /// FLUSH of an open ([`Recording::flush`]): answered without a wait for
    /// the disk.
    ///
    /// # Errors
    ///
    /// As [`Recording::flush`].
    pub fn flush(&self, handle: u64) -> Result<()> {
        self.sessions.recording.flush(handle)
    }

    /// Every record so far made durable, blocking the caller, never under
    /// the actor's lock ([`Recording::durable_all`]): what a move from the
    /// untracked area into the tree waits for before it unlinks the area's
    /// file.
    ///
    /// # Errors
    ///
    /// A failed fsync (the actor stops).
    pub fn durable_all(&self) -> Result<()> {
        self.sessions.recording.durable_all()
    }
}

/// Where a member call acts: one name, or a rename's two (docs/trees.md,
/// "Members and points").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberAt<'p> {
    Name(&'p str),
    Rename { from: &'p str, to: &'p str },
}

/// A [`MemberAt`] the job queued on a group's worker carries.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OwnedAt {
    Name(String),
    Rename { from: String, to: String },
}

impl OwnedAt {
    fn of(at: MemberAt<'_>) -> Self {
        match at {
            MemberAt::Name(path) => Self::Name(path.to_owned()),
            MemberAt::Rename { from, to } => Self::Rename {
                from: from.to_owned(),
                to: to.to_owned(),
            },
        }
    }

    fn at(&self) -> MemberAt<'_> {
        match self {
            Self::Name(path) => MemberAt::Name(path),
            Self::Rename { from, to } => MemberAt::Rename { from, to },
        }
    }
}

/// A member call queued on its group's worker ([`TreeSession::member_then`]):
/// run once, there, with the call held or the error that refused it.
pub type MemberJob = Box<dyn for<'c> FnOnce(Result<MemberCall<'c>>) + Send + 'static>;

/// One member call: its groups' gates held from before its first report to
/// after its file operation and any point it makes (docs/trees.md,
/// "Members and points"). Its creates, unlinks and renames are the
/// untracked area's, made here between the reports in their fixed order;
/// the view does a write, a truncate or an fsync on its own descriptor
/// between `writing` and the report after, never with the actor locked.
/// Only the group's own calls wait meanwhile.
pub struct MemberCall<'a> {
    session: &'a TreeSession,
    held: Vec<crate::tree_actor::GroupHeld<'a>>,
    at: OwnedAt,
}

impl TreeSession {
    /// Holds `at`'s groups for one call: their gates in key order, then
    /// each group's own lag. The library's direct call; a view queues its
    /// calls on the group's worker ([`TreeSession::member_then`]).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group, or of a group not
    /// adoptable; [`Error::Stopped`].
    pub fn member(&self, at: MemberAt<'_>) -> Result<MemberCall<'_>> {
        let held = self.sessions.recording.hold_member(self.tree, at)?;
        Ok(MemberCall {
            session: self,
            held,
            at: OwnedAt::of(at),
        })
    }

    /// Queues a member call at `at` on its group's worker (the first in
    /// key order of a rename's two), behind the group's earlier calls.
    /// `Ok`: `job` runs once, on that worker, never inline, with the call
    /// held ([`TreeSession::member`]) or its error. `Err`: `job` is
    /// dropped unrun and the caller answers.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group or of a group not
    /// adoptable; [`Error::Stopped`].
    pub fn member_then(&self, at: MemberAt<'_>, job: MemberJob) -> Result<()> {
        let recording = &self.sessions.recording;
        let group = recording.member_worker(self.tree, at)?;
        let session = self.clone();
        let at = OwnedAt::of(at);
        recording.submit_member(
            self.tree,
            &group,
            Box::new(move || job(session.member(at.at()))),
        )
    }
}

impl MemberCall<'_> {
    fn writer(&self) -> Result<WriterAt> {
        self.session.writes_as().ok_or(Error::ReadOnly)
    }

    fn recording(&self) -> &Recording {
        &self.session.sessions.recording
    }

    /// The call's one name: [`Error::Invalid`] for a rename's.
    fn name(&self) -> Result<&str> {
        match &self.at {
            OwnedAt::Name(path) => Ok(path),
            OwnedAt::Rename { .. } => Err(Error::Invalid),
        }
    }

    /// A free name, made in this order (fixed here): the group's record
    /// durable when this file adopts it; a write of `0..0` asked (another
    /// writer's change makes its point first; an empty member is pointed);
    /// the area's file (`O_CREAT | O_EXCL | O_RDWR`, `mode`, `owner`); its
    /// write-open's handle, which the open's calls report.
    ///
    /// # Errors
    ///
    /// [`Error::Exists`] for a taken name; [`Error::Invalid`] for a group
    /// not adoptable or a rename's call; [`Error::ReadOnly`]; a point's or
    /// the area's failure.
    pub fn create(&mut self, mode: u32, owner: FileOwner) -> Result<(OwnedFd, u64)> {
        let by = self.writer()?;
        let path = self.name()?.to_owned();
        self.recording()
            .member_create(&self.held, self.session.tree, &path, by, (mode, owner))
    }

    /// A write-open of the existing member by this session's client: its
    /// handle, which the open's calls report.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] for a read-only session; [`Error::Invalid`] for
    /// a rename's call.
    pub fn opened(&mut self) -> Result<u64> {
        let by = self.writer()?;
        let path = self.name()?.to_owned();
        self.recording()
            .member_open(&self.held, self.session.tree, &path, by)
    }

    /// Before a write of `range` through open `handle`: a point of the
    /// group as it was may be copied first.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such open; a point's failure (EIO).
    pub fn writing(&mut self, handle: u64, range: std::ops::Range<u64>) -> Result<()> {
        self.recording().member_writing(&self.held, handle, range)
    }

    /// After the bytes of a write through `handle` took effect:
    /// `zeroes_first` when it began at offset 0 and its first byte is zero
    /// (a `-journal`'s header zeroed while in use is its transaction's
    /// commit, a point after the write). Every write reports it.
    ///
    /// # Errors
    ///
    /// As [`MemberCall::writing`].
    pub fn wrote(&mut self, handle: u64, zeroes_first: bool) -> Result<()> {
        self.recording()
            .member_wrote(&self.held, handle, zeroes_first)
    }

    /// Before a cut or extension of the member to `to` through `handle`.
    ///
    /// # Errors
    ///
    /// As [`MemberCall::writing`].
    pub fn truncating(&mut self, handle: u64, to: u64) -> Result<()> {
        self.recording().member_truncating(&self.held, handle, to)
    }

    /// After the member was cut or extended to `to` through `handle`.
    ///
    /// # Errors
    ///
    /// As [`MemberCall::writing`].
    pub fn truncated(&mut self, handle: u64, to: u64) -> Result<()> {
        self.recording().member_truncated(&self.held, handle, to)
    }

    /// After the member's file was synced through `handle`: a point due is
    /// appended. No wait for the disk: the caller answers the fsync once
    /// every record is durable ([`TreeSession::durable_all_then`]).
    ///
    /// # Errors
    ///
    /// As [`MemberCall::writing`].
    pub fn synced(&mut self, handle: u64) -> Result<()> {
        self.recording().member_synced(&self.held, handle)
    }

    /// RELEASE of `handle`: `closed` of the file it opened; the group's
    /// last write-open makes a point.
    ///
    /// # Errors
    ///
    /// As [`MemberCall::writing`].
    pub fn closed(&mut self, handle: u64) -> Result<()> {
        self.recording().member_closed(&self.held, handle)
    }

    /// The area's unlink of the call's name, then its report (a point if
    /// due).
    ///
    /// # Errors
    ///
    /// The unlink's failure; [`Error::ReadOnly`]; [`Error::Invalid`] for a
    /// rename's call; a point's failure.
    pub fn unlink(&mut self) -> Result<()> {
        let by = self.writer()?;
        let path = self.name()?.to_owned();
        self.recording()
            .member_unlink(&self.held, self.session.tree, &path, &by)
    }

    /// The call's rename: `to`'s group adopted first when this adopts it,
    /// the area's rename, then its report (a point in each group it leaves
    /// or joins).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name's call or a group not adoptable; the
    /// rename's failure; [`Error::ReadOnly`]; a point's failure.
    pub fn rename(&mut self) -> Result<()> {
        let by = self.writer()?;
        let OwnedAt::Rename { from, to } = self.at.clone() else {
            return Err(Error::Invalid);
        };
        self.recording()
            .member_rename(&self.held, self.session.tree, (&from, &to), &by)
    }
}

/// `handle` is an open of `tree` by the writer `writes_as`.
fn own(actor: &TreeActor, tree: TreeId, writes_as: Option<&WriterAt>, handle: u64) -> Result<()> {
    let (of, writer) = actor.open_by(handle)?;
    match writes_as {
        Some(by) if of == tree && *writer == by.writer => Ok(()),
        _ => Err(Error::NotFound),
    }
}

/// The actor locked for one session: [`TreeActor`]'s calls of the same name,
/// with the session's tree and writer. The lock is [`Recording::actor`]'s
/// guard, measured as every hold is. Two calls may release it inside them
/// and take it again, to fold the client's pending saves:
/// [`SessionGuard::open_map`] and [`SessionGuard::write_open`].
pub struct SessionGuard<'a> {
    actor: ActorGuard<'a>,
    tree: TreeId,
    writes_as: Option<WriterAt>,
    /// A retried call's first refusal's record
    /// ([`TreeSession::lock_retrying`]): only a save begun before it
    /// refuses the call again.
    retrying: Option<RecordNo>,
}

impl SessionGuard<'_> {
    /// The session's writer; none for a read-only or unbound session.
    fn writer(&self) -> Result<&WriterAt> {
        self.writes_as.as_ref().ok_or(Error::ReadOnly)
    }

    /// `handle` is an open of this session's tree and writer.
    fn own(&self, handle: u64) -> Result<()> {
        own(&self.actor, self.tree, self.writes_as.as_ref(), handle)
    }

    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        self.actor.read(self.tree, path)
    }

    pub fn file_map(&self, path: &str) -> Result<FileMap> {
        self.actor.file_map(self.tree, path)
    }

    /// What an open of `path` by this session's client reads: the file as
    /// its client's pending saves leave it, else its saved map. Another
    /// client's pending save is not shown (close-to-open, ledger R1.1, for
    /// the file's own client). O(1) when one pending save whose base did
    /// not move and no page write is the file's; else the fold of its
    /// client's pending saves on the saved map, in close order
    /// (`TreeActor::open_content`).
    ///
    /// **The lock may be released inside.** A fold runs with the actor's
    /// lock released (`ActorGuard::unlocked`): the content is as of the
    /// hold that took its snapshot, and whatever the caller read through
    /// the guard before may have moved by the time this returns.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::file_map`]; a failed fold; [`Error::Stopped`] when
    /// the actor stopped while the fold ran.
    pub fn open_map(&mut self, path: &str) -> Result<FileMap> {
        let Some(by) = &self.writes_as else {
            return self.actor.file_map(self.tree, path);
        };
        match self.actor.open_content(self.tree, path, by)? {
            OpenContent::Ready(map) => Ok(map),
            OpenContent::Fold(fold) => self.actor.unlocked(|| fold.fold())?,
        }
    }

    pub fn file_len(&self, path: &str) -> Result<u64> {
        self.actor.file_len(self.tree, path)
    }

    /// The tracked entry at `path`; a member's name answers
    /// [`Error::NotFound`]: its file is the untracked area's
    /// ([`SessionGuard::is_member`]).
    pub fn node(&self, path: &str) -> Result<Node> {
        let node = self.actor.node(self.tree, path)?;
        if node
            .number
            .is_some_and(|object| self.actor.is_member_object(self.tree, object))
        {
            return Err(Error::NotFound);
        }
        Ok(node)
    }

    /// Whether a call at `path` is a member's (docs/trees.md, "Members and
    /// points"): a name of an adopted group, present or free, or a free
    /// name of a group a file there would adopt, in a directory of the
    /// tree. `false` for any other name, a name of a group not adoptable
    /// among them (its names stay untracked).
    pub fn is_member(&self, path: &str) -> bool {
        self.actor.is_member_name(self.tree, path)
    }

    /// Where `path`'s bytes are served: its tracked entry's form when the
    /// tree has one, else Rules' placement of a new `kind` (`Tracked(f)`:
    /// `agentfs_forms::serving(&f)`; `Untracked(_)`: [`Serving::Untracked`]).
    /// The views route a call by this answer alone: they never ask Rules
    /// or see a form (docs/library/forms.md).
    pub fn serving(&self, path: &str, kind: NewKind, facts: PathFacts) -> Serving {
        let form = match self.actor.form_at(self.tree, path) {
            Some(form) => form,
            None => match self.actor.rules().place(path, kind, facts) {
                Placement::Tracked(form) => form,
                Placement::Untracked(_) => return Serving::Untracked,
            },
        };
        agentfs_forms::serving(&form)
    }

    /// As [`TreeActor::node_at`]; a member's number answers
    /// [`Error::NotFound`].
    pub fn node_at(&self, number: u64) -> Result<(&str, Node)> {
        if self.actor.is_member_object(self.tree, number) {
            return Err(Error::NotFound);
        }
        self.actor.node_at(self.tree, number)
    }

    pub fn open_node(&self, object: u64) -> Result<Node> {
        self.actor.open_node(self.tree, object)
    }

    /// As [`TreeActor::children`], without members: their names are the
    /// untracked area's.
    pub fn children(&self, dir: &str, skip: usize, count: usize) -> Result<Vec<DirEntry>> {
        self.actor.listed_children(self.tree, dir, skip, count)
    }

    pub fn readlink(&self, path: &str) -> Result<Vec<u8>> {
        self.actor.readlink(self.tree, path)
    }

    pub fn mkdir(&mut self, path: &str, attrs: Attrs) -> Result<u64> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor.mkdir(self.tree, path, attrs, by)
    }

    pub fn rmdir(&mut self, path: &str) -> Result<()> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor.rmdir(self.tree, path, by)
    }

    pub fn symlink(&mut self, path: &str, target: &str, owner: FileOwner) -> Result<u64> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor.symlink(self.tree, path, target, owner, by)
    }

    pub fn set_meta(&mut self, path: &str, attrs: Attrs) -> Result<()> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor.set_meta(self.tree, path, attrs, by)
    }

    /// `utimensat(2)` ([`TreeActor::set_times`]): refused with nothing done
    /// while the file at `path` has a pending save, whose landing sets the
    /// modification time; so a time set after a close is not undone by
    /// that close's later landing.
    pub fn set_times(
        &mut self,
        path: &str,
        atime: Option<SetTime>,
        mtime: Option<SetTime>,
    ) -> Result<PathStep<()>> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        if let Some(pending) = self.actor.pending_save(self.tree, path, self.retrying) {
            return Ok(PathStep::WaitFor(pending));
        }
        self.actor
            .set_times(self.tree, path, atime, mtime, by)
            .map(PathStep::Done)
    }

    /// The pending save of the file at `path`, if it has one in flight:
    /// what a call that reads the file's content for another place (a move
    /// out of the tree) waits for first. Any such save, a retry's too: the
    /// copy must carry every save answered before it, and a save begun
    /// after the first refusal that landed on the tree's file once its
    /// name was gone would be lost.
    pub fn pending_save(&self, path: &str) -> Option<SavePending> {
        self.actor.pending_save(self.tree, path, None)
    }

    pub fn object_at(&self, path: &str) -> Result<u64> {
        self.actor.object_at(self.tree, path)
    }

    pub fn path_of(&self, object: u64) -> Result<&str> {
        self.actor.path_of(self.tree, object)
    }

    pub fn is_anonymous(&self, object: u64) -> Result<bool> {
        self.actor.is_anonymous(self.tree, object)
    }

    pub fn inode_size(&self, object: u64) -> Option<u64> {
        self.actor.inode_size(self.tree, object)
    }

    pub fn page_fill(&mut self, object: u64, offset: u64, size: u32) -> Result<Vec<u8>> {
        self.actor.page_fill(self.tree, object, offset, size)
    }

    /// A write-open of `path` ([`TreeActor::write_open`]): its view starts
    /// from the file as this client's pending saves leave it.
    ///
    /// **The lock may be released inside.** When those saves need a fold,
    /// the open is recorded in one hold, the fold runs with the actor's lock
    /// released (`ActorGuard::unlocked`), and the view is set in a second
    /// hold, with every page write of the file made meanwhile on it
    /// (`TreeActor::write_open_view`). Whatever the caller read through the
    /// guard before may have moved by the time this returns.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::write_open`]; a failed fold closes the open and is
    /// the answer; [`Error::NotFound`] when the client ended while the fold
    /// ran; [`Error::Stopped`].
    pub fn write_open(&mut self, path: &str, create: Option<Attrs>) -> Result<u64> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        match self.actor.write_open_begin(self.tree, path, by, create)? {
            WriteOpenStart::Ready(handle) => Ok(handle),
            WriteOpenStart::Fold { handle, fold } => {
                let folded = self.actor.unlocked(|| fold.fold())?;
                self.actor.write_open_folded(handle, folded)
            }
        }
    }

    pub fn write_open_truncating(&mut self, path: &str, create: Option<Attrs>) -> Result<u64> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor
            .write_open_truncating(self.tree, path, by, create)
    }

    pub fn anonymous_open(&mut self, attrs: Attrs) -> Result<u64> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor.anonymous_open(self.tree, by, attrs)
    }

    pub fn first_link(&mut self, object: u64, path: &str) -> Result<()> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        self.actor.first_link(self.tree, object, path, by)
    }

    /// `rename(2)` ([`TreeActor::rename`]): refused with nothing done while
    /// `to` names a file with a pending save (the rename would replace
    /// it); a pending save of `from` follows its file to `to`.
    pub fn rename(&mut self, from: &str, to: &str, mode: RenameMode) -> Result<PathStep<()>> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        if let Some(pending) = self.actor.pending_save(self.tree, to, self.retrying) {
            return Ok(PathStep::WaitFor(pending));
        }
        self.actor
            .rename(self.tree, from, to, mode, by)
            .map(PathStep::Done)
    }

    /// A whole-file replace of `path` with the `len` bytes of `src`
    /// ([`TreeActor::replace_file`]): refused with nothing done, `src`
    /// unread, while `path` names a file with a pending save.
    pub fn replace_file(
        &mut self,
        path: &str,
        attrs: Attrs,
        src: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<PathStep<Saved>> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        if let Some(pending) = self.actor.pending_save(self.tree, path, self.retrying) {
            return Ok(PathStep::WaitFor(pending));
        }
        self.actor
            .replace_file(self.tree, path, attrs, src, len, by)
            .map(PathStep::Done)
    }

    /// An integrator's change, `plan`, as one Apply step of this session's
    /// client (docs/trees.md, "The Apply step"): every entry written, one journal record and
    /// one commit authored as `source` says (`Agentfs-Source`), or nothing
    /// ([`Applied::Unchanged`]) when every entry is already as the plan
    /// writes it. Refused with nothing done while a path it writes names a
    /// file with a pending save ([`PathStep::WaitFor`]), as
    /// [`SessionGuard::replace_file`].
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`] for a session with no writer; [`Error::Invalid`]
    /// for an entry the tree refuses (a file over a directory the plan does
    /// not remove); [`Error::Busy`] for a group with a member write-open; [`Error::Untracked`]; a failed
    /// read of a blob or a failed record, which change nothing.
    pub fn apply(
        &mut self,
        plan: &crate::tree_actor::ApplyPlan,
        source: &agentfs_contracts::apply::Source,
    ) -> Result<PathStep<crate::tree_actor::Applied>> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        for entry in plan.entries() {
            if let Some(pending) =
                self.actor
                    .pending_save(self.tree, entry.path().as_str(), self.retrying)
            {
                return Ok(PathStep::WaitFor(pending));
            }
        }
        self.actor
            .apply_plan(self.tree, plan, source, by)
            .map(PathStep::Done)
    }

    /// A path `truncate(2)` of `path` to `size`: an open, its truncate and
    /// its close in this one hold ([`TreeActor::write_open_to_truncate`],
    /// [`TreeActor::truncate`], [`TreeActor::close`]), refused with nothing
    /// done while the file has a pending save. No fold of the client's
    /// pending saves is read: the close replays the truncate on the saved
    /// head, after them.
    ///
    /// # Errors
    ///
    /// [`Error::ReadOnly`]; as the three calls it makes.
    pub fn truncate_path(&mut self, path: &str, size: u64) -> Result<PathStep<()>> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        if let Some(pending) = self.actor.pending_save(self.tree, path, self.retrying) {
            return Ok(PathStep::WaitFor(pending));
        }
        let handle = self
            .actor
            .write_open_to_truncate(self.tree, path, by, None)?;
        let truncated = self.actor.truncate(handle, size);
        self.actor.close(handle)?;
        truncated.map(PathStep::Done)
    }

    /// `unlink(2)` ([`TreeActor::unlink`]): refused with nothing done while
    /// the file at `path` has a pending save, so history keeps the save,
    /// then the delete (the owner, 2026-11-23: the delete waits).
    pub fn unlink(&mut self, path: &str) -> Result<PathStep<()>> {
        let by = self.writes_as.as_ref().ok_or(Error::ReadOnly)?;
        if let Some(pending) = self.actor.pending_save(self.tree, path, self.retrying) {
            return Ok(PathStep::WaitFor(pending));
        }
        self.actor.unlink(self.tree, path, by).map(PathStep::Done)
    }

    pub fn open_object(&self, handle: u64) -> Result<u64> {
        self.own(handle)?;
        self.actor.open_object(handle)
    }

    pub fn read_open(&self, handle: u64) -> Result<&FileMap> {
        self.own(handle)?;
        self.actor.read_open(handle)
    }

    pub fn write(&mut self, handle: u64, offset: u64, bytes: &[u8], append: bool) -> Result<()> {
        self.own(handle)?;
        self.actor.write(handle, offset, bytes, append)
    }

    pub fn truncate(&mut self, handle: u64, size: u64) -> Result<()> {
        self.own(handle)?;
        self.actor.truncate(handle, size)
    }

    pub fn page_writeback(&mut self, handle: u64, offset: u64, bytes: &[u8]) -> Result<()> {
        self.own(handle)?;
        self.actor.page_writeback(handle, offset, bytes)
    }

    pub fn close(&mut self, handle: u64) -> Result<Saved> {
        self.own(handle)?;
        self.actor.close(handle)
    }

    /// Whether the session may write: a writer is bound.
    pub fn writable(&self) -> bool {
        self.writer().is_ok()
    }
}
