//! The variables of a new server process.

use std::collections::BTreeMap;

use environment_protocol::bytes::SecretString;

use crate::{config::ServerLaunch, exec::same_env_name};

/// What a launch adds to the daemon's scrubbed environment.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ServerVariables {
    pub plain: BTreeMap<String, String>,
    /// Secrets, and the paths of secret files.
    pub secret: BTreeMap<String, SecretString>,
    /// Never set, not even if the daemon has them.
    pub unset: Vec<String>,
}

impl ServerVariables {
    /// The definition's own `env` is the base, and what the request delivers
    /// goes over it. A name in `envFrom` belongs to the definition: it holds
    /// what was delivered under the other name, or nothing. Otherwise a server
    /// whose own account is missing would quietly use another one.
    pub fn new(
        definition: &ServerLaunch,
        env: &BTreeMap<String, String>,
        secrets: &BTreeMap<String, SecretString>,
    ) -> Self {
        let mut variables = Self {
            plain: definition.env.clone(),
            secret: BTreeMap::new(),
            unset: Vec::new(),
        };
        for (name, value) in env {
            variables.clear(name);
            variables.plain.insert(name.clone(), value.clone());
        }
        for (name, value) in secrets {
            variables.clear(name);
            variables.secret.insert(name.clone(), value.clone());
        }
        for (name, source) in &definition.env_from {
            variables.clear(name);
            if let Some(value) = find(secrets, source) {
                variables.secret.insert(name.clone(), value.clone());
            } else if let Some(value) = find(env, source) {
                variables.plain.insert(name.clone(), value.clone());
            } else {
                variables.unset.push(name.clone());
            }
        }
        variables
    }

    fn clear(&mut self, name: &str) {
        self.plain.retain(|other, _| !same_env_name(other, name));
        self.secret.retain(|other, _| !same_env_name(other, name));
    }
}

fn find<'a, T>(values: &'a BTreeMap<String, T>, name: &str) -> Option<&'a T> {
    values
        .iter()
        .find_map(|(other, value)| same_env_name(other, name).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map<T: From<&'static str>>(entries: &[(&str, &'static str)]) -> BTreeMap<String, T> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), T::from(value)))
            .collect()
    }

    fn definition(env: &[(&str, &'static str)], env_from: &[(&str, &'static str)]) -> ServerLaunch {
        ServerLaunch {
            argv: vec!["agent".to_owned()],
            env: map(env),
            env_from: map(env_from),
        }
    }

    #[test]
    fn the_request_goes_over_the_definition() {
        let variables = ServerVariables::new(
            &definition(&[("A", "own"), ("B", "own"), ("C", "own")], &[]),
            &map(&[("B", "requested"), ("D", "requested")]),
            &map(&[("C", "secret")]),
        );
        assert_eq!(
            variables.plain,
            map(&[("A", "own"), ("B", "requested"), ("D", "requested")])
        );
        assert_eq!(variables.secret, map(&[("C", "secret")]));
        assert!(variables.unset.is_empty());
    }

    #[test]
    fn two_agents_read_two_accounts_under_one_name() {
        let env = map(&[("REGION", "eu")]);
        let secrets = map(&[("TOKEN", "machine"), ("TOKEN_A", "a"), ("TOKEN_B", "b")]);
        for (source, value) in [("TOKEN_A", "a"), ("TOKEN_B", "b")] {
            let variables = ServerVariables::new(
                &definition(&[], &[("TOKEN", source), ("PLACE", "REGION")]),
                &env,
                &secrets,
            );
            assert_eq!(variables.secret["TOKEN"].expose(), value);
            assert_eq!(variables.plain["PLACE"], "eu");
        }
    }

    #[test]
    fn a_missing_account_is_not_replaced_by_another_one() {
        let variables = ServerVariables::new(
            &definition(&[], &[("TOKEN", "TOKEN_A")]),
            &BTreeMap::new(),
            &map(&[("TOKEN", "machine")]),
        );
        assert!(variables.secret.is_empty());
        assert_eq!(variables.unset, ["TOKEN"]);
    }

    #[test]
    fn two_names_can_swap_their_values() {
        let variables = ServerVariables::new(
            &definition(&[], &[("A", "B"), ("B", "A")]),
            &map(&[("A", "1")]),
            &map(&[("B", "2")]),
        );
        assert_eq!(variables.secret, map(&[("A", "2")]));
        assert_eq!(variables.plain, map(&[("B", "1")]));
    }
}
