//! Optional standard agent tools for `harness`.
//!
//! This crate owns optional tool packages, model-visible tool contracts,
//! and protocol/runtime adapters. The deterministic `harness` core stays
//! independent from this crate.

mod agent_catalog_text;
pub mod agent_close;
pub mod agent_configure;
pub mod agent_list;
pub mod agent_message;
pub mod agent_read;
pub mod agent_rename;
pub mod agents;
pub mod arguments;
pub mod ask_user;
pub mod blobs;
pub mod builtin;
pub mod callable;
pub mod catalog;
pub mod code;
pub mod commands;
pub mod concurrency;
pub mod content;
pub mod definitions;
pub mod environment;
pub mod environment_protocol;
pub mod error;
mod file_reference;
pub mod fs;
pub mod limits;
pub mod model_call;
pub mod prompts;
pub mod runtime;
pub mod skills;
pub mod toolset;
pub mod universe;
pub mod untrusted;
pub mod web;
pub mod workflow_tool;

pub use error::{ToolError, ToolResult};

// Keep existing Rust imports working.
#[doc(hidden)]
pub use agents as subagents;
