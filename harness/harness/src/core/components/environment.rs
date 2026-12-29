use serde::{Deserialize, Serialize};

use crate::EnvironmentId;

/// A session once chose its machine with these events. Today the machine is part of the
/// configuration, and they only stay readable: they change nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentEvent {
    ActiveEnvironmentSet { environment_id: EnvironmentId },
    ActiveEnvironmentCleared,
}
