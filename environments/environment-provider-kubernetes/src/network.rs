//! What a machine may reach: its own destinations, as far as the rules of the
//! installation allow them. Addresses and ports only, without any I/O.
//!
//! In a NetworkPolicy, a rule without `to` allows every address and one
//! without `ports` every port. No rule here is ever built with an empty list.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ops::RangeInclusive,
};

use anyhow::{Context, Result, ensure};
use environment_protocol::{
    control::network::{DestinationObservation, DestinationState, NetworkHost, NetworkHostKind},
    ids::DestinationName,
    metadata::DescriptiveText,
};
use k8s_openapi::{
    api::networking::v1::{IPBlock, NetworkPolicyEgressRule, NetworkPolicyPeer, NetworkPolicyPort},
    apimachinery::pkg::{
        apis::meta::v1::{LabelSelector, LabelSelectorRequirement},
        util::intstr::IntOrString,
    },
};
use serde::Deserialize;

use crate::{
    names::Lookup,
    resource::{Access, Destination, Network},
};

const LOOKUP_PORT: u16 = 53;
/// Parts that a message names one by one.
const NAMED_PARTS: usize = 3;

/// One egress rule of the installation, as in a NetworkPolicy. Unlike the API
/// server, which only sees the result, this refuses fields it does not know:
/// a misspelled selector or port would allow more than intended.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressRule {
    #[serde(default)]
    to: Vec<EgressPeer>,
    #[serde(default)]
    ports: Vec<EgressPort>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EgressPeer {
    ip_block: Option<EgressBlock>,
    namespace_selector: Option<Selector>,
    pod_selector: Option<Selector>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EgressBlock {
    cidr: String,
    #[serde(default)]
    except: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Selector {
    #[serde(default)]
    match_labels: BTreeMap<String, String>,
    #[serde(default)]
    match_expressions: Vec<Expression>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expression {
    key: String,
    operator: Operator,
    #[serde(default)]
    values: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
enum Operator {
    In,
    NotIn,
    Exists,
    DoesNotExist,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EgressPort {
    #[serde(default)]
    protocol: Protocol,
    port: Option<PortId>,
    end_port: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Protocol {
    #[default]
    Tcp,
    Udp,
    Sctp,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum PortId {
    Number(u16),
    Name(String),
}

/// An empty list is absent, as the API server returns it.
fn filled<T>(list: Vec<T>) -> Option<Vec<T>> {
    (!list.is_empty()).then_some(list)
}

impl Selector {
    fn into_label_selector(self) -> LabelSelector {
        LabelSelector {
            match_labels: (!self.match_labels.is_empty()).then_some(self.match_labels),
            match_expressions: filled(
                self.match_expressions
                    .into_iter()
                    .map(|e| LabelSelectorRequirement {
                        key: e.key,
                        operator: format!("{:?}", e.operator),
                        values: filled(e.values),
                    })
                    .collect(),
            ),
        }
    }
}

/// A range of addresses, written from its first one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Range {
    first: IpAddr,
    prefix: u8,
}

impl Range {
    fn new(address: IpAddr, prefix: u8) -> Self {
        // One spelling per address: an IPv4 address inside IPv6 is IPv4.
        let (address, prefix) = match address {
            IpAddr::V6(v6) if prefix >= 96 => match v6.to_ipv4_mapped() {
                Some(v4) => (IpAddr::V4(v4), prefix - 96),
                None => (address, prefix),
            },
            _ => (address, prefix),
        };
        let (width, bits) = number(address);
        let host = width - u32::from(prefix);
        let first = bits & u128::MAX.checked_shl(host).unwrap_or(0);
        Self {
            first: at(width, first),
            prefix,
        }
    }

    fn single(address: IpAddr) -> Self {
        Self::new(address, if address.is_ipv4() { 32 } else { 128 })
    }

    fn parse(cidr: &str) -> Result<Self> {
        let parsed = cidr.split_once('/').and_then(|(address, prefix)| {
            let address = address.parse::<IpAddr>().ok()?;
            let prefix = prefix.parse::<u8>().ok()?;
            (u32::from(prefix) <= number(address).0).then(|| Self::new(address, prefix))
        });
        parsed.with_context(|| format!("{cidr:?} is no address range such as 10.0.0.0/8"))
    }

    fn contains(self, other: Self) -> bool {
        self.first.is_ipv4() == other.first.is_ipv4()
            && self.prefix <= other.prefix
            && Self::new(other.first, self.prefix) == self
    }

    fn span(self) -> Span {
        let (width, first) = number(self.first);
        let size = u128::MAX
            .checked_shl(width - u32::from(self.prefix))
            .map_or(u128::MAX, |mask| !mask);
        Span {
            width,
            first,
            last: first | size,
        }
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.first, self.prefix)
    }
}

/// The width of an address in bits, and its value.
fn number(address: IpAddr) -> (u32, u128) {
    match address {
        IpAddr::V4(v4) => (32, u32::from(v4).into()),
        IpAddr::V6(v6) => (128, v6.into()),
    }
}

fn at(width: u32, value: u128) -> IpAddr {
    if width == 32 {
        Ipv4Addr::from(value as u32).into()
    } else {
        Ipv6Addr::from(value).into()
    }
}

/// Consecutive addresses, both ends included. Unlike ranges, one can be cut
/// out of another without splitting it into many.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Span {
    width: u32,
    first: u128,
    last: u128,
}

impl Span {
    /// What is left of `spans` without this one.
    fn cut_from(self, spans: Vec<Span>) -> Vec<Span> {
        let mut left = Vec::with_capacity(spans.len());
        for span in spans {
            if span.width != self.width || span.last < self.first || self.last < span.first {
                left.push(span);
                continue;
            }
            if span.first < self.first {
                left.push(Span {
                    last: self.first - 1,
                    ..span
                });
            }
            if self.last < span.last {
                left.push(Span {
                    first: self.last + 1,
                    ..span
                });
            }
        }
        left
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let first = at(self.width, self.first);
        if self.first == self.last {
            return write!(f, "{first}");
        }
        let host = 128 - (self.last - self.first).leading_zeros();
        if let Ok(prefix) = u8::try_from(self.width.saturating_sub(host)) {
            let range = Range::new(first, prefix);
            if range.span() == *self {
                return write!(f, "{range}");
            }
        }
        write!(f, "{first}-{}", at(self.width, self.last))
    }
}

/// A range without some parts of it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Block {
    range: Range,
    except: Vec<Range>,
}

impl Block {
    fn all() -> [Self; 2] {
        [Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()].map(|first| Self {
            range: Range { first, prefix: 0 },
            except: Vec::new(),
        })
    }

    /// What this block has in common with a range. Two ranges are either
    /// one inside the other, or apart.
    fn part(&self, of: Range) -> Option<Self> {
        let range = if self.range.contains(of) {
            of
        } else if of.contains(self.range) {
            self.range
        } else {
            return None;
        };
        let mut except = Vec::new();
        for hole in &self.except {
            if hole.contains(range) {
                return None;
            }
            if range.contains(*hole) {
                except.push(*hole);
            }
        }
        Some(Self { range, except })
    }

    fn spans(&self) -> Vec<Span> {
        self.except
            .iter()
            .fold(vec![self.range.span()], |spans, hole| {
                hole.span().cut_from(spans)
            })
    }

    fn into_peer(self) -> NetworkPolicyPeer {
        NetworkPolicyPeer {
            ip_block: Some(IPBlock {
                cidr: self.range.to_string(),
                except: filled(self.except.iter().map(Range::to_string).collect()),
            }),
            ..Default::default()
        }
    }
}

struct Rule {
    policy: NetworkPolicyEgressRule,
    /// Nothing for a rule that selects pods: what it allows cannot be
    /// compared with an address.
    blocks: Vec<Block>,
    tcp: Vec<RangeInclusive<u16>>,
    only_lookups: bool,
}

impl Rule {
    fn new(rule: EgressRule) -> Result<Self> {
        let mut blocks = Vec::new();
        let mut peers = Vec::new();
        if rule.to.is_empty() {
            blocks.extend(Block::all());
        }
        for peer in rule.to {
            let selects = peer.namespace_selector.is_some() || peer.pod_selector.is_some();
            ensure!(
                peer.ip_block.is_some() != selects,
                "each entry of `to` needs either an ipBlock or selectors"
            );
            if let Some(EgressBlock { cidr, except }) = &peer.ip_block {
                let range = Range::parse(cidr)?;
                let except = except
                    .iter()
                    .map(|hole| {
                        let hole = Range::parse(hole)?;
                        ensure!(
                            range.contains(hole) && hole != range,
                            "the exception {hole} is not a part of {range}"
                        );
                        Ok(hole)
                    })
                    .collect::<Result<Vec<_>>>()?;
                blocks.push(Block { range, except });
            }
            peers.push(NetworkPolicyPeer {
                ip_block: peer.ip_block.map(|block| IPBlock {
                    cidr: block.cidr,
                    except: filled(block.except),
                }),
                namespace_selector: peer.namespace_selector.map(Selector::into_label_selector),
                pod_selector: peer.pod_selector.map(Selector::into_label_selector),
            });
        }
        let mut tcp = Vec::new();
        if rule.ports.is_empty() {
            tcp.push(1..=u16::MAX);
        }
        let only_lookups = !rule.ports.is_empty()
            && rule.ports.iter().all(|p| {
                matches!(p.port, Some(PortId::Number(LOOKUP_PORT)))
                    && p.end_port.is_none_or(|end| end == LOOKUP_PORT)
            });
        let ports = rule
            .ports
            .into_iter()
            .map(|port| {
                let range = match (&port.port, port.end_port) {
                    (Some(PortId::Number(first)), end) => {
                        let last = end.unwrap_or(*first);
                        ensure!(
                            *first > 0 && *first <= last,
                            "ports start at 1, and endPort is not below port"
                        );
                        Some(*first..=last)
                    }
                    (None, None) => Some(1..=u16::MAX),
                    // The name of a port in the other pod.
                    (Some(PortId::Name(name)), None)
                        if name.len() <= 15 && name.bytes().any(|b| b.is_ascii_lowercase()) =>
                    {
                        None
                    }
                    _ => anyhow::bail!("a port is a number, with an endPort if needed, or a name"),
                };
                if port.protocol == Protocol::Tcp {
                    tcp.extend(range);
                }
                Ok(NetworkPolicyPort {
                    protocol: Some(
                        match port.protocol {
                            Protocol::Tcp => "TCP",
                            Protocol::Udp => "UDP",
                            Protocol::Sctp => "SCTP",
                        }
                        .into(),
                    ),
                    port: port.port.map(|id| match id {
                        PortId::Number(number) => IntOrString::Int(number.into()),
                        PortId::Name(name) => IntOrString::String(name),
                    }),
                    end_port: port.end_port.map(Into::into),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            policy: NetworkPolicyEgressRule {
                ports: filled(ports),
                to: filled(peers),
            },
            blocks,
            tcp,
            only_lookups,
        })
    }
}

/// The egress rules of the installation. No machine gets more than these.
pub(crate) struct Installation(Vec<Rule>);

/// The rules of one machine, and what each of its destinations comes to once
/// they are in place.
pub(crate) struct Plan {
    pub(crate) egress: Vec<NetworkPolicyEgressRule>,
    pub(crate) destinations: Vec<DestinationObservation>,
}

impl Installation {
    pub(crate) fn new(rules: Vec<EgressRule>) -> Result<Self> {
        rules
            .into_iter()
            .enumerate()
            .map(|(index, rule)| {
                Rule::new(rule).with_context(|| format!("workloadEgress[{index}]"))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    pub(crate) fn plan(
        &self,
        network: Option<&Network>,
        mut look_up: impl FnMut(&str) -> Lookup,
    ) -> Plan {
        let Some(network) = network.filter(|n| n.access == Access::Restricted) else {
            return Plan {
                egress: self.0.iter().map(|rule| rule.policy.clone()).collect(),
                destinations: Vec::new(),
            };
        };
        let lookups: Vec<_> = self
            .0
            .iter()
            .filter(|rule| rule.only_lookups)
            .map(|rule| rule.policy.clone())
            .collect();
        let mut egress = Vec::new();
        let mut destinations = Vec::new();
        let mut names = false;
        for destination in &network.destinations {
            // Only somebody who edits the resource can write another name.
            let Ok(name) = DestinationName::new(&destination.name) else {
                continue;
            };
            let host = NetworkHost::new(&destination.host);
            let named = matches!(
                host.as_ref().map(NetworkHost::kind),
                Ok(NetworkHostKind::Name(_))
            );
            names |= named;
            let (state, mut message) = match host.as_ref().map(NetworkHost::kind) {
                Ok(NetworkHostKind::Range(address, prefix)) => {
                    self.allow(destination, &[Range::new(address, prefix)], &mut egress)
                }
                Ok(NetworkHostKind::Name(host)) => match look_up(host) {
                    Lookup::Addresses(addresses) => {
                        let ranges: Vec<_> = addresses.into_iter().map(Range::single).collect();
                        self.allow(destination, &ranges, &mut egress)
                    }
                    Lookup::Pending => (
                        DestinationState::Pending,
                        Some(format!("looking up the addresses of {host}")),
                    ),
                    Lookup::Unknown => (
                        DestinationState::Blocked,
                        Some(format!(
                            "no address found for {host}; it is looked up again every {} seconds",
                            crate::names::REFRESH.as_secs()
                        )),
                    ),
                },
                Ok(NetworkHostKind::Below(host)) => (
                    DestinationState::Blocked,
                    Some(format!(
                        "Kubernetes cannot allow every name below {host}; add each name that is needed"
                    )),
                ),
                Err(_) => (
                    DestinationState::Blocked,
                    Some("not a name, an address or a range".into()),
                ),
            };
            if named && state == DestinationState::Active && lookups.is_empty() {
                let hint = "the installation has no rule for port 53 only, so the machine cannot look up names";
                message = Some(match message {
                    Some(message) => format!("{message}; {hint}"),
                    None => hint.into(),
                });
            }
            destinations.push(DestinationObservation {
                name,
                state,
                message: message.as_deref().and_then(DescriptiveText::lossy),
            });
        }
        if names {
            egress.extend(lookups);
        }
        Plan {
            egress,
            destinations,
        }
    }

    /// Add what the installation allows of one destination.
    fn allow(
        &self,
        destination: &Destination,
        ranges: &[Range],
        egress: &mut Vec<NetworkPolicyEgressRule>,
    ) -> (DestinationState, Option<String>) {
        // Ports that the same rules allow go together.
        let mut groups = BTreeMap::<Vec<usize>, BTreeSet<u16>>::new();
        for port in &destination.ports {
            let rules = self
                .0
                .iter()
                .enumerate()
                .filter(|(_, rule)| rule.tcp.iter().any(|ports| ports.contains(port)))
                .map(|(index, _)| index)
                .collect();
            groups.entry(rules).or_default().insert(*port);
        }
        let mut active = false;
        let mut missing = Vec::new();
        for (rules, ports) in groups {
            let blocks: BTreeSet<Block> = rules
                .iter()
                .flat_map(|index| &self.0[*index].blocks)
                .flat_map(|block| ranges.iter().filter_map(|range| block.part(*range)))
                .collect();
            let wanted: BTreeSet<Span> = ranges.iter().map(|range| range.span()).collect();
            let blocked = blocks
                .iter()
                .flat_map(Block::spans)
                .fold(Vec::from_iter(wanted.iter().copied()), |left, span| {
                    span.cut_from(left)
                });
            let nothing = wanted.iter().all(|span| blocked.contains(span));
            if !blocked.is_empty() {
                missing.push(format!("{} on {}", list(&blocked), ports_text(&ports)));
            }
            if nothing || blocks.is_empty() {
                continue;
            }
            active = true;
            egress.push(NetworkPolicyEgressRule {
                to: Some(blocks.into_iter().map(Block::into_peer).collect()),
                ports: Some(
                    ports
                        .into_iter()
                        .map(|port| NetworkPolicyPort {
                            protocol: Some("TCP".into()),
                            port: Some(IntOrString::Int(port.into())),
                            end_port: None,
                        })
                        .collect(),
                ),
            });
        }
        let message = (!missing.is_empty()).then(|| {
            format!(
                "{}the installation (workloadEgress) does not allow {}",
                if active { "partly active: " } else { "" },
                missing.join(", nor ")
            )
        });
        let state = if active {
            DestinationState::Active
        } else {
            DestinationState::Blocked
        };
        (state, message)
    }
}

fn list(items: &[impl fmt::Display]) -> String {
    let named: Vec<_> = items
        .iter()
        .take(NAMED_PARTS)
        .map(ToString::to_string)
        .collect();
    match items.len().saturating_sub(NAMED_PARTS) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}

fn ports_text(ports: &BTreeSet<u16>) -> String {
    let word = if ports.len() == 1 { "port" } else { "ports" };
    format!("{word} {}", list(&Vec::from_iter(ports)))
}

#[cfg(test)]
mod tests;
