//! The node's switch to a new release (docs/csi.md):
//! one pure judge, [`NodeSwitch`], held by the supervisor in memory and
//! rebuilt at every plugin start from the first [`RolloutState`] and what
//! runs. A node runs one release at a time: its hosts pod is replaced only
//! once no host and no plugin child runs on it, and then both of the node's
//! agentfs pods are deleted, the hosts pod first (the owner, 2026-12-09,
//! "Q3. no", in OWNER-GUIDANCE.md). A plugin pod that alone is outdated
//! deletes itself at once, once the hosts DaemonSet's controller has taken
//! its newest template: its hosts keep running and the next plugin
//! reconnects to them. Every step follows an event: a [`RolloutState`] from
//! the API watch (`crate::rollout`), a host started or ended, a delete that
//! failed. Nothing here polls or waits on a timer.
//!
use std::collections::{BTreeMap, BTreeSet};

/// A pod's `metadata.uid`: the precondition of its delete, so a pod already
/// replaced is never deleted again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PodUid(pub String);

/// One of the node's two agentfs pods, as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePod {
    pub name: String,
    pub uid: PodUid,
    /// Its `controller-revision-hash` label differs from its DaemonSet's
    /// newest ControllerRevision's (`crate::rollout::outdated`). Under
    /// `OnDelete` this stays true until the pod is deleted.
    pub outdated: bool,
    /// The image its agentfs container names (`spec`, as written: a tag
    /// or a digest), when the pod lists that container.
    pub image: Option<String>,
}

/// The node's two agentfs pods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutState {
    /// This plugin's own pod.
    pub plugin: NodePod,
    /// The node's hosts pod; none while it is being replaced.
    pub hosts: Option<NodePod>,
    /// The hosts DaemonSet holds a template its controller has not taken
    /// yet (`metadata.generation` above `status.observedGeneration`), so
    /// whether the hosts pod is outdated is not known: a release applied to
    /// both DaemonSets may show the plugin's new revision before the
    /// hosts'. A plugin pod outdated alone waits for the next state.
    pub hosts_pending: bool,
}

/// What holds the node on its release: a host, running or starting, or a
/// child of the plugin that `admit` admitted (`agentfs init`). An `agentfs
/// evict` is no holder: a pod delete cuts it as a plugin crash would, and
/// the next plugin's list of PersistentVolumes runs it again.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Holder {
    /// A volume's host, by the volume's handle.
    Host(String),
    /// A plugin child, by its launcher label (`init <handle>`).
    Child(String),
}

/// Where the node's switch stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchState {
    /// No state from the API yet, both pods match their DaemonSets, or the
    /// plugin pod is outdated while the hosts DaemonSet's newest template
    /// is still pending.
    Current,
    /// Only the plugin pod is outdated, and the hosts DaemonSet's template
    /// is taken: it deletes itself at once.
    PluginOutdated,
    /// The hosts pod is outdated and something holds the node: starts are
    /// admitted as usual, and the holders are logged.
    Waiting { holders: BTreeSet<Holder> },
    /// The hosts pod is outdated and nothing holds the node: its deletes
    /// are under way, and no start is admitted.
    Switching,
}

/// An event the judge takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchEvent {
    /// The API watch's state of the node's pods.
    Rollout(RolloutState),
    /// A holder admitted (a host's start, a child spawned).
    Held(Holder),
    /// A holder gone (a host's exit, a child's).
    Released(Holder),
    /// A delete the last step asked for failed (the API unreachable, or
    /// refused): starts are admitted again, and the next event judges anew.
    DeleteFailed,
}

/// What the supervisor does after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchStep {
    /// Delete this plugin's own pod (with its uid as precondition).
    DeletePlugin(NodePod),
    /// Delete the hosts pod, then this plugin's own pod. The keeper's loss
    /// that follows the first delete is expected: the plugin does not exit
    /// on it while switching.
    DeleteBoth { hosts: NodePod, plugin: NodePod },
}

