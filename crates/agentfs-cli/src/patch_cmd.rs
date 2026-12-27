//! `agentfs patch` on tree volumes (docs/patches.md,
//! docs/runbooks/patch-queue.md), each a thin call of the service or of
//! `git`, and the queue's run at a boot.
//!
//! - `patch apply` runs the queue on a stopped volume
//!   ([`agentfs_service::Domains::run_patches`], exit 75 while another
//!   process holds it): the inbox fetched from the patch remote (not with
//!   `--no-fetch`), then each patch taken as a keyed fork made at its parent
//!   and landed by the fork rules, or held. Exit 1 when a patch is held or
//!   the run stopped.
//! - `mount` and `host` run the same queue at boot ([`at_boot`]), after
//!   what a kill left of an integrator's change is finished and before any
//!   view is bound; the run never fails a boot, and its counts are what the
//!   patch gauges read until the next boot.
//! - `patch status` reads the Patches row `history.git` holds and the
//!   inbox, with no lock ([`agentfs_service::queue_status`]).
//! - `patch submit` runs in the producer's git repository: one commit in
//!   the volume's layout ([`agentfs_engine::layout`]) on the root's head as
//!   the remote holds it (or `--on REV`), pushed to the next free
//!   `refs/agentfs/<volume>/v0/inbox/<n>`, leased.
//!
//! A recording state area is refused (exit 1), naming the upgrading
//! runbook.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand};

use agentfs_contracts::caps::{IntegratorCap, Minter};
use agentfs_contracts::name::VolumeName;
use agentfs_contracts::patches::{
    PatchNumber, PatchesRow, QueueCounts, QueueStop, StopReason, Verdict,
};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::{CarriedRef, Prefix};
use agentfs_engine::layout;
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_engine::tree_actor::rules_dir;
use agentfs_service::{Domains, Fetch, FetchHold, QueueRun};
use agentfs_transport::remote_url::without_userinfo;

use crate::launcher;
use crate::patch_dir;
use crate::pod_args::PodArgs;

/// The trailer that makes a patch a barrier.
const BARRIER: &str = "Agentfs-Barrier: yes";
/// The trailer that makes a patch live (ledger R19).
const LIVE: &str = "Agentfs-Land: live";

/// How many inbox numbers `patch submit` tries when other submitters take
/// the next one first.
const ATTEMPTS: u32 = 10;

