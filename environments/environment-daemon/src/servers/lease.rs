//! The read lease of a running instance. `server/read` and `server/send` renew
//! it, and hold it while they are in flight, so a long-polling reader keeps
//! the instance alive however long its wait.

use std::{
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use tokio::time::Instant;

pub(super) struct ReadLease {
    duration: Duration,
    state: Mutex<LeaseState>,
}

struct LeaseState {
    renewed: Instant,
    holders: usize,
}

/// Holds the lease until dropped, then renews it.
pub(super) struct LeaseHold<'a>(&'a ReadLease);

impl ReadLease {
    pub(super) fn new(duration: Duration, now: Instant) -> Self {
        Self {
            duration,
            state: Mutex::new(LeaseState {
                renewed: now,
                holders: 0,
            }),
        }
    }

    pub(super) fn hold(&self) -> LeaseHold<'_> {
        let mut state = self.state();
        state.holders += 1;
        state.renewed = Instant::now();
        LeaseHold(self)
    }

    pub(super) fn duration(&self) -> Duration {
        self.duration
    }

    /// When the lease ends if nothing renews it, or `None` while held.
    pub(super) fn expires_at(&self) -> Option<Instant> {
        let state = self.state();
        (state.holders == 0).then(|| state.renewed + self.duration)
    }

    fn state(&self) -> MutexGuard<'_, LeaseState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl Drop for LeaseHold<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.holders -= 1;
        state.renewed = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEASE: Duration = Duration::from_secs(60);

    #[test]
    fn holders_suspend_the_lease_and_renew_it_on_release() {
        let started = Instant::now() - LEASE * 2;
        let lease = ReadLease::new(LEASE, started);
        assert_eq!(lease.expires_at(), Some(started + LEASE));
        let first = lease.hold();
        let second = lease.hold();
        assert_eq!(lease.expires_at(), None);
        drop(first);
        assert_eq!(lease.expires_at(), None, "another holder remains");
        let released = Instant::now();
        drop(second);
        assert!(lease.expires_at().unwrap() >= released + LEASE);
    }
}
