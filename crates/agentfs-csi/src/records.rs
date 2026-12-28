//! The driver's persisted records (docs/csi.md): the claim record
//! `csi.json` in each volume directory, and the node's published records,
//! from which a restarted node plugin reconciles. Each is JSON written
//! whole (a temporary file renamed over it, mode 0600) with
//! [`agentfs_os::fsutil::write_json_atomic`]. A field this driver does not
//! know fails the load, so a record of another build (the recording
//! driver's `csi.json` included) is refused, never half-read. A claim
//! record of another version (a release with named profiles wrote 1) is
//! refused naming the rebind (docs/runbooks/upgrading-the-csi-driver.md),
//! but for a fork claim's, whose format version 2 kept, and DeleteVolume
//! reads an old record's kind ([`load_old_kind`]).

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use agentfs_contracts::host::TreeRef;
use agentfs_contracts::name::{ClientLabel, RemoteName, VolumeName};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::volume::VolumeId;

use crate::claim::ClaimSettings;
use crate::error::Error;
use crate::layout::Layout;
use crate::node_disk::MountUse;

/// The claim records' version, in each `csi.json`'s `v`: 2 since claim
/// settings replaced named profiles.
pub const CLAIM_RECORD_VERSION: u32 = 2;
/// The published records' version, in each one's `v`.
pub const PUBLISHED_RECORD_VERSION: u32 = 1;

/// What a claim record keeps of a volume's settings beside its identity:
/// the remotes its class named and what its claim records, as its volume
/// context holds them (`crate::params::VolumeParams::settings`). Every host
/// start installs from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSettings {
    /// The remotes it mirrors, sorted.
    pub mirrors: Vec<RemoteName>,
    /// Its patch remote; `None`: none.
    pub patch_remote: Option<RemoteName>,
    /// What it records.
    pub claim: ClaimSettings,
    /// Its server mirror (`serverMirror: "true"`): its plain repository on
    /// the chart's git server, `<install>/<id>.git`, defined at each host
    /// start as the remote `agentfs-server`; `None`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_mirror: Option<String>,
    /// Whether it takes live patches (its claim's frozen `live-patches`
    /// annotation): written as `agentfs.livePatches` at each host start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_patches: bool,
}

/// What a claim is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClaimKind {
    /// A tree volume of its own in `<base>/<id>/state`.
    Volume {
        name: VolumeName,
        settings: VolumeSettings,
    },
    /// A fork in `source`'s volume under the key `<handle>` (the fork-claim
    /// slice builds it).
    Fork { source: String },
    /// A remote-backed volume, written by NodePublish before its host
    /// starts and removed with the directory once its cache on this node
    /// has settled: the claim itself lives on its home, never on a node,
    /// and its cache is under the node state (`Layout::cache_root`).
    Remote {
        name: VolumeName,
        settings: VolumeSettings,
        home: RemoteName,
        id: VolumeId,
        /// On the chart's git server, the install whose repository,
        /// `<install>/<id>.git`, holds the volume.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        install: Option<String>,
    },
    /// A volume on a disk of its own, written by NodePublish before its
    /// host starts and removed once the disk has left this node: the volume
    /// itself is on the disk ([`crate::node_disk`]).
    Disk {
        name: VolumeName,
        settings: VolumeSettings,
        id: VolumeId,
        /// The mount an `agentfs` process was last started on and has not
        /// been seen to end cleanly on. No other is started on it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened: Option<MountUse>,
    },
}

impl ClaimKind {
    /// The volume's settings; a fork's are its source's.
    pub fn settings(&self) -> Option<&VolumeSettings> {
        match self {
            Self::Volume { settings, .. }
            | Self::Remote { settings, .. }
            | Self::Disk { settings, .. } => Some(settings),
            Self::Fork { .. } => None,
        }
    }