#[derive(Subcommand)]
pub enum PatchCommand {
    /// Queue a patch for a tree volume (run in the producer's git
    /// repository): one commit in the volume's layout on the root's head as
    /// the remote holds it (or --on REV), built from --put/--delete, or a
    /// given TIP squashed onto its merge base with that head. Pushed to the
    /// next free inbox number, leased; prints `queued <n>`.
    Submit(SubmitArgs),
    /// Run the volume's patch queue now, with the volume stopped (exit 75
    /// while another process holds it): fetch the inbox, then take each
    /// patch as a keyed fork at its parent, landed by the fork rules. Exit 1
    /// when a patch is held or the run stopped.
    Apply(ApplyArgs),
    /// Show the patch queue as the last run left it (no lock, no network).
    Status {
        /// The Patches row and the queue's counts, as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
pub struct ApplyArgs {
    /// Run with what the inbox holds; do not contact the patch remote.
    #[arg(long)]
    no_fetch: bool,
    #[command(flatten)]
    pod: PodArgs,
}

#[derive(Args)]
pub struct SubmitArgs {
    /// A commit in the volume's layout whose tree is the patch (any
    /// revision): squashed onto its merge base with the head. Omit to build
    /// one commit from --put/--delete.
    tip: Option<String>,
    /// The volume.
    #[arg(long, env = "AGENTFS_VOLUME")]
    volume: String,
    /// The remote (name or URL) that carries the volume and holds its
    /// inbox: the volume's patch remote, or serve-git's URL.
    #[arg(long, default_value = "origin")]
    remote: String,
    /// The commit to build on (default: the root's head as the remote holds
    /// it, refs/agentfs/<volume>/v0/root).
    #[arg(long, value_name = "REV")]
    on: Option<String>,
    /// The producer's git repository.
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// Write PATH in the tree with the content of FILE; repeatable.
    #[arg(long = "put", value_name = "PATH=FILE")]
    puts: Vec<String>,
    /// Remove the file or link PATH from the tree; repeatable.
    #[arg(long = "delete", value_name = "PATH")]
    deletes: Vec<String>,
    /// Make the tree's files match DIR, by the volume's rules: write every
    /// file and link under DIR the rules record, remove every file and link
    /// the head holds that DIR lacks, and name each path left out. One
    /// commit, its bytes read one file at a time.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["tip", "puts", "deletes"])]
    dir: Option<PathBuf>,
    /// The volume's `info/exclude` (gitignore syntax), for --dir: the new
    /// paths it names are left out, as the volume keeps them untracked.
    #[arg(long, value_name = "FILE", requires = "dir")]
    exclude: Option<PathBuf>,
    /// The volume's `info/attributes`, for --dir: `-agentfs` paths and
    /// database groups' members are left out.
    #[arg(long, value_name = "FILE", requires = "dir")]
    attributes: Option<PathBuf>,
    /// The commit message of a built patch.
    #[arg(short = 'm', long = "message", default_value = "agentfs patch")]
    message: String,
    /// Make the patch a barrier: while it is held, every later patch waits
    /// (the `Agentfs-Barrier: yes` trailer).
    #[arg(long)]
    barrier: bool,
    /// Make the patch live (the `Agentfs-Land: live` trailer): a served
    /// volume lands it while it serves, only as a fast-forward of the root
    /// from its parent (the commit it is built on: --on REV, else the root's
    /// head; for TIP, its merge base with that), or holds it `moved`. The
    /// producer needs the `live` right.
    #[arg(long)]
    live: bool,
    /// Replace queued patch N, leased on what the remote lists, or fill gap
    /// N (a number below the next that the remote does not list).
    #[arg(long, value_name = "N")]
    replace: Option<u64>,
    /// Replace queued patch N, or fill gap N, with an empty patch, so the
    /// queue moves on.
    #[arg(long, value_name = "N", conflicts_with_all = ["tip", "puts", "deletes", "dir", "replace"])]
    skip: Option<u64>,
}

/// `agentfs patch ...`.
///
/// # Errors
///
/// The command's own failures (the volume not opened, `git` not run).
pub fn run(command: PatchCommand, state: &Path, minter: Minter) -> Result<ExitCode> {
    match command {
        // Every message `submit` prints names its remote, and git's own
        // may too: each URL's credentials are dropped here, once.
        PatchCommand::Submit(args) => {
            submit(args).map_err(|e| anyhow::anyhow!(redacted(&format!("{e:#}"))))
        }
        PatchCommand::Apply(args) => apply(state, &args, minter),
        PatchCommand::Status { json } => status(state, json),
    }
}

/// `patch apply`: the queue run on the volume opened with nothing serving
/// it.
fn apply(state: &Path, args: &ApplyArgs, minter: Minter) -> Result<ExitCode> {
    let (mut domains, by) = match crate::recovery::open(state, &args.pod, minter)? {
        Ok(opened) => opened,
        Err(code) => return Ok(code),
    };
    let operator = OperatorSettings::read(state).context("reading the operator settings")?;
    log_merge_drivers(state);
    let mut settings = operator.patches()?;
    if args.no_fetch {
        settings.fetch_timeout = None;
    }
    let run = domains.run_patches(&by, state, &settings, &FetchHold::default())?;
    for line in run_lines(&run) {
        println!("{line}");
    }
    Ok(if run.held_or_stopped() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// The queue's run at a `mount`'s or a `host`'s boot, as the integrator
/// `by`, with the operator settings read at boot: after
/// `Domains::finish_integrations` and before any view is bound. Never
/// fails the boot: settings it cannot read or a run that cannot record are
/// one line each, and the counts then say the queue is blocked. Its counts
/// are what the patch gauges read until the next boot. Answers too whether
/// its fetch, held to `hold`, failed: a served volume then fetches again.
pub(crate) fn at_boot(
    domains: &mut Domains,
    by: &IntegratorCap,
    state: &Path,
    settings: &OperatorSettings,
    hold: &FetchHold,
) -> (QueueCounts, bool) {
    let blocked = QueueCounts {
        blocked: true,
        ..QueueCounts::default()
    };
    log_merge_drivers(state);
    let settings = match settings.patches() {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("tree PatchBlocked: the queue did not run: {e}");
            return (blocked, false);
        }
    };
    match domains.run_patches(by, state, &settings, hold) {
        Ok(run) => {
            // On stderr with the boot's other lines; a quiet queue says
            // nothing.
            let quiet = run.verdicts.is_empty()
                && run.stopped.is_none()
                && run.counts == QueueCounts::default();
            if !quiet {
                for line in run_lines(&run) {
                    eprintln!("{line}");
                }
            }
            (run.counts, matches!(run.fetch, Fetch::Failed(_)))
        }
        Err(e) => {
            eprintln!("tree PatchBlocked: the queue did not run: {e}");
            (blocked, false)
        }
    }
}

/// One live run of the queue of a served volume (docs/patches.md, "Live
/// patches"), its inbox fetched first when `fetch`, as `by`: its lines
/// logged as a start's are, a quiet run saying nothing, and a live patch
/// waiting behind an at-start patch logged by the service (`tree
/// PatchWaiting`). None when the settings refuse the run or its row could
/// not be read (logged `tree PatchBlocked`): the volume serves on.
pub(crate) fn live_run(
    domains: &mut Domains,
    by: &IntegratorCap,
    state: &Path,
    settings: &OperatorSettings,
    fetch: bool,
) -> Option<QueueRun> {
    let settings = match settings.patches() {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("tree PatchBlocked: the live queue did not run: {e}");
            return None;
        }
    };
    match domains.run_patches_live(by, state, &settings, fetch) {
        Ok(run) => {
            let fetched = matches!(&run.fetch, Fetch::Fetched(f) if !f.updated.is_empty());
            if fetched || !run.verdicts.is_empty() || run.stopped.is_some() {
                for line in run_lines(&run) {
                    eprintln!("{line}");
                }
            }
            Some(run)
        }
        Err(e) => {
            eprintln!("tree PatchBlocked: the live queue did not run: {e}");
            None
        }
    }
}

/// Each `merge=<driver>` in the operator's `info/attributes`, logged as
/// not built: a patch lands by the fork rules, never through a merge
/// driver.
fn log_merge_drivers(state: &Path) {
    let Ok(text) = std::fs::read_to_string(rules_dir(state).join("attributes")) else {
        return;
    };
    for line in merge_drivers(&text) {
        eprintln!(
            "not built: {line} in info/attributes (patches): a patch lands by the fork rules; \
             merge drivers are not run"
        );
    }
}

/// The lines of an attributes file that set a merge driver
/// (`<pattern> merge=<driver>`), trimmed.
fn merge_drivers(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            line.split_whitespace()
                .skip(1)
                .any(|attr| attr.starts_with("merge="))
        })
        .collect()
}

