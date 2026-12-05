//! The engine's history as a replay reads it, from its bare repository (VERIFYING.md,
//! "The model as the conformance suite"): one long-lived `git cat-file`, this
//! crate's own reader of each commit's layout (docs/trees.md, "What a commit
//! holds": `files/`, `lines/` and `names/` under two hashed folders, and each
//! directory's record in `dirs/`), and [`EngineHistory`], the collisions and
//! heads a replay compares. Never the
//! library's bookkeeping (`tree_actor`): the folders are hashed here with `git
//! hash-object`, not the library's code.

use crate::engine_names::EngineNames;
use agentfs_model::calls::{
    CallError, Cause, EntryCollision, GroupShown, History, Kind, Meta, ShownCollision, TreeId,
    gather_collisions, gather_entry_collisions,
};
use agentfs_model::content::{Content, Line, State};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Every file commit, newest first: `rev-list` over every ref but the row
/// chains under `refs/agentfs/`, which hold event commits (docs/trees.md,
/// "Rows and event commits"), and the builder's scratch ref of a batch's
/// event commits, `refs/build/rows`, there while a batch is in flight (a
/// mount's attach is built while the harness reads).
pub const FILE_COMMITS: [&str; 4] = [
    "rev-list",
    "--exclude=refs/agentfs/*",
    "--exclude=refs/build/rows",
    "--all",
];

/// A line version in a commit: the file's identity, the line's, the bytes.
#[derive(Clone, Debug)]
pub(crate) struct FileMap {
    pub(crate) path: String,
    pub(crate) identity: u64,
    pub(crate) lines: Vec<(String, String, Option<Vec<u8>>)>,
    pub(crate) ancestors: BTreeMap<String, Option<String>>,
    /// The file's or link's metadata, the entry's third part.
    pub(crate) meta: Meta,
}

/// One commit, parsed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Commit {
    pub(crate) parents: Vec<String>,
    pub(crate) message: String,
    pub(crate) files: BTreeMap<String, Vec<u8>>,
    pub(crate) maps: BTreeMap<u64, FileMap>,
    /// Each file identity's name history: head, versions.
    pub(crate) names: BTreeMap<u64, (u64, BTreeMap<u64, NameVersion>)>,
    /// Each directory's record by path, the root's (`dirs/root`) at `""`.
    pub(crate) dirs: BTreeMap<String, Meta>,
    /// Each group member by path (docs/trees.md, "What a commit holds"): its
    /// `lines/` leaf's blob and its bytes, read from `pieces/`.
    pub(crate) members: BTreeMap<String, Member>,
}

/// A group's member in a commit: its four-element `lines/` leaf and its
/// bytes, its pieces in index order cut to the leaf's length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) leaf: String,
    pub(crate) bytes: Vec<u8>,
    /// Its identity and its opaque value's version: the point that wrote it.
    pub(crate) version: (u64, u64),
}

/// A member's piece: 4 KiB (docs/trees.md, "What a commit holds").
pub const PIECE: u64 = 4096;

#[derive(Clone, Debug)]
pub(crate) struct NameVersion {
    pub(crate) path: Option<String>,
    pub(crate) over: Option<u64>,
}

impl Commit {
    pub(crate) fn trailers(&self, key: &str) -> Vec<&str> {
        let prefix = format!("{key}: ");
        self.message
            .lines()
            .filter_map(|l| l.strip_prefix(prefix.as_str()))
            .collect()
    }

    pub(crate) fn holds_line(&self, file: u64, version: &str) -> bool {
        self.maps
            .get(&file)
            .is_some_and(|m| m.lines.iter().any(|l| l.0 == version))
    }

    pub(crate) fn name_path(&self, file: u64) -> Option<&str> {
        let (head, versions) = self.names.get(&file)?;
        versions.get(head)?.path.as_deref()
    }

    pub(crate) fn holds_name(&self, file: u64, version: u64) -> bool {
        self.names.get(&file).is_some_and(|(h, _)| *h == version)
    }

