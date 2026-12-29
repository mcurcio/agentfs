//! Which block device a mount is on, and whether the kernel still uses it
//! (docs/library/core.md).
//!
//! An unmount in one mount namespace says little: another process may keep a
//! private copy of the mount, a forced unmount leaves the filesystem alive
//! behind its open files, and none of that shows in the caller's own mount
//! table. The device itself knows. A filesystem claims its device for as
//! long as it lives, and Linux refuses an exclusive open (`O_EXCL`, `EBUSY`)
//! of a claimed one. The kubelet asks the same way before it lets go of a
//! disk.
//!
//! A device number is used again once its disk is gone, so a device is kept
//! with the kernel's sequence number for the disk (`diskseq`), which is not.
//!
//! It also sets how much the kernel reads past what a program asked of the
//! device ([`BlockDevice::read_ahead_at_most`]).

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{CWD, FileType, Mode};

use crate::mountinfo::MountEntry;

/// A block device: its number, and which disk had it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockDevice {
    pub major: u32,
    pub minor: u32,
    /// `/sys/dev/block/<major>:<minor>/diskseq`; none on a kernel before
    /// 5.15, and for a partition.
    pub diskseq: Option<u64>,
}

/// Why a mount names no block device.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// A network filesystem, an overlay, a tmpfs.
    #[error("{} is a {fstype} mount, which is on no block device", mountpoint.display())]
    NotABlockDevice { mountpoint: PathBuf, fstype: String },
    #[error("{}: {error}", path.display())]
    Io { path: PathBuf, error: io::Error },
}

const SYS: &str = "/sys";

fn number(text: &str) -> Option<(u32, u32)> {
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn read_optional(path: &Path) -> Result<Option<String>, DeviceError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DeviceError::Io {
            path: path.to_owned(),
            error,
        }),
    }
}

impl BlockDevice {
    /// The device `mount`'s filesystem is on. A btrfs mount has a number of
    /// its own (major 0), so its device is found by the mount's source.
    pub fn of(mount: &MountEntry) -> Result<Self, DeviceError> {
        Self::of_in(Path::new(SYS), mount)
    }

    fn of_in(sys: &Path, mount: &MountEntry) -> Result<Self, DeviceError> {
        let none = || DeviceError::NotABlockDevice {
            mountpoint: mount.mountpoint.clone(),
            fstype: mount.fstype.clone(),
        };
        let (major, minor) = match number(&mount.device) {
            Some((0, _)) if mount.fstype == "btrfs" => {
                let name = Path::new(&mount.source).file_name().ok_or_else(none)?;
                let dev = sys.join("class/block").join(name).join("dev");
                read_optional(&dev)?
                    .and_then(|text| number(&text))
                    .ok_or_else(none)?
            }
            Some((0, _)) | None => return Err(none()),
            Some(found) => found,
        };
        Ok(Self {
            major,
            minor,
            diskseq: diskseq(sys, major, minor)?,
        })
    }

    /// Whether the kernel still uses the device: a filesystem on it is
    /// alive, in any mount namespace. A device that is gone, or whose number
    /// is another disk's by now, is not used.
    ///
    /// `scratch` is a directory where a device node may be made and opened
    /// (`/dev`): a container's own `/dev` does not show a disk attached
    /// after it started.
    pub fn in_use(&self, scratch: &Path) -> io::Result<bool> {
        self.in_use_in(Path::new(SYS), scratch)
    }

    /// Lowers the device's read-ahead to `kib`, and answers what it was; none
    /// when it was no more than that already. A file takes the setting when
    /// it is opened, so files open by now keep the old one. A partition has
    /// no setting of its own, only its whole disk's, which others may use:
    /// it is left as it is. btrfs files use btrfs's own setting, not this
    /// one. Waits until the device's reads and writes have ended.
    pub fn read_ahead_at_most(&self, kib: u32) -> io::Result<Option<u32>> {
        self.read_ahead_at_most_in(Path::new(SYS), kib)
    }

    fn read_ahead_at_most_in(&self, sys: &Path, kib: u32) -> io::Result<Option<u32>> {
        let path = sys.join(format!(
            "dev/block/{}:{}/queue/read_ahead_kb",
            self.major, self.minor
        ));
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let was = text.trim().parse::<u32>().map_err(io::Error::other)?;
        if was <= kib {
            return Ok(None);
        }
        std::fs::write(&path, kib.to_string())?;
        Ok(Some(was))
    }