/// One verdict as the queue's lines say it: what follows `patch <n>`.
fn verdict_line(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Landed { at } => format!("landed at {at}"),
        Verdict::Held {
            head: Some(head), ..
        } => format!("held (moved): the root's head was {head}"),
        Verdict::Held { reason, paths, .. } if paths.is_empty() => {
            format!("held ({})", reason.as_str())
        }
        Verdict::Held { reason, paths, .. } => format!(
            "held ({}): {}",
            reason.as_str(),
            paths
                .iter()
                .map(TreeName::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Verdict::Waiting { behind } => format!("waiting behind {behind}"),
        Verdict::Duplicate { of } => format!("duplicate of {of}"),
        Verdict::Skipped => "skipped (it changes nothing)".to_owned(),
    }
}

/// Where a run stopped, as one line.
fn stop_line(stop: &QueueStop) -> String {
    match &stop.reason {
        StopReason::Gap => format!(
            "stopped at {}: a gap (no patch {} in the inbox)",
            stop.at, stop.at
        ),
        StopReason::Failed { detail } => format!("stopped at {}: {detail}", stop.at),
    }
}

/// The counts as one line.
fn counts_line(counts: &QueueCounts) -> String {
    format!(
        "{} queued, {} held{}",
        counts.queued,
        counts.held,
        if counts.blocked { ", blocked" } else { "" }
    )
}

/// A run's fetched patches, its verdicts, its stop and its counts, one
/// line each.
fn run_lines(run: &QueueRun) -> Vec<String> {
    let mut lines = Vec::new();
    if let Fetch::Fetched(fetched) = &run.fetch {
        for (n, tip) in &fetched.updated {
            lines.push(format!("fetched patch {n} at {tip}"));
        }
    }
    for (n, verdict) in &run.verdicts {
        lines.push(format!("patch {n} {}", verdict_line(verdict)));
    }
    if let Some(stop) = &run.stopped {
        lines.push(format!("patches: {}", stop_line(stop)));
    }
    lines.push(format!("patches: {}", counts_line(&run.counts)));
    lines
}

/// `patch status`: the row `history.git` holds and the inbox, no lock.
fn status(state: &Path, json: bool) -> Result<ExitCode> {
    let identity = match launcher::found(state)? {
        Ok(identity) => identity,
        Err(code) => return Ok(code),
    };
    let (row, counts) = agentfs_service::queue_status(state, &identity.name)?;
    if json {
        let doc = serde_json::json!({
            "row": row,
            "counts": {
                "queued": counts.queued,
                "held": counts.held,
                "blocked": counts.blocked,
            },
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(ExitCode::SUCCESS);
    }
    print_status(&row, &counts);
    Ok(ExitCode::SUCCESS)
}

fn print_status(row: &PatchesRow, counts: &QueueCounts) {
    println!("patches:   {}", counts_line(counts));
    for (n, record) in &row.patches {
        println!(
            "patch {n} {} ({})",
            verdict_line(&record.verdict),
            record.tip
        );
    }
    if let Some(stop) = &row.stopped {
        println!("blocked:   {}", stop_line(stop));
    }
}

/// `git` in the producer's repository.
struct Producer {
    repo: PathBuf,
}

impl Producer {
    /// `git -C <repo> args`, with `index` as its index and `stdin` fed to
    /// it: its stdout, trimmed.
    fn git(&self, args: &[&str], index: Option<&Path>, stdin: &[u8]) -> Result<String> {
        let out = self.output(args, index, stdin)?;
        if !out.status.success() {
            bail!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// `git -C <repo> args` as [`Producer::git`] runs it: its output,
    /// whatever its status.
    fn output(
        &self,
        args: &[&str],
        index: Option<&Path>,
        stdin: &[u8],
    ) -> Result<std::process::Output> {
        let mut command = Command::new("git");
        command.arg("-C").arg(&self.repo).args(args);
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("running git")?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(stdin).context("writing to git")?;
        }
        child.wait_with_output().context("running git")
    }

    /// The commit `rev` names.
    fn commit(&self, rev: &str) -> Result<String> {
        self.git(
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ],
            None,
            b"",
        )
    }

    /// Each ref under `pattern` the remote lists: `(name, oid)`.
    fn listed(&self, remote: &str, pattern: &str) -> Result<Vec<(String, String)>> {
        let out = self.git(&["ls-remote", "--refs", remote, pattern], None, b"")?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let (oid, name) = line.split_once('\t')?;
                Some((name.to_owned(), oid.to_owned()))
            })
            .collect())
    }
}

