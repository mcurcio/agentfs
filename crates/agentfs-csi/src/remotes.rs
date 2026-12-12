//! The install's remote definitions (docs/csi.md, "Remotes and credentials"):
//! one git-config file per remote in `--remotes-dir`, named by the remote,
//! holding only its own `[remote "<name>"]` section (the chart's `remotes`,
//! the ConfigMap `agentfs-csi-remotes`). Logins are files of the
//! credentials Secret, named by path. A definition on its own makes no
//! volume push anywhere: a StorageClass names it (`homeRemote`, `mirrors`).
//!
//! Each named definition is read and checked at CreateVolume and again at
//! every host start, so a definition removed or broken since fails there
//! (`FAILED_PRECONDITION`, retried once the operator fixes it).

use std::path::{Path, PathBuf};

use agentfs_contracts::identity::SERVER_REMOTE;
use agentfs_contracts::name::RemoteName;
use agentfs_engine::operator_settings::OperatorSettings;

use crate::claim::ClaimError;

/// The directory of the remote definitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDefinitions {
    pub dir: PathBuf,
}

impl RemoteDefinitions {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The definition file of `name`, checked: it exists, sets no include,
    /// sets only keys of `[remote "<name>"]`, binds exactly that one
    /// mirrored remote with nothing left out, and publishes no branch.
    /// `agentfs-server` is the chart's git server's reserved name, never a
    /// definition.
    ///
    /// # Errors
    ///
    /// [`ClaimError::UndefinedRemote`], [`ClaimError::Definition`],
    /// [`ClaimError::PublishedBranch`].
    pub fn definition(&self, name: &RemoteName) -> Result<PathBuf, ClaimError> {
        let bad = |why: String| ClaimError::Definition {
            remote: name.as_str().to_owned(),
            why,
        };
        if name.as_str() == SERVER_REMOTE {
            return Err(bad(format!(
                "{SERVER_REMOTE} is the reserved name of the chart's git server: name it with \
                 homeRemote: {SERVER_REMOTE} or serverMirror, never as a definition"
            )));
        }
        let path = self.dir.join(name.as_str());
        if !path.is_file() {
            return Err(ClaimError::UndefinedRemote {
                remote: name.clone(),
            });
        }
        check_file(name, &path).map_err(|why| {
            if why == PUBLISHED {
                ClaimError::PublishedBranch {
                    remote: name.clone(),
                }
            } else {
                bad(why)
            }
        })?;
        Ok(path)
    }

    /// The definition files of `names`, in their order.
    ///
    /// # Errors
    ///
    /// As [`Self::definition`], for the first that fails.
    pub fn definitions<'a>(
        &self,
        names: impl IntoIterator<Item = &'a RemoteName>,
    ) -> Result<Vec<PathBuf>, ClaimError> {
        names.into_iter().map(|n| self.definition(n)).collect()
    }
}

/// The checks of one definition file, as the reason a definition is
/// refused; a published branch is [`PUBLISHED`].
fn check_file(name: &RemoteName, path: &Path) -> Result<(), String> {
    let settings = OperatorSettings::read_file(path)
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    if !settings.includes().is_empty() {
        return Err("it sets include.path: a definition is one file, with no includes".into());
    }
    let section = format!("remote.{}.", name.as_str());
    for (key, _) in settings.entries() {
        let own = key
            .strip_prefix(&section)
            .is_some_and(|variable| !variable.is_empty() && !variable.contains('.'));
        if !own {
            return Err(format!(
                "it sets {key}: a definition sets only keys of its own [remote \"{}\"] section",
                name.as_str()
            ));
        }
    }
    let remotes = settings.remotes();
    if let Some(left) = remotes.left_out.first() {
        return Err(format!(
            "{} = {} leaves it out: {}",
            left.key, left.value, left.why
        ));
    }
    match remotes.mirrored.as_slice() {
        [spec] if spec.name == *name => {
            if spec.published.is_some() {
                return Err(PUBLISHED.into());
            }
            Ok(())
        }
        _ => Err(format!(
            "it defines no remote {}: a definition holds [remote \"{}\"] with its url",
            name.as_str(),
            name.as_str()
        )),
    }
}

/// The reason text of a published branch, told apart by [`RemoteDefinitions::definition`].
const PUBLISHED: &str = "agentfsRootBranch";

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(files: &[(&str, &str)]) -> (tempfile::TempDir, RemoteDefinitions) {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let defs = RemoteDefinitions::new(dir.path());
        (dir, defs)
    }

    fn name(text: &str) -> RemoteName {
        RemoteName::parse(text).unwrap()
    }

    const ORIGIN: &str = "[remote \"origin\"]\n\turl = \"https://git.example.com/a.git\"\n\tagentfsCredentials = \"/etc/agentfs-csi/credentials/origin\"\n";

    #[test]
    fn a_definition_of_its_own_section_passes() {
        let (dir, d) = defs(&[("origin", ORIGIN)]);
        assert_eq!(
            d.definition(&name("origin")).unwrap(),
            dir.path().join("origin")
        );
        assert_eq!(d.definitions([&name("origin")]).unwrap().len(), 1);
    }

    #[test]
    fn every_refusal() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "a",
                "[agentfs]\n\toverlayLimit = 1g\n[remote \"a\"]\n\turl = https://h/a.git\n",
                "agentfs.overlaylimit",
            ),
            (
                "b",
                "[remote \"b\"]\n\turl = https://h/b.git\n[remote \"x\"]\n\turl = https://h/x.git\n",
                "remote.x.url",
            ),
            (
                "c",
                "[include]\n\tpath = /etc/other\n[remote \"c\"]\n\turl = https://h/c.git\n",
                "include",
            ),
            (
                "d",
                "[remote \"other\"]\n\turl = https://h/d.git\n",
                "remote.other.url",
            ),
            (
                "e",
                "[remote \"e\"]\n\turl = https://h/e.git\n\tagentfsCredentials = relative/path\n",
                "leaves it out",
            ),
            (
                "f",
                "[remote \"f\"]\n\tpushurl = https://h/f.git\n",
                "defines no remote f",
            ),
        ];
        let files: Vec<(&str, &str)> = cases.iter().map(|(n, t, _)| (*n, *t)).collect();
        let (_dir, d) = defs(&files);
        for (n, _, want) in cases {
            let e = d.definition(&name(n)).unwrap_err();
            assert!(
                matches!(e, ClaimError::Definition { .. }) && e.to_string().contains(want),
                "{n}: {e}"
            );
        }
    }

    #[test]
    fn a_published_branch_a_missing_file_and_the_reserved_name() {
        let (_dir, d) = defs(&[
            (
                "pub",
                "[remote \"pub\"]\n\turl = https://h/p.git\n\tagentfsRootBranch = main\n",
            ),
            (SERVER_REMOTE, ORIGIN),
        ]);
        assert_eq!(
            d.definition(&name("pub")).unwrap_err(),
            ClaimError::PublishedBranch {
                remote: name("pub")
            }
        );
        assert_eq!(
            d.definition(&name("nowhere")).unwrap_err(),
            ClaimError::UndefinedRemote {
                remote: name("nowhere")
            }
        );
        let e = d.definition(&name(SERVER_REMOTE)).unwrap_err();
        assert!(e.to_string().contains("reserved"), "{e}");
    }
}
