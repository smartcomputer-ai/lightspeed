//! `target/setNetwork` and the network of a target: where its programs may
//! connect to. Requires `capabilities.network`.
//!
//! Only outgoing connections; what others may open on a target is
//! [`ingress`](crate::control::ingress). The rules of the provider's own
//! installation come first: a destination never opens what its operator
//! blocks.

use std::{fmt, net::IpAddr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use thiserror::Error;

use crate::{control::target::TargetRef, ids::DestinationName, metadata::DescriptiveText};

/// Most destinations of one target.
pub const MAX_NETWORK_DESTINATIONS: u32 = 500;

/// Most ports of one destination.
pub const MAX_DESTINATION_PORTS: u32 = 64;

/// JSON Schema pattern of [`NetworkHost`]; decoding checks more.
#[cfg(feature = "schema")]
const NETWORK_HOST_PATTERN: &str = "^[0-9a-z*][0-9a-z.:/_-]{0,254}$";

/// The complete network of a target. Applying one replaces the one before.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TargetNetwork {
    /// Counts the caller's changes. The provider reports the revision it
    /// applied and ignores one older than that.
    pub revision: u64,
    pub access: NetworkAccess,
    /// What a `restricted` target may reach, and nothing else. On an `open`
    /// target they only say what it is meant to reach. Names are unique;
    /// at most [`MAX_NETWORK_DESTINATIONS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<NetworkDestination>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum NetworkAccess {
    /// Everything the provider's installation allows.
    #[default]
    Open,
    /// The listed destinations only.
    Restricted,
}

/// One destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkDestination {
    pub name: DestinationName,
    pub host: NetworkHost,
    /// TCP ports, 1 to [`MAX_DESTINATION_PORTS`] of them, each from 1.
    pub ports: Vec<u16>,
}

/// Where a destination is: a DNS name (`db.example.com`), every name below
/// one (`*.example.com`), an IP address, or a range in CIDR notation
/// (`10.20.0.0/16`). Lowercase; a range names its first address.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NetworkHost(
    #[cfg_attr(
        feature = "schema",
        schemars(length(min = 1, max = 255), pattern(NETWORK_HOST_PATTERN))
    )]
    String,
);

/// What a [`NetworkHost`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkHostKind<'a> {
    /// One DNS name.
    Name(&'a str),
    /// Every name below this one, at any depth, and not the name itself.
    Below(&'a str),
    /// One address, or the first address and prefix length of a range.
    Range(IpAddr, u8),
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum NetworkHostError {
    #[error(
        "{0:?} is not a DNS name, a *.name, an IP address or a range such as 10.20.0.0/16; write it in lowercase and without a scheme, port or path"
    )]
    Grammar(String),

    #[error("the range {given} does not start at its first address; write {first}")]
    HostBits { given: String, first: String },
}

impl NetworkHost {
    pub fn new(value: impl Into<String>) -> Result<Self, NetworkHostError> {
        let value = value.into();
        parse_host(&value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn kind(&self) -> NetworkHostKind<'_> {
        parse_host(&self.0).expect("a NetworkHost is validated when it is made")
    }
}

fn parse_host(value: &str) -> Result<NetworkHostKind<'_>, NetworkHostError> {
    let grammar = || NetworkHostError::Grammar(value.to_owned());
    if let Ok(address) = value.parse::<IpAddr>() {
        // One spelling per address, so equal destinations compare equal.
        return if address.to_string() == value {
            Ok(NetworkHostKind::Range(address, max_prefix(address)))
        } else {
            Err(grammar())
        };
    }
    if let Some((address, prefix)) = value.split_once('/') {
        let address: IpAddr = address.parse().map_err(|_| grammar())?;
        let length: u8 = prefix.parse().map_err(|_| grammar())?;
        if length > max_prefix(address) || length.to_string() != prefix {
            return Err(grammar());
        }
        let first = format!("{}/{length}", first_address(address, length));
        if first != value {
            return Err(NetworkHostError::HostBits {
                given: value.to_owned(),
                first,
            });
        }
        return Ok(NetworkHostKind::Range(address, length));
    }
    match value.strip_prefix("*.") {
        Some(name) if is_dns_name(name) => Ok(NetworkHostKind::Below(name)),
        None if is_dns_name(value) => Ok(NetworkHostKind::Name(value)),
        _ => Err(grammar()),
    }
}