/// `patch submit`.
fn submit(args: SubmitArgs) -> Result<ExitCode> {
    let volume = VolumeName::parse(&args.volume).context("reading --volume")?;
    let prefix = Prefix::of(&volume);
    let producer = Producer {
        repo: args.repo.clone(),
    };
    if args.tip.is_some() && (!args.puts.is_empty() || !args.deletes.is_empty()) {
        bail!("give either TIP or --put/--delete, not both");
    }
    let base = match &args.on {
        Some(rev) => producer.commit(rev)?,
        None => {
            let root = prefix.carried(CarriedRef::Root);
            producer
                .git(
                    &["fetch", "--quiet", "--no-tags", &args.remote, root.as_str()],
                    None,
                    b"",
                )
                .with_context(|| {
                    format!(
                        "fetching the root's head {} from {}: has the volume pushed?",
                        root.as_str(),
                        args.remote
                    )
                })?;
            producer.commit("FETCH_HEAD")?
        }
    };
    let queued = producer.listed(&args.remote, &format!("{}*", prefix.inbox_refs()))?;
    let last = queued
        .iter()
        .filter_map(|(name, _)| name.strip_prefix(&prefix.inbox_refs()))
        .filter_map(|n| n.parse::<PatchNumber>().ok())
        .max()
        .map_or(0, PatchNumber::get);
    // A listed number is leased on what the remote lists; a gap (a number
    // below the next that is not listed) on its absence, so it is filled.
    let leased = match args.replace.or(args.skip) {
        Some(n) => {
            let n = PatchNumber::new(n).with_context(|| format!("{n} is not a patch number"))?;
            let name = prefix.inbox(n);
            match queued.iter().find(|(r, _)| r == name.as_str()) {
                Some((_, oid)) => Some((n, oid.clone())),
                None if n.get() < last => Some((n, String::new())),
                None => bail!(
                    "patch {n} is not queued on {} and is no gap (the next number is {})",
                    args.remote,
                    last + 1
                ),
            }
        }
        None => None,
    };
    let tip = if args.skip.is_some() {
        let tree = producer.git(&["rev-parse", &format!("{base}^{{tree}}")], None, b"")?;
        let message = with_trailers(
            &format!("skip patch {}", args.skip.unwrap_or_default()),
            &args,
        );
        producer.git(
            &["commit-tree", &tree, "-p", &base, "-F", "-"],
            None,
            message.as_bytes(),
        )?
    } else if let Some(tip) = &args.tip {
        squash(&producer, tip, &base, &args)?
    } else {
        if args.puts.is_empty() && args.deletes.is_empty() && args.dir.is_none() {
            bail!("nothing to submit: give TIP, --put/--delete, --dir or --skip N");
        }
        build(&producer, &args, &base)?
    };
    let number = match leased {
        Some((n, oid)) => push(
            &producer,
            &args.remote,
            &tip,
            prefix.inbox(n).as_str(),
            &oid,
        )?
        .then_some(n)
        .with_context(|| format!("patch {n} moved on {} meanwhile", args.remote))?,
        None => {
            let mut pushed = None;
            for next in (last + 1..).take(ATTEMPTS as usize) {
                let n = PatchNumber::new(next).context("the inbox's numbers are used up")?;
                if push(&producer, &args.remote, &tip, prefix.inbox(n).as_str(), "")? {
                    pushed = Some(n);
                    break;
                }
            }
            pushed.with_context(|| {
                format!("other submitters took {ATTEMPTS} inbox numbers first: submit again")
            })?
        }
    };
    println!("queued {number}");
    Ok(ExitCode::SUCCESS)
}

