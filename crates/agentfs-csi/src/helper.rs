//! The helper pod's one process (docs/csi.md): it keeps a base disk mounted
//! on its node by running, and lets it go only once no host uses it.
//!
//! The kubelet mounts the disk for the pod. This process makes the disk's
//! open mark ([`agentfs_os::open_mark`]), which every host of the volume
//! holds, and waits. Told to end, it withdraws the mark, which takes as long
//! as the last host does, and exits; the kubelet then unmounts. It calls no
//! API and reads nothing of agentfs's on the disk.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use agentfs_os::open_mark;

/// The open mark's name at the root of a base disk. It is the one contract
/// between a helper and a host of different releases: never rename it.
pub const OPEN_MARK: &str = "agentfs.open";

/// The open mark of the base disk mounted at `disk`.
pub fn mark_of(disk: &Path) -> PathBuf {
    disk.join(OPEN_MARK)
}

/// Keeps the disk mounted at `disk` open until `stop`, then until the last
/// host let go. An error to make the mark is returned at once: the disk does
/// not answer, and the pod's restart tries again. One to remove it is only
/// told: the hosts are gone, and the disk is to be unmounted all the same.
pub async fn run(disk: &Path, stop: impl Future<Output = ()>) -> io::Result<()> {
    let mark = open_mark::make(&mark_of(disk))?;
    eprintln!("{} is open", disk.display());
    stop.await;
    eprintln!("{}: waiting for its last host to end", disk.display());
    let withdrawn = tokio::task::spawn_blocking(move || mark.withdraw())
        .await
        .map_err(io::Error::other)?;
    match withdrawn {
        Ok(()) => eprintln!("{} is let go", disk.display()),
        Err(e) => eprintln!(
            "{} is let go; its open mark was not removed: {e}",
            disk.display()
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn the_helper_ends_only_once_no_host_holds_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().to_owned();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut helper = tokio::spawn({
            let disk = disk.clone();
            async move {
                run(&disk, async {
                    let _ = stopped.await;
                })
                .await
            }
        });
        let mark = mark_of(&disk);
        let host = loop {
            match open_mark::hold(&mark) {
                Ok(held) => break held,
                Err(_) => tokio::task::yield_now().await,
            }
        };
        stop.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut helper)
                .await
                .is_err(),
            "it ended under a running host"
        );
        drop(host);
        helper.await.unwrap().unwrap();
        // A host started again after that is refused.
        assert!(open_mark::hold(&mark).is_err());
    }

    #[tokio::test]
    async fn a_disk_that_is_not_there_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        assert!(run(&gone, async {}).await.is_err());
        assert!(!gone.exists());
    }
}
