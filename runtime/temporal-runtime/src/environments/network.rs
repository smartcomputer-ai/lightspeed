//! Where the programs of an environment may connect to: the settings, and
//! what is known about whether they are enforced.
//!
//! Nothing is enforced here. A change is owed to the provider that runs the
//! machine, which the reconciler tells; a machine that someone connected has
//! no provider, so its settings only say what is meant.

use super::*;

use ::environments::{
    ChangeEnvironmentNetwork, DestinationName, DestinationObservation, DestinationState,
    EnvironmentDestinationDraft, EnvironmentDestinationRecord, EnvironmentNetworkDraft,
    EnvironmentNetworkRecord, EnvironmentNetworkStore, EnvironmentRecord, EnvironmentState,
    EnvironmentStore, NetworkAccess, NetworkHost, NetworkObservation,
};

impl EnvironmentService {
    pub(crate) fn networks(&self) -> EnvironmentNetworks<'_> {
        EnvironmentNetworks {
            environments: self.store.as_ref(),
            networks: self.store.as_ref(),
            signals: &self.signals,
        }
    }
}

/// The networks of one universe's environments, over its stores.
#[derive(Clone, Copy)]
pub(crate) struct EnvironmentNetworks<'a> {
    environments: &'a dyn EnvironmentStore,
    networks: &'a dyn EnvironmentNetworkStore,
    signals: &'a EnvironmentSignals,
}

impl EnvironmentNetworks<'_> {
    /// `environments/network/read`.
    pub(crate) async fn read(
        &self,
        params: EnvironmentNetworkReadParams,
    ) -> Result<EnvironmentNetworkReadResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let network = self
            .networks
            .read_network(&environment_id)
            .await
            .map_err(map_environments_error)?;
        Ok(EnvironmentNetworkReadResponse {
            network: self.view(network).await?,
        })
    }

    /// `environments/network/update`: the access, and destinations to set or
    /// to remove, as one change.
    pub(crate) async fn update(
        &self,
        params: EnvironmentNetworkUpdateParams,
    ) -> Result<EnvironmentNetworkUpdateResponse, AgentApiError> {
        if params.access.is_none()
            && params.destinations.is_empty()
            && params.remove_destinations.is_empty()
        {
            return Err(AgentApiError::invalid_request(
                "name something to change: access, destinations or removeDestinations",
            ));
        }
        let change = ChangeEnvironmentNetwork {
            environment_id: parse_registry_environment_id(params.environment_id)?,
            access: params.access.map(network_access),
            put: destination_drafts(params.destinations)?,
            create_only: params.create_only,
            remove: params
                .remove_destinations
                .into_iter()
                .map(destination_name)
                .collect::<Result<_, _>>()?,
            at_ms: now_ms()?,
        };
        let network = self
            .networks
            .change_network(change)
            .await
            .map_err(map_environments_error)?;
        if network.next_attempt_at_ms.is_some() {
            self.signals.nudge_work();
        }
        Ok(EnvironmentNetworkUpdateResponse {
            network: self.view(network).await?,
        })
    }

    async fn view(
        &self,
        network: EnvironmentNetworkRecord,
    ) -> Result<EnvironmentNetworkView, AgentApiError> {
        let environment = self
            .environments
            .read_environment(&network.environment_id)
            .await
            .map_err(map_environments_error)?;
        Ok(network_view(&environment, &network))
    }
}

/// The network a new environment starts with.
pub(crate) fn network_draft(
    input: EnvironmentNetworkInput,
) -> Result<EnvironmentNetworkDraft, AgentApiError> {
    Ok(EnvironmentNetworkDraft {
        access: network_access(input.access),
        destinations: destination_drafts(input.destinations)?,
    })
}

fn destination_drafts(
    inputs: BTreeMap<String, EnvironmentDestinationInput>,
) -> Result<BTreeMap<DestinationName, EnvironmentDestinationDraft>, AgentApiError> {
    inputs
        .into_iter()
        .map(|(name, input)| {
            let name = destination_name(name)?;
            let host = NetworkHost::new(input.host).map_err(|error| {
                AgentApiError::invalid_request(format!("destination {name}: {error}"))
            })?;
            let draft = EnvironmentDestinationDraft {
                host,
                ports: input.ports,
                description: clean_description(input.description),
                metadata: input.metadata,
            };
            Ok((name, draft))
        })
        .collect()
}

fn destination_name(name: String) -> Result<DestinationName, AgentApiError> {
    DestinationName::new(name)
        .map_err(|error| AgentApiError::invalid_request(format!("invalid destination: {error}")))
}