/// Pushes `tip` to `name` on `remote`, leased on `expect` (empty: the ref
/// must not exist). `false` when the lease is refused, here or at the
/// remote's lock ([`lease_refused`]).
fn push(producer: &Producer, remote: &str, tip: &str, name: &str, expect: &str) -> Result<bool> {
    let lease = format!("--force-with-lease={name}:{expect}");
    let refspec = format!("{tip}:{name}");
    let args = ["push", "--porcelain", &lease, remote, &refspec];
    let out = producer.output(&args, None, b"")?;
    if out.status.success() {
        return Ok(true);
    }
    if lease_refused(
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
        name,
    ) {
        return Ok(false);
    }
    bail!(
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// Whether `git push --porcelain` says `name` was taken first. Its stdout
/// line for `name` is `!\t<src>:<name>\t<summary>`, where the summary is
/// git's local refusal, `[rejected] (<why>)` (a stale lease or a ref that
/// moved), or the remote's, `[remote rejected] (<why>)`. A remote that
/// could not lock a ref another push made or moved after git's check says
/// `(failed to update ref)`, and why only on `stderr`: `remote: error:
/// cannot lock ref '<name>': reference already exists` or `... is at <a>
/// but expected <b>`. Any other remote refusal (a hook's, no rights, a
/// full disk) is not a lost race.
fn lease_refused(stdout: &str, stderr: &str, name: &str) -> bool {
    let locked_first = || {
        let lock = format!("cannot lock ref '{name}': ");
        stderr.lines().any(|line| {
            line.split_once(&lock).is_some_and(|(_, why)| {
                why.starts_with("reference already exists") || why.contains(" but expected ")
            })
        })
    };
    stdout.lines().any(|line| {
        let mut fields = line.split('\t');
        fields.next() == Some("!")
            && fields
                .next()
                .and_then(|spec| spec.rsplit_once(':'))
                .is_some_and(|(_, dst)| dst == name)
            && fields.next().is_some_and(|summary| {
                summary.starts_with("[rejected]")
                    || (summary.starts_with("[remote rejected]") && locked_first())
            })
    })
}

/// `text` with the user information (a user, a password or a token) of
/// every URL in it dropped: `https://user:token@host/x` reads
/// `https://host/x`. A remote's name or path is left as it is. Each word
/// (between blanks and quotes) goes through the transport's one redactor,
/// [`without_userinfo`].
fn redacted(text: &str) -> String {
    let apart = |c: char| c.is_whitespace() || c == '\'';
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(apart) {
        let word = piece.strip_suffix(apart).unwrap_or(piece);
        out.push_str(&without_userinfo(word));
        out.push_str(&piece[word.len()..]);
    }
    out
}

/// `message` with the trailers `args` asks for: `--barrier`'s, `--live`'s.
fn with_trailers(message: &str, args: &SubmitArgs) -> String {
    with_live(&with_barrier(message, args.barrier), args.live)
}

/// `message` with the barrier trailer when `barrier` and it lacks one.
fn with_barrier(message: &str, barrier: bool) -> String {
    with_trailer(message, BARRIER, barrier)
}

/// `message` with the live trailer when `live` and it lacks one.
fn with_live(message: &str, live: bool) -> String {
    with_trailer(message, LIVE, live)
}

/// `message` with the trailer line `trailer` when `add` and it lacks one: in
/// its last paragraph when that holds trailers only (git reads trailers
/// there alone), else in a paragraph of its own.
fn with_trailer(message: &str, trailer: &str, add: bool) -> String {
    let message = message.trim_end();
    if !add
        || message
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case(trailer))
    {
        return format!("{message}\n");
    }
    let last = message.rsplit("\n\n").next().unwrap_or("");
    let trailers = message.contains("\n\n")
        && !last.is_empty()
        && last.lines().all(|line| {
            line.split_once(": ")
                .is_some_and(|(key, _)| !key.is_empty() && !key.contains(' '))
        });
    if trailers {
        format!("{message}\n{trailer}\n")
    } else {
        format!("{message}\n\n{trailer}\n")
    }
}

/// `tip`'s tree as one commit on its merge base with `head`, its author
/// and message kept.
fn squash(producer: &Producer, tip: &str, head: &str, args: &SubmitArgs) -> Result<String> {
    let tip = producer.commit(tip)?;
    let base = producer
        .git(&["merge-base", &tip, head], None, b"")
        .with_context(|| format!("{tip} shares no history with the root's head {head}"))?;
    let tree = producer.git(&["rev-parse", &format!("{tip}^{{tree}}")], None, b"")?;
    let author = producer.git(
        &["log", "-1", "--format=%an%x00%ae%x00%ad", &tip],
        None,
        b"",
    )?;
    let message = producer.git(&["log", "-1", "--format=%B", &tip], None, b"")?;
    let mut fields = author.split('\0');
    let (name, email, date) = (
        fields.next().unwrap_or_default(),
        fields.next().unwrap_or_default(),
        fields.next().unwrap_or_default(),
    );
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(&producer.repo)
        .args(["commit-tree", &tree, "-p", &base, "-F", "-"])
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_AUTHOR_DATE", date)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("running git")?;
    if let Some(mut input) = child.stdin.take() {
        input
            .write_all(with_trailers(&message, args).as_bytes())
            .context("writing to git")?;
    }
    let out = child.wait_with_output().context("running git")?;
    if !out.status.success() {
        bail!(
            "git commit-tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// One commit on `base` writing each `--put` and removing each `--delete`
/// in the volume's layout.
fn build(producer: &Producer, args: &SubmitArgs, base: &str) -> Result<String> {
    let index = PathBuf::from(producer.git(&["rev-parse", "--absolute-git-dir"], None, b"")?)
        .join("agentfs-submit-index");
    let _ = std::fs::remove_file(&index);
    let built = build_in(producer, args, base, &index);
    let _ = std::fs::remove_file(&index);
    built
}

fn build_in(producer: &Producer, args: &SubmitArgs, base: &str, index: &Path) -> Result<String> {
    if let Some(dir) = &args.dir {
        producer.git(&["read-tree", base], Some(index), b"")?;
        let rules = patch_dir::rules(args.exclude.as_deref(), args.attributes.as_deref())?;
        let built = patch_dir::write_index(&producer.repo, index, dir, &rules)?;
        for (path, why) in &built.left_out {
            eprintln!("left out {path}: {why}");
        }
        eprintln!(
            "from {}: {} file(s) and link(s) written, {} removed, {} path(s) left out",
            dir.display(),
            built.written,
            built.removed,
            built.left_out.len()
        );
        return commit(producer, args, base, index);
    }
    let index_file = index;
    let index = Some(index);
    producer.git(&["read-tree", base], index, b"")?;
    let mut info = String::new();
    for put in &args.puts {
        let Some((path, file)) = put.split_once('=') else {
            bail!("--put {put:?} is not PATH=FILE");
        };
        let entry = entry_of(path)?;
        let file = Path::new(file);
        let meta = std::fs::symlink_metadata(file)
            .with_context(|| format!("reading {}", file.display()))?;
        let (bytes, mode) = if meta.file_type().is_symlink() {
            let target = std::fs::read_link(file)?;
            (target.into_os_string().into_encoded_bytes(), 0o120000)
        } else if meta.is_file() {
            let executable = meta.permissions().mode() & 0o100 != 0;
            (
                std::fs::read(file)?,
                if executable { 0o100755 } else { 0o100644 },
            )
        } else {
            bail!("--put {path}: {} is no file or link", file.display());
        };
        let blob = producer.git(&["hash-object", "-w", "--stdin"], None, &bytes)?;
        info.push_str(&format!("{mode:o} {blob}\t{entry}\n"));
    }
    for path in &args.deletes {
        let entry = entry_of(path)?;
        if producer
            .git(&["ls-files", "--cached", "--", &entry], index, b"")?
            .is_empty()
        {
            bail!("--delete {path}: no file or link there on {base}");
        }
        info.push_str(&format!("0 {}\t{entry}\n", "0".repeat(40)));
    }
    producer.git(&["update-index", "--index-info"], index, info.as_bytes())?;
    commit(producer, args, base, index_file)
}

/// The index `index` written as one commit on `base`, with `args`' message.
fn commit(producer: &Producer, args: &SubmitArgs, base: &str, index: &Path) -> Result<String> {
    let tree = producer.git(&["write-tree"], Some(index), b"")?;
    let message = with_trailers(&args.message, args);
    producer.git(
        &["commit-tree", &tree, "-p", base, "-F", "-"],
        None,
        message.as_bytes(),
    )
}

/// `path`'s `files/` entry in the volume's layout.
fn entry_of(path: &str) -> Result<String> {
    let name = TreeName::new(path).with_context(|| format!("{path:?} is no tree path"))?;
    Ok(layout::file_entry(&name)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_driver_is_found_and_unset_merge_is_not() {
        let text = "# merge=x\n*.json merge=union\n*.bin -merge\n*.db binary\n";
        assert_eq!(merge_drivers(text), ["*.json merge=union"]);
    }

    /// Two submitters race for one number: the loser's leased push of a
    /// ref that now exists is a refused lease (`false`), read from git's
    /// porcelain stdout, so it tries the next number.
    #[test]
    fn a_lost_race_for_a_number_is_a_refused_lease() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let repo = dir.path().join("producer");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .env("GIT_AUTHOR_NAME", "p")
                .env("GIT_AUTHOR_EMAIL", "p@example.invalid")
                .env("GIT_COMMITTER_NAME", "p")
                .env("GIT_COMMITTER_EMAIL", "p@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(&["init", "-q", repo.to_str().unwrap()]);
        let tree = git(&["-C", repo.to_str().unwrap(), "mktree"]);
        let commit = |m: &str| git(&["-C", repo.to_str().unwrap(), "commit-tree", &tree, "-m", m]);
        let (first, second, third) = (commit("first"), commit("second"), commit("third"));
        let producer = Producer { repo };
        let remote = remote.to_str().unwrap();
        let name = "refs/agentfs/v/v0/inbox/0000000001";
        assert!(push(&producer, remote, &first, name, "").unwrap());
        assert!(!push(&producer, remote, &second, name, "").unwrap());
        assert!(
            push(
                &producer,
                remote,
                &second,
                "refs/agentfs/v/v0/inbox/0000000002",
                ""
            )
            .unwrap()
        );
        assert!(push(&producer, "/nonexistent/remote.git", &first, name, "").is_err());
        // Another push makes or moves the ref after git's lease check and
        // before the remote's lock (the remote's `update` hook does it
        // here): the remote refuses to lock it, which is a lost race too.
        let hook = Path::new(remote).join("hooks/update");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nexec git update-ref \"$1\" {first}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let made = "refs/agentfs/v/v0/inbox/0000000003";
        assert!(!push(&producer, remote, &second, made, "").unwrap());
        let moved = "refs/agentfs/v/v0/inbox/0000000002";
        assert!(!push(&producer, remote, &third, moved, &second).unwrap());
    }

    /// What git 2.47's `push --porcelain` prints, on stdout and stderr.
    #[test]
    fn a_remote_refusal_is_not_a_lost_race() {
        let name = "refs/x/1";
        assert!(lease_refused(
            "To r\n!\tHEAD:refs/x/1\t[rejected] (stale info)\nDone\n",
            "error: failed to push some refs to 'r'\n",
            name
        ));
        // A hook's refusal, or no rights.
        assert!(!lease_refused(
            "To r\n!\tHEAD:refs/x/1\t[remote rejected] (hook declined)\nDone\n",
            "remote: no\nerror: failed to push some refs to 'r'\n",
            name
        ));
        // Another push made or moved the ref between git's check and the
        // remote's lock: a lost race, so the next number is tried.
        let refused = "To r\n!\tHEAD:refs/x/1\t[remote rejected] (failed to update ref)\nDone\n";
        assert!(lease_refused(
            refused,
            "remote: error: cannot lock ref 'refs/x/1': reference already exists        \n\
             error: failed to push some refs to 'r'\n",
            name
        ));
        assert!(lease_refused(
            refused,
            "remote: error: cannot lock ref 'refs/x/1': is at bf5d29f7 but expected 5f67e64b        \n\
             error: failed to push some refs to 'r'\n",
            name
        ));
        // A ref update that failed for another reason (a full disk).
        assert!(!lease_refused(
            refused,
            "remote: error: unable to write file refs/x/1.lock: No space left on device\n",
            name
        ));
        // Another ref's lock.
        assert!(!lease_refused(
            refused,
            "remote: error: cannot lock ref 'refs/x/10': reference already exists\n",
            name
        ));
        assert!(!lease_refused(
            "!\tHEAD:refs/x/2\t[rejected] (stale info)\n",
            "",
            name
        ));
    }

    #[test]
    fn urls_lose_their_credentials() {
        assert_eq!(
            redacted(
                "fetching x from https://bot:ghp_secret@example.com/o/r.git: 'https://t@h/p' failed"
            ),
            "fetching x from https://example.com/o/r.git: 'https://h/p' failed"
        );
        assert_eq!(redacted("origin and /srv/r.git"), "origin and /srv/r.git");
        assert_eq!(
            redacted("ssh://git@example.com:22/r and file:///a@b/c"),
            "ssh://example.com:22/r and file:///a@b/c"
        );
    }

    #[test]
    fn the_barrier_trailer_is_added_once() {
        assert_eq!(with_barrier("one", false), "one\n");
        assert_eq!(with_barrier("one\n", true), "one\n\nAgentfs-Barrier: yes\n");
        assert_eq!(
            with_barrier("one\n\nAgentfs-Barrier: yes\n", true),
            "one\n\nAgentfs-Barrier: yes\n"
        );
        // The live trailer joins the barrier's block, so git reads both.
        assert_eq!(
            with_live(&with_barrier("one", true), true),
            "one\n\nAgentfs-Barrier: yes\nAgentfs-Land: live\n"
        );
        assert_eq!(
            with_live("one\n\ntwo words\n", true),
            "one\n\ntwo words\n\nAgentfs-Land: live\n"
        );
        assert!(agentfs_contracts::patches::is_live(&with_live("one", true)));
    }

    #[test]
    fn verdicts_read_as_lines() {
        let n = PatchNumber::new(2).unwrap();
        assert_eq!(
            verdict_line(&Verdict::Waiting { behind: n }),
            "waiting behind 0000000002"
        );
        assert_eq!(
            verdict_line(&Verdict::Held {
                reason: agentfs_contracts::patches::HoldReason::Conflict,
                paths: vec![TreeName::new("a/b").unwrap()],
                head: None,
            }),
            "held (conflict): a/b"
        );
        let head = agentfs_contracts::replication::CommitId::from_bytes([0xAB; 20]);
        assert_eq!(
            verdict_line(&Verdict::Held {
                reason: agentfs_contracts::patches::HoldReason::Moved,
                paths: Vec::new(),
                head: Some(head),
            }),
            format!("held (moved): the root's head was {head}")
        );
    }
}
