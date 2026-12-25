//! Session event-log primitives.
//!
//! This module owns the durable session-log vocabulary: ids, log entry
//! shapes, and the stored event envelope used by both session engines.

pub mod codec;
pub mod ids;
pub mod log;
pub mod stored;

pub use codec::*;
pub use ids::*;
pub use log::*;
pub use stored::*;
