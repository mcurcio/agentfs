//! The trigger of every tracked file today: a save at a write-open's
//! release, nothing at any other event.

use super::{Closed, Due, Opened, Renamed, Synced, Trigger, Truncated, Unlinked, Write, Wrote};
use crate::sealed::Sealed;

/// [`super::When::Close`]'s trigger: [`Trigger::closed`] gives
/// [`Due::Save`]; every other method gives [`Due::Nothing`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtClose;

impl Sealed for AtClose {}

impl Trigger for AtClose {
    type State = ();

    fn writing(&self, _: &mut (), _: &Write<'_>) -> Due {
        Due::Nothing
    }

    fn wrote(&self, _: &mut (), _: &Wrote<'_>) -> Due {
        Due::Nothing
    }

    fn opened(&self, _: &mut (), _: &Opened<'_>) -> Due {
        Due::Nothing
    }

    fn truncated(&self, _: &mut (), _: &Truncated<'_>) -> Due {
        Due::Nothing
    }

    fn synced(&self, _: &mut (), _: &Synced<'_>) -> Due {
        Due::Nothing
    }

    fn closed(&self, _: &mut (), _: &Closed<'_>) -> Due {
        Due::Save
    }

    fn unlinked(&self, _: &mut (), _: &Unlinked<'_>) -> Due {
        Due::Nothing
    }

    fn renamed(&self, _: &mut (), _: &Renamed<'_>) -> Due {
        Due::Nothing
    }

    fn forking(&self, _: &mut ()) -> Due {
        Due::Nothing
    }

    fn stopping(&self, _: &mut ()) -> Due {
        Due::Nothing
    }

    fn recovering(&self, _: &mut ()) -> Due {
        Due::Nothing
    }
}
