//! `patch submit --dir` (docs/patches.md, "A patch from a directory"): the
//! entries one patch writes to make a volume's files match a directory, by
//! the volume's own rules. The directory is walked once; each file the
//! rules record (or the head already holds) is written, each file and link
//! of the head the directory lacks is removed, and every path the rules
//! keep out of history is left out and named. Bytes go into the producer's
//! repository through `git hash-object --stdin-paths`, one file at a time,
//! so a directory of any size costs its paths in memory, never its bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};

use agentfs_contracts::paths::{TreeName, is_dotgit};
use agentfs_engine::layout;
use agentfs_rules::{NewKind, PathFacts, Placement, RuleSet, RuleTexts};

/// The volume's rules as the producer gives them: its `info/exclude` and
/// `info/attributes`, each empty when not given.
///
/// # Errors
///
/// A file that cannot be read; rules the volume would refuse.
pub(crate) fn rules(exclude: Option<&Path>, attributes: Option<&Path>) -> Result<RuleSet> {
    let read = |file: Option<&Path>| -> Result<Vec<u8>> {
        file.map_or(Ok(Vec::new()), |file| {
            std::fs::read(file).with_context(|| format!("reading {}", file.display()))
        })
    };
    Ok(RuleSet::build(&RuleTexts {
        exclude: read(exclude)?,
        attributes: read(attributes)?,
    })?)
}

/// One entry the patch writes: a file (executable or not) or a link.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    File { executable: bool },
    Link,
}

/// One path of the directory the patch writes.
#[derive(Debug)]
struct Item {
    path: TreeName,
    source: PathBuf,
    kind: Kind,
}

/// What the walk found: the entries to write, and each path left out with
/// why, a directory once for everything beneath it.
#[derive(Debug, Default)]
struct Walk {
    items: Vec<Item>,
    left_out: Vec<(String, String)>,
}

/// What `--dir` wrote into the index: the counts and the paths left out.
#[derive(Debug, Default)]
pub(crate) struct Built {
    pub written: usize,
    pub removed: usize,
    pub left_out: Vec<(String, String)>,
}

/// Walks `dir` by `rules`. `held`: the paths of every file and link the
/// head holds, which stay recorded whatever the rules say of new names, as
/// a tracked file does in git.
///
/// # Errors
///
/// A directory that cannot be read.
fn walk(dir: &Path, rules: &RuleSet, held: &BTreeSet<String>) -> Result<Walk> {
    let mut out = Walk::default();
    // (directory on disk, its tree path, whether the rules leave it untracked)
    let mut stack = vec![(dir.to_owned(), String::new(), false)];
    while let Some((at, prefix, untracked)) = stack.pop() {
        let mut entries = std::fs::read_dir(&at)
            .with_context(|| format!("reading {}", at.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("reading {}", at.display()))?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        // Pushed in reverse, so directories are walked in name order.
        let mut dirs = Vec::new();
        for entry in entries {
            let source = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                out.left_out.push((
                    format!("{prefix}{}", entry.file_name().to_string_lossy()),
                    "not UTF-8: no tree path".to_owned(),
                ));
                continue;
            };
            let path = format!("{prefix}{name}");
            let facts = PathFacts {
                parent_untracked: untracked,
            };
            let file_type = std::fs::symlink_metadata(&source)
                .with_context(|| format!("reading {}", source.display()))?;
            if is_dotgit(&name) {
                out.left_out.push((
                    path,
                    "a git directory: history keys it, and a patch may not write it".to_owned(),
                ));
                continue;
            }
            if file_type.is_dir() {
                let under = format!("{path}/");
                let holds_under = held
                    .range(under.clone()..)
                    .next()
                    .is_some_and(|p| p.starts_with(&under));
                match rules.place(&path, NewKind::Dir, facts) {
                    Placement::Untracked(_) if holds_under => dirs.push((source, under, true)),
                    Placement::Untracked(reason) => {
                        out.left_out.push((under, format!("untracked: {reason}")));
                    }
                    Placement::Tracked(_) => dirs.push((source, under, false)),
                }
                continue;
            }
            let kind = if file_type.file_type().is_symlink() {
                (NewKind::Symlink, Kind::Link)
            } else if file_type.is_file() {
                let executable = file_type.permissions().mode() & 0o100 != 0;
                (NewKind::File, Kind::File { executable })
            } else {
                out.left_out
                    .push((path, "a special file: no patch writes one".to_owned()));
                continue;
            };
            let tree_path = match TreeName::new(path.clone()) {
                Ok(name) => name,
                Err(e) => {
                    out.left_out.push((path, format!("no tree path: {e}")));
                    continue;
                }
            };
            match rules.place(&path, kind.0, facts) {
                Placement::Tracked(form) if form.group().is_some() => {
                    out.left_out.push((
                        path,
                        "a database group's member: a patch never writes one".to_owned(),
                    ));
                    continue;
                }
                Placement::Untracked(reason) if !held.contains(&path) => {
                    out.left_out.push((path, format!("untracked: {reason}")));
                    continue;
                }
                _ => {}
            }
            out.items.push(Item {
                path: tree_path,
                source,
                kind: kind.1,
            });
        }
        stack.extend(dirs.into_iter().rev());
    }
    Ok(out)
}

