//! Conformance suites that drive a real endpoint through this crate's
//! clients and check the protocol contract. Enabled by the `conformance`
//! feature.
//!
//! - [`controller`]: any provider controller, through
//!   [`ControllerClient`](crate::ControllerClient);
//! - [`data`]: any environment data server, such as the daemon, through
//!   [`DataClient`](crate::DataClient);
//! - [`data_route`]: a provider data route's refusals before the upgrade.

pub mod controller;
pub mod data;
pub mod data_route;
