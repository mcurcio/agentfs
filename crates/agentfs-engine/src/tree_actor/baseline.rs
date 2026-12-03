//! A volume's history and journal as one text, for the golden files that pin
//! what the recording writes (the storage forms' baseline,
//! `docs/library/forms.md`). Test builds only.
//!
//! The text is a function of content alone: commits are numbered by
//! generation, tree and message, never by date, and every commit id the
//! journal or the built log names is written as its number (`#n`), because a
//! commit's id holds its time. The values the clock, the pod or a random
//! draw fill are written `*` ([`MASKED`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use git2::Oid;
use serde_json::Value;

use super::history::built_log::BuiltLog;
use super::history::compactor::COMPACT_FROM;
use super::journal::compaction::{CompactGate, Gap};
use super::journal::segment::{self, SEGMENT_BYTES, Segment};
use super::journal::{At, Frame, frame_at};
use super::{BUILT_LOG, Error, JOURNAL, RecordNo, Recording, Upkeep};
use crate::tree_git::TreeGit;

/// The trailer names and JSON field names whose values the clock or the pod
/// fills: `*` in the text. `salt` is the journal's random draw.
pub const MASKED: &[&str] = &[
    "at_ns",
    "atime_ns",
    "mtime_ns",
    "ctime_ns",
    "salt",
    "namespace",
    "pod",
    "pod_uid",
    "node",
    "Agentfs-Namespace",
    "Agentfs-Pod",
    "Agentfs-Pod-Uid",
    "Agentfs-Node",
];

/// The width record and commit numbers are written at, so a block's sorted
/// lines read in number order.
const WIDTH: usize = 4;

/// The volume's history and journal as one text, after `settle`. Blocks, each line sorted within its block:
/// `commit <n> <tree-oid> parents=<n>,<n> refs=<ref>,…` for every commit reachable from every ref (row chains
/// and built refs included), from a commit a ref's name names (a collision's loser) and from one the journal or
/// the built log names, numbered by an order of content alone (generation, then tree id, then masked message),
/// never by dates, with `ref <ref> <oid>` for a ref at an object that is not a commit; `message <n> <i> <line>`
/// for each message line, `i` its place, masked; `leaf <ref> <path> <json>` for every `lines/` leaf at each tip;
/// `entry <record> <json>` for every journal record in the segments and carry files, masked, a tail as
/// ` tail=<length>:<git blob id>`; `checkpoint <json>`; `built <json>` per built-log entry. In every name and
/// JSON value, a commit's id is written `#<n>`.
///
/// # Errors
/// The repository's or the journal's read.
pub fn text(recording: &Recording) -> Result<String, Error> {
    recording.settle()?;
    let actor = recording.actor()?;
    let repo = actor.history().repo();
    let salt = actor.journal.salt();
    let root = repo
        .path()
        .parent()
        .ok_or_else(|| Error::Io(std::io::Error::other("the store has no state area")))?;
    let journal_dir = root.join(JOURNAL);
    let records = [
        entries(&journal_dir, salt)?,
        checkpoint(&journal_dir, salt)?,
        built(&root.join(BUILT_LOG))?,
    ];
    // A commit the journal or the built log names and no ref reaches (a
    // landed queue entry's) is numbered too.
    let mut named = Vec::new();
    for record in records.iter().flatten() {
        hex_in(&record.value, &mut named);
    }
    let commits = Commits::read(repo, named)?;
    let mut blocks = vec![
        commits.commit_lines(),
        commits.message_lines(),
        commits.leaf_lines(repo)?,
    ];
    blocks.extend(records.map(|block| {
        block
            .into_iter()
            .map(|r| format!("{} {}{}", r.prefix, commits.json(r.value), r.suffix))
            .collect()
    }));
    drop(actor);
    let mut out = String::new();
    for mut block in blocks {
        block.sort();
        for line in block {
            out.push_str(&line);
            out.push('\n');
        }
    }
    Ok(out)
}

