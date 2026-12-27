//! The mount operations of the node plugin: what is mounted at a path, which
//! processes have it mounted too, and lazy detaches of a view a host no longer
//! serves. A trait so tests can
//! keep an in-memory mount table.

use std::io;
use std::path::{Path, PathBuf};

use agentfs_fuse::MountState;
use agentfs_os::mountinfo::{self, MountEntry};
use rustix::fs::{AtFlags, StatxFlags};
use rustix::mount::UnmountFlags;

/// Most layers [`detach_agentfs`] removes: each crash of a host leaves one
/// stale layer under the view the restarted host stacks over it.
pub const MAX_LAYERS: usize = 64;

pub trait Mounter: Send + Sync + 'static {
    /// Lazily detaches the topmost mount at `path` (`MNT_DETACH`); `Ok`
    /// when nothing is mounted there.
    fn detach(&self, path: &Path) -> io::Result<()>;
    /// The topmost mount at `path`.
    fn state(&self, path: &Path) -> io::Result<MountState>;
    /// The number (`major:minor`) of the filesystem mounted at `path`.
    fn filesystem(&self, path: &Path) -> Option<String>;
    /// The processes that keep that filesystem in use.
    fn holders(&self, filesystem: &str) -> Vec<MountHolder>;
}

/// A process that keeps a filesystem in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountHolder {
    pub process: String,
    /// Where its own mount table shows the filesystem. None: it only has a
    /// file or directory of it open. The kernel takes a mount out of every
    /// table when the directory it is on is removed, whoever still uses it.
    pub mounted_at: Option<PathBuf>,
}

impl std::fmt::Display for MountHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.mounted_at {
            Some(at) => write!(f, "{} has it mounted at {}", self.process, at.display()),
            None => write!(f, "{} has a file of it open", self.process),
        }
    }
}

/// Who uses the filesystem numbered `filesystem` (`major:minor`), or a mount
/// `is_it` accepts, over every process this one sees (the node's, with
/// `hostPID`): one process for each place it is mounted, and each one that
/// has a file of it open.
pub fn holders_of(filesystem: &str, is_it: impl Fn(&MountEntry) -> bool) -> Vec<MountHolder> {
    let mut found: Vec<MountHolder> = Vec::new();
    let processes = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    for process in processes {
        let (name, dir) = (process.file_name(), process.path());
        let Some(pid) = name.to_str().filter(|n| n.parse::<u32>().is_ok()) else {
            continue;
        };
        let table = std::fs::read_to_string(dir.join("mountinfo")).unwrap_or_default();
        let mounted_at = mountinfo::parse(&table)
            .into_iter()
            .find(&is_it)
            .map(|m| m.mountpoint);
        // The processes of one container show the same table.
        let known = mounted_at.is_some() && found.iter().any(|h| h.mounted_at == mounted_at);
        if known || (mounted_at.is_none() && !has_open(&dir, filesystem)) {
            continue;
        }
        let command = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        found.push(MountHolder {
            process: format!("{} (pid {pid})", command.trim()),
            mounted_at,
        });
    }
    found
}

/// Whether the process of `/proc/<pid>` has something of `filesystem` open.
/// Asks no filesystem anything (`AT_STATX_DONT_SYNC`): one of them may hang.
fn has_open(process: &Path, filesystem: &str) -> bool {
    let files = std::fs::read_dir(process.join("fd")).into_iter().flatten();
    files
        .flatten()
        .map(|f| f.path())
        .chain([process.join("cwd"), process.join("root")])
        .any(|link| {
            rustix::fs::statx(
                rustix::fs::CWD,
                &link,
                AtFlags::STATX_DONT_SYNC,
                StatxFlags::TYPE,
            )
            .is_ok_and(|s| format!("{}:{}", s.stx_dev_major, s.stx_dev_minor) == filesystem)
        })
}

/// The kernel's mount table.
#[derive(Debug, Clone, Copy, Default)]
pub struct KernelMounter;

