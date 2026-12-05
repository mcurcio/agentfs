//! `agentfs restore` and `agentfs revert` on a tree volume
//! (docs/runbooks/recovery-and-undo.md; docs/library/service.md, "Restores
//! and reverts"): each a thin call of the service on a stopped volume. This
//! module is their composition root: it mints the volume's own launcher,
//! `cli`, and the integrator's capability beside it, opens the volume with
//! nothing serving it (`agentfs_service::Domains::open`, exit 75 while
//! another process holds it), and reports.
//!
//! A restore writes the scope as the commit holds it at the root's head: one
//! Apply step, recorded as one commit. A revert is a keyed fork made at the
//! commit, holding one Apply step, landed by the fork rules: it lands, or it
//! is lost whole to a later write of a line it writes and kept under
//! `refs/collisions/root/`. `--dry-run` opens the volume too, prints the plan
//! and records nothing.
//!
//! Exit status: 0 recorded, landed or already done; 1 refused, failed, lost
//! or waiting (and a state area of another format, or none); 2 usage; 75
//! while another process holds the volume.

use std::path::Path;
use std::process::ExitCode;

use anyhow::{Result, bail};

use agentfs_contracts::apply::{ApplyEntry, RestoreScope};
use agentfs_contracts::caps::{IntegratorCap, Minter};
use agentfs_contracts::name::ClientLabel;
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::trees::ForkPhase;
use agentfs_contracts::volume::VolumeError;
use agentfs_engine::tree_actor::ApplyPlan;
use agentfs_service::{Domains, Integrated, RecoverError, Restored, ServiceError, revert_key};

use crate::launcher;
use crate::pod_args::PodArgs;

/// The writer label of the client an integrator's change is written by
/// when `--writer` is not given.
const OPERATOR: &str = "operator";

/// `agentfs restore`'s flags.
#[derive(clap::Args)]
pub struct RestoreArgs {
    /// The path to restore, relative to the tree's root, or `.` for the
    /// whole tree.
    pub path: String,
    /// A commit on the root's line (any git revision syntax).
    pub commit: String,
    /// The client label the restore is written by: a safe name of at most
    /// 64 bytes, its commit's writer with the integrator's launcher.
    #[arg(long, default_value = OPERATOR)]
    pub writer: String,
    /// Print the plan and record nothing.
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub pod: PodArgs,
}

/// `agentfs revert`'s flags.
#[derive(clap::Args)]
pub struct RevertArgs {
    /// A commit on the root's line (any git revision syntax).
    pub commit: String,
    /// The client label the revert is written by, as `restore --writer`.
    #[arg(long, default_value = OPERATOR)]
    pub writer: String,
    /// Print the plan and record nothing; it cannot say whether the revert
    /// would land.
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub pod: PodArgs,
}

/// The volume at `state` opened as `cli` with nothing serving it, and the
/// integrator's capability its changes are written with, both minted from
/// `minter`. `Err` holds the exit status of no volume or another format (1)
/// and of a held volume (75).
///
/// # Errors
///
/// The pod flags, the state area or the volume's rows not read.
pub(crate) fn open(
    state: &Path,
    pod: &PodArgs,
    minter: Minter,
) -> Result<std::result::Result<(Domains, IntegratorCap), ExitCode>> {
    let at = launcher::context(pod)?;
    if let Err(code) = launcher::found(state)? {
        return Ok(Err(code));
    }
    let by = IntegratorCap::mint(&minter);
    let launcher = launcher::root_launcher(minter, at)?;
    match Domains::open(state, launcher) {
        Ok(domains) => Ok(Ok((domains, by))),
        Err(ServiceError::Volume(VolumeError::Busy)) => Ok(Err(launcher::busy())),
        Err(ServiceError::Volume(VolumeError::OtherFormat)) => {
            Ok(Err(launcher::other_format(state)))
        }
        Err(ServiceError::Volume(e)) => bail!("opening tree state: {e}"),
        Err(e) => Err(e.into()),
    }
}

/// `agentfs restore PATH|. COMMIT`.
///
/// # Errors
///
/// A label that is no client label; the volume not opened.
pub fn restore(state: &Path, args: RestoreArgs, minter: Minter) -> Result<ExitCode> {
    let writer = ClientLabel::parse(&args.writer)?;
    let scope = match args.path.as_str() {
        "." => RestoreScope::Whole,
        path => match TreeName::new(path) {
            Ok(name) => RestoreScope::Under(name),
            Err(e) => {
                eprintln!("restore refused: {path:?}: {e}");
                return Ok(ExitCode::FAILURE);
            }
        },
    };
    let (mut domains, by) = match open(state, &args.pod, minter)? {
        Ok(opened) => opened,
        Err(code) => return Ok(code),
    };
    let from = match domains.resolve(&args.commit) {
        Ok(from) => from,
        Err(e) => return Ok(failed("restore", &e)),
    };
    if args.dry_run {
        return Ok(match domains.plan_restore(&scope, from) {
            Ok(plan) => {
                print_plan(&plan);
                println!(
                    "dry run: {} change(s) planned, nothing recorded",
                    plan.entries().len()
                );
                ExitCode::SUCCESS
            }
            Err(e) => failed("restore", &e),
        });
    }
    Ok(match domains.restore(&by, &writer, &scope, from) {
        Ok(Restored::Recorded { commit, plan }) => {
            print_plan(&plan);
            let (written, removed) = counts(&plan);
            println!("restored {written} path(s), removed {removed}: commit {commit}");
            ExitCode::SUCCESS
        }
        Ok(Restored::AlreadyMatches) => {
            println!("already matches: nothing to do");
            ExitCode::SUCCESS
        }
        Err(e) => failed("restore", &e),
    })
}

