//! Protocol version numbers.
//!
//! A version has two parts, written `8.1`:
//!
//! - The **version** goes up when something that exists changes or goes
//!   away. Peers that state different versions refuse each other with
//!   `versionMismatch`; no range or negotiation exists.
//! - The **revision** goes up when something is only added, and starts again
//!   at 0 with a new version. It is never compared. It tells people which
//!   edition a peer was built from; what a peer can do, its capabilities
//!   say.
//!
//! Convention 14 of the crate says what counts as an addition.
//! `release/metadata.env` carries the same numbers and
//! `scripts/release/verify-metadata.sh` checks them.

/// Version of the data plane and the registration channel.
///
/// Both share one number so a data-plane change also changes the number in
/// the gateway's `registration/challenge`, which is what triggers a
/// registered daemon's automatic upgrade.
pub const ENVD_PROTOCOL_VERSION: u32 = 8;

/// Revision of [`ENVD_PROTOCOL_VERSION`].
pub const ENVD_PROTOCOL_REVISION: u32 = 0;

/// Version of the provider controller plane.
pub const CONTROLLER_PROTOCOL_VERSION: u32 = 6;

/// Revision of [`CONTROLLER_PROTOCOL_VERSION`].
pub const CONTROLLER_PROTOCOL_REVISION: u32 = 0;
