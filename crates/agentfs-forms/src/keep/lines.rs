//! The lines store, every tracked file's today: a blob in `files/` and a
//! line map that merges line by line. Appended bytes take new versions after
//! the old ones; any other change is one histogram alignment through the
//! engine's [`Differ`]; a link's target is one line.

use alloc::boxed::Box;
use alloc::vec::Vec;

use agentfs_lines::Image;
use agentfs_referee::{EventNumber, Value};

use super::{Changed, FileValue, Prior, Store, StoreError};
use crate::Part;
use crate::Ranges;
use crate::ports::{Checkout, Commit, Differ, Entries};

/// [`agentfs_contracts::forms::Keep::Lines`]'s store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lines;

/// Skeleton: every method is filled by slice R2.
impl Store for Lines {
    fn extent(&self, _: &Ranges) -> Ranges {
        unimplemented!("slice R2")
    }

    fn derive(
        &self,
        _: EventNumber,
        _: Prior<'_>,
        _: &dyn Image,
        _: Changed<'_>,
        _: &mut dyn Differ,
    ) -> Result<FileValue, StoreError> {
        unimplemented!("slice R2")
    }

    fn lay_out(
        &self,
        _: &str,
        _: &FileValue,
        _: &dyn Image,
        _: &mut dyn Entries,
    ) -> Result<(), StoreError> {
        unimplemented!("slice R2")
    }

    fn remove(&self, _: &str, _: &FileValue, _: &mut dyn Entries) {
        unimplemented!("slice R2")
    }

    fn check_out(
        &self,
        _: &dyn Commit,
        _: Option<&dyn Commit>,
        _: &mut dyn Checkout,
    ) -> Result<(), StoreError> {
        unimplemented!("slice R2")
    }

    fn bytes(&self, _: &FileValue, _: &str, _: &dyn Commit) -> Result<Box<dyn Image>, StoreError> {
        unimplemented!("slice R2")
    }

    fn assemble(
        &self,
        _: &Value,
        _: &[(&FileValue, &dyn Image)],
    ) -> Result<(FileValue, Vec<Part>), StoreError> {
        unimplemented!("slice R2")
    }
}
