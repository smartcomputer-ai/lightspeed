use environment_protocol::control::network::DestinationState::{self, *};
use serde_json::{Value, json};

use super::*;

fn installation(rules: Value) -> Installation {
    Installation::new(serde_json::from_value(rules).unwrap()).unwrap()
}

fn restricted(destinations: &[(&str, &[u16])]) -> Network {
    Network {
        revision: 1,
        access: Access::Restricted,
        destinations: destinations
            .iter()
            .enumerate()
            .map(|(index, (host, ports))| Destination {
                name: format!("d{index}"),
                host: (*host).into(),
                ports: ports.to_vec(),
            })
            .collect(),
    }
}

fn no_names(name: &str) -> Lookup {
    panic!("{name} was looked up")
}

/// The rules as JSON, and the state and message of each destination.
fn plan(
    installation: &Installation,
    destinations: &[(&str, &[u16])],
    look_up: impl FnMut(&str) -> Lookup,
) -> (Value, Vec<(DestinationState, String)>) {
    let plan = installation.plan(Some(&restricted(destinations)), look_up);
    for rule in &plan.egress {
        // An empty list would allow everything.
        assert!(rule.to.as_ref().is_some_and(|to| !to.is_empty()));
        assert!(rule.ports.as_ref().is_some_and(|ports| !ports.is_empty()));
    }
    (
        serde_json::to_value(&plan.egress).unwrap(),
        plan.destinations
            .into_iter()
            .map(|d| {
                let message = d.message.map(|m| m.as_str().to_owned());
                (d.state, message.unwrap_or_default())
            })
            .collect(),
    )
}

fn tcp(cidr: &str, port: u16) -> Value {
    json!({"to": [{"ipBlock": {"cidr": cidr}}], "ports": [{"protocol": "TCP", "port": port}]})
}

fn dns() -> Value {
    json!({
        "to": [{
            "namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
            "podSelector": {"matchExpressions": [
                {"key": "k8s-app", "operator": "In", "values": ["kube-dns"]},
            ]},
        }],
        "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}],
    })
}

#[test]
fn an_open_machine_gets_exactly_the_rules_of_the_installation() {
    let rules =
        json!([dns(), {"to": [{"ipBlock": {"cidr": "0.0.0.0/0", "except": ["10.0.0.0/8"]}}]}]);
    let installation = installation(rules.clone());
    let open = Network {
        access: Access::Open,
        ..restricted(&[("10.0.0.1", &[443])])
    };
    for network in [None, Some(&open)] {
        let plan = installation.plan(network, no_names);
        assert_eq!(serde_json::to_value(plan.egress).unwrap(), rules);
        assert!(plan.destinations.is_empty());
    }
}

#[test]
fn an_empty_list_allows_nothing_even_where_the_installation_allows_everything() {
    let (egress, states) = plan(&installation(json!([{}, dns()])), &[], no_names);
    assert_eq!(egress, json!([]));
    assert!(states.is_empty());
}

