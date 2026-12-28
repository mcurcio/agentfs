//! A push larger than its remote takes, sent in steps (docs/remotes.md, "A
//! remote's largest push").
//!
//! A host with a limit on one push refuses the whole of a larger one, often
//! after its upload and with an answer that reads like an outage (GitHub: a
//! bare HTTP 500 past 2 GB). So with `agentfsMaxPushSize` set the pack a push
//! would send is measured first. Over the limit, parts of it go before it,
//! each a push of its own to one of the writer's two refs under
//! [`Prefix::steps`](agentfs_contracts::replication::Prefix::steps); git then
//! leaves out of the ordinary push what those refs reach. The volume's own
//! refs move only in the ordinary push, whole as ever.
//!
//! - **`history`** names a commit whose parents are the oldest commits not
//!   sent yet, as many as fit, and the step before it.
//! - **`files`** names a tree of the first contents of one commit that is too
//!   large by itself, and of the tree before it. A tree, since git leaves out
//!   what an advertised tree holds, but not what the tree of a commit off to
//!   the side holds.
//!
//! No reader follows either ref: they hold objects, never history.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read};
use std::process::{Output, Stdio};

use agentfs_contracts::remote::{AlarmLabel, Pushed, RefUpdate, RemoteFailure};
use agentfs_contracts::replication::{CommitId, RemoteRef, StepRefs};
use rustix::process::{Pid, Signal};

use super::{AUTHOR, GitProgram, NO_SHALLOW, Remote as _};
use crate::stop::ChildError;

/// The file in the kept repository a child's input is handed to git in.
pub(super) const INPUT: &str = "agentfs-steps";

/// How one remote is sent more than it takes in one push.
pub(super) struct Steps {
    /// `agentfsMaxPushSize`.
    limit: u64,
    refs: StepRefs,
    /// What the last pushes left each ref at on the remote, by name: what a
    /// push is judged against before the remote is asked.
    sent: BTreeMap<String, String>,
}

/// How a pack is measured.
#[derive(Debug, Clone, Copy)]
enum Measure {
    /// Without git's search for differences the objects here do not have
    /// yet, which takes most of a pack's time and only makes it smaller.
    AtMost,
    /// As a push makes it.
    AsSent,
}

/// How much some objects are.
#[derive(Debug, Clone, Copy, Default)]
struct Size {
    /// On this side's disk. Less than a pack of them where they are kept as
    /// differences from objects the pack leaves out.
    disk: u64,
    /// Whole and uncompressed: more than any pack of them.
    full: u64,
}

impl Size {
    fn and(self, other: Self) -> Self {
        Self {
            disk: self.disk.saturating_add(other.disk),
            full: self.full.saturating_add(other.full),
        }
    }
}

/// How many of the first of some parts to try in one step, in turn until
/// one fits `most` bytes, by the size of all `through` each: the count that
/// should fit by their size on disk, then smaller ones, then one that must,
/// then one part alone.
fn tries(through: &[Size], most: u64) -> Vec<usize> {
    let on_disk = |most: u64| through.partition_point(|size| size.disk <= most);
    let in_full = through.partition_point(|size| size.full <= most);
    let mut tries: Vec<usize> = Vec::new();
    for count in [
        on_disk(most),
        on_disk(most / 2),
        on_disk(most / 4),
        in_full,
        1,
    ] {
        let count = count.max(1).min(through.len());
        if count > 0 && tries.last().is_none_or(|last| count < *last) {
            tries.push(count);
        }
    }
    tries
}

/// The oldest of what a push would send, read until there is enough for a
/// step: whole commits, and the files of the first.
#[derive(Debug, Default)]
struct Oldest {
    /// The first commit, read whole or not.
    first: Option<CommitId>,
    /// Each commit read whole, a parent before its child.
    commits: Vec<Commit>,
    /// The first commit's files not sent yet.
    files: Vec<(CommitId, Size)>,
    /// All that was read.
    size: Size,
    /// Everything the push would send was read.
    whole: bool,
}

#[derive(Debug)]
struct Commit {
    id: CommitId,
    parents: Vec<CommitId>,
    /// What was read up to its end.
    through: Size,
}

