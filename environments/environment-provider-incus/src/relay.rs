//! On-demand provider data connections.
//!
//! Lightspeed opens one provider WebSocket for a specific current target. The
//! provider validates the credential and ownership, wakes the target when it
//! is powered down, dials the target's private envd, and proxies the
//! connection until it closes or becomes idle. There is no
//! provider-initiated connection and no provider route registry in
//! Lightspeed.
//!
//! Every data connection, from the dial that may wake the target to the
//! relay's end, holds a [`RelayHold`] on its instance. The idle loop never
//! powers down or closes an instance while one is held.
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

use crate::{Config, idle, incus::OwnedTarget};

/// Data connections in progress, by instance name.
#[derive(Clone, Debug, Default)]
pub struct Relays(Arc<Mutex<HashMap<String, usize>>>);

impl Relays {
    /// Count one data connection to `name` until the hold is dropped.
    pub fn hold(&self, name: &str) -> RelayHold {
        *self.lock().entry(name.to_owned()).or_default() += 1;
        RelayHold {
            relays: self.clone(),
            name: name.to_owned(),
            wake_grace: None,
        }
    }

    /// True while any data connection to `name` is held.
    pub fn active(&self, name: &str) -> bool {
        self.lock().get(name).is_some_and(|count| *count > 0)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One counted data connection; see [`Relays::hold`].
#[derive(Debug)]
pub struct RelayHold {
    relays: Relays,
    name: String,
    pub(crate) wake_grace: Option<idle::Wakes>,
}

impl Drop for RelayHold {
    fn drop(&mut self) {
        // Start grace while the instance is still protected from the idle loop.
        if let Some(wakes) = &self.wake_grace {
            wakes.record(&self.name, std::time::Instant::now());
        }
        let mut relays = self.relays.lock();
        if let Some(count) = relays.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                relays.remove(&self.name);
            }
        }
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

pub async fn proxy(config: Config, lightspeed: axum::extract::ws::WebSocket, guest: GuestSocket) {
    let idle = Duration::from_secs(config.relay_idle_seconds);
    environment_provider::relay::proxy(idle, lightspeed, guest).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_holds_count_per_instance_until_dropped() {
        let relays = Relays::default();
        assert!(!relays.active("a"));
        let first = relays.hold("a");
        let second = relays.hold("a");
        assert!(relays.active("a"));
        assert!(!relays.active("b"));
        drop(first);
        assert!(relays.active("a"));
        drop(second);
        assert!(!relays.active("a"));
        assert!(relays.lock().is_empty());
    }
}
