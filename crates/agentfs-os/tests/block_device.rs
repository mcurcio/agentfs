//! `block_device` on a real disk, a loop device: the kernel's answer
//! outlives an unmount that leaves the filesystem alive.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use agentfs_os::block_device::BlockDevice;
use agentfs_os::mountinfo;

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Detaches the loop device however the test ends.
struct Loop(String);

impl Drop for Loop {
    fn drop(&mut self) {
        let _ = Command::new("losetup").args(["-d", &self.0]).status();
    }
}

#[test]
#[ignore = "needs root and a loop device: ci/fuse-tests.sh"]
fn a_disk_is_in_use_until_its_last_mount_and_file_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image");
    let at = dir.path().join("at");
    std::fs::create_dir(&at).unwrap();
    std::fs::File::create(&image)
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    run("mkfs.ext4", &["-q", image.to_str().unwrap()]);
    let disk = Loop(run("losetup", &["-f", "--show", image.to_str().unwrap()]));
    let mount = || run("mount", &[&disk.0, at.to_str().unwrap()]);
    let dev = Path::new("/dev");

    mount();
    let entries = mountinfo::read().unwrap();
    let entry = entries.iter().find(|e| e.mountpoint == at).unwrap();
    let device = BlockDevice::of(entry).unwrap();
    assert!(device.in_use(dev).unwrap(), "mounted");

    // A private copy in another mount namespace, as a container's.
    let mut copy = Command::new("unshare")
        .args(["-m", "--propagation", "private", "sleep", "600"])
        .spawn()
        .unwrap();
    let own = std::fs::read_link("/proc/self/ns/mnt").unwrap();
    let theirs = format!("/proc/{}/ns/mnt", copy.id());
    let until = Instant::now() + Duration::from_secs(10);
    while std::fs::read_link(&theirs).unwrap() == own {
        assert!(Instant::now() < until, "unshare never left the namespace");
        std::thread::yield_now();
    }
    // `sleep` runs only once the namespace is whole.
    while !std::fs::read_to_string(format!("/proc/{}/comm", copy.id()))
        .unwrap()
        .starts_with("sleep")
    {
        assert!(Instant::now() < until, "sleep never started");
        std::thread::yield_now();
    }
    run("umount", &[at.to_str().unwrap()]);
    assert!(
        !mountinfo::read()
            .unwrap()
            .iter()
            .any(|e| e.mountpoint == at),
        "this namespace no longer shows it"
    );
    assert!(device.in_use(dev).unwrap(), "a private copy is left");
    copy.kill().unwrap();
    copy.wait().unwrap();
    assert!(!device.in_use(dev).unwrap(), "the last copy went");

    // A lazy unmount with a file still open.
    mount();
    let open = std::fs::File::create(at.join("file")).unwrap();
    run("umount", &["-l", at.to_str().unwrap()]);
    assert!(device.in_use(dev).unwrap(), "a file is open");
    drop(open);
    assert!(!device.in_use(dev).unwrap(), "the file was closed");
    assert!(
        !std::fs::read_dir(dev).unwrap().any(|e| {
            let name = e.unwrap().file_name();
            name.to_string_lossy().starts_with(".agentfs-")
        }),
        "a device node was left"
    );
}