    fn in_use_in(&self, sys: &Path, scratch: &Path) -> io::Result<bool> {
        let found = diskseq(sys, self.major, self.minor).map_err(|e| match e {
            DeviceError::Io { error, .. } => error,
            other @ DeviceError::NotABlockDevice { .. } => io::Error::other(other),
        })?;
        if self.diskseq.is_some() && found != self.diskseq {
            return Ok(false);
        }
        let node = scratch.join(format!(
            ".agentfs-{}-{}-{}",
            std::process::id(),
            self.major,
            self.minor
        ));
        let remove = || match std::fs::remove_file(&node) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        remove()?;
        rustix::fs::mknodat(
            CWD,
            &node,
            FileType::BlockDevice,
            Mode::RUSR | Mode::WUSR,
            rustix::fs::makedev(self.major, self.minor),
        )?;
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EXCL)
            .open(&node);
        remove()?;
        match opened {
            Ok(_) => Ok(false),
            Err(e) => match e.raw_os_error() {
                Some(libc::EBUSY) => Ok(true),
                Some(libc::ENXIO | libc::ENODEV) => Ok(false),
                _ => Err(e),
            },
        }
    }
}

fn diskseq(sys: &Path, major: u32, minor: u32) -> Result<Option<u64>, DeviceError> {
    let path = sys.join(format!("dev/block/{major}:{minor}/diskseq"));
    Ok(read_optional(&path)?.and_then(|text| text.trim().parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(device: &str, fstype: &str, source: &str) -> MountEntry {
        let line = format!("36 35 {device} / /mnt/disk rw,noatime - {fstype} {source} rw");
        crate::mountinfo::parse(&line).remove(0)
    }

    fn sys(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    #[test]
    fn a_mount_names_its_device_and_its_disk() {
        let sys = sys(&[("dev/block/8:16/diskseq", "41\n")]);
        let found = BlockDevice::of_in(sys.path(), &mount("8:16", "ext4", "/dev/sdb")).unwrap();
        assert_eq!(
            found,
            BlockDevice {
                major: 8,
                minor: 16,
                diskseq: Some(41)
            }
        );
    }

    #[test]
    fn a_btrfs_mount_is_found_by_its_source() {
        let sys = sys(&[
            ("class/block/sdb/dev", "8:16\n"),
            ("dev/block/8:16/diskseq", "41\n"),
        ]);
        let found = BlockDevice::of_in(sys.path(), &mount("0:52", "btrfs", "/dev/sdb")).unwrap();
        assert_eq!((found.major, found.minor), (8, 16));
        assert_eq!(found.diskseq, Some(41));
    }

    #[test]
    fn a_network_mount_is_on_no_device() {
        let sys = sys(&[]);
        for (fstype, source) in [("nfs4", "nas:/v"), ("tmpfs", "tmpfs"), ("btrfs", "gone")] {
            let e = BlockDevice::of_in(sys.path(), &mount("0:52", fstype, source)).unwrap_err();
            assert!(matches!(e, DeviceError::NotABlockDevice { .. }), "{e}");
        }
    }

    /// The number is another disk's by now: ours is gone, whatever uses it.
    #[test]
    fn a_reused_number_is_not_our_disk() {
        let sys = sys(&[("dev/block/8:16/diskseq", "42\n")]);
        let ours = BlockDevice {
            major: 8,
            minor: 16,
            diskseq: Some(41),
        };
        let nowhere = Path::new("/nonexistent");
        assert!(!ours.in_use_in(sys.path(), nowhere).unwrap());
    }

    const DISK: BlockDevice = BlockDevice {
        major: 8,
        minor: 16,
        diskseq: Some(41),
    };

    #[test]
    fn a_large_read_ahead_is_lowered_and_a_small_one_is_kept() {
        const AT: &str = "dev/block/8:16/queue/read_ahead_kb";
        for (was, answer, now) in [
            ("4096\n", Some(4096), "128"),
            ("128\n", None, "128\n"),
            ("0\n", None, "0\n"),
        ] {
            let sys = sys(&[(AT, was)]);
            assert_eq!(DISK.read_ahead_at_most_in(sys.path(), 128).unwrap(), answer);
            assert_eq!(std::fs::read_to_string(sys.path().join(AT)).unwrap(), now);
        }
    }

    #[test]
    fn a_partition_keeps_its_disks_read_ahead() {
        let sys = sys(&[("dev/block/8:16/partition", "1\n")]);
        assert_eq!(DISK.read_ahead_at_most_in(sys.path(), 128).unwrap(), None);
    }
}