/// Why a start is not admitted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "node {node} is switching to its new release; the kubelet asks again and the new plugin answers"
)]
pub struct Switching {
    pub node: String,
}

/// The node's one judge of its release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSwitch {
    state: SwitchState,
    /// The last state of the node's pods; none before the first.
    rollout: Option<RolloutState>,
    /// What holds the node, each with how many times it was admitted and
    /// not yet released: a host's start for a volume whose host runs, at a
    /// plugin start, is a second hold of one holder.
    holders: BTreeMap<Holder, usize>,
    /// A delete failed: starts are admitted until the next rollout state
    /// or release judges again.
    failed: bool,
}

impl NodeSwitch {
    /// The judge at plugin start, before the first rollout state:
    /// `Current`, holding `holders` (the keeper's running hosts).
    pub fn new(holders: BTreeSet<Holder>) -> Self {
        Self {
            state: SwitchState::Current,
            rollout: None,
            holders: holders.into_iter().map(|h| (h, 1)).collect(),
            failed: false,
        }
    }

    /// Takes one event, and names the step it calls for, if any. A step is
    /// named once per entry into `PluginOutdated` or `Switching`.
    /// `Switching` is left only by a failed delete: its pods are being
    /// replaced.
    pub fn on(&mut self, event: SwitchEvent) -> Option<SwitchStep> {
        match event {
            SwitchEvent::Rollout(rollout) => {
                self.rollout = Some(rollout);
                self.failed = false;
            }
            SwitchEvent::Held(holder) => *self.holders.entry(holder).or_default() += 1,
            SwitchEvent::Released(holder) => {
                if let Some(n) = self.holders.get_mut(&holder) {
                    *n -= 1;
                    if *n == 0 {
                        self.holders.remove(&holder);
                    }
                }
                self.failed = false;
            }
            SwitchEvent::DeleteFailed => self.failed = true,
        }
        if self.state == SwitchState::Switching && !self.failed {
            return None;
        }
        let next = self.judge();
        let step = match (&self.state, &next, &self.rollout) {
            (SwitchState::PluginOutdated, SwitchState::PluginOutdated, _)
            | (SwitchState::Switching, SwitchState::Switching, _)
            | (_, _, None) => None,
            (_, SwitchState::PluginOutdated, Some(rollout)) => {
                Some(SwitchStep::DeletePlugin(rollout.plugin.clone()))
            }
            (_, SwitchState::Switching, Some(rollout)) => {
                rollout.hosts.clone().map(|hosts| SwitchStep::DeleteBoth {
                    hosts,
                    plugin: rollout.plugin.clone(),
                })
            }
            _ => None,
        };
        self.state = next;
        step
    }

    /// The state the pods and the holders call for.
    fn judge(&self) -> SwitchState {
        let Some(rollout) = &self.rollout else {
            return SwitchState::Current;
        };
        let holders = || self.holders.keys().cloned().collect();
        match &rollout.hosts {
            Some(hosts) if hosts.outdated => {
                if self.failed || !self.holders.is_empty() {
                    SwitchState::Waiting { holders: holders() }
                } else {
                    SwitchState::Switching
                }
            }
            _ if rollout.plugin.outdated && !rollout.hosts_pending && !self.failed => {
                SwitchState::PluginOutdated
            }
            _ => SwitchState::Current,
        }
    }

    pub fn state(&self) -> &SwitchState {
        &self.state
    }