    /// [`Self::settings`], to change.
    pub fn settings_mut(&mut self) -> Option<&mut VolumeSettings> {
        match self {
            Self::Volume { settings, .. }
            | Self::Remote { settings, .. }
            | Self::Disk { settings, .. } => Some(settings),
            Self::Fork { .. } => None,
        }
    }

    /// This claim with nothing said of what it records: what CreateVolume
    /// compares, as the claim's rules may have changed since.
    #[must_use]
    pub fn but_rules(mut self) -> Self {
        if let Some(settings) = self.settings_mut() {
            settings.claim = ClaimSettings::default();
        }
        self
    }
}

/// `<base>/<id>/csi.json` (a fork claim's `<base>/<pv>/csi.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRecord {
    pub v: u32,
    /// As requested; recorded, not enforced.
    pub capacity_bytes: i64,
    pub claim: ClaimKind,
}

/// `<node_state>/published/<handle>.json`: the claim's view is open at
/// `target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedRecord {
    pub v: u32,
    pub handle: String,
    /// The volume directory holding the state: the host serving the view.
    pub volume: String,
    pub tree: TreeRef,
    pub target: PathBuf,
    pub read_only: bool,
    pub pod: PodContext,
    pub label: ClientLabel,
}

/// Reads a record; `None` if there is none.
fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, Error> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Error::Internal(format!("reading {}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(format!("reading {}", path.display()), e)),
    }
}

/// Writes a record whole, creating its directory (0700).
fn store<T: Serialize>(path: &Path, value: &T) -> Result<(), Error> {
    let write = || -> io::Result<()> {
        if let Some(dir) = path.parent() {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        agentfs_os::fsutil::write_json_atomic(path, value)
    };
    write().map_err(|e| Error::io(format!("writing {}", path.display()), e))
}

/// What `csi.json` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "read once per call and matched at once, never kept or moved in a loop"
)]
pub enum ClaimState {
    /// A claim record of this version.
    Current(ClaimRecord),
    /// A claim record of another version (a release with named profiles
    /// wrote 1).
    Old(u64),
    /// None.
    None,
}

/// What a claim record of another version is told.
fn old_record(path: &Path, v: u64) -> Error {
    Error::FailedPrecondition(format!(
        "{} is a claim record of version {v}, written by a release with named profiles: rebind \
         its volume to a static PV with the six keys (docs/runbooks/upgrading-the-csi-driver.md)",
        path.display()
    ))
}

/// Reads a claim record at `path`, telling an older version apart.
fn load_claim_at(path: &Path) -> Result<ClaimState, Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ClaimState::None),
        Err(e) => return Err(Error::io(format!("reading {}", path.display()), e)),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Internal(format!("reading {}: {e}", path.display())))?;
    match value.get("v").and_then(serde_json::Value::as_u64) {
        Some(v) if v == u64::from(CLAIM_RECORD_VERSION) => serde_json::from_value(value)
            .map(ClaimState::Current)
            .map_err(|e| Error::Internal(format!("reading {}: {e}", path.display()))),
        // A fork claim's record is the same in both versions: read as this
        // version's, and written at it by the next store.
        Some(1) if old_kind(&value) == Some("fork") => serde_json::from_value::<ClaimRecord>(value)
            .map(|record| {
                ClaimState::Current(ClaimRecord {
                    v: CLAIM_RECORD_VERSION,
                    ..record
                })
            })
            .map_err(|e| Error::Internal(format!("reading {}: {e}", path.display()))),
        Some(v) => Ok(ClaimState::Old(v)),
        None => Err(Error::Internal(format!(
            "reading {}: no claim record (no version)",
            path.display()
        ))),
    }
}

/// The `claim.kind` of a record read as JSON.
fn old_kind(value: &serde_json::Value) -> Option<&str> {
    value.get("claim")?.get("kind")?.as_str()
}

/// What DeleteVolume reads of a claim record of an older version: its kind,
/// and a remote-backed claim's home. Its settings (a named profile) are
/// not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldClaim {
    /// A tree volume of its own.
    Volume,
    /// A remote-backed volume on `home`.
    Remote { home: RemoteName },
}

