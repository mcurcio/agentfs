//! The trigger of every tracked file today: a save at a write-open's
//! release, nothing at any other event.

use super::{Closed, Due, Renamed, Synced, Trigger, Truncated, Unlinked, Write};
use crate::sealed::Sealed;

/// [`super::When::Close`]'s trigger: [`Trigger::closed`] gives
/// [`Due::Save`]; every other method gives [`Due::Nothing`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtClose;

impl Sealed for AtClose {}

/// Skeleton: every method is filled by slice R1.
impl Trigger for AtClose {
    type State = ();

    fn writing(&self, _: &mut (), _: &Write<'_>) -> Due {
        unimplemented!("slice R1")
    }

    fn truncated(&self, _: &mut (), _: &Truncated<'_>) -> Due {
        unimplemented!("slice R1")
    }

    fn synced(&self, _: &mut (), _: &Synced<'_>) -> Due {
        unimplemented!("slice R1")
    }

    fn closed(&self, _: &mut (), _: &Closed<'_>) -> Due {
        unimplemented!("slice R1")
    }

    fn unlinked(&self, _: &mut (), _: &Unlinked<'_>) -> Due {
        unimplemented!("slice R1")
    }

    fn renamed(&self, _: &mut (), _: &Renamed<'_>) -> Due {
        unimplemented!("slice R1")
    }

    fn forking(&self, _: &mut ()) -> Due {
        unimplemented!("slice R1")
    }

    fn stopping(&self, _: &mut ()) -> Due {
        unimplemented!("slice R1")
    }

    fn recovering(&self, _: &mut ()) -> Due {
        unimplemented!("slice R1")
    }
}
