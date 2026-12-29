//! Where the programs of an environment may connect to.
//!
//! The runtime stores what is wanted and passes it to whoever runs the
//! machine; it enforces nothing itself. What a provider reports as active is
//! part of the target's observation. A change is owed to the provider until
//! it reports the change's revision.

use super::*;
use environment_protocol::control::network::{
    MAX_DESTINATION_PORTS, MAX_NETWORK_DESTINATIONS, NetworkDestination, TargetNetwork,
};
pub use environment_protocol::{
    control::network::{
        DestinationObservation, DestinationState, NetworkAccess, NetworkHost, NetworkObservation,
        NetworkSupport,
    },
    ids::DestinationName,
};

/// The port of a destination that names none.
pub const DEFAULT_DESTINATION_PORT: u16 = 443;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentNetworkRecord {
    pub environment_id: EnvironmentId,
    pub access: NetworkAccess,
    pub destinations: BTreeMap<DestinationName, EnvironmentDestinationRecord>,
    /// Goes up with every change; 0 until the first.
    pub revision: u64,
    /// When the latest change is sent to the provider next. `None` when
    /// nothing is owed: it was applied, or nobody can apply it.
    pub next_attempt_at_ms: Option<i64>,
    /// Consecutive failures to send it.
    pub attempts: u32,
    /// Why the latest change is not applied.
    pub message: Option<String>,
}

impl EnvironmentNetworkRecord {
    /// The network of an environment nobody has set one for.
    pub fn unset(environment_id: EnvironmentId) -> Self {
        Self {
            environment_id,
            access: NetworkAccess::Open,
            destinations: BTreeMap::new(),
            revision: 0,
            next_attempt_at_ms: None,
            attempts: 0,
            message: None,
        }
    }

    /// As a provider is told.
    pub fn target_network(&self) -> TargetNetwork {
        TargetNetwork {
            revision: self.revision,
            access: self.access,
            destinations: self
                .destinations
                .iter()
                .map(|(name, destination)| NetworkDestination {
                    name: name.clone(),
                    host: destination.host.clone(),
                    ports: destination.ports.clone(),
                })
                .collect(),
        }
    }

