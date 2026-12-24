//! `agentfs-bridge`, the files bridge in a cluster (docs/bridge.md):
//! `agentfs-bridge run --config FILE` reads its settings, its volume and its
//! forge, then runs the loop until it is stopped. One replica runs per
//! volume; every write it makes is leased or deduplicated, so a restart
//! repeats nothing harmful.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentfs_bridge_kube::config::Config;
use agentfs_bridge_kube::github::GitHub;
use agentfs_bridge_kube::metrics;
use agentfs_bridge_kube::validator::JobValidator;
use agentfs_bridge_kube::volume;
use agentfs_kube::Kube;
use agentfs_service::bridge::driver::Driver;
use agentfs_transport::ref_watch::Watched;
use clap::{Parser, Subcommand};

/// How often the forge is read (the owner's choice: no inbound endpoint).
const POLL: Duration = Duration::from_secs(60);
/// How long a failed start waits before it tries again.
const RETRY: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(name = "agentfs-bridge", version, about = "The agentfs files bridge")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Follow the forge's requests and the volume, until stopped.
    Run {
        /// The settings file (git-config syntax).
        #[arg(long, value_name = "FILE")]
        config: PathBuf,
        /// Where the bridge keeps its repository and its copies of the
        /// volume's login and the server's CA: a directory of its own, such
        /// as an emptyDir.
        #[arg(long, value_name = "DIR", default_value = "/var/lib/agentfs-bridge")]
        state: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let Command::Run { config, state } = cli.command;
    // SAFETY: set before any thread is started; every `git` the bridge runs
    // fails at once on a refused login instead of prompting.
    unsafe { std::env::set_var("GIT_TERMINAL_PROMPT", "0") };
    let config = match Config::read(&config) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("agentfs-bridge: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&config, &state) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agentfs-bridge: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(config: &Config, state: &std::path::Path) -> Result<(), String> {
    let metrics = Arc::new(metrics::init());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    let kube = Kube::in_cluster().map_err(|e| e.to_string())?;
    let volume = loop {
        match runtime.block_on(volume::open(&kube, config, state)) {
            Ok(volume) => break volume,
            Err(e) => {
                metrics.volume_unreadable(true);
                eprintln!("agentfs-bridge: the volume: {e}; trying again in {RETRY:?}");
                std::thread::sleep(RETRY);
            }
        }
    };
    metrics.volume_unreadable(false);
    eprintln!(
        "agentfs-bridge: volume {} at {}",
        config.volume.as_str(),
        volume.remote
    );
    let repo = volume.bridge.dir().to_path_buf();
    let mut forge =
        GitHub::new(config.forge.clone(), &repo, metrics.clone()).map_err(|e| e.to_string())?;
    while let Err(e) = forge.discover() {
        metrics.forge_unreachable(true);
        eprintln!("agentfs-bridge: the forge: {e}; trying again in {RETRY:?}");
        std::thread::sleep(RETRY);
    }
    metrics.forge_unreachable(false);
    let validator = JobValidator::new(
        kube,
        runtime.handle().clone(),
        config.check.clone(),
        &repo,
        &config.server_url,
        metrics.clone(),
    );
    let watch = volume.watch;
    let mut driver = Driver::new(
        forge,
        volume.bridge,
        validator,
        config.forge.approver,
        metrics,
    );
    let mut polled: Option<Instant> = None;
    let mut etag: Option<String> = None;
    loop {
        if let Err(e) = driver.validator().canary_if_due() {
            eprintln!("agentfs-bridge: the canary: {e}");
        }
        let poll = polled.is_none_or(|at| at.elapsed() >= POLL);
        match driver.cycle(poll) {
            Ok(()) => {
                if poll {
                    polled = Some(Instant::now());
                }
            }
            Err(e) => eprintln!("agentfs-bridge: {e}"),
        }
        let left = polled.map_or(RETRY, |at| POLL.saturating_sub(at.elapsed()));
        match &watch {
            Some(watch) if !left.is_zero() => match watch.wait(etag.as_deref(), left) {
                Ok(Watched::Changed { etag: tag, .. }) => etag = Some(tag),
                Ok(Watched::Unchanged) => {}
                Err(e) => {
                    eprintln!("agentfs-bridge: the volume's ref watch: {e}");
                    std::thread::sleep(left.min(RETRY));
                }
            },
            _ => std::thread::sleep(left),
        }
    }
}

/// Checks the bridge's settings table of docs/configuration.md against
/// [`agentfs_bridge_kube::config::KEYS`], and its flags against [`Cli`].
#[cfg(test)]
mod reference_tests {
    use agentfs_bridge_kube::config::KEYS;
    use agentfs_repo::doc_tables;
    use clap::CommandFactory;

    use super::Cli;

    const SECTION: &str = "The files bridge (`agentfs-bridge`)";

    fn section() -> doc_tables::Section {
        let sections = doc_tables::sections(&doc_tables::read_doc("configuration.md"));
        doc_tables::section(&sections, SECTION)
            .unwrap_or_else(|| panic!("docs/configuration.md has no `## {SECTION}` section"))
            .clone()
    }

    fn column(header: &str) -> Vec<String> {
        let section = section();
        let table = section
            .tables
            .iter()
            .find(|t| t.header.first().map(String::as_str) == Some(header))
            .unwrap_or_else(|| panic!("the bridge's section has no table headed `{header}`"));
        table
            .rows
            .iter()
            .flat_map(|row| doc_tables::code_spans(&row[0]))
            .collect()
    }

    #[test]
    fn every_key_is_documented_and_no_other() {
        let documented = column("Key");
        let missing: Vec<&&str> = KEYS
            .iter()
            .filter(|k| !documented.iter().any(|d| d == **k))
            .collect();
        assert!(
            missing.is_empty(),
            "docs/configuration.md, the bridge's keys: add {missing:?}"
        );
        let stale: Vec<&String> = documented
            .iter()
            .filter(|d| !KEYS.contains(&d.as_str()))
            .collect();
        assert!(
            stale.is_empty(),
            "docs/configuration.md documents bridge keys it does not have: {stale:?}"
        );
    }

    #[test]
    fn every_flag_is_documented() {
        let documented = column("Flag");
        let cli = Cli::command();
        let run = cli.find_subcommand("run").expect("the run subcommand");
        for arg in run.get_arguments() {
            let Some(long) = arg.get_long() else { continue };
            if long == "help" {
                continue;
            }
            assert!(
                documented
                    .iter()
                    .any(|d| d.split_whitespace().next() == Some(&format!("--{long}"))),
                "docs/configuration.md, the bridge's flags: add --{long}"
            );
        }
    }
}