impl Oldest {
    /// Reads `lines`, one object each (kind, size, size on disk, id, and a
    /// commit's parents), until it has a step of about `target` bytes.
    fn read(lines: impl Iterator<Item = io::Result<String>>, target: u64) -> io::Result<Self> {
        let mut read = Self::default();
        let mut begun: Option<Commit> = None;
        // What of the first commit's files can go in a step.
        let mut can_go = 0_u64;
        for line in lines {
            let line = line?;
            let unread = || io::Error::other(format!("git cat-file said {line:?}"));
            let mut fields = line.split(' ').filter(|field| !field.is_empty());
            let mut field = || fields.next().ok_or_else(unread);
            let kind = field()?.to_owned();
            let full: u64 = field()?.parse().map_err(|_| unread())?;
            let disk: u64 = field()?.parse().map_err(|_| unread())?;
            let id: CommitId = field()?.parse().map_err(|_| unread())?;
            if kind == "commit" {
                if let Some(mut commit) = begun.take() {
                    commit.through = read.size;
                    read.commits.push(commit);
                }
                let parents = fields.map(str::parse).collect::<Result<_, _>>();
                read.first.get_or_insert(id);
                begun = Some(Commit {
                    id,
                    parents: parents.map_err(|_| unread())?,
                    through: Size::default(),
                });
            } else if kind == "blob" && read.commits.is_empty() {
                read.files.push((id, Size { disk, full }));
                can_go += if disk <= target { disk } else { 0 };
            }
            read.size = read.size.and(Size { disk, full });
            let enough = if read.commits.is_empty() {
                can_go > target
            } else {
                read.size.disk > target
            };
            if enough {
                return Ok(read);
            }
        }
        if let Some(mut commit) = begun {
            commit.through = read.size;
            read.commits.push(commit);
        }
        read.whole = true;
        Ok(read)
    }

    /// The newest of the first `count` commits: each no other's parent among
    /// them.
    fn heads(&self, count: usize) -> Vec<CommitId> {
        let commits = &self.commits[..count];
        let parents: BTreeSet<CommitId> = commits.iter().flat_map(|c| c.parents.clone()).collect();
        commits
            .iter()
            .map(|commit| commit.id)
            .filter(|id| !parents.contains(id))
            .collect()
    }
}

/// One step, ready to be pushed.
struct Step {
    name: RemoteRef,
    /// What `name` moves to.
    id: String,
    /// The commits, or the files, it sends.
    sends: Vec<CommitId>,
}

impl GitProgram {
    /// This remote's pushes sent in steps through `refs` where its spec says
    /// the largest it takes; without this no push is measured.
    #[must_use]
    pub fn with_steps(mut self, refs: StepRefs) -> Self {
        self.steps = self.spec.max_push.map(|limit| Steps {
            limit,
            refs,
            sent: BTreeMap::new(),
        });
        self
    }