fn network_access(access: EnvironmentNetworkAccessView) -> NetworkAccess {
    match access {
        EnvironmentNetworkAccessView::Open => NetworkAccess::Open,
        EnvironmentNetworkAccessView::Restricted => NetworkAccess::Restricted,
    }
}

/// The wanted network, with what the provider last reported about it.
pub(crate) fn network_view(
    environment: &EnvironmentRecord,
    network: &EnvironmentNetworkRecord,
) -> EnvironmentNetworkView {
    let enforcement = enforcement(environment, network);
    EnvironmentNetworkView {
        environment_id: network.environment_id.to_string(),
        access: match network.access {
            NetworkAccess::Open => EnvironmentNetworkAccessView::Open,
            NetworkAccess::Restricted => EnvironmentNetworkAccessView::Restricted,
        },
        destinations: network
            .destinations
            .iter()
            .map(|(name, destination)| {
                let (state, message) = match &enforcement {
                    Some(EnvironmentNetworkEnforcementView::Enforced {}) => {
                        reported_destination(name, environment.reported_network())
                    }
                    // What the provider reports is about the rules before.
                    Some(EnvironmentNetworkEnforcementView::Pending { .. }) => {
                        (Some(EnvironmentDestinationStateView::Pending), None)
                    }
                    Some(EnvironmentNetworkEnforcementView::NotEnforced { .. }) | None => {
                        (None, None)
                    }
                };
                destination_view(name, destination, state, message)
            })
            .collect(),
        revision: network.revision,
        enforcement,
    }
}

/// Whether the restriction is in place; `None` for an open network.
fn enforcement(
    environment: &EnvironmentRecord,
    network: &EnvironmentNetworkRecord,
) -> Option<EnvironmentNetworkEnforcementView> {
    use EnvironmentNetworkEnforcementView::{Enforced, NotEnforced, Pending};
    if network.access == NetworkAccess::Open {
        return None;
    }
    let not_enforced = |message: &str| {
        Some(NotEnforced {
            message: message.to_owned(),
        })
    };
    if environment.provisioned().is_none() {
        return not_enforced(
            "someone connected this machine, and an agent on it could undo a rule; the destinations only say what it is meant to reach",
        );
    }
    let reported = environment.reported_network();
    if network.is_applied(reported) {
        return if reported.is_some_and(|reported| reported.access == NetworkAccess::Restricted) {
            Some(Enforced {})
        } else {
            not_enforced("the provider reports the network of this machine as open")
        };
    }
    let message = network.message.as_deref();
    if !matches!(
        environment.state,
        EnvironmentState::Provisioning | EnvironmentState::Open
    ) {
        return not_enforced(message.unwrap_or("this environment is no longer in use"));
    }
    // An older report without anything owed is about to be followed up.
    if network.next_attempt_at_ms.is_some() || (message.is_none() && reported.is_some()) {
        return Some(Pending {
            message: network.message.clone(),
        });
    }
    not_enforced(message.unwrap_or("the provider of this machine cannot restrict its network"))
}

/// A destination of an enforced network, as its provider reports it.
fn reported_destination(
    name: &DestinationName,
    reported: Option<&NetworkObservation>,
) -> (Option<EnvironmentDestinationStateView>, Option<String>) {
    let Some(DestinationObservation { state, message, .. }) = reported
        .into_iter()
        .flat_map(|reported| &reported.destinations)
        .find(|destination| destination.name == *name)
    else {
        return (
            Some(EnvironmentDestinationStateView::Pending),
            Some("the provider has not reported this destination yet".to_owned()),
        );
    };
    let message = message.as_ref().map(ToString::to_string);
    match state {
        DestinationState::Active => (Some(EnvironmentDestinationStateView::Active), message),
        DestinationState::Pending => (Some(EnvironmentDestinationStateView::Pending), message),
        DestinationState::Blocked => (Some(EnvironmentDestinationStateView::Blocked), message),
        // A newer provider's state. It is not active.
        DestinationState::Unknown => (
            Some(EnvironmentDestinationStateView::Blocked),
            Some(message.unwrap_or_else(|| {
                "the provider reports a state that this runtime does not know".to_owned()
            })),
        ),
    }
}