fn max_prefix(address: IpAddr) -> u8 {
    if address.is_ipv4() { 32 } else { 128 }
}

fn first_address(address: IpAddr, prefix: u8) -> IpAddr {
    match address {
        IpAddr::V4(address) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4((u32::from(address) & mask).into())
        }
        IpAddr::V6(address) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6((u128::from(address) & mask).into())
        }
    }
}

/// Lowercase letters, digits, hyphens and underscores in labels of 1 to 63
/// bytes. The last label is not a number, so a mistyped address is no name.
fn is_dns_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
        })
        && !name
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().all(|b| b.is_ascii_digit()))
}

impl fmt::Display for NetworkHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for NetworkHost {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NetworkHost {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(D::Error::custom)
    }
}

/// `target/setNetwork` params: replace the network of a target that stays.
/// Idempotent per revision. The answer reports what is active so far; a
/// change that takes longer is followed with `target/get`. Connections that
/// are already open may outlive the change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetTargetNetworkParams {
    pub target: TargetRef,
    pub network: TargetNetwork,
}

/// The network of a target as realized. A target that was told to be
/// `restricted` is never more open than its list, whatever a destination's
/// state says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NetworkObservation {
    /// The revision these facts are about.
    pub revision: u64,
    pub access: NetworkAccess,
    /// One entry per destination of a `restricted` network, in its order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<DestinationObservation>,
}

/// One destination as realized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DestinationObservation {
    pub name: DestinationName,
    pub state: DestinationState,
    /// Why it is not active, or what is worth knowing if it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<DescriptiveText>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(rename_all = "camelCase")]
pub enum DestinationState {
    /// The rule is in place. Not a proof that the address answers.
    Active,
    /// Being applied; blocked until then.
    Pending,
    /// Not applied and therefore blocked; see `message`.
    Blocked,
    /// A state this side does not know yet, read as not active.
    #[serde(other)]
    Unknown,
}

/// What a template's targets can enforce.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(rename_all = "camelCase")]
pub enum NetworkSupport {
    /// `restricted` with addresses and ranges. A destination given by name
    /// is reported `blocked`.
    Addresses,
    /// `restricted` with addresses, ranges and names.
    Names,
    /// Something this side does not know yet, read as `addresses`.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_names_addresses_and_ranges() {
        assert_eq!(
            NetworkHost::new("ledger-db.internal").unwrap().kind(),
            NetworkHostKind::Name("ledger-db.internal")
        );
        assert_eq!(
            NetworkHost::new("*.example.com").unwrap().kind(),
            NetworkHostKind::Below("example.com")
        );
        assert_eq!(
            NetworkHost::new("10.1.2.3").unwrap().kind(),
            NetworkHostKind::Range("10.1.2.3".parse().unwrap(), 32)
        );
        assert_eq!(
            NetworkHost::new("2001:db8::/32").unwrap().kind(),
            NetworkHostKind::Range("2001:db8::".parse().unwrap(), 32)
        );
        assert_eq!(
            NetworkHost::new("0.0.0.0/0").unwrap().kind(),
            NetworkHostKind::Range("0.0.0.0".parse().unwrap(), 0)
        );
    }

    #[test]
    fn anything_else_is_refused() {
        for value in [
            "",
            "*",
            "*.",
            "a.*.example.com",
            "https://example.com",
            "example.com:443",
            "example.com/path",
            "Example.com",
            "example.com.",
            "-a.example.com",
            "10.1.2",
            "10.1.2.300",
            "10.0.0.0/33",
            "10.0.0.0/08",
            "2001:DB8::1",
        ] {
            assert!(NetworkHost::new(value).is_err(), "{value}");
        }
        assert_eq!(
            NetworkHost::new("10.1.2.3/16"),
            Err(NetworkHostError::HostBits {
                given: "10.1.2.3/16".to_owned(),
                first: "10.1.0.0/16".to_owned(),
            })
        );
    }

    #[test]
    fn a_state_of_a_later_revision_reads_as_unknown() {
        let state: DestinationState = serde_json::from_str("\"throttled\"").unwrap();
        assert_eq!(state, DestinationState::Unknown);
        let support: NetworkSupport = serde_json::from_str("\"applications\"").unwrap();
        assert_eq!(support, NetworkSupport::Unknown);
    }
}