    /// Sends ahead what `updates`' push would hold over the remote's
    /// largest: none once that push fits, or what refused a step.
    ///
    /// # Errors
    ///
    /// [`RemoteFailure`]: a step's push as any push, and
    /// [`AlarmLabel::Local`] where the push could not be measured;
    /// [`AlarmLabel::TooLarge`] where a commit is over the limit with all
    /// that can go ahead of it sent. The steps sent stay sent: the next attempt
    /// goes on from them.
    pub(super) fn send_ahead(
        &mut self,
        updates: &[RefUpdate],
    ) -> Result<Option<Pushed>, RemoteFailure> {
        let Some(steps) = &self.steps else {
            return Ok(None);
        };
        let limit = steps.limit;
        let wanted: Vec<String> = updates.iter().map(|u| u.to().to_string()).collect();
        let sent: Vec<String> = steps.sent.values().cloned().collect();
        if !sent.is_empty() {
            let oldest = self.oldest(&wanted, &self.held(&sent)?, limit)?;
            if oldest.whole && oldest.size.full <= limit / 2 {
                return Ok(None);
            }
        }
        let mut listed: BTreeMap<String, String> = self
            .list(&["refs/*"])?
            .into_iter()
            .map(|(name, id)| (name, id.to_string()))
            .collect();
        let mut stepped = BTreeSet::new();
        loop {
            let held = self.held(listed.values())?;
            let oldest = self.oldest(&wanted, &held, limit)?;
            if oldest.whole
                && (oldest.size.full <= limit / 2
                    || self.fits(&wanted, &held, limit, Measure::AtMost)?)
            {
                if let Some(steps) = &mut self.steps {
                    steps.sent = listed;
                }
                return Ok(None);
            }
            let step = self.step(&oldest, &held, &listed, limit)?;
            // A step always sends something new, or this would never end.
            if step.sends.iter().all(|id| stepped.contains(id)) {
                return Err(not_measured("git would send again what a step holds"));
            }
            stepped.extend(step.sends);
            let (name, id) = (step.name, step.id);
            let lease = listed.get(name.as_str()).cloned().unwrap_or_default();
            let args = [
                "push".to_owned(),
                "--porcelain".to_owned(),
                "--no-verify".to_owned(),
                format!("--force-with-lease={}:{lease}", name.as_str()),
                "--".to_owned(),
                self.url().to_owned(),
                format!("{id}:{}", name.as_str()),
            ];
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            // A long backlog can outlast the login it began with.
            self.before_network()?;
            let out = self.network_with(&self.kept, &args, &[NO_SHALLOW])?;
            match self.pushed(&out)? {
                Pushed::Landed => {
                    listed.insert(name.as_str().to_owned(), id);
                }
                refused @ Pushed::NotLanded { .. } => return Ok(Some(refused)),
            }
        }
    }

    /// Notes how `updates`' push ended: one that did not land has the next
    /// ask the remote what it holds.
    pub(super) fn sent(&mut self, updates: &[RefUpdate], landed: bool) {
        let Some(steps) = &mut self.steps else {
            return;
        };
        if landed {
            let now = updates
                .iter()
                .map(|u| (u.name().as_str().to_owned(), u.to().to_string()));
            steps.sent.extend(now);
        } else {
            steps.sent.clear();
        }
    }

    /// The next step, made of `oldest` in the kept repository and measured:
    /// the oldest commits that fit together; else the first one's files that
    /// do, passing over a file that fits in no push by itself; else, all
    /// that could go ahead of it sent, the first commit as git sends it, its
    /// large files as their differences.
    fn step(
        &self,
        oldest: &Oldest,
        held: &[String],
        listed: &BTreeMap<String, String>,
        limit: u64,
    ) -> Result<Step, RemoteFailure> {
        let refs = &self
            .steps
            .as_ref()
            .ok_or_else(|| not_measured("no steps"))?
            .refs;
        // A step before it only while both sides hold it.
        let before = |name: &RemoteRef| {
            listed
                .get(name.as_str())
                .filter(|id| held.contains(id))
                .cloned()
        };
        let fits = |id: &String, as_measured| {
            self.fits(std::slice::from_ref(id), held, limit, as_measured)
        };
        let history = |heads: &[CommitId]| self.commit_of(before(&refs.history), heads);
        let most = limit - limit / 10;
        let through: Vec<Size> = oldest.commits.iter().map(|c| c.through).collect();
        for count in tries(&through, most) {
            let sends = oldest.heads(count);
            let id = history(&sends)?;
            if fits(&id, Measure::AtMost)? {
                let name = refs.history.clone();
                return Ok(Step { name, id, sends });
            }
        }
        let mut files = &oldest.files[..];
        while !files.is_empty() {
            let through: Vec<Size> = files
                .iter()
                .scan(Size::default(), |all, (_, size)| {
                    *all = all.and(*size);
                    Some(*all)
                })
                .collect();
            for count in tries(&through, most) {
                // One whose size here is over the limit is not read to know.
                if count == 1 && files[0].1.disk > limit {
                    continue;
                }
                let sends: Vec<CommitId> = files[..count].iter().map(|(id, _)| *id).collect();
                let id = self.tree_of(before(&refs.files), &sends)?;
                if fits(&id, Measure::AtMost)? {
                    let name = refs.files.clone();
                    return Ok(Step { name, id, sends });
                }
            }
            files = &files[1..];
        }
        if let Some(first) = oldest.first {
            let id = history(&[first])?;
            if fits(&id, Measure::AsSent)? {
                return Ok(Step {
                    name: refs.history.clone(),
                    id,
                    sends: vec![first],
                });
            }
        }
        Err(RemoteFailure::NotSent {
            label: AlarmLabel::TooLarge,
            message: format!(
                "one commit is over the remote's agentfsMaxPushSize ({limit} bytes) with every \
                 file that fits in a push sent ahead of it: {}",
                match oldest.files.iter().max_by_key(|(_, size)| size.full) {
                    Some((file, size)) =>
                        format!("its largest left is {file}, {} bytes", size.full),
                    None => "its directories alone are".to_owned(),
                }
            ),
        })
    }

