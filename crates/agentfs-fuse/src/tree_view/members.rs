//! A view's member calls (docs/trees.md, "Members and points"): every call
//! that changes a database group's member or may make its point (a create,
//! a write-open, a write, a sized setattr, an fsync, a RELEASE, an unlink, a
//! rename of two members) runs on its group's worker
//! (`TreeSession::member_then`), in arrival order, and answers the kernel
//! from there, so the view's own thread never waits on a group. Reads,
//! lookups, listings, a read-only open, FLUSH and a setattr without a size
//! stay on the view's thread. A member's bytes are its untracked area
//! file's, read and written through the area's descriptor; an fsync's
//! report does not wait for the disk, and the call answers once every
//! record is durable (`durable_all_then`). The view's end waits for every
//! member call it queued ([`MemberJobs`]).

use std::sync::{Arc, Condvar, Mutex, PoisonError};

use agentfs_contracts::clients::FileOwner;
use agentfs_engine::session::{MemberAt, MemberCall};
use agentfs_engine::tree_actor::Error;
use fuser::{Errno, FileAttr, INodeNo, WriteFlags};

use super::{AreaOpen, AttrChanges, Open, Result, View, errno, sync_flags, untracked};

/// What a member call's job answers: at once, or once every record is
/// durable (an fsync, an `O_SYNC` write).
enum Answer<T> {
    Now(T),
    Durable(T),
}

/// The member calls one view queued and has not finished: the view's end
/// waits until none is left, as it drains its save worker.
#[derive(Default)]
pub(super) struct MemberJobs {
    queued: Mutex<usize>,
    idle: Condvar,
    /// Tests: told how many calls a wait waits for, each time it blocks.
    #[cfg(test)]
    pub(super) blocking: Mutex<Option<std::sync::mpsc::Sender<usize>>>,
}

/// One queued member call; dropped when its job has run, or when its job
/// was dropped unrun.
struct Ticket(Arc<MemberJobs>);

impl MemberJobs {
    fn ticket(self: &Arc<Self>) -> Ticket {
        *self.queued.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Ticket(Arc::clone(self))
    }

    /// Returns once every member call queued so far has run: what the
    /// view's thread calls after its session ends and before
    /// `HostEvent::ViewEnded`.
    pub(super) fn wait(&self) {
        let mut queued = self.queued.lock().unwrap_or_else(PoisonError::into_inner);
        while *queued > 0 {
            #[cfg(test)]
            if let Some(tell) = &*self.blocking.lock().unwrap_or_else(PoisonError::into_inner) {
                let _ = tell.send(*queued);
            }
            queued = self
                .idle
                .wait(queued)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut queued = self.0.queued.lock().unwrap_or_else(PoisonError::into_inner);
        *queued -= 1;
        if *queued == 0 {
            self.0.idle.notify_all();
        }
    }
}

/// An answer that either the job or, when the job is refused unrun, the
/// view's thread gives: whichever takes it first.
type Slot<F> = Arc<Mutex<Option<F>>>;

fn take<F>(slot: &Slot<F>) -> Option<F> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// The open flags of a member's write-open on the area: its access mode
/// (read and write for an `O_TRUNC` asked read-only), its sync flags; never
/// `O_TRUNC` (the call reports the cut) or `O_APPEND` (the view's own).
fn write_open_flags(flags: i32) -> i32 {
    let access = match flags & libc::O_ACCMODE {
        libc::O_RDONLY => libc::O_RDWR,
        access => access,
    };
    access | (flags & (libc::O_SYNC | libc::O_DSYNC))
}

impl View {
    /// Queues `run` on the group of `at` (`TreeSession::member_then`):
    /// `then` gets its answer there, or, when the call is refused unrun,
    /// its error on this thread (`EINVAL` for a name of no group or of a
    /// group not adoptable, `EIO` once stopped).
    fn member_call<T, F, R>(&self, at: MemberAt<'_>, then: F, run: R)
    where
        T: Send + 'static,
        F: FnOnce(Result<T>) + Send + 'static,
        R: for<'c> FnOnce(&View, MemberCall<'c>) -> Result<Answer<T>> + Send + 'static,
    {
        let then: Slot<F> = Arc::new(Mutex::new(Some(then)));
        let answer = Arc::clone(&then);
        let view = self.clone();
        let ticket = self.members.ticket();
        let job = move |call: std::result::Result<MemberCall<'_>, Error>| {
            let _ticket = ticket;
            let Some(then) = take(&answer) else {
                return;
            };
            // The call is dropped (its gates released) before a durability
            // wait is queued.
            match call.map_err(errno).and_then(|call| run(&view, call)) {
                Ok(Answer::Now(value)) => then(Ok(value)),
                Ok(Answer::Durable(value)) => {
                    view.session.durable_all_then(Box::new(move |durable| {
                        then(durable.map(|()| value).map_err(errno))
                    }))
                }
                Err(e) => then(Err(e)),
            }
        };
        if let Err(e) = self.session.member_then(at, Box::new(job))
            && let Some(then) = take(&then)
        {
            then(Err(errno(e)));
        }
    }