    /// The provider has this revision or a later one.
    pub fn is_applied(&self, reported: Option<&NetworkObservation>) -> bool {
        reported.is_some_and(|reported| reported.revision >= self.revision)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentDestinationRecord {
    pub host: NetworkHost,
    /// Ascending, without duplicates.
    pub ports: Vec<u16>,
    pub description: Option<String>,
    /// Caller metadata only.
    pub metadata: BTreeMap<String, String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// What a caller sets for one destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentDestinationDraft {
    pub host: NetworkHost,
    /// Empty for [`DEFAULT_DESTINATION_PORT`].
    pub ports: Vec<u16>,
    pub description: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

impl EnvironmentDestinationDraft {
    fn into_record(
        mut self,
        name: &DestinationName,
        existing: Option<&EnvironmentDestinationRecord>,
        at_ms: i64,
    ) -> Result<EnvironmentDestinationRecord, EnvironmentRegistryError> {
        if self.ports.is_empty() {
            self.ports.push(DEFAULT_DESTINATION_PORT);
        }
        self.ports.sort_unstable();
        self.ports.dedup();
        if self.ports[0] == 0 || self.ports.len() > MAX_DESTINATION_PORTS as usize {
            return invalid(format!(
                "destination {name} has 1 to {MAX_DESTINATION_PORTS} ports from 1 to 65535"
            ));
        }
        validate_description(name.as_str(), self.description.as_deref())?;
        validate_caller_metadata(&self.metadata)
            .map_err(|error| invalid_error(format!("metadata of {name}: {error}")))?;
        Ok(EnvironmentDestinationRecord {
            host: self.host,
            ports: self.ports,
            description: self.description,
            metadata: self.metadata,
            created_at_ms: existing.map_or(at_ms, |record| record.created_at_ms),
            updated_at_ms: existing.map_or(at_ms, |record| record.updated_at_ms.max(at_ms)),
        })
    }
}

/// The network a new environment starts with.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentNetworkDraft {
    pub access: NetworkAccess,
    pub destinations: BTreeMap<DestinationName, EnvironmentDestinationDraft>,
}

impl EnvironmentNetworkDraft {
    /// Revision 1, owed to the provider that creates the target.
    pub fn into_record(
        self,
        environment_id: EnvironmentId,
        at_ms: i64,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError> {
        let mut record = EnvironmentNetworkRecord::unset(environment_id.clone());
        ChangeEnvironmentNetwork {
            environment_id,
            access: Some(self.access),
            put: self.destinations,
            create_only: false,
            remove: BTreeSet::new(),
            at_ms,
        }
        .apply(&mut record, true)?;
        Ok(record)
    }
}

/// Change the network of an environment: its access, some destinations, or
/// both. Everything else stays as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeEnvironmentNetwork {
    pub environment_id: EnvironmentId,
    pub access: Option<NetworkAccess>,
    pub put: BTreeMap<DestinationName, EnvironmentDestinationDraft>,
    /// Refuse a destination that exists already.
    pub create_only: bool,
    /// Each must exist, and none is also in `put`.
    pub remove: BTreeSet<DestinationName>,
    pub at_ms: i64,
}

impl ChangeEnvironmentNetwork {
    /// Applies the change. `provisioned` says whether a provider runs the
    /// machine, which is then owed the change. False when nothing changed.
    pub fn apply(
        self,
        record: &mut EnvironmentNetworkRecord,
        provisioned: bool,
    ) -> Result<bool, EnvironmentRegistryError> {
        validate_nonnegative_i64(self.at_ms, "at_ms")?;
        let mut next = record.clone();
        if let Some(access) = self.access {
            next.access = access;
        }
        for name in &self.remove {
            if self.put.contains_key(name) {
                return invalid(format!(
                    "destination {name} is both set and removed in one change"
                ));
            }
            if next.destinations.remove(name).is_none() {
                return Err(not_found(
                    "environment_destination",
                    &format!("{}/{name}", self.environment_id),
                ));
            }
        }
        for (name, draft) in self.put {
            let existing = next.destinations.get(&name);
            if existing.is_some() && self.create_only {
                return Err(EnvironmentRegistryError::AlreadyExists {
                    kind: "environment_destination",
                    id: format!("{}/{name}", self.environment_id),
                });
            }
            let destination = draft.into_record(&name, existing, self.at_ms)?;
            // Writing what is there already is no change, so it does not
            // make the provider apply everything again.
            let same = existing.is_some_and(|existing| {
                EnvironmentDestinationRecord {
                    updated_at_ms: existing.updated_at_ms,
                    ..destination.clone()
                } == *existing
            });
            if !same {
                next.destinations.insert(name, destination);
            }
        }
        if next.destinations.len() > MAX_NETWORK_DESTINATIONS as usize {
            return invalid(format!(
                "an environment has at most {MAX_NETWORK_DESTINATIONS} network destinations"
            ));
        }
        if next == *record && record.revision > 0 {
            return Ok(false);
        }
        next.revision += 1;
        next.attempts = 0;
        next.message = None;
        next.next_attempt_at_ms = provisioned.then_some(self.at_ms);
        *record = next;
        Ok(true)
    }
}

/// The outcome of sending a change to the provider, unless the network has
/// moved on since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleNetworkAttempt {
    pub environment_id: EnvironmentId,
    /// The revision that was sent.
    pub revision: u64,
    /// `None` gives up until the next change: nobody can apply this one.
    pub next_attempt_at_ms: Option<i64>,
    pub attempts: u32,
    /// Cleaned and cut by [`clean_state_message`].
    pub message: Option<String>,
}

impl ScheduleNetworkAttempt {
    /// False when the network has another revision by now.
    pub fn apply(&self, record: &mut EnvironmentNetworkRecord) -> bool {
        if record.revision != self.revision {
            return false;
        }
        record.next_attempt_at_ms = self.next_attempt_at_ms;
        record.attempts = self.attempts;
        record.message = self.message.as_deref().and_then(clean_state_message);
        true
    }
}

/// A universe's environment networks. An environment without one has
/// [`EnvironmentNetworkRecord::unset`].
///
/// [`EnvironmentStore::record_target_observation`] settles what is owed: once
/// the provider reports the current revision, nothing is.
#[async_trait]
pub trait EnvironmentNetworkStore: Send + Sync {
    async fn read_network(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError>;
    /// The environment must exist and not be closed.
    async fn change_network(
        &self,
        request: ChangeEnvironmentNetwork,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError>;
    async fn schedule_network_attempt(
        &self,
        request: ScheduleNetworkAttempt,
    ) -> Result<EnvironmentNetworkRecord, EnvironmentRegistryError>;
    /// Open environments whose provider is owed a change that is due at
    /// `now_ms`, earliest first. While a machine is still being created, its
    /// creation carries the network.
    async fn list_network_work(
        &self,
        now_ms: i64,
        limit: u32,
    ) -> Result<Vec<EnvironmentRecord>, EnvironmentRegistryError>;
}