    pub(crate) fn holds(&self, v: &Version) -> bool {
        match v {
            Version::Line { file, version } => self.holds_line(*file, version),
            Version::Name { file, version } => self.holds_name(*file, *version),
            Version::Entry { path } => match path.strip_suffix('/') {
                Some(dir) => self.dirs.contains_key(dir),
                None => self.files.contains_key(path),
            },
            Version::Opaque { file, version } => {
                self.members
                    .values()
                    .any(|m| m.version == (*file, *version))
                    // A file kept whole (R17.1): its one line's version.
                    || self.holds_line(*file, &format!("o{version}"))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Version {
    Line {
        file: u64,
        version: String,
    },
    Name {
        file: u64,
        version: u64,
    },
    /// An entry rules 13 and 14 judged, the winner of a whole loss they decided:
    /// a file's path, or a directory's and a `/`.
    Entry {
        path: String,
    },
    /// A group member's point, won or lost whole (R16.2): the member's
    /// identity and the point's event.
    Opaque {
        file: u64,
        version: u64,
    },
}

impl Version {
    pub(crate) fn parse(v: &Value) -> Result<Self, String> {
        let number = |x: &Value| x.as_u64().ok_or_else(|| format!("bad version {v}"));
        if let Some(line) = v.get("Line") {
            Ok(Self::Line {
                file: number(&line["file"])?,
                version: line["version"]
                    .as_str()
                    .ok_or_else(|| format!("bad version {v}"))?
                    .to_owned(),
            })
        } else if let Some(name) = v.get("Name") {
            Ok(Self::Name {
                file: number(&name["file"])?,
                version: number(&name["version"])?,
            })
        } else if let Some(opaque) = v.get("Opaque") {
            Ok(Self::Opaque {
                file: number(&opaque["file"])?,
                version: number(&opaque["version"])?,
            })
        } else if let Some(entry) = v.get("Entry") {
            Ok(Self::Entry {
                path: entry["path"]
                    .as_str()
                    .ok_or_else(|| format!("bad version {v}"))?
                    .to_owned(),
            })
        } else {
            Err(format!("bad version {v}"))
        }
    }

    /// The file a line or name version is of; none for an entry.
    pub(crate) fn file(&self) -> Option<u64> {
        match self {
            Self::Line { file, .. } | Self::Name { file, .. } | Self::Opaque { file, .. } => {
                Some(*file)
            }
            Self::Entry { .. } => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Decision {
    pub(crate) lost: Version,
    pub(crate) winner: Version,
    pub(crate) whole: bool,
}

/// A loss by rule 13 or 14: `{"cause":..,"path":..}`, its path a file's or a
/// directory's and a `/`.
#[derive(Clone, Debug)]
pub(crate) struct EntryDecision {
    pub(crate) cause: Cause,
    pub(crate) path: String,
}

/// A commit's recorded decisions: of line and name versions, and of entries.
pub(crate) fn all_decisions(c: &Commit) -> Result<(Vec<Decision>, Vec<EntryDecision>), String> {
    let (mut versions, mut entries) = (Vec::new(), Vec::new());
    for json in c.trailers("Agentfs-Collisions") {
        let parsed: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        for d in parsed.as_array().ok_or("collisions are not a list")? {
            if let Some(cause) = d["cause"].as_str() {
                entries.push(EntryDecision {
                    cause: Cause::from_word(cause).ok_or_else(|| format!("bad cause {d}"))?,
                    path: d["path"]
                        .as_str()
                        .ok_or_else(|| format!("bad entry {d}"))?
                        .to_owned(),
                });
                continue;
            }
            versions.push(Decision {
                lost: Version::parse(&d["lost"])?,
                winner: Version::parse(&d["winner"])?,
                whole: d["kind"] == "Whole",
            });
        }
    }
    Ok((versions, entries))
}

/// Metadata as history holds it: `{"kind":"file","mode":"0644","uid":0,"gid":0}`.
pub(crate) fn parse_meta(v: &Value) -> Result<Meta, String> {
    let bad = || format!("bad metadata {v}");
    let kind = match v["kind"].as_str().ok_or_else(bad)? {
        "file" => Kind::File,
        "symlink" => Kind::Symlink,
        "dir" => Kind::Dir,
        _ => return Err(bad()),
    };
    let mode = v["mode"]
        .as_str()
        .filter(|m| m.len() == 4)
        .ok_or_else(bad)?;
    let number = |k: &str| {
        v[k].as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(bad)
    };
    Ok(Meta {
        kind,
        mode: u32::from_str_radix(mode, 8).map_err(|_| bad())?,
        uid: number("uid")?,
        gid: number("gid")?,
    })
}

/// One long-lived `git cat-file --batch`, and short `git` commands.
pub(crate) struct Git {
    dir: PathBuf,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    /// Each name's blob id, once asked of `git hash-object`.
    hashes: BTreeMap<String, String>,
}

impl Git {
    pub(crate) fn new(dir: &Path) -> Result<Self, String> {
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let input = child.stdin.take().ok_or("no stdin")?;
        let output = BufReader::new(child.stdout.take().ok_or("no stdout")?);
        Ok(Self {
            dir: dir.to_owned(),
            child,
            input,
            output,
            hashes: BTreeMap::new(),
        })
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&self.dir)
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        String::from_utf8(out.stdout).map_err(|e| e.to_string())
    }

    pub(crate) fn object(&mut self, name: &str) -> Result<Vec<u8>, String> {
        writeln!(self.input, "{name}").map_err(|e| e.to_string())?;
        self.input.flush().map_err(|e| e.to_string())?;
        let mut header = String::new();
        self.output
            .read_line(&mut header)
            .map_err(|e| e.to_string())?;
        let size: usize = header
            .trim_end()
            .rsplit(' ')
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("{name}: {header:?}"))?;
        let mut bytes = vec![0; size + 1];
        self.output
            .read_exact(&mut bytes)
            .map_err(|e| e.to_string())?;
        bytes.pop();
        Ok(bytes)
    }

    /// Commit `oid`'s parents and message only.
    pub(crate) fn header(&mut self, oid: &str) -> Result<Commit, String> {
        let raw = self.object(oid)?;
        let raw = String::from_utf8_lossy(&raw);
        let (head, message) = raw.split_once("\n\n").unwrap_or((&raw, ""));
        let parents = head
            .lines()
            .filter_map(|l| l.strip_prefix("parent "))
            .map(str::to_owned)
            .collect();
        Ok(Commit {
            parents,
            message: message.to_owned(),
            ..Commit::default()
        })
    }

    /// `<aa>/<bb>`: hex digits 1-2 and 3-4 of `git hash-object --stdin` of
    /// `name`, the folders the layout keeps it in.
    fn folders(&mut self, name: &str) -> Result<String, String> {
        let hex = self.hash(name)?;
        Ok(format!("{}/{}", &hex[..2], &hex[2..4]))
    }

    /// `git hash-object --stdin` of `name`: its blob id.
    fn hash(&mut self, name: &str) -> Result<String, String> {
        if let Some(hex) = self.hashes.get(name) {
            return Ok(hex.clone());
        }
        let mut child = Command::new("git")
            .args(["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .take()
            .ok_or("no stdin")?
            .write_all(name.as_bytes())
            .map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        let hex = String::from_utf8(out.stdout).map_err(|e| e.to_string())?;
        let hex = hex.trim().to_owned();
        if !out.status.success() || hex.len() < 4 {
            return Err(format!("git hash-object of {name:?}: {hex:?}"));
        }
        self.hashes.insert(name.to_owned(), hex.clone());
        Ok(hex)
    }

    /// Every blob under `top/` of commit `oid`: its name and object. A blob
    /// outside the folders its name hashes to is a layout the engine never
    /// writes.
    fn leaves(&mut self, oid: &str, top: &str) -> Result<Vec<(String, String)>, String> {
        let listing = self.run(&[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            oid,
            &format!("{top}/"),
        ])?;
        let mut leaves = Vec::new();
        for record in listing.split_terminator('\0') {
            let (meta, path) = record.split_once('\t').ok_or_else(|| record.to_owned())?;
            let blob = meta.rsplit(' ').next().ok_or_else(|| record.to_owned())?;
            let mut parts = path.splitn(4, '/');
            let (Some(_), Some(aa), Some(bb), Some(name)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(format!("{oid:.7}: {path} is not {top}/<aa>/<bb>/<name>"));
            };
            if self.folders(name)? != format!("{aa}/{bb}") {
                return Err(format!("{oid:.7}: {path} is not in its name's folders"));
            }
            leaves.push((name.to_owned(), blob.to_owned()));
        }
        Ok(leaves)
    }

    pub(crate) fn commit(&mut self, oid: &str) -> Result<Commit, String> {
        let header = self.header(oid)?;
        // The root commit has no envelope and holds no file: its tree is the
        // root directory's record alone.
        if header.trailers("Agentfs-Format").is_empty() {
            for line in self.run(&["ls-tree", "-r", "--full-tree", oid])?.lines() {
                let (_, path) = line.split_once('\t').ok_or_else(|| line.to_owned())?;
                if path != "dirs/root" {
                    return Err(format!("{oid:.7}: the root commit holds {path}"));
                }
            }
            let mut commit = header;
            commit.dirs = self.dirs(oid)?;
            return Ok(commit);
        }
        let mut commit = header;
        commit.dirs = self.dirs(oid)?;
        for (name, blob) in self.leaves(oid, "files")? {
            if keyed(&name) {
                return Err(format!("{oid:.7}: {name}, which git refuses, under files/"));
            }
            let bytes = self.object(&blob)?;
            commit.files.insert(name, bytes);
        }
        // A path git refuses (a `.git` spelling) is keyed: `keyed-lines/`
        // holds its path, `keyed-files/` its bytes under the same key.
        let keyed_leaves = self.keyed_leaves(oid)?;
        let by_key: BTreeMap<&str, &str> = keyed_leaves
            .iter()
            .map(|(key, path, ..)| (key.as_str(), path.as_str()))
            .collect();
        for (key, blob) in self.keyed(oid, "keyed-files")? {
            let path = by_key
                .get(key.as_str())
                .ok_or_else(|| format!("{oid:.7}: keyed-files/ {key} with no keyed leaf"))?;
            let bytes = self.object(&blob)?;
            commit.files.insert((*path).to_owned(), bytes);
        }
        if !self.keyed(oid, "keyed-pieces")?.is_empty() {
            return Err(format!("{oid:.7}: keyed pieces, which no replay makes"));
        }
        for (file, blob) in self.leaves(oid, "names")? {
            let history: Value =
                serde_json::from_slice(&self.object(&blob)?).map_err(|e| e.to_string())?;
            let file: u64 = file.parse().map_err(|_| "bad file identity")?;
            let head = history["head"].as_u64().ok_or("bad name head")?;
            let mut versions = BTreeMap::new();
            for (n, v) in history["versions"].as_object().ok_or("bad name versions")? {
                versions.insert(
                    n.parse::<u64>().map_err(|_| "bad name version")?,
                    NameVersion {
                        path: v["path"].as_str().map(str::to_owned),
                        over: v["over"].as_u64(),
                    },
                );
            }
            commit.names.insert(file, (head, versions));
        }
        let mut lengths = BTreeMap::new();
        let mut leaves = Vec::new();
        for (path, blob) in self.leaves(oid, "lines")? {
            if keyed(&path) {
                return Err(format!("{oid:.7}: {path}, which git refuses, under lines/"));
            }
            let entry: Value =
                serde_json::from_slice(&self.object(&blob)?).map_err(|e| e.to_string())?;
            leaves.push((path, blob, entry));
        }
        let any_keyed = !keyed_leaves.is_empty();
        for (_, path, blob, entry) in keyed_leaves {
            leaves.push((path, blob, entry));
        }
        for (path, blob, entry) in leaves {
            // A file kept whole (R17.1): [identity, value, meta, {"whole": {}}],
            // its bytes in `files/` as a lines file's.
            if entry.get(3) == Some(&serde_json::json!({"whole": {}})) {
                let bytes = commit
                    .files
                    .get(&path)
                    .ok_or_else(|| format!("{oid:.7}: whole {path} with no file"))?;
                let map = parse_whole(&path, &entry, bytes)
                    .map_err(|e| format!("{oid:.7} {path}: {e}"))?;
                if commit.name_path(map.identity) != Some(path.as_str()) {
                    return Err(format!(
                        "{oid:.7}: whole {path} names file {}, whose name is elsewhere",
                        map.identity
                    ));
                }
                commit.maps.insert(map.identity, map);
                continue;
            }
            // A member's leaf: [identity, value, meta, {"pieces": ...}].
            if let Some(kept) = entry.get(3) {
                let length = member_length(kept).map_err(|e| format!("{oid:.7} {path}: {e}"))?;
                if commit.files.contains_key(&path) {
                    return Err(format!("{oid:.7}: member {path} has a files/ entry"));
                }
                let version = (entry[0].as_u64(), entry[1]["version"].as_u64());
                let (Some(identity), Some(version)) = version else {
                    return Err(format!("{oid:.7}: member {path}'s leaf names no version"));
                };
                lengths.insert(path, (blob, length, (identity, version)));
                continue;
            }
            let bytes = commit
                .files
                .get(&path)
                .ok_or_else(|| format!("{oid:.7}: lines of {path} with no file"))?;
            let map = parse_map(&path, &entry, bytes).map_err(|e| format!("{oid} {path}: {e}"))?;
            if commit.name_path(map.identity) != Some(path.as_str()) {
                return Err(format!(
                    "{oid:.7}: lines of {path} name file {}, whose name is elsewhere",
                    map.identity
                ));
            }
            commit.maps.insert(map.identity, map);
        }
        commit.members = self.members(oid, lengths)?;
        // envelope-4 exactly where a keyed entry is, else envelope-3 exactly
        // where a member is, else envelope-2.
        let want = if any_keyed {
            "envelope-4"
        } else if !commit.members.is_empty() {
            "envelope-3"
        } else {
            "envelope-2"
        };
        if commit.trailers("Agentfs-Format") != [want] {
            return Err(format!(
                "{oid:.7}: {} members, keyed entries {any_keyed}, under Agentfs-Format {:?}",
                commit.members.len(),
                commit.trailers("Agentfs-Format")
            ));
        }
        Ok(commit)
    }

    /// Every blob under `top/` (`keyed-files`, `keyed-lines`, `keyed-pieces`) of
    /// commit `oid`: `<top>/<aa>/<bb>/<key>`, `aa` and `bb` the key's first four
    /// digits; by key.
    fn keyed(&mut self, oid: &str, top: &str) -> Result<BTreeMap<String, String>, String> {
        let listing = self.run(&[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            oid,
            &format!("{top}/"),
        ])?;
        let mut out = BTreeMap::new();
        for record in listing.split_terminator('\0') {
            let (meta, path) = record.split_once('\t').ok_or_else(|| record.to_owned())?;
            let blob = meta.rsplit(' ').next().ok_or_else(|| record.to_owned())?;
            let parts: Vec<&str> = path.split('/').collect();
            let [_, aa, bb, key] = parts[..] else {
                return Err(format!("{oid:.7}: {path} is not {top}/<aa>/<bb>/<key>"));
            };
            if key.len() < 4 || key[..2] != *aa || key[2..4] != *bb {
                return Err(format!("{oid:.7}: {path} is not in its key's folders"));
            }
            out.insert(key.to_owned(), blob.to_owned());
        }
        Ok(out)
    }

    /// Every `keyed-lines/` leaf of commit `oid`, `{"path": <path>, "leaf":
    /// <leaf>}`: its key and path, which git refuses and whose blob id is the
    /// key, with its blob and inner leaf.
    fn keyed_leaves(&mut self, oid: &str) -> Result<Vec<(String, String, String, Value)>, String> {
        let mut out = Vec::new();
        for (key, blob) in self.keyed(oid, "keyed-lines")? {
            let entry: Value =
                serde_json::from_slice(&self.object(&blob)?).map_err(|e| e.to_string())?;
            let path = entry["path"]
                .as_str()
                .ok_or_else(|| format!("{oid:.7}: keyed leaf {key} holds no path"))?;
            if self.hash(path)? != key || !keyed(path) {
                return Err(format!("{oid:.7}: keyed leaf {key} holds {path}"));
            }
            out.push((key, path.to_owned(), blob, entry["leaf"].clone()));
        }
        Ok(out)
    }

    /// Each member of commit `oid`, from its leaf's length (`lengths`: path
    /// to leaf blob and length) and its pieces: exactly ceil(length/4096),
    /// every index present, none of a path with no leaf.
    fn members(
        &mut self,
        oid: &str,
        lengths: BTreeMap<String, (String, u64, (u64, u64))>,
    ) -> Result<BTreeMap<String, Member>, String> {
        let mut pieces = self.pieces(oid)?;
        let mut out = BTreeMap::new();
        for (path, (leaf, length, version)) in lengths {
            let held = pieces.remove(&path).unwrap_or_default();
            let want = length.div_ceil(PIECE);
            let indexes: Vec<u64> = held.keys().copied().collect();
            if indexes != (0..want).collect::<Vec<_>>() {
                return Err(format!(
                    "{oid:.7}: member {path} of {length} bytes holds pieces {indexes:?}"
                ));
            }
            let mut bytes = Vec::with_capacity(length as usize);
            for blob in held.values() {
                bytes.extend(self.object(blob)?);
            }
            if (bytes.len() as u64) < length {
                return Err(format!(
                    "{oid:.7}: member {path}'s pieces hold {} of its {length} bytes",
                    bytes.len()
                ));
            }
            bytes.truncate(length as usize);
            out.insert(
                path,
                Member {
                    leaf,
                    bytes,
                    version,
                },
            );
        }
        if let Some(path) = pieces.keys().next() {
            return Err(format!("{oid:.7}: pieces of {path}, no member's"));
        }
        Ok(out)
    }

    /// Every piece under `pieces/` of commit `oid`, by member path and
    /// index: `pieces/<aa>/<bb>/<path>/<i>`, the index eight hex digits in
    /// four folders, the path in the folders its name hashes to.
    fn pieces(&mut self, oid: &str) -> Result<BTreeMap<String, BTreeMap<u64, String>>, String> {
        let listing = self.run(&["ls-tree", "-r", "-z", "--full-tree", oid, "pieces/"])?;
        let mut out: BTreeMap<String, BTreeMap<u64, String>> = BTreeMap::new();
        for record in listing.split_terminator('\0') {
            let (meta, path) = record.split_once('\t').ok_or_else(|| record.to_owned())?;
            let blob = meta.rsplit(' ').next().ok_or_else(|| record.to_owned())?;
            let parts: Vec<&str> = path.split('/').collect();
            let bad = || format!("{oid:.7}: {path} is not pieces/<aa>/<bb>/<path>/<i>");
            if parts.len() < 8 || parts[0] != "pieces" {
                return Err(bad());
            }
            let (aa, bb) = (parts[1], parts[2]);
            let (name, index) = parts[3..].split_at(parts.len() - 7);
            let name = name.join("/");
            if index.iter().any(|d| d.len() != 2) {
                return Err(bad());
            }
            let index = u64::from_str_radix(&index.concat(), 16).map_err(|_| bad())?;
            if self.folders(&name)? != format!("{aa}/{bb}") {
                return Err(format!("{oid:.7}: {path} is not in its name's folders"));
            }
            out.entry(name).or_default().insert(index, blob.to_owned());
        }
        Ok(out)
    }
}

/// A member leaf's fourth element, `{"pieces": {"piece": 4096, "length": n}}`:
/// its length.
fn member_length(kept: &Value) -> Result<u64, String> {
    let pieces = &kept["pieces"];
    if pieces["piece"].as_u64() != Some(PIECE) {
        return Err(format!(
            "a member's leaf names piece size {}",
            pieces["piece"]
        ));
    }
    pieces["length"]
        .as_u64()
        .ok_or_else(|| format!("a member's leaf has no length: {kept}"))
}

impl Git {
    /// Every directory record of commit `oid`: `dirs/root`, and each
    /// `dirs/<aa>/<bb>/<key>` whose `key` is its recorded path's whole blob
    /// id, in the folders that id starts with. Any other blob under `dirs/`
    /// is a layout the engine never writes.
    fn dirs(&mut self, oid: &str) -> Result<BTreeMap<String, Meta>, String> {
        let listing = self.run(&["ls-tree", "-r", "-z", "--full-tree", oid, "dirs/"])?;
        let mut dirs = BTreeMap::new();
        for record in listing.split_terminator('\0') {
            let (head, path) = record.split_once('\t').ok_or_else(|| record.to_owned())?;
            let blob = head.rsplit(' ').next().ok_or_else(|| record.to_owned())?;
            let meta: Value =
                serde_json::from_slice(&self.object(blob)?).map_err(|e| e.to_string())?;
            let dir = meta["path"]
                .as_str()
                .ok_or_else(|| format!("{oid:.7}: {path} names no path"))?
                .to_owned();
            match path.split('/').collect::<Vec<_>>().as_slice() {
                ["dirs", "root"] if dir.is_empty() => {}
                ["dirs", aa, bb, leaf] if !dir.is_empty() => {
                    let key = self.hash(&dir)?;
                    if key != *leaf || !key.starts_with(&format!("{aa}{bb}")) {
                        return Err(format!("{oid:.7}: {path} is not at {dir:?}'s key"));
                    }
                }
                _ => return Err(format!("{oid:.7}: {path} is not dirs/<aa>/<bb>/<key>")),
            }
            let meta = parse_meta(&meta).map_err(|e| format!("{oid:.7} {path}: {e}"))?;
            if meta.kind != Kind::Dir {
                return Err(format!("{oid:.7}: {path} records a {:?}", meta.kind));
            }
            dirs.insert(dir, meta);
        }
        Ok(dirs)
    }
}

impl Drop for Git {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The version `n` after `version` (`"<event>:<index>"`) in its event's numbering.
fn nth(version: &str, n: u64) -> Result<String, String> {
    if n == 0 {
        return Ok(version.to_owned());
    }
    let (event, index) = version.split_once(':').ok_or("bad version")?;
    let index: u64 = index.parse().map_err(|_| "bad version")?;
    Ok(format!("{event}:{}", index + n))
}

/// A `lines/` entry, `[identity, line map, meta]`, over the file's bytes. The map is
/// runs of lines whose identities and versions number on; each live line ends
/// at a newline, or after `open` bytes for a run's last line that has none; the
/// ancestors are runs too (docs/trees.md, "What a commit holds").
pub(crate) fn parse_map(path: &str, entry: &Value, bytes: &[u8]) -> Result<FileMap, String> {
    let identity = entry[0].as_u64().ok_or("bad identity")?;
    let meta = parse_meta(&entry[2])?;
    if meta.kind == Kind::Dir {
        return Err("a directory's metadata on a file".into());
    }
    let map = &entry[1];
    let mut rest = bytes;
    let mut lines = Vec::new();
    for run in map["lines"].as_array().ok_or("bad lines")? {
        let first = run["identity"].as_str().ok_or("bad line identity")?;
        let version = run["version"].as_str().ok_or("bad version")?;
        let count = run["count"].as_u64().ok_or("bad count")?;
        let dead = run["dead"].as_bool().unwrap_or(false);
        for i in 0..count {
            let bytes = if dead {
                None
            } else {
                let len = match run["open"].as_u64() {
                    Some(open) if i + 1 == count => open as usize,
                    _ => {
                        rest.iter()
                            .position(|b| *b == b'\n')
                            .ok_or("a live line past the file's bytes")?
                            + 1
                    }
                };
                if len > rest.len() {
                    return Err("a live line past the file's bytes".into());
                }
                let (line, after) = rest.split_at(len);
                rest = after;
                Some(line.to_vec())
            };
            lines.push((nth(version, i)?, nth(first, i)?, bytes));
        }
    }
    if !rest.is_empty() {
        return Err("bytes past the map's live lines".into());
    }
    let mut ancestors = BTreeMap::new();
    for run in map["ancestors"].as_array().ok_or("bad ancestors")? {
        let version = run["version"].as_str().ok_or("bad version")?;
        let over = run["over"].as_str();
        for i in 0..run["count"].as_u64().ok_or("bad count")? {
            ancestors.insert(nth(version, i)?, over.map(|o| nth(o, i)).transpose()?);
        }
    }
    Ok(FileMap {
        path: path.to_owned(),
        identity,
        lines,
        ancestors,
        meta,
    })
}

/// Whether history keys `path`'s entries: git refuses one of its components
/// (a `.git` spelling), as the shared kernel says.
fn keyed(path: &str) -> bool {
    use agentfs_contracts::paths::{StoredAt, TreeName, stored_at};
    TreeName::new(path).is_ok_and(|p| matches!(stored_at(&p), StoredAt::Keyed(_)))
}

/// A file kept whole's leaf, `[identity, {"version": e, "history": {e: over}},
/// meta, {"whole": {}}]`, over its bytes: one line holding every byte (as the
/// model keeps it, R17.1), its versions the opaque value's, `o<e>`.
pub(crate) fn parse_whole(path: &str, entry: &Value, bytes: &[u8]) -> Result<FileMap, String> {
    let identity = entry[0].as_u64().ok_or("bad identity")?;
    let meta = parse_meta(&entry[2])?;
    let version = entry[1]["version"].as_u64().ok_or("bad version")?;
    let mut ancestors = BTreeMap::new();
    for (e, over) in entry[1]["history"].as_object().ok_or("bad history")? {
        let e: u64 = e.parse().map_err(|_| "bad history version")?;
        ancestors.insert(format!("o{e}"), over.as_u64().map(|o| format!("o{o}")));
    }
    if !ancestors.contains_key(&format!("o{version}")) {
        return Err("its version is not in its history".into());
    }
    Ok(FileMap {
        path: path.to_owned(),
        identity,
        lines: vec![(
            format!("o{version}"),
            format!("whole-{identity}"),
            Some(bytes.to_vec()),
        )],
        ancestors,
        meta,
    })
}

/// A file in the model's terms, so its pure checks apply. Its name is one more
/// line, its ids this file's own.
pub(crate) fn content(c: &Commit, file: u64) -> Option<Content> {
    let map = c.maps.get(&file)?;
    let (head, versions) = c.names.get(&file)?;
    let named = versions.get(head)?;
    let name = Line {
        id: format!("name{head}"),
        line: format!("name-of-{file}"),
        over: named.over.map(|o| format!("name{o}")),
        state: named.path.clone().map_or(State::Gone, State::Live),
    };
    let lines = map
        .lines
        .iter()
        .map(|(version, identity, bytes)| Line {
            id: version.clone(),
            line: identity.clone(),
            over: map.ancestors.get(version).cloned().flatten(),
            state: bytes.as_ref().map_or(State::Gone, |b| {
                State::Live(String::from_utf8_lossy(b).into_owned())
            }),
        })
        .collect();
    Some(Content { name, lines })
}

pub(crate) fn descends<'a>(map: &'a FileMap, mut version: &'a str, from: &str) -> bool {
    loop {
        if version == from {
            return true;
        }
        match map.ancestors.get(version) {
            Some(Some(over)) => version = over,
            _ => return false,
        }
    }
}

/// Group `group`'s members in commit `c`: the database and each name its
/// SQLite group kind derives from it (`<group>-wal`, `<group>-journal`, ...).
fn group_members(c: &Commit, group: &str) -> BTreeMap<String, Member> {
    c.members
        .iter()
        .filter(|(p, _)| {
            p.as_str() == group
                || p.strip_prefix(group)
                    .is_some_and(|rest| rest.starts_with('-'))
        })
        .map(|(p, m)| (p.clone(), m.clone()))
        .collect()
}

/// The engine's collisions and heads, read from its bare repository after each
/// call. A landing's lost lines come from the `Agentfs-Collisions` it records (R3b,
/// R3e), each live line's bytes from the incoming commit, its tree from
/// `Agentfs-Tree`.
pub struct EngineHistory {
    git: Git,
    names: EngineNames,
    refs: String,
    seen: BTreeSet<String>,
    lost: Vec<ShownCollision>,
    lost_entries: Vec<EntryCollision>,
    /// Each commit read for its groups, by id.
    commits: BTreeMap<String, Commit>,
    /// On a mount, each tree's one writer of the trace's group calls
    /// ([`EngineHistory::viewed`]).
    viewed: BTreeMap<TreeId, String>,
}

/// Whether `writer` is a view's client (`<label>#<n>@<launcher>/<tree>`).
fn a_views_client(writer: &str) -> bool {
    writer
        .split_once('#')
        .and_then(|(_, rest)| rest.split_once('@'))
        .is_some_and(|(n, at)| n.parse::<u64>().is_ok() && at.contains('/'))
}

impl EngineHistory {
    /// Over the bare repository at `repo`, its trees named by `names`.
    pub fn new(repo: &Path, names: EngineNames) -> Result<EngineHistory, String> {
        Ok(EngineHistory {
            git: Git::new(repo)?,
            names,
            refs: String::new(),
            seen: BTreeSet::new(),
            lost: Vec::new(),
            lost_entries: Vec::new(),
            commits: BTreeMap::new(),
            viewed: BTreeMap::new(),
        })
    }

    /// Read through a mount, whose calls are one view's client in each tree
    /// (`agentfs_conformance::group_writers`): a point named by a view's client
    /// reads as `writers`' writer of its tree. Any other writer reads as it
    /// is, agentfs's own (a restart's recovery point, which the model names by
    /// the volume too) among them, so a point of the trace's writer, or of
    /// none, still differs.
    #[must_use]
    pub fn viewed(mut self, writers: BTreeMap<TreeId, String>) -> Self {
        self.viewed = writers;
        self
    }

    /// The writer the trace names for a point `writer` made in tree `t`.
    fn traced_writer(&self, t: TreeId, writer: String) -> String {
        match self.viewed.get(&t) {
            Some(traced) if a_views_client(&writer) => traced.clone(),
            _ => writer,
        }
    }

    fn read(&mut self, oid: &str) -> Result<Commit, String> {
        if let Some(c) = self.commits.get(oid) {
            return Ok(c.clone());
        }
        let c = self.git.commit(oid)?;
        self.commits.insert(oid.to_owned(), c.clone());
        Ok(c)
    }

    /// Group `group` as tree `t`'s head holds it (rule 16): its members
    /// there, and the writer of the point that recorded them, the newest
    /// `Point by` commit on the head's first parents whose members of the
    /// group differ from its parent's. None before any point, and once a
    /// point found no member: the group is unadopted.
    pub fn group_at(&mut self, t: TreeId, group: &str) -> Result<Option<GroupShown>, String> {
        self.refresh()?;
        let branch = self.names.branch(t).map_err(|e| e.to_string())?;
        let head = self.git.run(&["rev-parse", &branch])?.trim().to_owned();
        let at_head = self.read(&head)?;
        if group_members(&at_head, group).is_empty() {
            return Ok(None);
        }
        let mut oid = head;
        loop {
            let c = self.read(&oid)?;
            let Some(parent) = c.parents.first().cloned() else {
                return Ok(None);
            };
            let before = self.read(&parent)?;
            if c.message.starts_with("Point by ")
                && group_members(&c, group) != group_members(&before, group)
            {
                let writer = self.traced_writer(t, c.trailers("Agentfs-Writer").concat());
                return Ok(Some(GroupShown {
                    writer,
                    members: group_members(&at_head, group)
                        .into_iter()
                        .map(|(p, m)| (p, m.bytes))
                        .collect(),
                }));
            }
            oid = parent;
        }
    }

    /// After a ref moved: the forks, and each new landing's lost lines.
    fn refresh(&mut self) -> Result<(), String> {
        let refs = self.git.run(&["for-each-ref"])?;
        if refs == self.refs {
            return Ok(());
        }
        let forks = self.git.run(&EngineNames::LIST_FORKS)?;
        self.names.read_forks(&forks).map_err(|e| e.to_string())?;
        // Every file commit: the row chains hold event commits only.
        for oid in self.git.run(&FILE_COMMITS)?.lines() {
            if self.seen.insert(oid.to_owned())
                && self.git.header(oid)?.trailers("Agentfs-Cause") == ["Landing"]
            {
                self.landing(oid)?;
            }
        }
        self.refs = refs;
        Ok(())
    }

    fn landing(&mut self, oid: &str) -> Result<(), String> {
        let c = self.git.commit(oid)?;
        let [_, incoming] = c.parents.as_slice() else {
            return Err(format!("{oid:.7}: a landing without two parents"));
        };
        let incoming = self.git.commit(incoming)?;
        let name = c.trailers("Agentfs-Tree").join("");
        let tree = self
            .names
            .tree(&name)
            .ok_or_else(|| format!("{oid:.7}: a landing in {name:?}, no tree of the trace"))?;
        let (versions, entries) = all_decisions(&c)?;
        self.lost_entries
            .extend(entries.into_iter().map(|d| EntryCollision {
                tree,
                cause: d.cause,
                path: d.path,
            }));
        for d in versions {
            let path = match (&d.lost, d.lost.file()) {
                (Version::Entry { path }, _) => path.clone(),
                (_, Some(file)) => c
                    .name_path(file)
                    .or(incoming.name_path(file))
                    .unwrap_or_default()
                    .to_owned(),
                (_, None) => String::new(),
            };
            let lost_bytes = match &d.lost {
                Version::Line { file, version } => incoming
                    .maps
                    .get(file)
                    .and_then(|m| m.lines.iter().find(|l| l.0 == *version))
                    .and_then(|l| l.2.clone())
                    .into_iter()
                    .collect(),
                // A member's loss is the group's, which shows no bytes.
                Version::Name { .. } | Version::Entry { .. } | Version::Opaque { .. } => Vec::new(),
            };
            self.lost.push(ShownCollision {
                tree,
                path,
                lost_bytes,
                whole: d.whole,
            });
        }
        Ok(())
    }
}

impl<T: ?Sized> History<T> for EngineHistory {
    fn collisions(&mut self, _: &T) -> Result<Vec<ShownCollision>, CallError> {
        self.refresh().map_err(CallError::new)?;
        Ok(gather_collisions(self.lost.iter().cloned()))
    }

    fn entry_collisions(&mut self, _: &T) -> Result<Vec<EntryCollision>, CallError> {
        self.refresh().map_err(CallError::new)?;
        Ok(gather_entry_collisions(self.lost_entries.iter().cloned()))
    }

    fn head(&mut self, _: &T, t: TreeId) -> Result<(String, usize), CallError> {
        self.refresh().map_err(CallError::new)?;
        let oid = self
            .git
            .run(&["rev-parse", &self.names.branch(t)?])
            .map_err(CallError::new)?;
        let head = self.git.header(oid.trim()).map_err(CallError::new)?;
        Ok((head.trailers("Agentfs-Cause").concat(), head.parents.len()))
    }
    fn group(&mut self, _: &T, t: TreeId, group: &str) -> Result<Option<GroupShown>, CallError> {
        self.group_at(t, group).map_err(CallError::new)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A bare repository whose commits the real `one_writer` reads.
    pub(crate) struct Repo {
        dir: tempfile::TempDir,
    }

    impl Repo {
        /// The repository's directory.
        pub(crate) fn path(&self) -> &Path {
            self.dir.path()
        }

        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let status = Command::new("git")
                .args(["init", "--bare", "-q"])
                .arg(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
            Self { dir }
        }

        pub(crate) fn git(&self, args: &[&str], input: &[u8]) -> String {
            let mut child = Command::new("git")
                .arg("--git-dir")
                .arg(self.dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "agentfs")
                .env("GIT_AUTHOR_EMAIL", "agentfs@localhost")
                .env("GIT_COMMITTER_NAME", "agentfs")
                .env("GIT_COMMITTER_EMAIL", "agentfs@localhost")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        /// A commit with `parents`, `cause` and, for file 1, the line versions it
        /// holds; `None` for a tree that ended the file.
        pub(crate) fn commit(
            &self,
            parents: &[&str],
            cause: &str,
            lines: Option<&[&str]>,
        ) -> String {
            self.commit_with(parents, cause, lines, "")
        }

        /// [`Repo::commit`] with `extra` trailers after its own.
        pub(crate) fn commit_with(
            &self,
            parents: &[&str],
            cause: &str,
            lines: Option<&[&str]>,
            extra: &str,
        ) -> String {
            // File 1 at `a` (`git hash-object` gives 2e65...), its name history
            // at `1` (56a6...).
            let (map, history) = match lines {
                Some(lines) => {
                    let lines: Vec<String> = lines
                        .iter()
                        .map(|v| format!(r#"{{"identity":"{v}","version":"{v}","count":1}}"#))
                        .collect();
                    let ancestors: Vec<String> = lines_versions(&lines);
                    (
                        Some(format!(
                            r#"[1,{{"lines":[{}],"ancestors":[{}]}},{{"kind":"file","mode":"0644","uid":0,"gid":0}}]"#,
                            lines.join(","),
                            ancestors.join(",")
                        )),
                        r#"{"head":1,"versions":{"1":{"path":"a","over":null}}}"#.to_owned(),
                    )
                }
                None => (
                    None,
                    r#"{"head":2,"versions":{"2":{"path":null,"over":1}}}"#.to_owned(),
                ),
            };
            let blob = |text: &str| self.git(&["hash-object", "-w", "--stdin"], text.as_bytes());
            let folder = |name: &str, entry: &str| {
                self.git(&["mktree"], format!("{entry}\t{name}\n").as_bytes())
            };
            let hashed = |top: &str, aa: &str, bb: &str, leaf: &str, text: &str| {
                let leaf = folder(leaf, &format!("100644 blob {}", blob(text)));
                let bb = folder(bb, &format!("040000 tree {leaf}"));
                format!(
                    "040000 tree {}\t{top}\n",
                    folder(aa, &format!("040000 tree {bb}"))
                )
            };
            let mut listing = String::new();
            if let (Some(map), Some(lines)) = (&map, lines) {
                listing.push_str(&hashed(
                    "files",
                    "2e",
                    "65",
                    "a",
                    &"x\n".repeat(lines.len()),
                ));
                listing.push_str(&hashed("lines", "2e", "65", "a", map));
            }
            listing.push_str(&hashed("names", "56", "a6", "1", &history));
            let tree = self.git(&["mktree"], listing.as_bytes());
            let mut args = vec!["commit-tree", tree.as_str()];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            args.extend(["-F", "-"]);
            self.git(
            &args,
            format!(
                "{cause}\n\nAgentfs-Writer: agentfs\nAgentfs-Cause: {cause}\nAgentfs-Format: envelope-2\n{extra}"
            )
            .as_bytes(),
        )
        }
    }

    /// The ancestor runs of single-line runs: each version new.
    fn lines_versions(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|run| {
                let at = run.find(r#""version":""#).unwrap() + 11;
                let version = &run[at..at + run[at..].find('"').unwrap()];
                format!(r#"{{"version":"{version}","count":1}}"#)
            })
            .collect()
    }

    /// The engine's history reads a landing's lost line, its bytes from the
    /// incoming commit and its tree by name, and a head's cause and parents.
    #[test]
    fn a_landings_lost_line_and_a_head_are_read_from_git() {
        let repo = Repo::new();
        let base = repo.commit(&[], "Root", Some(&["1:1"]));
        let before = repo.commit(&[&base], "Direct", Some(&["2:1"]));
        let incoming = repo.commit(&[&base], "Direct", Some(&["3:1"]));
        let trailers = format!(
            "Agentfs-Tree: fork/3\n{}{}\n",
            r#"Agentfs-Collisions: [{"lost":{"Line":{"file":1,"version":"3:1"}},"#,
            r#""winner":{"Line":{"file":1,"version":"2:1"}},"kind":"Line"}]"#,
        );
        let landing = repo.commit_with(&[&before, &incoming], "Landing", Some(&["2:1"]), &trailers);
        repo.git(&["update-ref", "refs/heads/root", &landing], b"");
        repo.git(&["update-ref", "refs/heads/fork/3", &incoming], b"");
        let mut history = EngineHistory::new(repo.path(), EngineNames::new()).unwrap();
        let fork = TreeId::new(1);
        assert_eq!(
            History::<()>::collisions(&mut history, &()).unwrap(),
            [ShownCollision {
                tree: fork,
                path: "a".into(),
                lost_bytes: vec![b"x\n".to_vec()],
                whole: false,
            }]
        );
        assert_eq!(
            History::<()>::head(&mut history, &(), TreeId::ROOT).unwrap(),
            ("Landing".into(), 2)
        );
        assert_eq!(
            History::<()>::head(&mut history, &(), fork).unwrap(),
            ("Direct".into(), 1)
        );
    }

    /// A library-built repository's members, read through their pieces alone
    /// (docs/trees.md, "What a commit holds"): every index, ceil(length/4096)
    /// pieces, the last partial; a hole's pieces one shared zero blob; an
    /// emptied member with a leaf and no folder; `envelope-3` exactly on the
    /// commits that hold a member; and the group as the head holds it.
    #[test]
    fn a_libraries_members_are_their_pieces_in_index_order() {
        use agentfs_model::calls::{Caller, TreeCalls};
        let dir = tempfile::tempdir().unwrap();
        let mut library =
            crate::Library::grouped(&dir.path().join("state"), EngineNames::new()).unwrap();
        let m1 = Caller::Root("m1".into());
        let db: Vec<u8> = (0..2 * PIECE + 100).map(|i| (i % 251) as u8).collect();
        let h = library.open_member(&m1, "q.db").unwrap();
        library.member_write(h, 0, &db).unwrap();
        let wal = library.open_member(&m1, "q.db-wal").unwrap();
        library.member_write(wal, 4 * PIECE + 1, b"frame").unwrap();
        let journal = library.open_member(&m1, "q.db-journal").unwrap();
        library.member_write(journal, 0, b"old").unwrap();
        library.member_fsync(h).unwrap();
        // The journal cut to nothing: a rollback transaction's commit, a point.
        library.member_truncate(journal, 0).unwrap();
        for open in [h, wal, journal] {
            library.close_member(open).unwrap();
        }
        let repo = library.repo();
        let mut history = EngineHistory::new(&repo, EngineNames::new()).unwrap();
        let group = history.group_at(TreeId::ROOT, "q.db").unwrap().unwrap();
        let mut hole = vec![0; 4 * PIECE as usize + 1];
        hole.extend(b"frame");
        assert_eq!(group.writer, "m1");
        assert_eq!(
            group.members,
            BTreeMap::from([
                ("q.db".to_owned(), db.clone()),
                ("q.db-journal".to_owned(), Vec::new()),
                ("q.db-wal".to_owned(), hole),
            ])
        );
        let mut git = Git::new(&repo).unwrap();
        let head = git.run(&["rev-parse", "refs/heads/root"]).unwrap();
        let head = head.trim();
        let listing = git
            .run(&["ls-tree", "-r", "--full-tree", head, "pieces/"])
            .unwrap();
        let pieces = |name: &str| -> Vec<(String, String)> {
            listing
                .lines()
                .filter(|l| l.contains(&format!("/{name}/")))
                .map(|l| {
                    let (meta, path) = l.split_once('\t').unwrap();
                    let index = path.rsplitn(5, '/').take(4).collect::<Vec<_>>();
                    let index: String = index.into_iter().rev().collect();
                    (index, meta.rsplit(' ').next().unwrap().to_owned())
                })
                .collect()
        };
        let indexes =
            |name: &str| -> Vec<String> { pieces(name).into_iter().map(|p| p.0).collect() };
        assert_eq!(indexes("q.db"), ["00000000", "00000001", "00000002"]);
        let last = &pieces("q.db")[2].1;
        assert_eq!(git.object(last).unwrap(), db[2 * PIECE as usize..]);
        let wal_pieces = pieces("q.db-wal");
        assert_eq!(wal_pieces.len(), 5, "{listing}");
        let zeros: BTreeSet<&String> = wal_pieces[..4].iter().map(|p| &p.1).collect();
        assert_eq!(zeros.len(), 1, "one shared zero blob: {listing}");
        assert_eq!(
            git.object(zeros.into_iter().next().unwrap()).unwrap(),
            vec![0; PIECE as usize]
        );
        assert!(pieces("q.db-journal").is_empty(), "{listing}");
        let journal_leaf = git
            .run(&["ls-tree", "-r", "--full-tree", head, "lines/"])
            .unwrap();
        assert!(journal_leaf.contains("/q.db-journal"), "{journal_leaf}");
        // Every commit holding a member is envelope-3 and every other is not
        // (Git::commit refuses either mismatch); both kinds are here.
        let mut formats = BTreeSet::new();
        for oid in git.run(&FILE_COMMITS).unwrap().lines() {
            let c = git.commit(oid).unwrap();
            let format = c.trailers("Agentfs-Format").concat();
            // The root commit has no envelope.
            if !format.is_empty() {
                formats.insert((format, c.members.is_empty()));
            }
        }
        assert_eq!(
            formats,
            BTreeSet::from([
                ("envelope-2".to_owned(), true),
                ("envelope-3".to_owned(), false),
            ])
        );
    }
}