    /// The name a member open's calls are queued by: its inode's current
    /// path (a rename moves it), else the name it was opened at (an unlink
    /// while open forgets the inode's path).
    fn member_name(&self, ino: INodeNo, opened_at: &str) -> String {
        self.untracked
            .path(ino)
            .unwrap_or_else(|_| opened_at.to_owned())
    }

    /// Keeps a member's write-open: its area descriptor and the engine's
    /// handle. Never called with a member call's report under way.
    fn keep_member(
        &self,
        fd: std::os::fd::OwnedFd,
        name: &str,
        handle: u64,
        flags: i32,
    ) -> Result<u64> {
        let mut handles = self.handles()?;
        let fh = handles.next;
        handles.next += 1;
        handles.entries.insert(
            fh,
            Open::Member {
                area: AreaOpen {
                    fd: Arc::new(fd),
                    append: flags & libc::O_APPEND != 0,
                    moved: false,
                },
                handle,
                sync: sync_flags(flags),
                name: name.to_owned(),
            },
        );
        Ok(fh)
    }

    /// A write-open of the existing member `path` in `call`: `opened`, the
    /// area's descriptor, and for `O_TRUNC` the cut reported around it. A
    /// failure after `opened` closes the open again.
    fn member_opened(&self, call: &mut MemberCall<'_>, path: &str, flags: i32) -> Result<u64> {
        let handle = call.opened().map_err(errno)?;
        let opened = (|| {
            let fd = self.untracked.open(path, write_open_flags(flags))?;
            if flags & libc::O_TRUNC != 0 {
                call.truncating(handle, 0).map_err(errno)?;
                let _writing = self.untracked.writing();
                rustix::fs::ftruncate(&fd, 0).map_err(untracked::io)?;
                call.truncated(handle, 0).map_err(errno)?;
            }
            Ok(fd)
        })();
        match opened {
            Ok(fd) => self.keep_member(fd, path, handle, flags),
            Err(e) => {
                if let Err(closed) = call.closed(handle) {
                    eprintln!(
                        "tree PointFailed: tree={} open={handle}: {closed}",
                        self.session.tree()
                    );
                }
                Err(e)
            }
        }
    }

    /// CREATE of the member name `path`: made by the call
    /// (`MemberCall::create`), its handle and attributes; a taken name
    /// without `O_EXCL` is opened as an OPEN of it is.
    pub(super) fn member_create(
        &self,
        path: String,
        flags: i32,
        mode: u32,
        owner: FileOwner,
        then: impl FnOnce(Result<(u64, FileAttr)>) + Send + 'static,
    ) {
        let at = path.clone();
        self.member_call(MemberAt::Name(&at), then, move |view, mut call| {
            let fh = match call.create(mode & 0o7777, owner) {
                Ok((fd, handle)) => view.keep_member(fd, &path, handle, flags)?,
                Err(Error::Exists) if flags & libc::O_EXCL == 0 => {
                    view.member_opened(&mut call, &path, flags)?
                }
                Err(e) => return Err(errno(e)),
            };
            drop(call);
            let attr = view.untracked.lookup(&path)?.ok_or(Errno::ENOENT)?;
            Ok(Answer::Now((fh, attr)))
        });
    }

