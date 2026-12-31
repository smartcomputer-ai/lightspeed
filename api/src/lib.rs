//! Client-facing API contracts for Lightspeed agents.
//!
//! This crate is intentionally independent of `harness` core types. Hosts
//! can implement these contracts from a local event-log runner, a Temporal
//! workflow gateway, or another substrate while clients keep speaking the same
//! session/run/item protocol.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error;

mod access;
mod bots;
mod config;
mod connection;
mod constants;
mod credentials;
mod deployment;
mod environments;
mod external;
mod follow;
mod headers;
mod http_contract;
mod http_export;
mod ids;
mod mcp;
mod model;
mod model_calls;
mod model_catalog;
mod model_defaults;
mod models;
mod notifications;
mod operations;
mod profiles;
mod runs;
mod schema_export;
mod service;
mod sessions;
mod skills;
mod storage;
mod transcriptions;
mod universe_configuration;
mod vaults;
mod views;
mod watch;

pub use access::*;
pub use bots::*;
pub use config::*;
pub use connection::*;
pub use constants::*;
pub use credentials::*;
pub use deployment::*;
pub use environments::*;
pub use external::*;
pub use follow::*;
pub use headers::*;
pub use http_contract::*;
pub use ids::*;
pub use mcp::*;
pub use model::*;
pub use model_calls::*;
pub use model_catalog::*;
pub use model_defaults::*;
pub use models::*;
pub use notifications::*;
pub use operations::*;
pub use profiles::*;
pub use runs::*;
pub use schema_export::{ExportedSchemas, export_schemas};
pub use service::*;
pub use sessions::*;
pub use skills::*;
pub use storage::*;
pub use transcriptions::*;
pub use universe_configuration::*;
pub use vaults::*;
pub use views::*;
pub use watch::*;

#[cfg(test)]
mod tests;
