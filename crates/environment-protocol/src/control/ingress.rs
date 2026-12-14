//! `ingress/*`: ingress of one target. Requires
//! `capabilities.ingress`. `target/close` removes ingress by contract, so
//! `ingress/remove` exists only to disable ingress on a target that stays.
//! Both answer [`TargetResponse`](crate::control::target::TargetResponse)
//! with the realized ingress in the observation. The runtime calls them
//! synchronously on a user's request and caches the observed endpoint; it
//! records no ingress intent and retries nothing.

use serde::{Deserialize, Serialize};

use crate::control::target::TargetRef;

/// A choice of browser origin, not a visitor authorization decision. Both
/// require the same route ticket; switching must change hostnames. The
/// original namespace preserves pre-existing application URLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum IngressOrigin {
    Isolated,
    Original,
}

/// `ingress/ensure` params: route the template's ingress to the
/// target. Idempotent. A target whose template has no `publicIngress` is
/// `failedPrecondition` (`ingressUnsupported`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnsureIngressParams {
    /// Reject unsupported origin namespaces rather than reusing another host.
    pub origin: IngressOrigin,
    pub target: TargetRef,
}

/// `ingress/remove` params: stop routing ingress to the target.
/// Idempotent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoveIngressParams {
    pub target: TargetRef,
}