#[test]
fn a_destination_opens_only_what_the_installation_allows() {
    let installation = installation(json!([
        dns(),
        {"to": [{"ipBlock": {"cidr": "10.0.0.0/8", "except": ["10.9.0.0/16", "10.1.2.0/24"]}}],
         "ports": [{"port": 443}, {"port": 5000, "endPort": 6000}, {"protocol": "UDP", "port": 123}]},
        {"to": [{"ipBlock": {"cidr": "2001:db8::/32"}}]},
    ]));
    for (host, ports, egress, state, message) in [
        (
            "10.5.0.7",
            &[5432][..],
            json!([tcp("10.5.0.7/32", 5432)]),
            Active,
            "",
        ),
        (
            "2001:db8::7",
            &[22],
            json!([tcp("2001:db8::7/128", 22)]),
            Active,
            "",
        ),
        // The exceptions of the installation stay exceptions.
        (
            "10.1.0.0/16",
            &[443],
            json!([{"to": [{"ipBlock": {"cidr": "10.1.0.0/16", "except": ["10.1.2.0/24"]}}],
                    "ports": [{"protocol": "TCP", "port": 443}]}]),
            Active,
            "partly active: the installation (workloadEgress) does not allow 10.1.2.0/24 on port 443",
        ),
        (
            "10.9.1.1",
            &[443],
            json!([]),
            Blocked,
            "the installation (workloadEgress) does not allow 10.9.1.1 on port 443",
        ),
        (
            "10.5.0.7",
            &[22, 443, 123],
            json!([tcp("10.5.0.7/32", 443)]),
            Active,
            "partly active: the installation (workloadEgress) does not allow 10.5.0.7 on ports 22, 123",
        ),
        // Larger than what the installation allows.
        (
            "10.0.0.0/7",
            &[6000],
            json!([{"to": [{"ipBlock": {"cidr": "10.0.0.0/8", "except": ["10.9.0.0/16", "10.1.2.0/24"]}}],
                    "ports": [{"protocol": "TCP", "port": 6000}]}]),
            Active,
            "partly active: the installation (workloadEgress) does not allow 10.1.2.0/24, 10.9.0.0/16, 11.0.0.0/8 on port 6000",
        ),
        (
            "192.0.2.1",
            &[443],
            json!([]),
            Blocked,
            "the installation (workloadEgress) does not allow 192.0.2.1 on port 443",
        ),
        (
            "2001:db9::",
            &[443],
            json!([]),
            Blocked,
            "the installation (workloadEgress) does not allow 2001:db9:: on port 443",
        ),
    ] {
        let (rules, states) = plan(&installation, &[(host, ports)], no_names);
        assert_eq!(rules, egress, "{host}");
        assert_eq!(states, [(state, message.to_owned())], "{host}");
    }
}

#[test]
fn several_rules_add_up() {
    let installation = installation(json!([
        {"to": [{"ipBlock": {"cidr": "10.0.0.0/9"}}, {"ipBlock": {"cidr": "10.128.0.0/9"}}],
         "ports": [{"port": 443}]},
        // Another rule allows the exception of this one.
        {"to": [{"ipBlock": {"cidr": "10.0.0.0/8", "except": ["10.3.0.0/16"]}}], "ports": [{"port": 80}]},
        {"to": [{"ipBlock": {"cidr": "10.3.0.0/16"}}]},
        // Two exceptions that leave nothing.
        {"to": [{"ipBlock": {"cidr": "172.16.0.0/16",
                             "except": ["172.16.0.0/17", "172.16.128.0/17"]}}]},
    ]));
    let (rules, states) = plan(&installation, &[("10.0.0.0/8", &[80, 443])], no_names);
    assert_eq!(states, [(Active, String::new())]);
    assert_eq!(rules.as_array().unwrap().len(), 2);
    let (rules, states) = plan(&installation, &[("172.16.0.0/16", &[443])], no_names);
    assert_eq!(rules, json!([]));
    assert_eq!(states[0].0, Blocked);
}

#[test]
fn a_rule_without_addresses_or_ports_allows_all_of_them_but_selectors_cannot_be_compared() {
    let all = installation(json!([{}]));
    for host in ["10.0.0.1", "2001:db8::1", "0.0.0.0/0", "::/0"] {
        let (rules, states) = plan(&all, &[(host, &[443])], no_names);
        assert_eq!(states, [(Active, String::new())]);
        assert!(rules[0]["to"][0]["ipBlock"]["except"].is_null());
    }
    let selected = installation(json!([
        {"to": [{"namespaceSelector": {}}], "ports": [{"port": 443}]},
        {"to": [{"ipBlock": {"cidr": "10.0.0.0/8"}}], "ports": [{"port": "https"}, {"protocol": "UDP"}]},
    ]));
    let (rules, states) = plan(&selected, &[("10.0.0.1", &[443])], no_names);
    assert_eq!(rules, json!([]));
    assert_eq!(states[0].0, Blocked);
}

