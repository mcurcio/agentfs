//! Patches (MODEL.md, rules 18 and 19): what a producer queues in a volume's
//! inbox, the keyed fork a run makes of each, and each patch's verdict, all as
//! refs in the model's repository so the checks read them from git. A patch is
//! one commit on its parent, by its own writer `p<n>`; a live patch's carries
//! the trailer `Agentfs-Land: live` (rule 19, the owner, 2026-12-23), read from
//! git at every take, never kept in memory. The live-landing design
//! (`docs/target-architecture/future/live-landing.md`) names the engine's
//! refs; the model keeps one ref per patch for each:
//!
//! | Ref | Holds |
//! |---|---|
//! | `refs/inbox/<n>` | patch `n`'s tip, as the producer last pushed it (`patch submit --replace N` moves it) |
//! | `refs/heads/patch/<n>` | its keyed fork, from the run's apply step to its take |
//! | `refs/patches/<n>/<tip>` | the verdict for that tip, a blob ([`Verdict`]): the row keys a verdict by number and tip |
//!
//! A number is judged once the verdict for the tip its inbox ref names now is
//! recorded, or once any tip of it landed: a replacement of a landed number is
//! never landed (patches.md, "One change per patch, after any crash").

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::git::{git, git_in};

/// The trailer that asks for live landing (rule 19).
pub const LAND: &str = "Agentfs-Land";

/// The ref of patch `n`'s tip in the inbox.
pub fn inbox_ref(n: u32) -> String {
    format!("refs/inbox/{n}")
}

/// The ref of patch `n`'s keyed fork.
pub fn fork_ref(n: u32) -> String {
    format!("refs/heads/patch/{n}")
}

/// The ref of patch `n`'s verdict for its tip `tip`.
pub fn verdict_ref(n: u32, tip: &str) -> String {
    format!("refs/patches/{n}/{tip}")
}

/// A patch's verdict (patches.md, "Verdicts"; rule 19's `moved`), as its blob holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The fork landed; the root's commit that brought it.
    Landed(String),
    /// A live patch whose parent was not the root's head when its take ran:
    /// the head that take found. Nothing of it was written.
    Moved(String),
    /// An at-start patch whose change lost whole (rule 3e); it stays in history
    /// under its collision ref.
    Conflict,
}

impl Verdict {
    pub fn render(&self) -> String {
        match self {
            Verdict::Landed(c) => format!("landed {c}\n"),
            Verdict::Moved(h) => format!("held moved {h}\n"),
            Verdict::Conflict => "held conflict\n".to_string(),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim_end();
        if let Some(c) = s.strip_prefix("landed ") {
            return Some(Verdict::Landed(c.to_string()));
        }
        if let Some(h) = s.strip_prefix("held moved ") {
            return Some(Verdict::Moved(h.to_string()));
        }
        (s == "held conflict").then_some(Verdict::Conflict)
    }
}

/// Every patch ref of the repository, read from git: each inbox tip, each keyed
/// fork's commit by number, and each verdict by number and tip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refs {
    pub inbox: BTreeMap<u32, String>,
    pub forks: BTreeMap<u32, String>,
    pub verdicts: BTreeMap<(u32, String), Verdict>,
}

impl Refs {
    /// Read from `git for-each-ref` lines (`<oid> <ref>`), each verdict's blob read once.
    pub fn read(repo: &Path, listing: &str) -> Self {
        let mut r = Refs::default();
        for line in listing.lines() {
            let Some((oid, name)) = line.split_once(' ') else {
                continue;
            };
            let num = |prefix: &str| name.strip_prefix(prefix).and_then(|n| n.parse().ok());
            if let Some(n) = num("refs/inbox/") {
                r.inbox.insert(n, oid.to_string());
            } else if let Some(n) = num("refs/heads/patch/") {
                r.forks.insert(n, oid.to_string());
            } else if let Some((n, tip)) = name
                .strip_prefix("refs/patches/")
                .and_then(|k| k.split_once('/'))
                .and_then(|(n, tip)| Some((n.parse::<u32>().ok()?, tip)))
            {
                r.verdicts
                    .insert((n, tip.to_string()), verdict_blob(repo, n, oid));
            }
        }
        r
    }

    /// Patch `n`'s verdict for the tip the inbox names now; or, whatever it
    /// names, the verdict of a tip of `n` that landed.
    pub fn verdict(&self, n: u32) -> Option<&Verdict> {
        let tip = self.inbox.get(&n)?;
        self.verdicts.get(&(n, tip.clone())).or_else(|| {
            self.verdicts
                .range((n, String::new())..)
                .take_while(|((m, _), _)| *m == n)
                .map(|(_, v)| v)
                .find(|v| matches!(v, Verdict::Landed(_)))
        })
    }

    /// Whether patch `n` is judged ([`Refs::verdict`]).
    pub fn judged(&self, n: u32) -> bool {
        self.verdict(n).is_some()
    }

    /// Whether some tip of patch `n` landed.
    pub fn landed(&self, n: u32) -> bool {
        self.verdicts
            .iter()
            .any(|((m, _), v)| *m == n && matches!(v, Verdict::Landed(_)))
    }

    /// Read from the repository now; with no patch ever queued, nothing to read.
    pub fn now(repo: &Path) -> Self {
        if !repo.join(".git/refs/inbox").exists() {
            return Self::default();
        }
        let listing = git(
            repo,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/inbox",
                "refs/heads/patch",
                "refs/patches",
            ],
        );
        Self::read(repo, &listing)
    }
}

thread_local! {
    /// Verdict blobs by object id: a blob never changes, so each is read once.
    static BLOBS: RefCell<HashMap<String, Verdict>> = RefCell::new(HashMap::new());
}

/// The verdict blob `oid` of patch `n` holds.
fn verdict_blob(repo: &Path, n: u32, oid: &str) -> Verdict {
    if let Some(v) = BLOBS.with(|b| b.borrow().get(oid).cloned()) {
        return v;
    }
    let text = git(repo, &["cat-file", "-p", oid]);
    let v = Verdict::parse(&text)
        .unwrap_or_else(|| panic!("an unreadable verdict of patch {n}: {text:?}"));
    BLOBS.with(|b| b.borrow_mut().insert(oid.to_string(), v.clone()));
    v
}

/// Writes patch `n`'s verdict for its tip `tip`.
pub fn write_verdict(repo: &Path, n: u32, tip: &str, v: &Verdict) {
    let blob = git_in(repo, &["hash-object", "-w", "--stdin"], &v.render());
    git(repo, &["update-ref", &verdict_ref(n, tip), &blob]);
}

/// The tips of patch `n` that reached `at`'s history (a landing brings its tip,
/// a lost one too, as its second parent): its taken versions, read from git.
pub fn taken_tips(repo: &Path, n: u32, at: &str) -> Vec<String> {
    git(
        repo,
        &[
            "rev-list",
            &format!("--grep=^Agentfs-Source: patch {n}$"),
            at,
        ],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts_round_trip() {
        for v in [
            Verdict::Landed("abc".into()),
            Verdict::Moved("def".into()),
            Verdict::Conflict,
        ] {
            assert_eq!(Verdict::parse(&v.render()), Some(v));
        }
        assert_eq!(Verdict::parse("held other"), None);
    }
}
