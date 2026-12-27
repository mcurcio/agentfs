//! How often one remote is synced (docs/remotes.md, "How often a remote is
//! synced"): the least time between the starts of two syncs, and the wait
//! after one that failed. The rule every sync of a volume follows, its
//! mirrors', its home's and its files branch's; each keeps the time of its
//! own last start and asks here, so nothing in this crate reads a clock.

use core::time::Duration;

use agentfs_contracts::replication::RetrySchedule;

/// The interval of a mirrored remote with no `agentfsPushInterval`.
const MIRROR_INTERVAL: Duration = Duration::from_secs(60);

/// Why a sync is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The volume changed.
    Changes,
    /// A person waits for what the sync says: a files branch's answer to a
    /// merge. It goes at once, as a stop's and a move's last sync does,
    /// which asks for no rest.
    Answer,
}

/// One remote's pace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    interval: Duration,
    retry: RetrySchedule,
}

impl Pace {
    /// A mirrored remote's, or its files branch's: `interval` as set, else
    /// one minute.
    pub fn of_mirror(interval: Option<Duration>, retry: RetrySchedule) -> Self {
        Self {
            interval: interval.unwrap_or(MIRROR_INTERVAL),
            retry,
        }
    }

    /// A home's: `interval` as set, else none, a sync after every change.
    /// What the home lacks exists on one node only.
    pub fn of_home(interval: Option<Duration>, retry: RetrySchedule) -> Self {
        Self {
            interval: interval.unwrap_or(Duration::ZERO),
            retry,
        }
    }

    /// How long a sync wanted for `why` still waits, the last one having
    /// started `since` ago (none: there was none).
    pub fn rest(&self, since: Option<Duration>, why: Why) -> Duration {
        match (why, since) {
            (Why::Answer, _) | (Why::Changes, None) => Duration::ZERO,
            (Why::Changes, Some(since)) => self.interval.saturating_sub(since),
        }
    }

    /// The wait after `failures` failed syncs in a row: the retry
    /// schedule's, never under the interval.
    pub fn retry(&self, failures: u32) -> Duration {
        self.retry.delay(failures).max(self.interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETRY: RetrySchedule = RetrySchedule::DEFAULT;

    const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_change_waits_out_the_interval_and_an_answer_does_not() {
        let pace = Pace::of_mirror(Some(secs(300)), RETRY);
        assert_eq!(pace.rest(None, Why::Changes), secs(0));
        assert_eq!(pace.rest(Some(secs(0)), Why::Changes), secs(300));
        assert_eq!(pace.rest(Some(secs(299)), Why::Changes), secs(1));
        assert_eq!(pace.rest(Some(secs(300)), Why::Changes), secs(0));
        assert_eq!(pace.rest(Some(secs(9000)), Why::Changes), secs(0));
        assert_eq!(pace.rest(Some(secs(1)), Why::Answer), secs(0));
    }

    #[test]
    fn an_unset_interval_is_a_minute_for_a_mirror_and_none_for_a_home() {
        let since = Some(secs(0));
        let mirror = Pace::of_mirror(None, RETRY);
        assert_eq!(mirror.rest(since, Why::Changes), secs(60));
        let home = Pace::of_home(None, RETRY);
        assert_eq!(home.rest(since, Why::Changes), secs(0));
        let every_change = Pace::of_mirror(Some(secs(0)), RETRY);
        assert_eq!(every_change.rest(since, Why::Changes), secs(0));
        let spaced = Pace::of_home(Some(secs(10)), RETRY);
        assert_eq!(spaced.rest(since, Why::Changes), secs(10));
    }

    #[test]
    fn a_retry_is_never_sooner_than_the_interval() {
        let pace = Pace::of_mirror(Some(secs(300)), RETRY);
        assert_eq!(pace.retry(1), secs(300));
        assert_eq!(pace.retry(4), secs(480));
        assert_eq!(Pace::of_home(None, RETRY).retry(1), secs(60));
    }
}