/// The kind of `<base>/<handle>/csi.json` when it is a claim record of an
/// older version; `None` when it is not one.
pub fn load_old_kind(layout: &Layout, handle: &str) -> Result<Option<OldClaim>, Error> {
    let path = layout.csi_json(handle);
    if !matches!(load_claim_at(&path)?, ClaimState::Old(_)) {
        return Ok(None);
    }
    let bytes = fs::read(&path).map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Internal(format!("reading {}: {e}", path.display())))?;
    let unreadable = || {
        Error::Internal(format!(
            "reading {}: an old claim record of no kind this driver knows",
            path.display()
        ))
    };
    match old_kind(&value) {
        Some("volume") => Ok(Some(OldClaim::Volume)),
        Some("remote") => {
            let home = value["claim"]
                .get("home")
                .and_then(serde_json::Value::as_str)
                .and_then(|h| RemoteName::parse(h).ok())
                .ok_or_else(unreadable)?;
            Ok(Some(OldClaim::Remote { home }))
        }
        _ => Err(unreadable()),
    }
}

/// What `<base>/<handle>/csi.json` holds.
pub fn load_claim_state(layout: &Layout, handle: &str) -> Result<ClaimState, Error> {
    load_claim_at(&layout.csi_json(handle))
}

/// The claim record of `handle`, if the claim exists on this node. A
/// record of an older version is `FAILED_PRECONDITION`, naming the rebind.
pub fn load_claim(layout: &Layout, handle: &str) -> Result<Option<ClaimRecord>, Error> {
    current(
        &layout.csi_json(handle),
        load_claim_at(&layout.csi_json(handle))?,
    )
}

fn current(path: &Path, state: ClaimState) -> Result<Option<ClaimRecord>, Error> {
    match state {
        ClaimState::Current(record) => Ok(Some(record)),
        ClaimState::None => Ok(None),
        ClaimState::Old(v) => Err(old_record(path, v)),
    }
}

/// The name and settings of the tree volume in the directory `volume`:
/// from its `csi.json`, else from its `csi.retained.json` (a kept volume).
/// `None` when neither names a volume of its own.
pub fn load_volume_claim(
    layout: &Layout,
    volume: &str,
) -> Result<Option<(VolumeName, VolumeSettings)>, Error> {
    let record = match load_claim(layout, volume)? {
        Some(record) => Some(record),
        None => {
            let path = layout.retained_json(volume);
            current(&path, load_claim_at(&path)?)?
        }
    };
    Ok(match record.map(|r| r.claim) {
        Some(
            ClaimKind::Volume { name, settings }
            | ClaimKind::Remote { name, settings, .. }
            | ClaimKind::Disk { name, settings, .. },
        ) => Some((name, settings)),
        Some(ClaimKind::Fork { .. }) | None => None,
    })
}

/// Writes the claim record of `handle`.
pub fn store_claim(layout: &Layout, handle: &str, record: &ClaimRecord) -> Result<(), Error> {
    store(&layout.csi_json(handle), record)
}

/// Every published record, in name order, and the names under the
/// published directory that are no readable record (an older driver's
/// node state among them), which are left where they are.
pub fn load_published(layout: &Layout) -> (Vec<PublishedRecord>, Vec<String>) {
    let dir = layout.published_dir();
    let mut paths: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(entries) => entries.filter_map(Result::ok).map(|e| e.path()).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return (Vec::new(), vec![format!("{}: {e}", dir.display())]),
    };
    paths.sort();
    let mut good = Vec::new();
    let mut bad = Vec::new();
    for path in paths {
        let name = path.display().to_string();
        if path.extension().is_some_and(|x| x == "tmp") {
            continue;
        }
        if !path.is_file() || path.extension().is_none_or(|x| x != "json") {
            bad.push(name);
            continue;
        }
        match load::<PublishedRecord>(&path) {
            Ok(Some(record)) => good.push(record),
            Ok(None) => {}
            Err(e) => bad.push(format!("{name}: {e}")),
        }
    }
    (good, bad)
}

