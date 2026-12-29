//! On-demand provider data connections.
//!
//! Lightspeed opens one provider WebSocket for a specific current target. The
//! provider validates the credential and ownership, wakes the target when it
//! is powered down, dials the target's private envd, and proxies the
//! connection until it closes or becomes idle. There is no
//! provider-initiated connection and no provider route registry in
//! Lightspeed.
//!
//! A dial, which may wake the target, holds a [`DialHold`] on its instance
//! until it is answered. The idle loop leaves the instance alone for that
//! long. An open connection does not keep it awake: envd reports which
//! requests used the machine, and a connection may stay open without any.
//! Before the provider powers an instance down or deletes it, it ends the
//! instance's connections ([`Relays::end`]). Their client then dials again
//! for its next request, which wakes the target, instead of waiting for an
//! answer of a machine that sleeps.
//!
//! The relay is an intermediary under the protocol's liveness rule: it
//! forwards pings and pongs, counts every frame in either direction as
//! activity, and never idle-closes sooner than `relayIdleSeconds`, which
//! config loading keeps at or above the protocol minimum. Both legs carry the
//! protocol's message and frame limit.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context as _;
pub use environment_provider::relay::{GuestSocket, websocket_config};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};

use crate::{Config, idle, incus::OwnedTarget};

/// How long [`Relays::end`] waits for the sockets to close.
const END_TIMEOUT: Duration = Duration::from_secs(2);

/// Data connections by instance name.
#[derive(Clone, Debug, Default)]
pub struct Relays(Arc<Mutex<HashMap<String, Instance>>>);

#[derive(Debug, Default)]
struct Instance {
    /// Dials in progress.
    dials: usize,
    open: OpenRelays,
}

/// The connections that one [`Relays::end`] ends together.
#[derive(Clone, Debug, Default)]
struct OpenRelays {
    end: CancellationToken,
    running: TaskTracker,
}

impl Instance {
    fn is_unused(&self) -> bool {
        self.dials == 0 && self.open.running.is_empty()
    }
}

impl Relays {
    /// Count one dial of `name` until the hold is dropped.
    pub fn dial(&self, name: &str) -> DialHold {
        self.lock().entry(name.to_owned()).or_default().dials += 1;
        DialHold {
            relays: self.clone(),
            name: name.to_owned(),
            wake_grace: None,
        }
    }

    /// True while `name` is being dialed.
    pub fn dialing(&self, name: &str) -> bool {
        self.lock()
            .get(name)
            .is_some_and(|instance| instance.dials > 0)
    }

    /// Register one open connection to `name` until the hold is dropped. It
    /// has to close once the token is cancelled.
    pub fn open(&self, name: &str) -> (RelayHold, CancellationToken) {
        let open = self.lock().entry(name.to_owned()).or_default().open.clone();
        let hold = RelayHold {
            relays: self.clone(),
            name: name.to_owned(),
            running: Some(open.running.token()),
        };
        (hold, open.end)
    }

    /// End every open connection to `name` and wait until its sockets are
    /// closed. Connections opened from now on are not affected.
    pub async fn end(&self, name: &str) {
        let Some(open) = self
            .lock()
            .get_mut(name)
            .map(|instance| std::mem::take(&mut instance.open))
        else {
            return;
        };
        open.end.cancel();
        open.running.close();
        let _ = tokio::time::timeout(END_TIMEOUT, open.running.wait()).await;
    }

    fn forget_unused(&self, name: &str) {
        let mut instances = self.lock();
        if instances.get(name).is_some_and(Instance::is_unused) {
            instances.remove(name);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instance>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One dial in progress; see [`Relays::dial`].
#[derive(Debug)]
pub struct DialHold {
    relays: Relays,
    name: String,
    /// Set by a dial that woke the instance.
    pub(crate) wake_grace: Option<idle::Wakes>,
}

impl Drop for DialHold {
    fn drop(&mut self) {
        // Start grace while the instance is still protected from the idle loop.
        if let Some(wakes) = &self.wake_grace {
            wakes.record(&self.name, std::time::Instant::now());
        }
        if let Some(instance) = self.relays.lock().get_mut(&self.name) {
            instance.dials -= 1;
        }
        self.relays.forget_unused(&self.name);
    }
}

/// One open connection; see [`Relays::open`].
#[derive(Debug)]
pub struct RelayHold {
    relays: Relays,
    name: String,
    running: Option<TaskTrackerToken>,
}

impl Drop for RelayHold {
    fn drop(&mut self) {
        self.running = None;
        self.relays.forget_unused(&self.name);
    }
}

pub async fn dial_guest(config: &Config, target: &OwnedTarget) -> anyhow::Result<GuestSocket> {
    dial_guest_within(
        config,
        target,
        Duration::from_secs(config.dial_timeout_seconds),
    )
    .await
}

/// Dial the guest's envd listener, giving up after `timeout`.
pub async fn dial_guest_within(
    config: &Config,
    target: &OwnedTarget,
    timeout: Duration,
) -> anyhow::Result<GuestSocket> {
    let address = target
        .ipv4_address
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("target has no private IPv4 address"))?;
    let address = std::net::SocketAddr::new(address.parse()?, config.envd_port);
    tokio::time::timeout(timeout, environment_provider::relay::dial_guest(address))
        .await
        .context("envd dial timeout")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dials_count_per_instance_until_dropped() {
        let relays = Relays::default();
        assert!(!relays.dialing("a"));
        let first = relays.dial("a");
        let second = relays.dial("a");
        assert!(relays.dialing("a"));
        assert!(!relays.dialing("b"));
        drop(first);
        assert!(relays.dialing("a"));
        drop(second);
        assert!(!relays.dialing("a"));
        assert!(relays.lock().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ending_waits_for_the_open_connections_of_one_instance() {
        let relays = Relays::default();
        relays.end("a").await;
        let (other, other_end) = relays.open("b");
        let (hold, end) = relays.open("a");
        assert!(!relays.dialing("a"), "an open connection is no dial");
        let closing = tokio::spawn(async move {
            end.cancelled().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(hold);
            std::time::Instant::now()
        });
        relays.end("a").await;
        let ended = std::time::Instant::now();
        assert!(closing.await.unwrap() <= ended);
        assert!(!other_end.is_cancelled());

        let (later, later_end) = relays.open("a");
        assert!(!later_end.is_cancelled());
        drop((other, later));
        assert!(relays.lock().is_empty());
    }
}