/// `agentfs revert COMMIT`.
///
/// # Errors
///
/// A label that is no client label; the volume not opened.
pub fn revert(state: &Path, args: RevertArgs, minter: Minter) -> Result<ExitCode> {
    let writer = ClientLabel::parse(&args.writer)?;
    let (mut domains, by) = match open(state, &args.pod, minter)? {
        Ok(opened) => opened,
        Err(code) => return Ok(code),
    };
    let commit = match domains.resolve(&args.commit) {
        Ok(commit) => commit,
        Err(e) => return Ok(failed("revert", &e)),
    };
    if args.dry_run {
        return Ok(match domains.plan_revert(commit) {
            Ok(plan) => {
                print_plan(&plan);
                println!(
                    "dry run: {} change(s) planned, nothing recorded; whether the revert lands \
                     is decided when it runs",
                    plan.entries().len()
                );
                ExitCode::SUCCESS
            }
            Err(e) => failed("revert", &e),
        });
    }
    // A fork under the key that has ended is an earlier revert's: the
    // service answers its outcome and records nothing.
    let already = matches!(
        domains.keyed(&revert_key(commit)),
        Some((_, ForkPhase::Ended | ForkPhase::Dropped))
    );
    Ok(match domains.revert(&by, &writer, commit) {
        Ok(Integrated::Landed { at }) if already => {
            println!("already reverted at {at}");
            ExitCode::SUCCESS
        }
        Ok(Integrated::Landed { at }) => {
            // The plan is read from history alone: what the Apply wrote.
            if let Ok(plan) = domains.plan_revert(commit) {
                print_plan(&plan);
            }
            println!("reverted {commit}: commit {at}");
            ExitCode::SUCCESS
        }
        Ok(Integrated::Lost { kept, paths }) => {
            for path in &paths {
                eprintln!("{}", lost_line(path, commit));
            }
            eprintln!("the revert is kept at refs/collisions/root/{kept}");
            ExitCode::FAILURE
        }
        Ok(Integrated::Waiting { .. }) => {
            eprintln!("recorded; it is decided at the next start");
            ExitCode::FAILURE
        }
        Ok(Integrated::Unchanged) => {
            println!("already matches: nothing to do");
            ExitCode::SUCCESS
        }
        Err(e) => failed("revert", &e),
    })
}

/// `  write P` or `  remove P`, one line per entry, in the order the Apply
/// step writes them.
fn print_plan(plan: &ApplyPlan) {
    for entry in plan.entries() {
        match entry {
            ApplyEntry::File { path, .. } | ApplyEntry::Dir { path, .. } => {
                println!("  write {path}");
            }
            ApplyEntry::Group { group, .. } => println!("  write {group}"),
            ApplyEntry::Remove { path } => println!("  remove {path}"),
        }
    }
}

/// The entries a plan writes, and those it removes.
fn counts(plan: &ApplyPlan) -> (usize, usize) {
    let removed = plan
        .entries()
        .iter()
        .filter(|e| matches!(e, ApplyEntry::Remove { .. }))
        .count();
    (plan.entries().len() - removed, removed)
}

/// Reports a refusal or a failure; exit status 1. Nothing is recorded by a
/// refusal; a failure says what the engine or a domain answered.
fn failed(command: &str, error: &RecoverError) -> ExitCode {
    match error {
        RecoverError::Refused(refused) => eprintln!("{command} refused: {refused}"),
        RecoverError::TakeFailing(failing) => eprintln!(
            "{command} refused: {failing}; nothing was recorded (docs/runbooks/\
             recovery-and-undo.md)"
        ),
        e => eprintln!("{command} failed: {e}"),
    }
    ExitCode::FAILURE
}

/// What a lost revert says of each path it lost.
fn lost_line(path: &TreeName, commit: CommitId) -> String {
    format!(
        "revert lost: {path} changed again since {commit}; restore it from {commit}^ to undo it \
         anyway"
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
        crate::Cli::try_parse_from(args)
    }

    #[test]
    fn restore_and_revert_take_writer_and_dry_run() {
        let cli = parse(&["agentfs", "restore", ".", "HEAD~1", "--dry-run"]).unwrap();
        let crate::Command::Restore(args) = cli.command else {
            panic!("not restore");
        };
        assert_eq!((args.path.as_str(), args.commit.as_str()), (".", "HEAD~1"));
        assert_eq!(args.writer, super::OPERATOR);
        assert!(args.dry_run);
        let cli = parse(&["agentfs", "revert", "abc", "--writer", "ops"]).unwrap();
        let crate::Command::Revert(args) = cli.command else {
            panic!("not revert");
        };
        assert_eq!((args.commit.as_str(), args.writer.as_str()), ("abc", "ops"));
        assert!(!args.dry_run);
    }

    /// `--force` is gone: an unknown flag, clap's usage error (exit 2).
    #[test]
    fn force_is_an_unknown_flag() {
        for args in [
            &["agentfs", "restore", "--force", "a", "HEAD"][..],
            &["agentfs", "revert", "--force", "HEAD"][..],
        ] {
            let error = parse(args).err().expect("refused");
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn a_lost_line_says_how_to_undo_it_anyway() {
        let commit: agentfs_contracts::replication::CommitId =
            "0123456789012345678901234567890123456789".parse().unwrap();
        let path = agentfs_contracts::paths::TreeName::new("a/b").unwrap();
        assert_eq!(
            super::lost_line(&path, commit),
            "revert lost: a/b changed again since 0123456789012345678901234567890123456789; \
             restore it from 0123456789012345678901234567890123456789^ to undo it anyway"
        );
    }
}
