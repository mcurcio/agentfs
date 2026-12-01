//! The storage forms' baseline on the conformance traces
//! (`docs/target-architecture/future/storage-forms.md`): every trace under
//! `tests/rules/` and `tests/regressions/`, replayed on the library as
//! `rules.rs` replays it, settled after every call, then the volume's history
//! and journal as `tree_actor::baseline::text` writes them. Each trace's text
//! is built twice, from two fresh volumes, and its git blob id is the one
//! `baseline.txt` holds (`<trace> <blob id>`). The storage-form slices must
//! leave every id as it is; the file changes only by a hand edit.
//!
//! The library replay compacts at every built event at whatever point its
//! compactor reaches, so after the replay the volume is reopened and given
//! the baseline's one compaction at a `mkdir` of its own, then one more
//! `mkdir`, whose batch rewrites the built log from that checkpoint. What
//! the text shows is then a function of the trace alone.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agentfs_conformance::invariants::Invariants;
use agentfs_conformance::{EngineHistory, EngineNames, Library};
use agentfs_contracts::TreeId;
use agentfs_contracts::clients::FileOwner;
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::WriterLabel;
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_engine::tree_actor::baseline::{Compaction, text};
use agentfs_engine::tree_actor::{Error, Recording};
use agentfs_model::calls::{Recorder, parse, replay};

/// The golden: each trace's text's git blob id.
const GOLDEN: &str = include_str!("baseline.txt");

/// The directories of traces, under `tests/`.
const DIRS: [&str; 2] = ["rules", "regressions"];

/// The root directory's owner. Left unset, it is the euid of the process
/// that creates the volume, and every commit's tree holds it: the golden
/// would then depend on who runs the test (root in a container, 1001 on
/// GitHub Actions).
const ROOT_OWNER: FileOwner = FileOwner { uid: 0, gid: 0 };

/// A `mkdir` of the root's `name` by writer `baseline`, owned by 0:0.
fn mkdir(rec: &Recording, name: &str) -> Result<(), Error> {
    let by = WriterAt {
        writer: WriterLabel::parse("baseline").map_err(|_| Error::Name)?,
        at: PodContext::default(),
    };
    let attrs = Attrs {
        perm: Perm::from_mode(0o755),
        owner: FileOwner { uid: 0, gid: 0 },
    };
    rec.actor()?.mkdir(TreeId::Root, name, attrs, &by)?;
    Ok(())
}

/// The trace at `path` replayed on a new library at `dir`, then its text.
/// A trace of `regressions/` stops at the call where it differs from today's
/// library, as `regressions.rs` shows; every other trace replays whole.
fn text_of(path: &Path, dir: &Path) -> String {
    let name = path.display();
    let trace = parse(&std::fs::read_to_string(path).unwrap()).unwrap();
    let state = dir.join("state");
    {
        let mut library = Library::with_root_owner(&state, EngineNames::new(), ROOT_OWNER).unwrap();
        let repo = library.repo();
        let mut history = EngineHistory::new(&repo, EngineNames::new()).unwrap();
        let mut invariants = Invariants::new(&repo, EngineNames::new()).unwrap();
        let replayed = replay(
            &trace,
            &mut library,
            &mut history,
            &mut Recorder::default(),
            &mut |t, r| invariants.after(t, r),
        );
        let regression = path.parent().is_some_and(|p| p.ends_with("regressions"));
        match replayed {
            Ok(()) => assert!(!regression, "{name}: a regression replays whole"),
            Err(e) => assert!(regression, "{name}: {e}"),
        }
    }
    let compaction = Compaction::new();
    let rec = Recording::open_with(&state, &PodContext::default(), compaction.upkeep()).unwrap();
    compaction
        .compact_at(&rec, |rec| mkdir(rec, "baseline-checkpoint"))
        .unwrap();
    mkdir(&rec, "baseline-after").unwrap();
    let out = text(&rec).unwrap();
    drop(rec);
    out
}

/// `text`'s git blob id, from the `git` program.
fn blob_id(text: &str) -> String {
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git hash-object: {}", out.status);
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Every trace, as `<dir>/<file>`, sorted.
fn traces() -> Vec<(String, PathBuf)> {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut out = Vec::new();
    for dir in DIRS {
        for entry in std::fs::read_dir(tests.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|x| x == "trace") {
                let file = path.file_name().unwrap().to_string_lossy().into_owned();
                out.push((format!("{dir}/{file}"), path));
            }
        }
    }
    out.sort();
    out
}

/// Each trace's text, the same from two fresh volumes, has the golden's id.
#[test]
fn every_traces_history_and_journal_are_the_golden() {
    let golden: Vec<(&str, &str)> = GOLDEN
        .lines()
        .map(|line| line.split_once(' ').expect("<trace> <blob id>"))
        .collect();
    let actual_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("baseline");
    std::fs::create_dir_all(&actual_dir).unwrap();
    let mut got = Vec::new();
    for (name, path) in traces() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let first = text_of(&path, one.path());
        let second = text_of(&path, two.path());
        let file = actual_dir.join(name.replace('/', "-"));
        std::fs::write(&file, &first).unwrap();
        if first != second {
            std::fs::write(file.with_extension("second"), &second).unwrap();
        }
        assert!(
            first == second,
            "{name}: two volumes differ: {}",
            file.display()
        );
        got.push((name, blob_id(&first)));
    }
    let got: Vec<(&str, &str)> = got
        .iter()
        .map(|(n, id)| (n.as_str(), id.as_str()))
        .collect();
    assert_eq!(
        got,
        golden,
        "the texts are not the golden's; each is under {}",
        actual_dir.display()
    );
}