/// One journal record, the checkpoint or a built-log entry, as read: its
/// line's first word (and record number), its JSON, and what follows it.
struct Raw {
    prefix: String,
    value: Value,
    suffix: String,
}

/// Each 40-digit hex run in `value`'s strings and keys, as an id.
fn hex_in(value: &Value, out: &mut Vec<Oid>) {
    match value {
        Value::Object(map) => {
            for (key, field) in map {
                hex_runs(key, out);
                hex_in(field, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| hex_in(item, out)),
        Value::String(text) => hex_runs(text, out),
        _ => {}
    }
}

/// Each 40-digit hex run in `text`, as an id.
fn hex_runs(text: &str, out: &mut Vec<Oid>) {
    replace_hex(text, |oid| {
        out.push(oid);
        None
    });
}

/// The baseline's one checkpoint: a compaction gate that refuses every
/// compaction until [`Compaction::compact_at`] lets one through, at the
/// record of a step the caller makes. A gated compactor compacts at every
/// built event, at whatever point is built when it runs; refusing all but
/// one, at a built event only that step makes, fixes the checkpoint's point
/// whatever the threads' timing.
#[derive(Default)]
pub struct Compaction {
    open: AtomicBool,
}

impl Compaction {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A volume's upkeep that compacts only through this gate, in segments
    /// of the default size: a compaction in a volume of one segment covers
    /// none, so every record stays in the [`text`].
    #[must_use]
    pub fn upkeep(self: &Arc<Self>) -> Upkeep {
        let gate: Arc<dyn CompactGate> = Arc::clone(self) as Arc<dyn CompactGate>;
        Upkeep {
            segment_bytes: SEGMENT_BYTES,
            compact_from: COMPACT_FROM,
            gate: Some(gate),
            point_after: agentfs_forms::when::at_points::POINT_AFTER,
        }
    }

    /// One compaction at the last record `step` appends: every record
    /// before it built and switched, and every built event before it done
    /// with (refused), then the gate opened for `step`'s built event alone,
    /// and closed again once its compaction has ended. `step` must append
    /// one step and nothing the builder is asked for before it (a chmod, a
    /// `mkdir`).
    ///
    /// # Errors
    ///
    /// `step`'s, and as [`Recording::settle`].
    pub fn compact_at(
        &self,
        recording: &Recording,
        step: impl FnOnce(&Recording) -> Result<(), Error>,
    ) -> Result<(), Error> {
        recording.settle()?;
        // Every pointer still at a step is switched now, so `step` appends
        // no switch record behind its own, which a batch could end before.
        recording.actor()?.on_built();
        let built = recording.settle()?;
        let history = recording.history();
        history.wait_compactor(built)?;
        let before = history.checkpointed();
        self.open.store(true, Ordering::Release);
        let stepped = step(recording).and_then(|()| recording.settle());
        let compacted = stepped.and_then(|through| {
            let mut last = before;
            while last.built < through {
                last = history.wait_checkpointed(last.generation)?;
            }
            history.wait_compacted(last.generation)?;
            Ok(())
        });
        self.open.store(false, Ordering::Release);
        compacted
    }
}

impl CompactGate for Compaction {
    fn at(&self, _gap: Gap) -> io::Result<()> {
        if self.open.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(io::Error::other("the baseline's compaction gate is closed"))
        }
    }
}

/// Every commit reachable from every ref, numbered by content.
struct Commits {
    /// The refs at commits.
    refs: Vec<(String, Oid)>,
    /// The refs at any other object.
    objects: Vec<(String, Oid)>,
    /// Each commit in number order: its id, tree, parents' numbers, masked
    /// message and the refs at it.
    numbered: Vec<Numbered>,
    number: BTreeMap<Oid, usize>,
}

struct Numbered {
    tree: Oid,
    parents: Vec<usize>,
    message: Vec<String>,
    refs: Vec<String>,
}

impl Commits {
    fn read(repo: &TreeGit, named: Vec<Oid>) -> Result<Self, Error> {
        let mut refs = Vec::new();
        let mut objects = Vec::new();
        for (name, oid) in repo.list_refs("refs/")? {
            // A ref at a blob (a row's text) names its content: its id is
            // the content's own.
            match repo.read_commit(oid) {
                Ok(_) => refs.push((name, oid)),
                Err(crate::tree_git::Error::Invalid(_)) => objects.push((name, oid)),
                Err(e) => return Err(e.into()),
            }
        }
        let mut found: BTreeMap<Oid, crate::tree_git::Commit> = BTreeMap::new();
        let mut todo: Vec<Oid> = refs.iter().map(|(_, oid)| *oid).collect();
        // A ref's name may name a commit too (a collision's loser).
        let mut named = named;
        for (name, _) in refs.iter().chain(&objects) {
            hex_runs(name, &mut named);
        }
        for oid in named {
            match repo.read_commit(oid) {
                Ok(_) => todo.push(oid),
                Err(crate::tree_git::Error::Invalid(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        while let Some(oid) = todo.pop() {
            if found.contains_key(&oid) {
                continue;
            }
            let commit = repo.read_commit(oid)?;
            todo.extend(commit.parents.iter().copied());
            found.insert(oid, commit);
        }
        // Generation: one past the highest parent's, zero for a root.
        let mut generation: BTreeMap<Oid, usize> = BTreeMap::new();
        let mut stack: Vec<Oid> = found.keys().copied().collect();
        while let Some(oid) = stack.pop() {
            if generation.contains_key(&oid) {
                continue;
            }
            let parents = &found[&oid].parents;
            let missing: Vec<Oid> = parents
                .iter()
                .filter(|p| !generation.contains_key(p))
                .copied()
                .collect();
            if missing.is_empty() {
                let g = parents.iter().map(|p| generation[p] + 1).max().unwrap_or(0);
                generation.insert(oid, g);
            } else {
                stack.push(oid);
                stack.extend(missing);
            }
        }
        let known: BTreeSet<Oid> = found.keys().copied().collect();
        let mut at: BTreeMap<Oid, Vec<String>> = BTreeMap::new();
        for (name, oid) in &refs {
            at.entry(*oid).or_default().push(name.clone());
        }
        let mut by_generation: BTreeMap<usize, Vec<Oid>> = BTreeMap::new();
        for (oid, g) in &generation {
            by_generation.entry(*g).or_default().push(*oid);
        }
        let mut number: BTreeMap<Oid, usize> = BTreeMap::new();
        let mut numbered = Vec::new();
        for (_, oids) in by_generation {
            // Parents are of lower generations: numbered already.
            let mut keyed: Vec<_> = oids
                .into_iter()
                .map(|oid| {
                    let commit = &found[&oid];
                    let message = mask_message(&commit.message, &known);
                    let parents: Vec<usize> = commit.parents.iter().map(|p| number[p]).collect();
                    let mut refs: Vec<String> = at
                        .get(&oid)
                        .into_iter()
                        .flatten()
                        .map(|name| mask_hex(name, &known))
                        .collect();
                    refs.sort();
                    ((commit.tree.to_string(), message, parents, refs), oid)
                })
                .collect();
            keyed.sort();
            for ((_, _, parents, _), oid) in keyed {
                number.insert(oid, numbered.len());
                let commit = &found[&oid];
                numbered.push(Numbered {
                    tree: commit.tree,
                    parents,
                    message: Vec::new(),
                    refs: at.get(&oid).cloned().unwrap_or_default(),
                });
            }
        }
        let mut commits = Self {
            refs,
            objects,
            numbered,
            number,
        };
        // Messages may name commits: written with every number known.
        let messages: Vec<(usize, Vec<String>)> = commits
            .number
            .iter()
            .map(|(oid, n)| {
                let lines = String::from_utf8_lossy(&found[oid].message)
                    .lines()
                    .map(|line| commits.renumber(&mask_trailer(line)))
                    .collect();
                (*n, lines)
            })
            .collect();
        for (n, lines) in messages {
            commits.numbered[n].message = lines;
        }
        Ok(commits)
    }

    /// `text` with each commit id it holds written as the commit's number.
    fn renumber(&self, text: &str) -> String {
        replace_hex(text, |oid| self.number.get(&oid).map(|n| format!("#{n}")))
    }

    fn commit_lines(&self) -> Vec<String> {
        let refs = self
            .objects
            .iter()
            .map(|(name, oid)| format!("ref {} {oid}", self.renumber(name)));
        self.numbered
            .iter()
            .enumerate()
            .map(|(n, c)| {
                let parents: Vec<String> =
                    c.parents.iter().map(|p| format!("{p:0WIDTH$}")).collect();
                let mut refs: Vec<String> = c.refs.iter().map(|r| self.renumber(r)).collect();
                refs.sort();
                format!(
                    "commit {n:0WIDTH$} {} parents={} refs={}",
                    c.tree,
                    parents.join(","),
                    refs.join(",")
                )
            })
            .chain(refs)
            .collect()
    }

    fn message_lines(&self) -> Vec<String> {
        self.numbered
            .iter()
            .enumerate()
            .flat_map(|(n, c)| {
                c.message
                    .iter()
                    .enumerate()
                    .map(move |(i, line)| format!("message {n:0WIDTH$} {i:02} {line}"))
            })
            .collect()
    }

    /// Every blob under `lines/` and `keyed-lines/` at each ref's tip.
    fn leaf_lines(&self, repo: &TreeGit) -> Result<Vec<String>, Error> {
        let mut out = Vec::new();
        for (name, oid) in &self.refs {
            let tree = repo.read_commit(*oid)?.tree;
            let mut todo: Vec<(String, Oid)> = repo
                .list_tree(tree)?
                .into_iter()
                .filter(|e| e.mode == 0o40000 && (e.name == b"lines" || e.name == b"keyed-lines"))
                .map(|e| (String::from_utf8_lossy(&e.name).into_owned(), e.oid))
                .collect();
            // Popped last first: `lines/` before `keyed-lines/`.
            todo.reverse();
            while let Some((path, tree)) = todo.pop() {
                for entry in repo.list_tree(tree)? {
                    let path = format!("{path}/{}", String::from_utf8_lossy(&entry.name));
                    if entry.mode == 0o40000 {
                        todo.push((path, entry.oid));
                    } else {
                        let json: Value = serde_json::from_slice(&repo.read_blob(entry.oid)?)?;
                        let name = self.renumber(name);
                        out.push(format!("leaf {name} {path} {}", self.json(json)));
                    }
                }
            }
        }
        Ok(out)
    }

    /// `value` masked and renumbered, as one line.
    fn json(&self, mut value: Value) -> String {
        mask_json(&mut value, self);
        value.to_string()
    }
}

/// Every record in the journal's segments and carry files, each once.
fn entries(dir: &Path, salt: u32) -> Result<Vec<Raw>, Error> {
    let mut files: Vec<(RecordNo, std::path::PathBuf)> = segment::list(dir)?;
    files.extend(
        segment::list_carries(dir)?
            .into_iter()
            .map(|(_, path)| (RecordNo::ZERO, path)),
    );
    let mut records: BTreeMap<u64, Raw> = BTreeMap::new();
    for (first, path) in files {
        for (record, tail) in frames(&Segment::open(first, &path)?, salt)? {
            let seq = record.seq.get();
            if records.contains_key(&seq) {
                continue;
            }
            let mut suffix = String::new();
            if tail.len > 0 {
                let mut bytes = vec![0; usize::try_from(tail.len).map_err(|_| Error::TooLarge)?];
                tail.pos.read(0, &mut bytes)?;
                let blob = Oid::hash_object(git2::ObjectType::Blob, &bytes)?;
                suffix = format!(" tail={}:{blob}", tail.len);
            }
            let raw = Raw {
                prefix: format!("entry {seq:0WIDTH$}"),
                value: serde_json::json!({"at_ns": record.at_ns, "entry": record.entry}),
                suffix,
            };
            records.insert(seq, raw);
        }
    }
    Ok(records.into_values().collect())
}

/// The checkpoint file's one frame.
fn checkpoint(dir: &Path, salt: u32) -> Result<Vec<Raw>, Error> {
    let path = dir.join(super::journal::compaction::CHECKPOINT);
    let frames = frames(&Segment::open(RecordNo::ZERO, &path)?, salt)?;
    Ok(frames
        .into_iter()
        .map(|(record, _)| Raw {
            prefix: "checkpoint".to_owned(),
            value: serde_json::json!({"at_ns": record.at_ns, "entry": record.entry}),
            suffix: String::new(),
        })
        .collect())
}

/// Each built-log entry.
fn built(path: &Path) -> Result<Vec<Raw>, Error> {
    let (_, entries) = BuiltLog::open(path)?;
    entries
        .into_iter()
        .map(|entry| {
            Ok(Raw {
                prefix: "built".to_owned(),
                value: serde_json::to_value(entry)?,
                suffix: String::new(),
            })
        })
        .collect()
}

/// Every whole frame of `file`, from its start.
fn frames(file: &std::sync::Arc<Segment>, salt: u32) -> Result<Vec<Frame>, Error> {
    let mut out = Vec::new();
    let mut at = 0;
    while let At::Frame(frame, len) = frame_at(file, at, salt, RecordNo::new(u64::MAX))? {
        out.push(*frame);
        at += len;
    }
    Ok(out)
}

/// A message line, its trailer's value `*` when [`MASKED`] names it.
fn mask_trailer(line: &str) -> String {
    match line.split_once(": ") {
        Some((name, _)) if MASKED.contains(&name) => format!("{name}: *"),
        _ => line.to_owned(),
    }
}

/// A message masked, with every commit id it holds written `#`: the part of
/// a commit's sort key that its message gives, before any number is known.
fn mask_message(message: &[u8], known: &BTreeSet<Oid>) -> String {
    let text: Vec<String> = String::from_utf8_lossy(message)
        .lines()
        .map(mask_trailer)
        .collect();
    mask_hex(&text.join("\n"), known)
}

/// `text` with each commit id of `known` it holds written `#`.
fn mask_hex(text: &str, known: &BTreeSet<Oid>) -> String {
    replace_hex(text, |oid| known.contains(&oid).then(|| "#".to_owned()))
}

/// Each field [`MASKED`] names `*`, and each commit id renumbered.
fn mask_json(value: &mut Value, commits: &Commits) {
    match value {
        Value::Object(map) => {
            let fields = std::mem::take(map);
            for (key, mut field) in fields {
                if MASKED.contains(&key.as_str()) {
                    field = Value::String("*".to_owned());
                } else {
                    mask_json(&mut field, commits);
                }
                map.insert(commits.renumber(&key), field);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| mask_json(item, commits)),
        Value::String(text) => *text = commits.renumber(text),
        _ => {}
    }
}

/// `text` with each 40-digit hex run that `with` answers replaced.
fn replace_hex(text: &str, mut with: impl FnMut(Oid) -> Option<String>) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        let run = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            .count();
        if run == 40 {
            let hex = &text[at..at + 40];
            match Oid::from_str(hex).ok().and_then(&mut with) {
                Some(n) => out.push_str(&n),
                None => out.push_str(hex),
            }
            at += 40;
        } else if run > 0 {
            out.push_str(&text[at..at + run]);
            at += run;
        } else {
            let ch = text[at..].chars().next().unwrap_or_default();
            out.push(ch);
            at += ch.len_utf8().max(1);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hex_run_of_forty_is_replaced_and_others_are_kept() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let text = format!("a {oid} b {}x", &oid[..39]);
        let out = replace_hex(&text, |_| Some("#1".to_owned()));
        assert_eq!(out, format!("a #1 b {}x", &oid[..39]));
    }

    #[test]
    fn a_masked_trailer_keeps_its_name() {
        assert_eq!(mask_trailer("Agentfs-Pod: p-1"), "Agentfs-Pod: *");
        assert_eq!(mask_trailer("Agentfs-Tree: root"), "Agentfs-Tree: root");
    }
}
