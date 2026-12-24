//! The Rules domain (docs/trees.md, "Rules and the untracked area"): which
//! new names a tree records and which live in its untracked area. Pure:
//! built once from the operator's rule files, it reads nothing itself.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod operator;
mod set;

pub use operator::{AttrState, OperatorRules};
pub use set::{
    NewKind, PathFacts, Placement, RuleSet, RuleTexts, RulesError, SQLITE_GROUP_ATTRIBUTES,
    Untracked, claim_attributes,
};