impl Mounter for KernelMounter {
    fn detach(&self, path: &Path) -> io::Result<()> {
        match rustix::mount::unmount(path, UnmountFlags::DETACH) {
            // Not a mount point.
            Err(rustix::io::Errno::INVAL) => Ok(()),
            other => other.map_err(io::Error::from),
        }
    }

    fn state(&self, path: &Path) -> io::Result<MountState> {
        agentfs_fuse::mount_state(path)
    }

    fn filesystem(&self, path: &Path) -> Option<String> {
        let mounts = mountinfo::read().ok()?;
        let topmost = mounts.into_iter().rfind(|m| m.mountpoint == path)?;
        Some(topmost.device)
    }

    fn holders(&self, filesystem: &str) -> Vec<MountHolder> {
        holders_of(filesystem, |m| m.device == filesystem)
    }
}

/// Detaches every agentfs mount stacked at `path`, live or stale; returns
/// how many. Anything else mounted there is left alone.
///
/// # Errors
///
/// A failed detach or mount table read, or more than [`MAX_LAYERS`] layers.
pub fn detach_agentfs(mounter: &dyn Mounter, path: &Path) -> io::Result<usize> {
    for n in 0..MAX_LAYERS {
        match mounter.state(path)? {
            MountState::Live { .. } | MountState::Stale { .. } => mounter.detach(path)?,
            MountState::NotMounted | MountState::Foreign { .. } => return Ok(n),
        }
    }
    Err(io::Error::other(format!(
        "{} still has agentfs mounts after {MAX_LAYERS} detaches",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// A process is named for its mounts, and without one for an open file.
    #[test]
    fn a_process_is_found_by_its_mount_and_by_its_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let mounts = mountinfo::read().unwrap();
        let on = mountinfo::containing(&mounts, dir.path()).unwrap();
        let me = format!("(pid {})", std::process::id());
        let named = |held: &[MountHolder]| held.iter().any(|h| h.process.ends_with(&me));
        assert!(!holders_of(&on.device, |m| m.device == on.device).is_empty());
        let _file = std::fs::File::create(dir.path().join("f")).unwrap();
        assert!(named(&holders_of(&on.device, |_| false)));
        assert!(!named(&holders_of("0:0", |_| false)));
    }

    /// A stack of mounts per path.
    #[derive(Default)]
    struct Table(Mutex<HashMap<PathBuf, Vec<MountState>>>);

    impl Mounter for Table {
        fn state(&self, path: &Path) -> io::Result<MountState> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(path)
                .and_then(|s| s.last().cloned())
                .unwrap_or(MountState::NotMounted))
        }
        fn filesystem(&self, _: &Path) -> Option<String> {
            None
        }
        fn holders(&self, _: &str) -> Vec<MountHolder> {
            Vec::new()
        }
        fn detach(&self, path: &Path) -> io::Result<()> {
            self.0.lock().unwrap().get_mut(path).and_then(Vec::pop);
            Ok(())
        }
    }

    #[test]
    fn every_agentfs_layer_goes_and_nothing_else() {
        let t = Table::default();
        let stale = MountState::Stale {
            source: "agentfs:v".into(),
        };
        let foreign = MountState::Foreign {
            fstype: "tmpfs".into(),
        };
        t.0.lock().unwrap().insert(
            "/t".into(),
            vec![foreign.clone(), stale.clone(), stale.clone(), stale],
        );
        assert_eq!(detach_agentfs(&t, Path::new("/t")).unwrap(), 3);
        assert_eq!(t.state(Path::new("/t")).unwrap(), foreign);
        assert_eq!(detach_agentfs(&t, Path::new("/none")).unwrap(), 0);

        struct Stuck;
        impl Mounter for Stuck {
            fn state(&self, _: &Path) -> io::Result<MountState> {
                Ok(MountState::Stale {
                    source: "agentfs:v".into(),
                })
            }
            fn filesystem(&self, _: &Path) -> Option<String> {
                None
            }
            fn holders(&self, _: &str) -> Vec<MountHolder> {
                Vec::new()
            }
            fn detach(&self, _: &Path) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(detach_agentfs(&Stuck, Path::new("/t")).is_err());
    }
}