    /// A regular file's MKNOD at the member name `path`: made by the call
    /// and closed, its attributes.
    pub(super) fn member_mknod(
        &self,
        path: String,
        mode: u32,
        owner: FileOwner,
        then: impl FnOnce(Result<FileAttr>) + Send + 'static,
    ) {
        let at = path.clone();
        self.member_call(MemberAt::Name(&at), then, move |view, mut call| {
            let (fd, handle) = call.create(mode & 0o7777, owner).map_err(errno)?;
            drop(fd);
            call.closed(handle).map_err(errno)?;
            drop(call);
            Ok(Answer::Now(
                view.untracked.lookup(&path)?.ok_or(Errno::ENOENT)?,
            ))
        });
    }

    /// A write-open (or an `O_TRUNC` open) of the existing member `path`.
    pub(super) fn member_open(
        &self,
        path: String,
        flags: i32,
        then: impl FnOnce(Result<u64>) + Send + 'static,
    ) {
        let at = path.clone();
        self.member_call(MemberAt::Name(&at), then, move |view, mut call| {
            view.member_opened(&mut call, &path, flags).map(Answer::Now)
        });
    }

    /// A WRITE through member open `fh`: reported, written to the area's
    /// file, and for a sync open synced and answered once durable.
    pub(super) fn member_write(
        &self,
        ino: INodeNo,
        fh: u64,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        then: Box<dyn FnOnce(Result<u32>) + Send>,
    ) {
        let (area, handle, sync, name) = match self.member_fd(fh) {
            Ok(Some(open)) => open,
            Ok(None) => return then(Err(Errno::EBADF)),
            Err(e) => return then(Err(e)),
        };
        let name = self.member_name(ino, &name);
        // A page write lands where the kernel says; a write of an
        // `O_APPEND` open at the file's end, read under the group's call.
        let append = area.append && !write_flags.contains(WriteFlags::FUSE_WRITE_CACHE);
        let data = data.to_vec();
        self.member_call(MemberAt::Name(&name), then, move |view, mut call| {
            let at = if append {
                rustix::fs::fstat(area.fd.as_ref())
                    .map_err(untracked::io)?
                    .st_size as u64
            } else {
                offset
            };
            let written = u32::try_from(data.len()).map_err(|_| Errno::EFBIG)?;
            call.writing(handle, at..at + data.len() as u64)
                .map_err(errno)?;
            {
                let writing = view.untracked.writing();
                untracked::write(&writing, &area.fd, at, &data, false)?;
            }
            call.wrote(handle, at == 0 && data.first() == Some(&0))
                .map_err(errno)?;
            if !sync {
                return Ok(Answer::Now(written));
            }
            rustix::fs::fdatasync(area.fd.as_ref()).map_err(untracked::io)?;
            call.synced(handle).map_err(errno)?;
            Ok(Answer::Durable(written))
        });
    }

    /// FSYNC of member open `fh`: the area's file synced, then reported (a
    /// point if due), answered once every record is durable.
    pub(super) fn member_fsync(
        &self,
        ino: INodeNo,
        fh: u64,
        datasync: bool,
        then: impl FnOnce(Result<()>) + Send + 'static,
    ) {
        let (area, handle, _, name) = match self.member_fd(fh) {
            Ok(Some(open)) => open,
            Ok(None) => return then(Err(Errno::EBADF)),
            Err(e) => return then(Err(e)),
        };
        let name = self.member_name(ino, &name);
        self.member_call(MemberAt::Name(&name), then, move |_, mut call| {
            if datasync {
                rustix::fs::fdatasync(area.fd.as_ref())
            } else {
                rustix::fs::fsync(area.fd.as_ref())
            }
            .map_err(untracked::io)?;
            call.synced(handle).map_err(errno)?;
            Ok(Answer::Durable(()))
        });
    }

