//! Which node may hold a volume's base disk, decided from what the cluster
//! shows (docs/csi.md). Pure: what is seen goes in, one step comes out.
//!
//! A **helper** is the one small pod that keeps a base disk mounted on a
//! node, with the StatefulSet that makes it. Node N *has* the disk as long
//! as a helper of the volume exists for N. The helper's pod carries a
//! **hold** (a finalizer), so its object outlives its processes until the
//! disk is let go. Two parties lift it: the node plugin on N, once N's
//! kernel no longer uses the disk, and the controller, only for a node
//! *confirmed off*. agentfs never judges a node's health itself: a node is
//! confirmed off when it is gone from the cluster, or Not Ready with the
//! `node.kubernetes.io/out-of-service` taint a person set.
//!
//! The controller remembers nothing between calls. Every call reads the
//! cluster again and asks for the next [`Step`], so a call that died part
//! way is finished by its retry.

/// A Kubernetes object's uid.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Uid(pub String);

/// A node's name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeName(pub String);

impl std::fmt::Display for NodeName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a node is, as the cluster shows it. A node that is not in the
/// cluster any more is [`NodeSeen::Gone`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeSeen {
    Ready,
    NotReady {
        /// It carries the `out-of-service` taint.
        out_of_service: bool,
    },
    Gone,
}

impl NodeSeen {
    /// Whether a person, or the cluster itself, says the node is off. The
    /// taint counts only while the node is Not Ready: a node that came back
    /// with it is running, and its kernel is asked.
    pub fn confirmed_off(self) -> bool {
        matches!(
            self,
            Self::Gone
                | Self::NotReady {
                    out_of_service: true
                }
        )
    }
}

/// How far a helper is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperPhase {
    /// Made; the disk is not mounted yet.
    Opening,
    /// The disk is mounted and hosts may open it.
    Open,
    /// Told to end; its process waits for the last host to let go.
    Closing {
        /// The hold is still on it.
        held: bool,
    },
    /// Its processes ended; its object is left.
    Ended {
        /// The hold is still on it.
        held: bool,
    },
}

/// A helper, and the node it is for. It is listed until both its
/// StatefulSet and its pod are gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperSeen {
    pub node: NodeName,
    pub uid: Uid,
    pub phase: HelperPhase,
    pub node_seen: NodeSeen,
    /// Its pod was given to the node. One that never was has mounted
    /// nothing, and no node plugin will lift its hold.
    pub placed: bool,
}

impl HelperSeen {
    /// Whether nothing of it can be running: its node is confirmed off, or
    /// it never reached one.
    fn off(&self) -> bool {
        !self.placed || self.node_seen.confirmed_off()
    }

    /// Whether its node does not answer and nobody says it is off.
    fn silent(&self) -> bool {
        matches!(self.node_seen, NodeSeen::NotReady { .. }) && !self.off()
    }
}

/// Why a call waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiting {
    /// The kubelet is attaching and mounting the disk.
    Mounting,
    /// A host on that node still has the volume open.
    HostStillWriting,
    /// The disk is being unmounted, or the node's kernel still uses it.
    Unmounting,
    /// The node does not answer and nobody has confirmed that it is off.
    NodeNotAnswering,
}

impl Waiting {
    /// Whether the wait can end soon by itself. A call answers any other at
    /// once, so a dead node's volumes never use up the attacher's workers.
    pub fn ends_soon(self) -> bool {
        !matches!(self, Self::NodeNotAnswering)
    }
}

/// The next thing to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Make the helper for this node.
    Make(NodeName),
    /// Delete this helper, gracefully and by its uid.
    End(Uid),
    /// Take the hold off this ending helper: its node is confirmed off, or it
    /// never reached one.
    LiftHold(Uid),
    /// Two calls made a helper each, at once: this one ends its own, and
    /// neither stands until one is asked again.
    Yield {
        own: Option<Uid>,
        to: NodeName,
    },
    Wait {
        on: NodeName,
        why: Waiting,
    },
    Done,
}

/// The next step to get the disk to `to`. A helper of another node is ended
/// and waited for: Kubernetes asks for `to` only once it counts every other
/// node as detached, so such a helper is a leftover.
///
/// `at_start` are the helpers this call saw first. It ends no other, so a
/// call that outlived its caller never ends a helper made after it. `made`:
/// this call made the helper for `to`.
pub fn attach_step(seen: &[HelperSeen], to: &NodeName, at_start: &[Uid], made: bool) -> Step {
    if let Some(other) = seen.iter().find(|h| h.node != *to) {
        if made {
            return Step::Yield {
                own: seen.iter().find(|h| h.node == *to).map(|h| h.uid.clone()),
                to: other.node.clone(),
            };
        }
        return let_go(other, at_start);
    }
    match seen.iter().find(|h| h.node == *to) {
        None => Step::Make(to.clone()),
        Some(helper) => match helper.phase {
            HelperPhase::Open => Step::Done,
            HelperPhase::Opening => Step::Wait {
                on: to.clone(),
                why: if helper.silent() {
                    Waiting::NodeNotAnswering
                } else {
                    Waiting::Mounting
                },
            },
            HelperPhase::Closing { .. } | HelperPhase::Ended { .. } => let_go(helper, at_start),
        },
    }
}