fn destination_view(
    name: &DestinationName,
    destination: &EnvironmentDestinationRecord,
    state: Option<EnvironmentDestinationStateView>,
    message: Option<String>,
) -> EnvironmentDestinationView {
    EnvironmentDestinationView {
        name: name.to_string(),
        host: destination.host.to_string(),
        ports: destination.ports.clone(),
        description: destination.description.clone(),
        metadata: destination.metadata.clone(),
        state,
        message,
        created_at_ms: destination.created_at_ms,
        updated_at_ms: destination.updated_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use ::environments::{
        CreateEnvironment, CreateEnvironmentRegistrationKey, CreateExternalEnvironment,
        CreateRegisteredEnvironment, DaemonBuild, EnvironmentEndpoint, EnvironmentId,
        EnvironmentProviderBindingStore, EnvironmentProviderId, EnvironmentProviderStore,
        EnvironmentProvisionRequestId, EnvironmentRegistrationKeyId,
        EnvironmentRegistrationKeyStore, EnvironmentTemplateId, FailEnvironment,
        InMemoryEnvironmentRegistryStore, ObservedTarget, OpenEnvironment,
        ProviderCredentialChange, PutEnvironmentProvider, PutEnvironmentProviderBinding,
        RecordTargetObservation, RegisteredIdentityMode, RegistrationKeyPolicy,
        ScheduleNetworkAttempt, TargetPhase, mint_registration_key,
    };
    use environment_protocol::{ids::ProviderTargetId, metadata::DescriptiveText};

    use super::*;

    const MACHINE: &str = "machine";

    #[derive(Default)]
    struct Fixture {
        store: InMemoryEnvironmentRegistryStore,
        signals: EnvironmentSignals,
    }

    fn build() -> DaemonBuild {
        DaemonBuild {
            version: None,
            git_sha: None,
            protocol_version: environment_protocol::ENVD_PROTOCOL_VERSION,
            protocol_revision: 0,
            os: None,
        }
    }

    impl Fixture {
        /// An open environment that a provider runs.
        async fn provisioned() -> Self {
            let fixture = Self::default();
            let provider_id = EnvironmentProviderId::new("provider");
            fixture
                .store
                .put_provider(PutEnvironmentProvider {
                    provider_id: provider_id.clone(),
                    display_name: None,
                    controller_endpoint: EnvironmentEndpoint::parse("ws://provider.test/control")
                        .unwrap(),
                    data_route_base: None,
                    credential: ProviderCredentialChange::Keep,
                    updated_at_ms: 1,
                })
                .await
                .unwrap();
            fixture
                .store
                .put_provider_binding(PutEnvironmentProviderBinding {
                    universe_id: fixture.store.universe_id(),
                    provider_id: provider_id.clone(),
                    updated_at_ms: 1,
                })
                .await
                .unwrap();
            fixture
                .store
                .create_environment(CreateEnvironment {
                    request_id: EnvironmentProvisionRequestId::new("request"),
                    environment_id: EnvironmentId::new(MACHINE),
                    provider_id,
                    template_id: EnvironmentTemplateId::new("template"),
                    idle: None,
                    display_name: None,
                    metadata: BTreeMap::new(),
                    variables: BTreeMap::new(),
                    network: None,
                    workspaces: BTreeMap::new(),
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            fixture
                .store
                .open_environment(OpenEnvironment {
                    environment_id: EnvironmentId::new(MACHINE),
                    daemon_build: build(),
                    at_ms: 2,
                })
                .await
                .unwrap();
            fixture
        }

        /// An environment whose daemon someone else started.
        async fn registered() -> Self {
            let fixture = Self::default();
            let key_id = EnvironmentRegistrationKeyId::new("rk");
            let minted = mint_registration_key(
                key_id.clone(),
                RegistrationKeyPolicy {
                    display_name: "fleet".to_owned(),
                    identity_mode: RegisteredIdentityMode::Persistent,
                    max_active_environments: None,
                    ephemeral_disconnect_grace_ms: None,
                    offline_close_after_ms: None,
                    declared_only: false,
                    expires_at_ms: None,
                },
                1,
            )
            .unwrap();
            let secret_hash = minted.secret.secret_hash;
            fixture
                .store
                .create_registration_key(CreateEnvironmentRegistrationKey {
                    secret_hash: secret_hash.clone(),
                    record: minted.record,
                })
                .await
                .unwrap();
            fixture
                .store
                .create_registered_environment(CreateRegisteredEnvironment {
                    registration_key_id: key_id,
                    secret_hash,
                    environment_id: EnvironmentId::new(MACHINE),
                    daemon_public_key: "ab".repeat(32),
                    display_name: None,
                    metadata: BTreeMap::new(),
                    daemon_build: build(),
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            fixture
        }

        async fn external() -> Self {
            let fixture = Self::default();
            fixture
                .store
                .create_external_environment(CreateExternalEnvironment {
                    request_id: EnvironmentProvisionRequestId::new("request"),
                    environment_id: EnvironmentId::new(MACHINE),
                    endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
                    display_name: None,
                    metadata: BTreeMap::new(),
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            fixture
        }

        fn networks(&self) -> EnvironmentNetworks<'_> {
            EnvironmentNetworks {
                environments: &self.store,
                networks: &self.store,
                signals: &self.signals,
            }
        }

        async fn update(
            &self,
            params: EnvironmentNetworkUpdateParams,
        ) -> Result<EnvironmentNetworkView, AgentApiError> {
            self.networks()
                .update(params)
                .await
                .map(|response| response.network)
        }

        async fn restrict(&self) -> EnvironmentNetworkView {
            self.update(EnvironmentNetworkUpdateParams {
                access: Some(EnvironmentNetworkAccessView::Restricted),
                ..update_params(&[])
            })
            .await
            .expect("restrict")
        }

        async fn put(
            &self,
            destinations: &[(&str, &str)],
        ) -> Result<EnvironmentNetworkView, AgentApiError> {
            self.update(update_params(destinations)).await
        }

        async fn read(&self) -> EnvironmentNetworkView {
            self.networks()
                .read(EnvironmentNetworkReadParams {
                    environment_id: MACHINE.to_owned(),
                })
                .await
                .expect("read")
                .network
        }

        async fn report(&self, network: Option<NetworkObservation>, at_ms: i64) {
            self.store
                .record_target_observation(RecordTargetObservation {
                    environment_id: EnvironmentId::new(MACHINE),
                    provider_target_id: Some(ProviderTargetId::new("target").unwrap()),
                    observed: ObservedTarget {
                        phase: TargetPhase::Active,
                        power: None,
                        message: None,
                        mounts: Vec::new(),
                        network,
                        observed_at_ms: at_ms,
                    },
                    public_endpoint: None,
                    ingress_access: None,
                    observed_at_ms: at_ms,
                })
                .await
                .expect("report");
        }

        async fn attempted(&self, next_attempt_at_ms: Option<i64>, message: &str) {
            let environment_id = EnvironmentId::new(MACHINE);
            let revision = self
                .store
                .read_network(&environment_id)
                .await
                .unwrap()
                .revision;
            self.store
                .schedule_network_attempt(ScheduleNetworkAttempt {
                    environment_id,
                    revision,
                    next_attempt_at_ms,
                    attempts: 1,
                    message: Some(message.to_owned()),
                })
                .await
                .unwrap();
        }
    }

    fn update_params(destinations: &[(&str, &str)]) -> EnvironmentNetworkUpdateParams {
        EnvironmentNetworkUpdateParams {
            environment_id: MACHINE.to_owned(),
            access: None,
            destinations: destinations
                .iter()
                .map(|(name, host)| {
                    (
                        (*name).to_owned(),
                        EnvironmentDestinationInput {
                            host: (*host).to_owned(),
                            ports: Vec::new(),
                            description: None,
                            metadata: BTreeMap::new(),
                        },
                    )
                })
                .collect(),
            remove_destinations: Vec::new(),
            create_only: false,
        }
    }

    fn reported(revision: u64, destinations: &[(&str, DestinationState)]) -> NetworkObservation {
        NetworkObservation {
            revision,
            access: NetworkAccess::Restricted,
            destinations: destinations
                .iter()
                .map(|(name, state)| DestinationObservation {
                    name: DestinationName::new(*name).unwrap(),
                    state: *state,
                    message: (*state == DestinationState::Blocked)
                        .then(|| DescriptiveText::new("no rule for a name").unwrap()),
                })
                .collect(),
        }
    }

    fn states(
        view: &EnvironmentNetworkView,
    ) -> Vec<(&str, Option<EnvironmentDestinationStateView>)> {
        view.destinations
            .iter()
            .map(|destination| (destination.name.as_str(), destination.state))
            .collect()
    }

    fn not_enforced(view: &EnvironmentNetworkView) -> &str {
        match &view.enforcement {
            Some(EnvironmentNetworkEnforcementView::NotEnforced { message }) => message,
            other => panic!("expected a network that is not enforced, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_restriction_of_a_connected_machine_is_stored_and_not_enforced() {
        for fixture in [Fixture::registered().await, Fixture::external().await] {
            fixture
                .put(&[("ledger", "10.1.2.3")])
                .await
                .expect("destinations");
            let view = fixture.restrict().await;
            assert_eq!(view.access, EnvironmentNetworkAccessView::Restricted);
            assert!(not_enforced(&view).contains("connected"));
            assert_eq!(states(&view), [("ledger", None)]);
            assert_eq!(fixture.read().await, view);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_open_network_only_lists_what_is_meant() {
        let fixture = Fixture::provisioned().await;
        let untouched = fixture.read().await;
        assert_eq!(untouched.access, EnvironmentNetworkAccessView::Open);
        assert_eq!((untouched.revision, untouched.enforcement), (0, None));
        let view = fixture
            .put(&[("ledger", "10.1.2.3")])
            .await
            .expect("destinations");
        assert_eq!(view.enforcement, None);
        assert_eq!(states(&view), [("ledger", None)]);
        assert_eq!(view.destinations[0].ports, [443]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_change_wakes_the_reconciler_and_is_pending_until_it_is_reported() {
        use EnvironmentDestinationStateView::{Active, Blocked, Pending};
        let fixture = Fixture::provisioned().await;
        fixture
            .put(&[
                ("active", "10.0.0.1"),
                ("blocked", "example.com"),
                ("later", "10.0.0.2"),
                ("omitted", "10.0.0.3"),
            ])
            .await
            .expect("destinations");
        let view = fixture.restrict().await;
        assert_eq!(view.revision, 2);
        assert_eq!(
            view.enforcement,
            Some(EnvironmentNetworkEnforcementView::Pending { message: None })
        );
        assert!(
            states(&view)
                .iter()
                .all(|(_, state)| *state == Some(Pending))
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fixture.signals.work_nudged(),
        )
        .await
        .expect("the reconciler is told");

        fixture
            .attempted(Some(9_000), "provider is unreachable")
            .await;
        assert_eq!(
            fixture.read().await.enforcement,
            Some(EnvironmentNetworkEnforcementView::Pending {
                message: Some("provider is unreachable".to_owned())
            })
        );

        // A report about the rules before says nothing about the new ones.
        fixture
            .report(
                Some(reported(1, &[("active", DestinationState::Active)])),
                10,
            )
            .await;
        assert!(
            states(&fixture.read().await)
                .iter()
                .all(|(_, state)| *state == Some(Pending))
        );

        fixture
            .report(
                Some(reported(
                    2,
                    &[
                        ("active", DestinationState::Active),
                        ("blocked", DestinationState::Blocked),
                        ("later", DestinationState::Unknown),
                    ],
                )),
                20,
            )
            .await;
        let enforced = fixture.read().await;
        assert_eq!(
            enforced.enforcement,
            Some(EnvironmentNetworkEnforcementView::Enforced {})
        );
        assert_eq!(
            states(&enforced),
            [
                ("active", Some(Active)),
                ("blocked", Some(Blocked)),
                // Unknown is never read as active.
                ("later", Some(Blocked)),
                ("omitted", Some(Pending)),
            ]
        );
        assert_eq!(enforced.destinations[0].message, None);
        assert_eq!(
            enforced.destinations[1].message.as_deref(),
            Some("no rule for a name")
        );
        assert!(enforced.destinations[2].message.is_some());

        // The next change is pending again, whatever was reported before.
        let changed = fixture.put(&[("new", "10.0.0.9")]).await.expect("change");
        assert_eq!(
            changed.enforcement,
            Some(EnvironmentNetworkEnforcementView::Pending { message: None })
        );
        // Until its provider turns out not to be able to do it.
        fixture
            .attempted(None, "the template enforces nothing")
            .await;
        let given_up = fixture.read().await;
        assert_eq!(not_enforced(&given_up), "the template enforces nothing");
        assert!(states(&given_up).iter().all(|(_, state)| state.is_none()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_restriction_is_only_enforced_if_the_provider_says_so() {
        let fixture = Fixture::provisioned().await;
        fixture.restrict().await;
        fixture
            .report(
                Some(NetworkObservation {
                    access: NetworkAccess::Open,
                    ..reported(1, &[])
                }),
                10,
            )
            .await;
        assert!(not_enforced(&fixture.read().await).contains("open"));
        // It stops reporting one: nothing is known to be enforced.
        fixture.report(None, 20).await;
        assert!(not_enforced(&fixture.read().await).contains("cannot restrict"));

        // Nobody works on the network of an environment that failed.
        let fixture = Fixture::provisioned().await;
        fixture.restrict().await;
        fixture
            .store
            .fail_environment(FailEnvironment {
                environment_id: EnvironmentId::new(MACHINE),
                message: "disk lost".to_owned(),
                daemon_build: None,
                at_ms: 30,
            })
            .await
            .unwrap();
        not_enforced(&fixture.read().await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_destinations_are_refused_with_the_reason() {
        let fixture = Fixture::provisioned().await;
        for (name, host, reason) in [
            ("wiki", "https://example.com", "scheme"),
            ("wiki", "10.1.2.3/16", "10.1.0.0/16"),
            ("a b", "example.com", "' '"),
            ("", "example.com", "empty"),
        ] {
            let refused = fixture
                .put(&[("good", "10.0.0.1"), (name, host)])
                .await
                .expect_err("malformed");
            assert_eq!(refused.kind, AgentApiErrorKind::InvalidRequest);
            assert!(refused.message.contains(reason), "{}", refused.message);
        }
        let mut port = update_params(&[("wiki", "example.com")]);
        port.destinations.get_mut("wiki").unwrap().ports = vec![0];
        let refused = fixture.update(port).await.expect_err("port 0");
        assert_eq!(refused.kind, AgentApiErrorKind::InvalidRequest);
        assert!(fixture.read().await.destinations.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_update_is_one_change_of_everything_it_names() {
        let fixture = Fixture::provisioned().await;
        let mut create = update_params(&[("ledger", "10.1.2.3"), ("wiki", "10.1.2.4")]);
        create.destinations.get_mut("ledger").unwrap().description =
            Some(" the ledger database ".to_owned());
        create.create_only = true;
        let view = fixture.update(create.clone()).await.expect("create");
        assert_eq!(view.revision, 1);
        assert_eq!(
            view.destinations[0].description.as_deref(),
            Some("the ledger database")
        );
        let conflict = fixture.update(create).await.expect_err("they exist");
        assert_eq!(conflict.kind, AgentApiErrorKind::Conflict);
        assert!(conflict.message.contains("ledger"), "{}", conflict.message);

        let view = fixture
            .update(EnvironmentNetworkUpdateParams {
                access: Some(EnvironmentNetworkAccessView::Restricted),
                remove_destinations: vec!["ledger".to_owned()],
                ..update_params(&[("files", "10.1.2.5")])
            })
            .await
            .expect("update");
        assert_eq!(view.revision, 2, "the provider gets one change");
        assert_eq!(view.access, EnvironmentNetworkAccessView::Restricted);
        let names = |view: &EnvironmentNetworkView| -> Vec<String> {
            view.destinations
                .iter()
                .map(|destination| destination.name.clone())
                .collect()
        };
        assert_eq!(names(&view), ["files", "wiki"]);

        // One bad part, and nothing of the request is applied.
        for (remove, kind) in [
            ("ledger", AgentApiErrorKind::NotFound),
            ("new", AgentApiErrorKind::InvalidRequest),
            ("a b", AgentApiErrorKind::InvalidRequest),
        ] {
            let refused = fixture
                .update(EnvironmentNetworkUpdateParams {
                    access: Some(EnvironmentNetworkAccessView::Open),
                    remove_destinations: vec![remove.to_owned()],
                    ..update_params(&[("new", "10.1.2.6")])
                })
                .await
                .expect_err("refused");
            assert_eq!(refused.kind, kind, "{remove}: {}", refused.message);
        }
        assert_eq!(fixture.read().await, view);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_update_names_an_environment_and_something_to_change() {
        let fixture = Fixture::provisioned().await;
        let nothing = fixture
            .update(EnvironmentNetworkUpdateParams {
                create_only: true,
                ..update_params(&[])
            })
            .await
            .expect_err("nothing to change");
        assert_eq!(nothing.kind, AgentApiErrorKind::InvalidRequest);
        let elsewhere = fixture
            .update(EnvironmentNetworkUpdateParams {
                environment_id: "elsewhere".to_owned(),
                ..update_params(&[("wiki", "10.1.2.4")])
            })
            .await
            .expect_err("no such environment");
        assert_eq!(elsewhere.kind, AgentApiErrorKind::NotFound);
        let unknown = fixture
            .networks()
            .read(EnvironmentNetworkReadParams {
                environment_id: "elsewhere".to_owned(),
            })
            .await
            .expect_err("no such environment");
        assert_eq!(unknown.kind, AgentApiErrorKind::NotFound);
    }
}