    /// Admits `holder` (recorded as a [`SwitchEvent::Held`]) unless the node
    /// is switching: the check and the record are one step, so no host
    /// starts in a hosts pod being deleted.
    ///
    /// # Errors
    ///
    /// [`Switching`], naming `node`.
    pub fn admit(&mut self, holder: Holder, node: &str) -> Result<(), Switching> {
        if self.state == SwitchState::Switching {
            return Err(Switching {
                node: node.to_owned(),
            });
        }
        // A hold never enters `PluginOutdated` or `Switching`: no step.
        let step = self.on(SwitchEvent::Held(holder));
        debug_assert!(step.is_none(), "a hold named a step: {step:?}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(name: &str, outdated: bool) -> NodePod {
        NodePod {
            name: name.to_owned(),
            uid: PodUid(format!("uid-{name}")),
            outdated,
            image: None,
        }
    }

    fn rollout(plugin: bool, hosts: Option<bool>) -> SwitchEvent {
        SwitchEvent::Rollout(RolloutState {
            plugin: pod("plugin", plugin),
            hosts: hosts.map(|outdated| pod("hosts", outdated)),
            hosts_pending: false,
        })
    }

    /// As [`rollout`], the hosts DaemonSet's template pending.
    fn pending(plugin: bool, hosts: bool) -> SwitchEvent {
        SwitchEvent::Rollout(RolloutState {
            plugin: pod("plugin", plugin),
            hosts: Some(pod("hosts", hosts)),
            hosts_pending: true,
        })
    }

    fn host(v: &str) -> Holder {
        Holder::Host(v.to_owned())
    }

    fn both() -> SwitchStep {
        SwitchStep::DeleteBoth {
            hosts: pod("hosts", true),
            plugin: pod("plugin", true),
        }
    }

    /// Every order of a hosts pod outdated, a host started and the host
    /// ended: the node switches only once nothing holds it, the step named
    /// once, and a start is refused only while switching.
    ///
    /// Mutation: `Switching` entered while a host starts (the holders not
    /// counted) → red.
    #[test]
    fn the_node_switches_only_once_nothing_holds_it() {
        // A host runs, then the hosts pod is outdated: waiting.
        let mut s = NodeSwitch::new(BTreeSet::from([host("a")]));
        assert_eq!(s.state(), &SwitchState::Current);
        assert_eq!(s.on(rollout(true, Some(true))), None);
        assert_eq!(
            s.state(),
            &SwitchState::Waiting {
                holders: BTreeSet::from([host("a")])
            }
        );
        // A second host is admitted while waiting.
        s.admit(host("b"), "n").unwrap();
        assert_eq!(s.on(SwitchEvent::Released(host("a"))), None);
        assert!(matches!(s.state(), SwitchState::Waiting { .. }));
        // The last holder gone: the deletes, once.
        assert_eq!(s.on(SwitchEvent::Released(host("b"))), Some(both()));
        assert_eq!(s.state(), &SwitchState::Switching);
        assert_eq!(s.admit(host("c"), "n"), Err(Switching { node: "n".into() }));
        assert_eq!(s.on(rollout(true, None)), None, "still switching");
        assert_eq!(s.on(rollout(true, Some(false))), None);
        assert_eq!(s.state(), &SwitchState::Switching);

        // Outdated first, then a start before the last release: the start
        // holds the node.
        let mut s = NodeSwitch::new(BTreeSet::new());
        s.admit(host("a"), "n").unwrap();
        assert_eq!(s.on(rollout(false, Some(true))), None);
        s.admit(host("a"), "n").unwrap();
        assert_eq!(s.on(SwitchEvent::Released(host("a"))), None, "held twice");
        assert!(matches!(s.state(), SwitchState::Waiting { .. }));
        let step = s.on(SwitchEvent::Released(host("a")));
        assert_eq!(
            step,
            Some(SwitchStep::DeleteBoth {
                hosts: pod("hosts", true),
                plugin: pod("plugin", false),
            })
        );

        // A child holds the node as a host does.
        let mut s = NodeSwitch::new(BTreeSet::new());
        s.admit(Holder::Child("init v".into()), "n").unwrap();
        assert_eq!(s.on(rollout(false, Some(true))), None);
        assert_eq!(
            s.on(SwitchEvent::Released(Holder::Child("init v".into()))),
            Some(SwitchStep::DeleteBoth {
                hosts: pod("hosts", true),
                plugin: pod("plugin", false),
            })
        );

        // Nothing held when the state comes: at once.
        let mut s = NodeSwitch::new(BTreeSet::new());
        assert_eq!(s.on(rollout(true, Some(true))), Some(both()));
        // Current pods: nothing.
        let mut s = NodeSwitch::new(BTreeSet::new());
        assert_eq!(s.on(rollout(false, Some(false))), None);
        assert_eq!(s.on(rollout(false, None)), None);
        assert_eq!(s.state(), &SwitchState::Current);
        s.admit(host("a"), "n").unwrap();
    }

    /// A failed delete admits starts again, and the next event judges anew.
    ///
    /// Mutation: `DeleteFailed` ignored → red.
    #[test]
    fn a_failed_delete_admits_starts_again() {
        let mut s = NodeSwitch::new(BTreeSet::new());
        assert_eq!(s.on(rollout(true, Some(true))), Some(both()));
        assert_eq!(s.on(SwitchEvent::DeleteFailed), None);
        assert!(matches!(s.state(), SwitchState::Waiting { .. }));
        s.admit(host("a"), "n").unwrap();
        assert_eq!(s.on(rollout(true, Some(true))), None, "a holder now");
        assert_eq!(s.on(SwitchEvent::Released(host("a"))), Some(both()));
        // A failed plugin delete: the next state names it again.
        let mut s = NodeSwitch::new(BTreeSet::new());
        let plugin = Some(SwitchStep::DeletePlugin(pod("plugin", true)));
        assert_eq!(s.on(rollout(true, Some(false))), plugin);
        assert_eq!(s.on(SwitchEvent::DeleteFailed), None);
        assert_eq!(s.state(), &SwitchState::Current);
        assert_eq!(s.on(rollout(true, Some(false))), plugin);
    }

    /// A plugin pod outdated alone deletes itself, never the hosts pod,
    /// whatever holds the node, and names its step once.
    ///
    /// Mutation: `DeletePlugin` and `DeleteBoth` swapped → red.
    #[test]
    fn a_plugin_outdated_alone_deletes_only_itself() {
        let mut s = NodeSwitch::new(BTreeSet::from([host("a")]));
        let plugin = Some(SwitchStep::DeletePlugin(pod("plugin", true)));
        assert_eq!(s.on(rollout(true, Some(false))), plugin);
        assert_eq!(s.state(), &SwitchState::PluginOutdated);
        assert_eq!(s.on(rollout(true, Some(false))), None, "named once");
        assert_eq!(s.on(SwitchEvent::Released(host("a"))), None);
        s.admit(host("b"), "n").unwrap();
        // No hosts pod at all: the plugin alone.
        let mut s = NodeSwitch::new(BTreeSet::new());
        assert_eq!(s.on(rollout(true, None)), plugin);
    }

    /// A release applied to both DaemonSets, its plugin revision seen
    /// before the hosts DaemonSet's controller took its template: the
    /// plugin pod does not delete itself (the next plugin would meet a
    /// keeper of the old release running hosts, and exit); once the hosts
    /// pod shows outdated, the node switches as one.
    ///
    /// Mutation: `hosts_pending` ignored by `judge` → red.
    #[test]
    fn a_plugin_outdated_waits_for_the_hosts_template() {
        let mut s = NodeSwitch::new(BTreeSet::from([host("a")]));
        assert_eq!(s.on(pending(true, false)), None);
        assert_eq!(s.state(), &SwitchState::Current);
        assert_eq!(s.on(SwitchEvent::Released(host("a"))), None);
        // The hosts pod now outdated, nothing holding: both deleted.
        assert_eq!(s.on(rollout(true, Some(true))), Some(both()));
        // Pending, then taken with the hosts pod current: the plugin alone.
        let mut s = NodeSwitch::new(BTreeSet::new());
        assert_eq!(s.on(pending(true, false)), None);
        assert_eq!(
            s.on(rollout(true, Some(false))),
            Some(SwitchStep::DeletePlugin(pod("plugin", true)))
        );
        // A hosts pod known outdated switches whatever is pending.
        let mut s = NodeSwitch::new(BTreeSet::new());
        assert_eq!(s.on(pending(true, true)), Some(both()));
    }
}
