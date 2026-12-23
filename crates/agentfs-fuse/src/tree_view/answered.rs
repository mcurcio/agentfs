//! A FUSE reply that carries its request's clock ([`Answered`]), so a reply
//! sent later and from another thread (the lag gate, a durability wait, a
//! save waited for) is timed whole. Every reply of a view goes through it:
//! the view's helpers take this type, not fuser's.

use agentfs_engine::tree_actor::stages::{self, Answer, Op, Request};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite,
};
use std::ffi::OsStr;
use std::time::Duration;

/// Starts measuring a request of `op` as its handler begins: the handler's
/// own time, until the first is dropped, and the time to its answer, which
/// `reply` now carries.
pub(super) fn timed<R>(op: Op, reply: R) -> (Request, Answered<R>) {
    let request = stages::request(op);
    let answer = request.answer();
    let reply = Answered {
        reply,
        _answer: answer,
    };
    (request, reply)
}

/// `reply`, timed until it is sent: the clock stops as it is dropped, after
/// the reply is (fuser answers `EIO` for one dropped unsent).
#[derive(Debug)]
pub(super) struct Answered<R> {
    reply: R,
    _answer: Answer,
}

/// Each reply's way to fail, the same for every kind.
macro_rules! fails {
    ($($reply:ident),*) => {$(
        impl Answered<$reply> {
            pub(super) fn error(self, error: Errno) {
                self.reply.error(error);
            }
        }
    )*};
}
fails!(
    ReplyAttr,
    ReplyCreate,
    ReplyData,
    ReplyDirectory,
    ReplyEmpty,
    ReplyEntry,
    ReplyOpen,
    ReplyWrite
);

impl Answered<ReplyAttr> {
    pub(super) fn attr(self, ttl: &Duration, attr: &FileAttr) {
        self.reply.attr(ttl, attr);
    }
}

impl Answered<ReplyCreate> {
    pub(super) fn created(
        self,
        ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
        fh: FileHandle,
        flags: FopenFlags,
    ) {
        self.reply.created(ttl, attr, generation, fh, flags);
    }
}

impl Answered<ReplyData> {
    pub(super) fn data(self, data: &[u8]) {
        self.reply.data(data);
    }
}

impl Answered<ReplyDirectory> {
    /// Whether the buffer is full, the entry then left out.
    pub(super) fn add(
        &mut self,
        ino: INodeNo,
        offset: u64,
        kind: FileType,
        name: impl AsRef<OsStr>,
    ) -> bool {
        self.reply.add(ino, offset, kind, name)
    }

    pub(super) fn ok(self) {
        self.reply.ok();
    }
}

impl Answered<ReplyEmpty> {
    pub(super) fn ok(self) {
        self.reply.ok();
    }
}

impl Answered<ReplyEntry> {
    pub(super) fn entry(self, ttl: &Duration, attr: &FileAttr, generation: Generation) {
        self.reply.entry(ttl, attr, generation);
    }
}

impl Answered<ReplyOpen> {
    pub(super) fn opened(self, fh: FileHandle, flags: FopenFlags) {
        self.reply.opened(fh, flags);
    }
}

impl Answered<ReplyWrite> {
    pub(super) fn written(self, size: u32) {
        self.reply.written(size);
    }
}
