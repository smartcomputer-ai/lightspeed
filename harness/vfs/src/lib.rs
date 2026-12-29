//! CAS-backed virtual filesystem models and snapshot helpers.
//!
//! This crate owns VFS paths, immutable snapshots as trees of folder lists in an
//! injected `BlobStore`, and the records of workspaces and their revisions.
//! Host filesystem access, materialization, and process execution live outside
//! this crate.

pub mod attachment;
pub mod catalog;
pub mod manifest;
pub mod memory;
pub mod path;
pub mod snapshot;
pub mod tree;

pub use attachment::*;
pub use catalog::*;
pub use manifest::*;
pub use memory::*;
pub use path::*;
pub use snapshot::*;
pub use tree::*;