/// The tree path a `files/<aa>/<bb>/<path>` entry names.
fn path_of_entry(entry: &str) -> Option<&str> {
    let mut parts = entry.splitn(4, '/');
    (parts.next() == Some("files")).then_some(())?;
    parts.next()?;
    parts.next()?;
    parts.next()
}

/// Writes into `index` (already holding the base's tree) the entries that
/// make the base's files match `dir` by `rules`: every file and link of
/// `dir` the rules record, written; every file and link of the base `dir`
/// lacks, removed. `git` is run in `repo`.
///
/// # Errors
///
/// The directory not read; `git` failing.
pub(crate) fn write_index(repo: &Path, index: &Path, dir: &Path, rules: &RuleSet) -> Result<Built> {
    let listed = git(
        repo,
        index,
        &["ls-files", "-z", "--cached", "--", "files/"],
        b"",
    )?;
    let held: BTreeSet<String> = listed
        .split(|b| *b == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .filter_map(path_of_entry)
        .map(str::to_owned)
        .collect();
    let walked = walk(dir, rules, &held)?;
    let mut left_out = walked.left_out;
    let mut items = Vec::with_capacity(walked.items.len());
    for item in walked.items {
        // `--stdin-paths` reads one path a line.
        if item.source.as_os_str().as_encoded_bytes().contains(&b'\n') {
            left_out.push((item.path.to_string(), "a newline in its name".to_owned()));
            continue;
        }
        match layout::file_entry(&item.path) {
            Ok(entry) => items.push((item, entry)),
            Err(e) => left_out.push((item.path.to_string(), e.to_string())),
        }
    }
    let files: Vec<&Path> = items
        .iter()
        .filter(|(item, _)| matches!(item.kind, Kind::File { .. }))
        .map(|(item, _)| item.source.as_path())
        .collect();
    let mut blobs = hash_paths(repo, &files)?.into_iter();
    // Each line by its entry, as the index orders them: `update-index`
    // then appends each, so a patch of many paths costs no more than their
    // count.
    let mut lines = BTreeMap::new();
    let mut written = BTreeSet::new();
    for (item, entry) in &items {
        let (mode, blob) = match item.kind {
            Kind::File { executable } => (
                if executable { 0o100755 } else { 0o100644 },
                blobs
                    .next()
                    .context("git hash-object answered fewer blobs than paths")?,
            ),
            Kind::Link => {
                let target = std::fs::read_link(&item.source)
                    .with_context(|| format!("reading {}", item.source.display()))?;
                let blob = String::from_utf8_lossy(&git_plain(
                    repo,
                    &["hash-object", "-w", "--stdin"],
                    target.as_os_str().as_encoded_bytes(),
                )?)
                .trim()
                .to_owned();
                (0o120000, blob)
            }
        };
        lines.insert(entry.clone(), format!("{mode:o} {blob}\t{entry}\n"));
        written.insert(item.path.as_str());
    }
    let mut removed = 0;
    for path in &held {
        if written.contains(path.as_str()) {
            continue;
        }
        let entry = layout::file_entry(&TreeName::new(path.clone())?)?;
        lines.insert(entry.clone(), format!("0 {}\t{entry}\n", "0".repeat(40)));
        removed += 1;
    }
    let info: String = lines.into_values().collect();
    git(
        repo,
        index,
        &["update-index", "--index-info"],
        info.as_bytes(),
    )?;
    Ok(Built {
        written: written.len(),
        removed,
        left_out,
    })
}

/// Each of `files` written into `repo`'s objects, as stored, with no
/// filter: their blob ids in order. One `git hash-object` reads them one
/// at a time.
fn hash_paths(repo: &Path, files: &[&Path]) -> Result<Vec<String>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["hash-object", "-w", "--no-filters", "--stdin-paths"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git hash-object")?;
    let mut stdin = child.stdin.take().context("git hash-object's stdin")?;
    let paths: Vec<Vec<u8>> = files
        .iter()
        .map(|file| file.as_os_str().as_encoded_bytes().to_vec())
        .collect();
    // Written beside the reads, so neither pipe fills while the other waits.
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        for path in paths {
            stdin.write_all(&path)?;
            stdin.write_all(b"\n")?;
        }
        Ok(())
    });
    let stdout = child.stdout.take().context("git hash-object's stdout")?;
    let blobs = BufReader::new(stdout)
        .lines()
        .collect::<std::io::Result<Vec<_>>>()
        .context("reading git hash-object")?;
    let wrote = writer
        .join()
        .map_err(|_| anyhow::anyhow!("writing to git hash-object"))?;
    let out = child
        .wait_with_output()
        .context("running git hash-object")?;
    if !out.status.success() {
        bail!(
            "git hash-object --stdin-paths: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    wrote.context("writing to git hash-object")?;
    if blobs.len() != files.len() {
        bail!(
            "git hash-object answered {} blobs for {} paths",
            blobs.len(),
            files.len()
        );
    }
    Ok(blobs)
}

/// `git -C repo args` with `index` as its index and `stdin` fed to it: its
/// stdout.
fn git(repo: &Path, index: &Path, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
    run(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .env("GIT_INDEX_FILE", index),
        args,
        stdin,
    )
}

/// `git -C repo args` with `stdin` fed to it: its stdout.
fn git_plain(repo: &Path, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
    run(Command::new("git").arg("-C").arg(repo), args, stdin)
}

fn run(command: &mut Command, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git")?;
    let mut input = child.stdin.take().context("git's stdin")?;
    let bytes = stdin.to_vec();
    let writer = std::thread::spawn(move || input.write_all(&bytes));
    let out = child.wait_with_output().context("running git")?;
    let wrote = writer
        .join()
        .map_err(|_| anyhow::anyhow!("writing to git"))?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    wrote.context("writing to git")?;
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_files_entry_names_its_path() {
        assert_eq!(path_of_entry("files/ab/cd/a/b.txt"), Some("a/b.txt"));
        assert_eq!(path_of_entry("dirs/ab/cd/x"), None);
        assert_eq!(path_of_entry("files/ab"), None);
    }

    /// The walk leaves out what the volume's rules keep out of history:
    /// an excluded directory once, a database group's member, a git
    /// directory, a special file; it keeps a file the head holds under an
    /// excluded directory, and records links and executables as they are.
    #[test]
    fn the_walk_keeps_what_the_rules_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("notes/a.md"), b"a\n");
        write(&root.join("bin/run"), b"#!/bin/sh\n");
        std::fs::set_permissions(root.join("bin/run"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        write(&root.join("cache/x/1"), b"1");
        write(&root.join("cache/kept"), b"k");
        write(&root.join("state.db"), b"SQLite format 3\0");
        write(&root.join("repo/.git/HEAD"), b"ref: refs/heads/main\n");
        write(&root.join("repo/README"), b"r\n");
        std::os::unix::fs::symlink("notes/a.md", root.join("link")).unwrap();
        let exclude = root.join("../exclude");
        let attributes = root.join("../attributes");
        std::fs::write(&exclude, "cache/\n").unwrap();
        std::fs::write(
            &attributes,
            "*.db agentfs.commit=fsync agentfs.group=sqlite\n",
        )
        .unwrap();
        let rules = rules(Some(&exclude), Some(&attributes)).unwrap();
        let held = BTreeSet::from(["cache/kept".to_owned()]);
        let walked = walk(root, &rules, &held).unwrap();
        let items: Vec<(&str, &Kind)> = walked
            .items
            .iter()
            .map(|item| (item.path.as_str(), &item.kind))
            .collect();
        assert_eq!(
            items,
            [
                ("link", &Kind::Link),
                ("bin/run", &Kind::File { executable: true }),
                ("cache/kept", &Kind::File { executable: false }),
                ("notes/a.md", &Kind::File { executable: false }),
                ("repo/README", &Kind::File { executable: false }),
            ]
        );
        let left: Vec<&str> = walked.left_out.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(left, ["state.db", "cache/x/", "repo/.git"]);
    }
}