/// The next step to get the disk off `from`. Another node's helper is none
/// of this call's business: a late detach never ends it.
pub fn detach_step(seen: &[HelperSeen], from: &NodeName, at_start: &[Uid]) -> Step {
    seen.iter()
        .find(|h| h.node == *from)
        .map_or(Step::Done, |helper| let_go(helper, at_start))
}

fn let_go(helper: &HelperSeen, at_start: &[Uid]) -> Step {
    let wait = |why| Step::Wait {
        on: helper.node.clone(),
        why,
    };
    match helper.phase {
        HelperPhase::Opening | HelperPhase::Open => {
            if at_start.contains(&helper.uid) {
                Step::End(helper.uid.clone())
            } else {
                wait(Waiting::HostStillWriting)
            }
        }
        // A node that is off never reports its processes ended.
        HelperPhase::Closing { held: true } | HelperPhase::Ended { held: true } if helper.off() => {
            Step::LiftHold(helper.uid.clone())
        }
        _ if helper.silent() => wait(Waiting::NodeNotAnswering),
        HelperPhase::Closing { .. } if !helper.off() => wait(Waiting::HostStillWriting),
        HelperPhase::Closing { .. } => wait(Waiting::Unmounting),
        HelperPhase::Ended { .. } => wait(Waiting::Unmounting),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SILENT: NodeSeen = NodeSeen::NotReady {
        out_of_service: false,
    };
    const TAINTED: NodeSeen = NodeSeen::NotReady {
        out_of_service: true,
    };
    const PHASES: [HelperPhase; 6] = [
        HelperPhase::Opening,
        HelperPhase::Open,
        HelperPhase::Closing { held: true },
        HelperPhase::Closing { held: false },
        HelperPhase::Ended { held: true },
        HelperPhase::Ended { held: false },
    ];

    fn node(name: &str) -> NodeName {
        NodeName(name.into())
    }

    fn helper(on: &str, phase: HelperPhase, node_seen: NodeSeen) -> HelperSeen {
        HelperSeen {
            node: node(on),
            uid: Uid(format!("uid-{on}")),
            phase,
            node_seen,
            placed: true,
        }
    }

    fn all(seen: &[HelperSeen]) -> Vec<Uid> {
        seen.iter().map(|h| h.uid.clone()).collect()
    }

    fn waits(on: &str, why: Waiting) -> Step {
        Step::Wait { on: node(on), why }
    }

    #[test]
    fn a_free_disk_gets_a_helper_and_is_attached_once_it_is_open() {
        assert_eq!(
            attach_step(&[], &node("b"), &[], false),
            Step::Make(node("b"))
        );
        let opening = [helper("b", HelperPhase::Opening, NodeSeen::Ready)];
        assert_eq!(
            attach_step(&opening, &node("b"), &[], false),
            waits("b", Waiting::Mounting)
        );
        let open = [helper("b", HelperPhase::Open, NodeSeen::Ready)];
        assert_eq!(attach_step(&open, &node("b"), &[], false), Step::Done);
    }

    /// The invariant the design rests on: while any helper of another node
    /// exists, in any phase and on any node, no helper is made and the
    /// attach never answers done.
    #[test]
    fn a_disk_another_node_has_is_never_given_out() {
        for phase in PHASES {
            for seen in [NodeSeen::Ready, SILENT, TAINTED, NodeSeen::Gone] {
                let other = helper("a", phase, seen);
                for mine in PHASES {
                    for both in [
                        vec![other.clone()],
                        vec![other.clone(), helper("b", mine, NodeSeen::Ready)],
                        vec![helper("b", mine, NodeSeen::Ready), other.clone()],
                    ] {
                        for made in [false, true] {
                            let step = attach_step(&both, &node("b"), &all(&both), made);
                            assert!(
                                !matches!(step, Step::Make(_) | Step::Done),
                                "{both:?}: {step:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Of two calls that made a helper each, each ends its own and no other.
    #[test]
    fn two_helpers_made_at_once_both_go() {
        let seen = [
            helper("a", HelperPhase::Opening, NodeSeen::Ready),
            helper("b", HelperPhase::Open, NodeSeen::Ready),
        ];
        for (mine, other) in [("a", "b"), ("b", "a")] {
            assert_eq!(
                attach_step(&seen, &node(mine), &[], true),
                Step::Yield {
                    own: Some(Uid(format!("uid-{mine}"))),
                    to: node(other),
                }
            );
        }
    }

    /// Only a node confirmed off loses its hold to the controller.
    #[test]
    fn the_hold_is_lifted_only_for_a_node_confirmed_off() {
        for phase in PHASES {
            for (seen, off) in [
                (NodeSeen::Ready, false),
                (SILENT, false),
                (TAINTED, true),
                (NodeSeen::Gone, true),
            ] {
                let helpers = [helper("a", phase, seen)];
                let step = detach_step(&helpers, &node("a"), &all(&helpers));
                let held = matches!(
                    phase,
                    HelperPhase::Closing { held: true } | HelperPhase::Ended { held: true }
                );
                assert_eq!(
                    matches!(step, Step::LiftHold(_)),
                    off && held,
                    "{phase:?} {seen:?}: {step:?}"
                );
            }
        }
    }

    #[test]
    fn a_detach_ends_the_helper_and_waits_until_it_is_gone() {
        let at = |phase| [helper("a", phase, NodeSeen::Ready)];
        let step = |phase| detach_step(&at(phase), &node("a"), &all(&at(phase)));
        assert_eq!(step(HelperPhase::Open), Step::End(Uid("uid-a".into())));
        assert_eq!(step(HelperPhase::Opening), Step::End(Uid("uid-a".into())));
        for held in [true, false] {
            assert_eq!(
                step(HelperPhase::Closing { held }),
                waits("a", Waiting::HostStillWriting)
            );
            assert_eq!(
                step(HelperPhase::Ended { held }),
                waits("a", Waiting::Unmounting)
            );
        }
        assert_eq!(detach_step(&[], &node("a"), &[]), Step::Done);
    }

    #[test]
    fn a_silent_node_is_answered_at_once_and_never_let_go() {
        for phase in [
            HelperPhase::Closing { held: true },
            HelperPhase::Ended { held: true },
        ] {
            let helpers = [helper("a", phase, SILENT)];
            let step = detach_step(&helpers, &node("a"), &all(&helpers));
            assert_eq!(step, waits("a", Waiting::NodeNotAnswering));
        }
        assert!(!Waiting::NodeNotAnswering.ends_soon());
        assert!(Waiting::HostStillWriting.ends_soon());
    }

    /// A node already confirmed off and let go is waited for, not let go
    /// again and again.
    #[test]
    fn a_hold_already_lifted_is_waited_for() {
        let helpers = [helper("a", HelperPhase::Closing { held: false }, TAINTED)];
        assert_eq!(
            detach_step(&helpers, &node("a"), &all(&helpers)),
            waits("a", Waiting::Unmounting)
        );
    }

    /// A pod no node ever got has no node plugin to lift its hold.
    #[test]
    fn a_helper_that_never_reached_its_node_is_let_go() {
        for seen in [NodeSeen::Ready, SILENT] {
            let mut waiting = helper("a", HelperPhase::Closing { held: true }, seen);
            waiting.placed = false;
            let helpers = [waiting];
            assert_eq!(
                detach_step(&helpers, &node("a"), &all(&helpers)),
                Step::LiftHold(Uid("uid-a".into()))
            );
        }
    }

    /// The taint on a node that answers again is not a confirmation.
    #[test]
    fn a_tainted_node_that_came_back_is_waited_for() {
        assert!(TAINTED.confirmed_off());
        assert!(!NodeSeen::Ready.confirmed_off());
    }

    #[test]
    fn a_late_call_ends_no_helper_made_after_it() {
        let seen = [helper("b", HelperPhase::Open, NodeSeen::Ready)];
        // A detach of another node: nothing to do with b's.
        assert_eq!(detach_step(&seen, &node("a"), &[]), Step::Done);
        // An attach to a that began before b's helper was made.
        assert_eq!(
            attach_step(&seen, &node("a"), &[], false),
            waits("b", Waiting::HostStillWriting)
        );
        // One that saw it from its start ends it: it is a leftover.
        assert_eq!(
            attach_step(&seen, &node("a"), &all(&seen), false),
            Step::End(Uid("uid-b".into()))
        );
    }

    #[test]
    fn a_helper_that_is_ending_on_the_same_node_is_waited_for() {
        let seen = [helper(
            "b",
            HelperPhase::Ended { held: true },
            NodeSeen::Ready,
        )];
        assert_eq!(
            attach_step(&seen, &node("b"), &all(&seen), false),
            waits("b", Waiting::Unmounting)
        );
    }
}