    /// RELEASE of member open `fh`: gone from the view's handles at once,
    /// so a later request finds it closed; `closed` reported on the
    /// group's worker (the group's last write-open makes its point).
    pub(super) fn member_release(
        &self,
        ino: INodeNo,
        fh: u64,
        then: impl FnOnce(Result<()>) + Send + 'static,
    ) {
        let removed = self.handles().map(|mut h| h.entries.remove(&fh));
        let (area, handle, name) = match removed {
            Ok(Some(Open::Member {
                area, handle, name, ..
            })) => (area, handle, name),
            Ok(_) => return then(Err(Errno::EBADF)),
            Err(e) => return then(Err(e)),
        };
        let name = self.member_name(ino, &name);
        self.member_call(MemberAt::Name(&name), then, move |_, mut call| {
            let closed = call.closed(handle).map_err(errno);
            drop(area);
            closed.map(Answer::Now)
        });
    }

    /// A setattr with a size of the member at `ino` (through `fh` when
    /// given, else a write-open of its own): the cut reported around it,
    /// with the rest of `changes` made in the same call.
    pub(super) fn member_setattr(
        &self,
        ino: INodeNo,
        fh: Option<u64>,
        changes: AttrChanges,
        then: impl FnOnce(Result<FileAttr>) + Send + 'static,
    ) {
        let Some(size) = changes.size else {
            return then(Err(Errno::EINVAL));
        };
        let (open, name) = match fh.map(|fh| self.member_fd(fh)).transpose() {
            Ok(Some(Some((area, handle, _, name)))) => (Some((area, handle)), name),
            Ok(Some(None)) => return then(Err(Errno::EBADF)),
            Ok(None) => match self.untracked.path(ino) {
                Ok(path) => (None, path),
                Err(e) => return then(Err(e)),
            },
            Err(e) => return then(Err(e)),
        };
        let name = self.member_name(ino, &name);
        self.member_call(MemberAt::Name(&name), then, move |view, mut call| {
            let (handle, own) = match &open {
                Some((_, handle)) => (*handle, false),
                None => (call.opened().map_err(errno)?, true),
            };
            let cut: Result<FileAttr> = (|| {
                call.truncating(handle, size).map_err(errno)?;
                let fd = open.as_ref().map(|(area, _)| area.fd.as_ref());
                let attr = view.untracked.setattr(ino, changes, fd)?;
                call.truncated(handle, size).map_err(errno)?;
                Ok(attr)
            })();
            let closed = if own {
                call.closed(handle).map_err(errno)
            } else {
                Ok(())
            };
            let attr = cut?;
            closed?;
            Ok(Answer::Now(attr))
        });
    }

    /// UNLINK of the member `path`: the area's unlink and its report (a
    /// point if due), on the group's worker.
    pub(super) fn member_unlink(
        &self,
        path: String,
        then: impl FnOnce(Result<()>) + Send + 'static,
    ) {
        let at = path.clone();
        self.member_call(MemberAt::Name(&at), then, move |view, mut call| {
            call.unlink().map_err(errno)?;
            view.untracked.forget(&path);
            Ok(Answer::Now(()))
        });
    }

    /// RENAME of member `from` onto member name `to`: a point in each group
    /// it leaves or joins, on the first group's worker holding both;
    /// `RENAME_NOREPLACE` judged with both held.
    pub(super) fn member_rename(
        &self,
        from: String,
        to: String,
        no_replace: bool,
        then: impl FnOnce(Result<()>) + Send + 'static,
    ) {
        let (at_from, at_to) = (from.clone(), to.clone());
        let at = MemberAt::Rename {
            from: &at_from,
            to: &at_to,
        };
        self.member_call(at, then, move |view, mut call| {
            if no_replace && view.untracked.exists(&to)? {
                return Err(Errno::EEXIST);
            }
            call.rename().map_err(errno)?;
            view.untracked.renamed(&from, &to);
            Ok(Answer::Now(()))
        });
    }

    /// A member write-open's area descriptor, engine handle, sync flag and
    /// the name it was opened at; `None` for any other handle.
    pub(super) fn member_fd(&self, fh: u64) -> Result<Option<(AreaOpen, u64, bool, String)>> {
        Ok(
            match self.handles()?.entries.get(&fh).ok_or(Errno::EBADF)? {
                Open::Member {
                    area,
                    handle,
                    sync,
                    name,
                } => Some((area.clone(), *handle, *sync, name.clone())),
                _ => None,
            },
        )
    }
}
