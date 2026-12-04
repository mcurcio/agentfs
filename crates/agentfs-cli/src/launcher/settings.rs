//! The operator settings at every mount (docs/trees.md, "Operator
//! settings"): `<state>/config` read with its includes followed, a deleted
//! key (`agentfs.nested`) refused; an include a view would show the workload
//! is refused; a missing include is warned
//! of; each key whose capability tree volumes do not build yet is logged,
//! one line per key, and counted by the `agentfs.not_built` gauge; each
//! remote left out of the mirrors is warned of, with the key and why; the
//! keys tree volumes build are read and checked (`agentfs.overlayLimit`).

use std::path::{Path, PathBuf};

use agentfs_engine::operator_settings::{LeftOut, NotBuilt, OperatorSettings};
use anyhow::{Context as _, Result, bail};

use super::mountpoint::resolved;

/// What the operator settings give a mount or host at boot.
pub(super) struct BootSettings {
    /// Each configured key tree volumes do not build yet, logged.
    pub not_built: Vec<NotBuilt>,
    /// The settings read, their overlay limit checked: the one read the
    /// volume is staged with.
    pub settings: OperatorSettings,
    /// Each remote with a `url` the volume does not mirror, logged.
    pub left_out: Vec<LeftOut>,
}

/// Reads the operator settings of the volume at `state`, served at
/// `views`, and logs what is not built.
///
/// # Errors
///
/// Settings that cannot be read or set a deleted key (`agentfs.nested`),
/// an include under a view's mount point
/// (the workload could edit the operator's settings), or a built key with a
/// value it refuses.
pub(super) fn at_boot(state: &Path, views: &[&Path]) -> Result<BootSettings> {
    let settings = OperatorSettings::read(state).context("reading the operator settings")?;
    let views: Vec<PathBuf> = views.iter().map(|at| resolved(at)).collect();
    for include in settings.includes() {
        let path = resolved(include);
        if let Some(view) = views.iter().find(|view| path.starts_with(view)) {
            bail!(
                "operator settings: include {} is under the mount point {}, where the workload \
                 could change it: keep the operator's settings outside every view",
                path.display(),
                view.display()
            );
        }
    }
    for missing in settings.missing_includes() {
        eprintln!(
            "warning: operator settings: include {} is missing",
            missing.display()
        );
    }
    // Refused here, before any mount point is touched; stage applies it.
    settings.overlay_limit()?;
    let not_built = settings.not_built();
    for gap in &not_built {
        eprintln!(
            "not built: {} ({}): {}",
            gap.key,
            gap.capability.as_str(),
            gap.capability.meaning()
        );
    }
    let boot = BootSettings {
        not_built,
        left_out: settings.remotes().left_out,
        settings,
    };
    for remote in &boot.left_out {
        eprintln!("{}", left_out_line(remote));
    }
    Ok(boot)
}

/// A left-out remote's warning: `<key> = "<value>"`, or the key alone
/// when nothing is set there (a section missing a key it needs).
fn left_out_line(remote: &LeftOut) -> String {
    if remote.value.is_empty() {
        format!(
            "warning: remote {} is left out: {}: {}",
            remote.remote, remote.key, remote.why
        )
    } else {
        format!(
            "warning: remote {} is left out: {} = {:?}: {}",
            remote.remote, remote.key, remote.value, remote.why
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_left_out_remote_names_its_value_only_when_one_is_set() {
        let mut remote = LeftOut {
            remote: "s".into(),
            key: "remote.s.agentfsRootBranch".into(),
            value: "a b".into(),
            why: "bad".into(),
        };
        assert_eq!(
            left_out_line(&remote),
            "warning: remote s is left out: remote.s.agentfsRootBranch = \"a b\": bad"
        );
        remote.key = "remote.s".into();
        remote.value = String::new();
        assert_eq!(
            left_out_line(&remote),
            "warning: remote s is left out: remote.s: bad"
        );
    }

    #[test]
    fn a_bad_overlay_limit_fails_at_boot() {
        let state = tempfile::tempdir().unwrap();
        std::fs::write(
            state.path().join(agentfs_engine::operator_settings::FILE),
            "[agentfs]\n\toverlayLimit = 0\n",
        )
        .unwrap();
        let refused = at_boot(state.path(), &[]).err().expect("refused");
        assert!(
            refused.to_string().contains("agentfs.overlaylimit"),
            "{refused:#}"
        );
    }

    /// `agentfs.nested` is deleted on tree volumes: a mount or host whose
    /// settings set it fails at boot, before the volume is staged, naming
    /// the key.
    #[test]
    fn a_deleted_key_fails_at_boot() {
        let state = tempfile::tempdir().unwrap();
        std::fs::write(
            state.path().join(agentfs_engine::operator_settings::FILE),
            "[agentfs]\n\tnested = exclude\n",
        )
        .unwrap();
        let refused = at_boot(state.path(), &[]).err().expect("refused");
        assert!(
            format!("{refused:#}").contains("agentfs.nested is deleted"),
            "{refused:#}"
        );
    }

    #[test]
    fn the_overlay_limit_is_read_at_boot() {
        let state = tempfile::tempdir().unwrap();
        assert_eq!(
            at_boot(state.path(), &[])
                .unwrap()
                .settings
                .overlay_limit()
                .unwrap(),
            agentfs_engine::operator_settings::DEFAULT_OVERLAY_LIMIT
        );
        std::fs::write(
            state.path().join(agentfs_engine::operator_settings::FILE),
            "[agentfs]\n\toverlayLimit = 1m\n",
        )
        .unwrap();
        let boot = at_boot(state.path(), &[]).unwrap();
        assert_eq!(boot.settings.overlay_limit().unwrap(), 1 << 20);
        assert!(boot.not_built.is_empty());
        assert!(boot.left_out.is_empty());
    }
}