/// Writes a published record.
pub fn store_published(layout: &Layout, record: &PublishedRecord) -> Result<(), Error> {
    store(&layout.published(&record.handle), record)
}

/// Removes the published record of `handle`; a missing one is fine.
pub fn remove_published(layout: &Layout, handle: &str) -> Result<(), Error> {
    let path = layout.published(handle);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(Error::io(format!("removing {}", path.display()), e))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use agentfs_contracts::name::{ForkKey, Label};

    use super::*;

    fn layout(dir: &Path) -> Layout {
        Layout {
            base: dir.join("base"),
            node_state: dir.join("node"),
        }
    }

    fn settings() -> VolumeSettings {
        VolumeSettings {
            mirrors: vec![RemoteName::parse("origin").unwrap()],
            patch_remote: None,
            claim: ClaimSettings::default(),
            server_mirror: None,
            live_patches: false,
        }
    }

    fn volume_claim() -> ClaimRecord {
        ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 1 << 30,
            claim: ClaimKind::Volume {
                name: VolumeName::parse("apps.data.pvc-1").unwrap(),
                settings: settings(),
            },
        }
    }

    #[test]
    fn claim_records_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        assert_eq!(load_claim(&l, "pvc-1").unwrap(), None);
        assert_eq!(load_volume_claim(&l, "pvc-1").unwrap(), None);
        store_claim(&l, "pvc-1", &volume_claim()).unwrap();
        assert_eq!(load_claim(&l, "pvc-1").unwrap(), Some(volume_claim()));
        let text = fs::read_to_string(l.csi_json("pvc-1")).unwrap();
        assert!(text.contains("\"kind\": \"volume\""), "{text}");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&l.csi_json("pvc-1")), 0o600);
        assert_eq!(mode(&l.volume_dir("pvc-1")), 0o700);
        let found = load_volume_claim(&l, "pvc-1").unwrap().unwrap();
        assert_eq!(found.0.as_str(), "apps.data.pvc-1");
        assert_eq!(found.1, settings());
        // A kept volume is found by its retained record.
        fs::rename(l.csi_json("pvc-1"), l.retained_json("pvc-1")).unwrap();
        assert_eq!(load_claim(&l, "pvc-1").unwrap(), None);
        assert_eq!(load_volume_claim(&l, "pvc-1").unwrap(), Some(found));

        let fork = ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Fork {
                source: "pvc-1".into(),
            },
        };
        store_claim(&l, "pvc-2", &fork).unwrap();
        assert_eq!(load_claim(&l, "pvc-2").unwrap(), Some(fork));
        assert_eq!(load_volume_claim(&l, "pvc-2").unwrap(), None);
    }

    /// A release with named profiles wrote version 1: refused, naming the
    /// rebind, and told apart as old.
    #[test]
    fn a_claim_record_of_a_release_with_profiles_is_old() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        fs::create_dir_all(l.volume_dir("pvc-1")).unwrap();
        fs::write(
            l.csi_json("pvc-1"),
            r#"{"v":1,"capacity_bytes":0,"claim":{"kind":"volume","name":"v","profile":"ci"}}"#,
        )
        .unwrap();
        assert_eq!(load_claim_state(&l, "pvc-1").unwrap(), ClaimState::Old(1));
        assert_eq!(load_old_kind(&l, "pvc-1").unwrap(), Some(OldClaim::Volume));
        let err = load_claim(&l, "pvc-1").unwrap_err();
        assert!(matches!(err, Error::FailedPrecondition(_)), "{err:?}");
        assert!(
            err.to_string().contains("upgrading-the-csi-driver.md"),
            "{err}"
        );
        assert_eq!(load_claim_state(&l, "none").unwrap(), ClaimState::None);
        assert_eq!(load_old_kind(&l, "none").unwrap(), None);

        // A remote-backed claim's: its home is read for DeleteVolume.
        fs::create_dir_all(l.volume_dir("pvc-3")).unwrap();
        fs::write(
            l.csi_json("pvc-3"),
            r#"{"v":1,"capacity_bytes":0,"claim":{"kind":"remote","name":"v","profile":"ci","home":"origin","id":"0123abcd-0000-4000-8000-000000000001"}}"#,
        )
        .unwrap();
        assert_eq!(
            load_old_kind(&l, "pvc-3").unwrap(),
            Some(OldClaim::Remote {
                home: RemoteName::parse("origin").unwrap()
            })
        );
    }

    /// A fork claim's record of a release with named profiles is the same
    /// as this version's: read as current, so its pod publishes and its
    /// claim deletes after the upgrade.
    ///
    /// Mutation: treat every version 1 record as old.
    #[test]
    fn a_fork_claims_record_of_a_release_with_profiles_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        fs::create_dir_all(l.volume_dir("f")).unwrap();
        fs::write(
            l.csi_json("f"),
            r#"{"v":1,"capacity_bytes":0,"claim":{"kind":"fork","source":"pvc-1"}}"#,
        )
        .unwrap();
        let want = ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Fork {
                source: "pvc-1".into(),
            },
        };
        assert_eq!(
            load_claim_state(&l, "f").unwrap(),
            ClaimState::Current(want.clone())
        );
        assert_eq!(load_claim(&l, "f").unwrap(), Some(want));
        assert_eq!(load_old_kind(&l, "f").unwrap(), None);
    }

    /// The recording driver's `csi.json` is no claim record.
    #[test]
    fn a_recording_csi_json_does_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        fs::create_dir_all(l.volume_dir("old")).unwrap();
        fs::write(
            l.csi_json("old"),
            r#"{"params":{"profile":"p","volume":"v","on_delete":"retain"},"capacity_bytes":1,"created":1,"static_volume":false}"#,
        )
        .unwrap();
        let err = load_claim(&l, "old").unwrap_err();
        assert!(matches!(err, Error::Internal(_)), "{err:?}");
        assert!(err.to_string().contains("csi.json"), "{err}");
        // A field this driver does not know is refused too.
        let mut json = serde_json::to_value(volume_claim()).unwrap();
        json["created"] = serde_json::json!(1);
        fs::write(l.csi_json("old"), json.to_string()).unwrap();
        assert!(load_claim(&l, "old").is_err());
    }

    #[test]
    fn published_records_round_trip_and_bad_ones_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        assert_eq!(load_published(&l), (Vec::new(), Vec::new()));
        let record = |handle: &str, tree: TreeRef| PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: handle.into(),
            volume: "pvc-1".into(),
            tree,
            target: format!("/var/lib/kubelet/pods/{handle}/mount").into(),
            read_only: false,
            pod: PodContext {
                namespace: Some(Label::parse("apps").unwrap()),
                pod: Some(Label::parse("w-0").unwrap()),
                pod_uid: None,
                node: Some(Label::parse("n1").unwrap()),
            },
            label: ClientLabel::parse("csi-0123456789abcdef").unwrap(),
        };
        let b = record("b", TreeRef::Fork(ForkKey::parse("b").unwrap()));
        let a = record("a", TreeRef::Root);
        store_published(&l, &b).unwrap();
        store_published(&l, &a).unwrap();
        // An older driver's node state: a directory per volume, and junk.
        fs::create_dir_all(l.published_dir().join("old-volume")).unwrap();
        fs::write(l.published("c"), "{").unwrap();
        let (good, bad) = load_published(&l);
        assert_eq!(good, vec![a, b]);
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad.iter().any(|b| b.ends_with("old-volume")), "{bad:?}");
        assert!(bad.iter().any(|b| b.contains("c.json")), "{bad:?}");
        remove_published(&l, "a").unwrap();
        remove_published(&l, "a").unwrap();
        assert!(!l.published("a").exists());
    }
}
