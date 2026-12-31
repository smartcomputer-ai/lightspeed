//! Hosted Lightspeed runtime.
//!
//! This crate owns the process-facing Temporal gateway and worker wiring. The
//! deterministic workflow contract remains in `temporal-workflow`.

pub mod agents;
pub(crate) mod audio;
pub mod bots;
pub(crate) mod checkpoint;
pub mod code;
pub mod config;
pub mod convert_configs;
pub mod credential_vaults;
pub(crate) mod environment_variables;
pub mod environments;
pub(crate) mod external_log;
pub mod gateway;
pub mod model_calls;
mod model_handles;
pub mod roles;
pub(crate) mod session_deletion;
pub(crate) mod session_identity;
pub mod universe;
mod universe_deletion;
mod universe_workflows;
pub mod worker;

pub use config::{
    DeploymentStores, GatewayAuthMode, gateway_auth_mode_from_env, pg_store_from_env,
    task_queue_from_env, universe_id_from_env,
};
pub use universe::{UniverseError, UniverseRuntime, UniverseState};

// Keep existing Rust imports working.
#[doc(hidden)]
pub use agents as subagents;