#[test]
fn a_name_allows_its_addresses_and_lookups() {
    let block = json!({"to": [{"ipBlock": {"cidr": "10.0.0.0/8"}}], "ports": [{"port": 443}]});
    let with_dns = installation(json!([dns(), block, {"ports": [{"port": 53}, {"port": 54}]}]));
    let answer = |addresses: &[&str]| {
        let found: Vec<_> = addresses.iter().map(|a| a.parse().unwrap()).collect();
        move |name: &str| {
            assert_eq!(name, "db.example.com");
            Lookup::Addresses(found.clone())
        }
    };
    let name = [("db.example.com", &[443][..])];
    let (rules, states) = plan(&with_dns, &name, answer(&["10.0.0.1", "10.0.0.2"]));
    let addresses = json!({
        "to": [{"ipBlock": {"cidr": "10.0.0.1/32"}}, {"ipBlock": {"cidr": "10.0.0.2/32"}}],
        "ports": [{"protocol": "TCP", "port": 443}],
    });
    assert_eq!(rules, json!([addresses, dns()]));
    assert_eq!(states, [(Active, String::new())]);

    let (rules, states) = plan(&with_dns, &name, answer(&["10.0.0.1", "192.0.2.1"]));
    assert_eq!(rules, json!([tcp("10.0.0.1/32", 443), dns()]));
    assert_eq!(states[0].0, Active);
    assert!(
        states[0]
            .1
            .ends_with("does not allow 192.0.2.1 on port 443")
    );

    for (lookup, state) in [(Lookup::Pending, Pending), (Lookup::Unknown, Blocked)] {
        let (rules, states) = plan(&with_dns, &name, |_| lookup.clone());
        assert_eq!(rules, json!([dns()]));
        assert_eq!(states[0].0, state);
        assert!(states[0].1.contains("db.example.com"));
    }

    // Without a rule for lookups, the name is of no use to a program.
    let (_, states) = plan(&installation(json!([block])), &name, answer(&["10.0.0.1"]));
    assert_eq!(states[0].0, Active);
    assert!(states[0].1.contains("cannot look up names"));
}

#[test]
fn every_name_below_another_is_blocked_and_needs_no_lookups() {
    let (rules, states) = plan(
        &installation(json!([dns(), {}])),
        &[("*.example.com", &[443])],
        no_names,
    );
    assert_eq!(rules, json!([]));
    assert_eq!(states[0].0, Blocked);
    assert!(states[0].1.contains("every name below example.com"));
}

#[test]
fn an_edited_resource_opens_nothing() {
    let mut network = restricted(&[("10.0.0.1:443", &[443]), ("10.0.0.2", &[443])]);
    network.destinations[1].name = "\n".into();
    let plan = installation(json!([{}])).plan(Some(&network), no_names);
    assert!(plan.egress.is_empty());
    assert_eq!(plan.destinations.len(), 1);
    assert_eq!(plan.destinations[0].state, Blocked);
}

#[test]
fn an_address_has_one_spelling() {
    let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
    assert_eq!(Range::single(mapped).to_string(), "10.0.0.1/32");
    assert_eq!(
        Range::parse("10.1.2.3/8").unwrap().to_string(),
        "10.0.0.0/8"
    );
    let odd = Span {
        width: 32,
        first: 1,
        last: 2,
    };
    assert_eq!(odd.to_string(), "0.0.0.1-0.0.0.2");
    for all in ["0.0.0.0/0", "::/0"] {
        assert_eq!(Range::parse(all).unwrap().span().to_string(), all);
    }
}

#[test]
fn mistakes_in_the_rules_of_the_installation_are_refused() {
    for rule in [
        json!({"too": []}),
        json!({"to": [{}]}),
        json!({"to": [{"ipBlock": {"cidr": "10.0.0.0/8"}, "podSelector": {}}]}),
        json!({"to": [{"podSelector": {"matchLabel": {"a": "b"}}}]}),
        json!({"to": [{"podSelector": {"matchExpressions": [{"key": "a", "operator": "in"}]}}]}),
        json!({"to": [{"ipBlock": {"cidr": "10.0.0.0"}}]}),
        json!({"to": [{"ipBlock": {"cidr": "10.0.0.0/33"}}]}),
        json!({"to": [{"ipBlock": {"cidr": "10.0.0.0/8", "except": ["11.0.0.0/16"]}}]}),
        json!({"to": [{"ipBlock": {"cidr": "10.0.0.0/8", "except": ["10.0.0.0/8"]}}]}),
        json!({"ports": [{"port": 0}]}),
        json!({"ports": [{"port": 80, "endPort": 79}]}),
        json!({"ports": [{"endPort": 79}]}),
        json!({"ports": [{"port": "80"}]}),
        json!({"ports": [{"port": 80, "protocol": "ICMP"}]}),
    ] {
        let parsed = serde_json::from_value::<Vec<EgressRule>>(json!([rule]));
        assert!(
            parsed.is_err() || Installation::new(parsed.unwrap()).is_err(),
            "{rule}"
        );
    }
}