    /// Those of `ids` this side holds: git cannot leave out what an unknown
    /// one reaches.
    fn held<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a String>,
    ) -> Result<Vec<String>, RemoteFailure> {
        let ids: BTreeSet<&String> = ids.into_iter().collect();
        let asked = ids.iter().fold(String::new(), |mut text, id| {
            let _ = writeln!(text, "{id}");
            text
        });
        let said = self.measured(&["cat-file", "--batch-check=%(objectname)"], &asked)?;
        Ok(said
            .lines()
            .filter(|line| !line.ends_with(" missing"))
            .map(str::to_owned)
            .collect())
    }

    /// The oldest objects `wanted` reaches and `held` does not, read until
    /// they make a step within `limit`. git lists them and says their sizes
    /// in two children, one fed by the other, both killed once there is
    /// enough.
    fn oldest(
        &self,
        wanted: &[String],
        held: &[String],
        limit: u64,
    ) -> Result<Oldest, RemoteFailure> {
        let list = [
            "rev-list",
            "--objects",
            "--no-object-names",
            "--in-commit-order",
            "--topo-order",
            "--reverse",
            "--parents",
            "--stdin",
        ];
        let mut list = self.command(&self.kept, &list, &[NO_SHALLOW]);
        list.stdin(self.handed(&revisions(wanted, held))?);
        let format =
            "--batch-check=%(objecttype) %(objectsize) %(objectsize:disk) %(objectname) %(rest)";
        let mut size = self.command(&self.kept, &["cat-file", "--buffer", format], &[NO_SHALLOW]);
        let (ids, mut to_size) = io::pipe().map_err(|e| not_measured(&e.to_string()))?;
        size.stdin(Stdio::from(ids));
        let (listed, sized) = std::thread::scope(|scope| {
            let lister = scope.spawn(move || {
                self.stop.run_read(list, false, None, |ids, group| {
                    // Fails once the reader has enough.
                    if io::copy(ids, &mut to_size).is_err() {
                        kill(group);
                    }
                })
            });
            let sized = self.stop.run_read(size, false, None, |sizes, group| {
                let sizes: &mut dyn Read = sizes;
                let read = Oldest::read(BufReader::new(sizes).lines(), limit - limit / 10);
                if !matches!(&read, Ok(read) if read.whole) {
                    kill(group);
                }
                read
            });
            (lister.join(), sized)
        });
        let (read, sized) = sized.map_err(child)?;
        let read = read.map_err(|e| not_measured(&e.to_string()))?;
        if read.whole {
            let ((), listed) = listed
                .map_err(|_| not_measured("the listing's thread ended"))?
                .map_err(child)?;
            self.said(&listed)?;
            self.said(&sized)?;
        } else if self.stop.cancelled() {
            return Err(RemoteFailure::Cancelled);
        }
        Ok(read)
    }

    /// Whether the pack git makes of what `wanted` reaches and `held` does
    /// not is at most `limit` bytes: the push's own pack, or that pack at
    /// most ([`Measure`]).
    fn fits(
        &self,
        wanted: &[String],
        held: &[String],
        limit: u64,
        as_measured: Measure,
    ) -> Result<bool, RemoteFailure> {
        let mut args = vec![
            "pack-objects",
            "--revs",
            "--stdout",
            "--thin",
            "--delta-base-offset",
            "--quiet",
        ];
        if matches!(as_measured, Measure::AtMost) {
            args.push("--window=0");
        }
        let mut command = self.command(&self.kept, &args, &[NO_SHALLOW]);
        command.stdin(self.handed(&revisions(wanted, held))?);
        let (size, out) = self.stop.run_counted(command, limit).map_err(child)?;
        if size > limit {
            return Ok(false);
        }
        self.said(&out).map(|_| true)
    }

    /// A commit of nothing over `before` and `heads`, in the kept
    /// repository. It is dated as the newest of them: git walks history by
    /// date, and past a commit older than its parents it can stop before it
    /// has marked all that the commit reaches as held.
    fn commit_of(
        &self,
        before: Option<String>,
        heads: &[CommitId],
    ) -> Result<String, RemoteFailure> {
        let tree = self.measured(&["mktree"], "")?;
        let mut text = format!("tree {}\n", tree.trim());
        let mut parents: Vec<String> = before.into_iter().collect();
        parents.extend(heads.iter().map(CommitId::to_string));
        for parent in &parents {
            let _ = writeln!(text, "parent {parent}");
        }
        let dates = ["show", "--no-patch", "--format=%ct", "--stdin"];
        let dates = self.measured(&dates, &revisions(&parents, &[]))?;
        let newest = dates.lines().filter_map(|date| date.parse::<u64>().ok());
        let newest = newest.max().unwrap_or_default();
        for who in ["author", "committer"] {
            let _ = writeln!(text, "{who} {} <{}> {newest} +0000", AUTHOR.0, AUTHOR.1);
        }
        text.push_str("\nPart of a push over the remote's largest\n");
        let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
        Ok(self.measured(&args, &text)?.trim().to_owned())
    }

    /// A tree of the tree `before` and of `blobs`, in the kept repository.
    fn tree_of(&self, before: Option<String>, blobs: &[CommitId]) -> Result<String, RemoteFailure> {
        let mut text = String::new();
        if let Some(before) = before {
            let _ = writeln!(text, "040000 tree {before}\tbefore");
        }
        for (n, blob) in blobs.iter().enumerate() {
            let _ = writeln!(text, "100644 blob {blob}\t{n:010}");
        }
        Ok(self.measured(&["mktree"], &text)?.trim().to_owned())
    }

    /// What git says to `input` in the kept repository, a child the stop
    /// kills: measuring changes nothing a stop must wait for.
    fn measured(&self, args: &[&str], input: &str) -> Result<String, RemoteFailure> {
        let mut command = self.command(&self.kept, args, &[NO_SHALLOW]);
        command.stdin(self.handed(input)?);
        let out = self.stop.run(command, false).map_err(child)?;
        self.said(&out)
    }

    /// A measuring child's answer, or why it gave none.
    pub(super) fn said(&self, out: &Output) -> Result<String, RemoteFailure> {
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else if out.status.code().is_none() && self.stop.cancelled() {
            Err(RemoteFailure::Cancelled)
        } else {
            Err(not_measured(&String::from_utf8_lossy(&out.stderr)))
        }
    }

    /// `input` as a child's standard input: a file, since a child that
    /// answers before it has read a pipe whole would wait on us.
    fn handed(&self, input: &str) -> Result<File, RemoteFailure> {
        let path = self.kept.join(INPUT);
        std::fs::write(&path, input)
            .and_then(|()| File::open(&path))
            .map_err(|e| not_measured(&format!("{}: {e}", path.display())))
    }
}

/// Ends a child that is not needed any more, with its group.
fn kill(group: Pid) {
    // A group already gone has nothing left to kill.
    let _ = rustix::process::kill_process_group(group, Signal::KILL);
}

/// `wanted` without what `held` reaches, as git reads revisions.
fn revisions(wanted: &[String], held: &[String]) -> String {
    let mut text = String::new();
    for id in wanted {
        let _ = writeln!(text, "{id}");
    }
    for id in held {
        let _ = writeln!(text, "^{id}");
    }
    text
}

fn child(e: ChildError) -> RemoteFailure {
    match e {
        ChildError::Cancelled => RemoteFailure::Cancelled,
        ChildError::Io(e) => not_measured(&e.to_string()),
    }
}

fn not_measured(why: &str) -> RemoteFailure {
    RemoteFailure::NotSent {
        label: AlarmLabel::Local,
        message: format!("measuring the push: {}", why.trim()),
    }
}
