use std::collections::BTreeMap;

use environment_protocol::{
    ids::ProviderTargetId,
    metadata::{DescriptiveText, MAX_METADATA_ENTRIES},
};
use uuid::Uuid;

use super::*;

const PROVIDER: &str = "incus-local";

fn endpoint(value: &str) -> EnvironmentEndpoint {
    EnvironmentEndpoint::parse(value).expect("endpoint")
}

fn target(value: &str) -> ProviderTargetId {
    ProviderTargetId::new(value).expect("target id")
}

fn provider() -> PutEnvironmentProvider {
    PutEnvironmentProvider {
        provider_id: EnvironmentProviderId::new(PROVIDER),
        display_name: Some("Local Incus".to_owned()),
        controller_endpoint: endpoint("ws://127.0.0.1:19090/control"),
        data_route_base: None,
        credential: ProviderCredentialChange::Set(SecretValue::new("provider-secret")),
        // Bindings decide, so the tests exercise them.
        updated_at_ms: 1_000,
    }
}

fn binding(universe_id: Uuid, at: i64) -> PutEnvironmentProviderBinding {
    PutEnvironmentProviderBinding {
        universe_id,
        provider_id: EnvironmentProviderId::new(PROVIDER),
        updated_at_ms: at,
    }
}

fn create(request: &str, environment: &str, at: i64) -> CreateEnvironment {
    CreateEnvironment {
        request_id: EnvironmentProvisionRequestId::new(request),
        environment_id: EnvironmentId::new(environment),
        provider_id: EnvironmentProviderId::new(PROVIDER),
        template_id: EnvironmentTemplateId::new("rust-v1"),
        idle: None,
        display_name: None,
        metadata: BTreeMap::new(),
        variables: BTreeMap::new(),
        network: None,
        workspaces: BTreeMap::new(),
        created_at_ms: at,
    }
}

fn external(request: &str, environment: &str, at: i64) -> CreateExternalEnvironment {
    CreateExternalEnvironment {
        request_id: EnvironmentProvisionRequestId::new(request),
        environment_id: EnvironmentId::new(environment),
        endpoint: endpoint("ws://envd.example:9000"),
        display_name: None,
        metadata: BTreeMap::new(),
        created_at_ms: at,
    }
}

fn build(version: &str) -> DaemonBuild {
    DaemonBuild {
        version: Some(version.to_owned()),
        git_sha: Some("aaaa".to_owned()),
        protocol_version: 4,
        protocol_revision: 0,
        os: None,
    }
}

fn observed(phase: TargetPhase, power: Option<PowerState>, at: i64) -> ObservedTarget {
    ObservedTarget {
        phase,
        power,
        message: None,
        mounts: Vec::new(),
        network: None,
        observed_at_ms: at,
    }
}

fn observation(
    environment_id: &EnvironmentId,
    target_id: Option<&str>,
    target: ObservedTarget,
) -> RecordTargetObservation {
    RecordTargetObservation {
        environment_id: environment_id.clone(),
        provider_target_id: target_id.map(self::target),
        observed_at_ms: target.observed_at_ms,
        observed: target,
        public_endpoint: None,
        ingress_access: None,
    }
}

async fn store() -> (Uuid, InMemoryEnvironmentRegistryStore) {
    let universe_id = Uuid::new_v4();
    let store = InMemoryEnvironmentRegistryStore::for_universe(universe_id);
    store.put_provider(provider()).await.expect("provider");
    store
        .put_provider_binding(binding(universe_id, 1_000))
        .await
        .expect("binding");
    (universe_id, store)
}

async fn open_provisioned(
    store: &InMemoryEnvironmentRegistryStore,
    environment: &str,
) -> EnvironmentRecord {
    let created = store
        .create_environment(create(&format!("req-{environment}"), environment, 2_000))
        .await
        .expect("create");
    store
        .record_target_observation(observation(
            &created.environment_id,
            Some(&format!("target-{environment}")),
            observed(TargetPhase::Active, Some(PowerState::Running), 2_100),
        ))
        .await
        .expect("observe");
    store
        .open_environment(OpenEnvironment {
            environment_id: created.environment_id,
            daemon_build: build("0.5.0"),
            at_ms: 2_200,
        })
        .await
        .expect("open")
}

// --- providers and bindings --------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn provider_credentials_are_optional_and_follow_the_change() {
    let store = InMemoryEnvironmentRegistryStore::new();
    let provider_id = EnvironmentProviderId::new(PROVIDER);
    let mut bare = provider();
    bare.credential = ProviderCredentialChange::Keep;
    let created = store
        .put_provider(bare.clone())
        .await
        .expect("no credential");
    assert!(!created.has_credential);
    assert_eq!(
        store
            .read_provider_credential(&provider_id)
            .await
            .expect("read"),
        None
    );

    let mut unprintable = provider();
    unprintable.credential = ProviderCredentialChange::Set(SecretValue::new("two words"));
    assert!(matches!(
        store.put_provider(unprintable).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));

    let set = store.put_provider(provider()).await.expect("set");
    assert!(set.has_credential);
    assert_eq!(set.created_at_ms, 1_000);
    bare.updated_at_ms = 2_000;
    let kept = store.put_provider(bare).await.expect("keep");
    assert!(kept.has_credential);
    assert_eq!(
        store
            .read_provider_credential(&provider_id)
            .await
            .expect("read")
            .expect("stored")
            .expose(),
        "provider-secret"
    );

    let mut clear = provider();
    clear.credential = ProviderCredentialChange::Clear;
    clear.updated_at_ms = 3_000;
    let cleared = store.put_provider(clear).await.expect("clear");
    assert!(!cleared.has_credential);
    assert_eq!(
        store
            .read_provider_credential(&provider_id)
            .await
            .expect("read"),
        None
    );
    assert!(matches!(
        store
            .read_provider_credential(&EnvironmentProviderId::new("missing"))
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
    let debug = format!("{:?}", provider());
    assert!(!debug.contains("provider-secret"));
}

#[tokio::test(flavor = "current_thread")]
async fn replacing_bindings_is_atomic_idempotent_and_scoped_to_one_universe() {
    let (universe, store) = store().await;
    let other = Uuid::new_v4();
    let original = store
        .put_provider_binding(binding(other, 1000))
        .await
        .unwrap();
    let first = EnvironmentProviderId::new(PROVIDER);
    let next = EnvironmentProviderId::new("other");
    store
        .put_provider(PutEnvironmentProvider {
            provider_id: next.clone(),
            ..provider()
        })
        .await
        .unwrap();
    let ids = BTreeSet::from([first.clone(), next.clone()]);
    let both = store
        .replace_provider_bindings(universe, ids.clone(), 2000)
        .await
        .unwrap();
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].created_at_ms, 1000);
    assert_eq!(
        store
            .replace_provider_bindings(universe, ids, 3000)
            .await
            .unwrap(),
        both
    );
    assert!(matches!(
        store
            .replace_provider_bindings(
                universe,
                BTreeSet::from([next.clone(), EnvironmentProviderId::new("unknown")]),
                4000
            )
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
    assert_eq!(store.list_provider_bindings(universe).await.unwrap(), both);
    assert_eq!(
        store
            .replace_provider_bindings(universe, BTreeSet::from([next]), 5000)
            .await
            .unwrap(),
        both[1..]
    );
    assert!(
        store
            .replace_provider_bindings(universe, BTreeSet::new(), 6000)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.list_provider_bindings(other).await.unwrap(),
        vec![original]
    );
}

#[test]
fn data_route_base_is_configured_or_derived_and_never_downgrades() {
    let derived = provider().into_record(None).expect("derived");
    assert_eq!(
        derived.effective_data_route_base().expect("base").as_str(),
        "ws://127.0.0.1:19090/routes"
    );

    let mut configured = provider();
    configured.data_route_base = Some(DataRouteBase::new("ws://relay.example:7000/data").unwrap());
    let configured = configured.into_record(None).expect("configured");
    assert_eq!(
        configured
            .effective_data_route_base()
            .expect("base")
            .as_str(),
        "ws://relay.example:7000/data"
    );

    let mut downgrade = provider();
    downgrade.controller_endpoint = endpoint("wss://incus.example.com/control");
    downgrade.data_route_base = Some(DataRouteBase::new("ws://incus.example.com/routes").unwrap());
    assert!(matches!(
        downgrade.into_record(None),
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));

    let mut unix = provider();
    unix.controller_endpoint = endpoint("unix:///run/incus-provider.sock");
    assert!(matches!(
        unix.clone().into_record(None),
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    unix.data_route_base = Some(DataRouteBase::new("ws://127.0.0.1:19091/routes").unwrap());
    unix.into_record(None).expect("unix with a configured base");
}

#[tokio::test(flavor = "current_thread")]
async fn bindings_are_one_per_provider_and_guard_deletes() {
    let (universe_id, store) = store().await;
    let provider_id = EnvironmentProviderId::new(PROVIDER);
    let replaced = store
        .put_provider_binding(binding(universe_id, 1_500))
        .await
        .expect("replace");
    assert_eq!(replaced.created_at_ms, 1_000);
    assert_eq!(
        store
            .list_provider_bindings(universe_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        store
            .put_provider_binding(PutEnvironmentProviderBinding {
                provider_id: EnvironmentProviderId::new("missing"),
                ..binding(universe_id, 1_600)
            })
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));

    // Unbinding prevents new creates.
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .expect("unbind");
    assert!(matches!(
        store
            .create_environment(create("r-1", "env-1", 2_000))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    store
        .put_provider_binding(binding(universe_id, 1_700))
        .await
        .expect("bind");
    let environment = store
        .create_environment(create("r-1", "env-1", 2_000))
        .await
        .expect("create");

    // Live environments guard the provider, not the binding: unbinding
    // cuts the universe off.
    assert!(matches!(
        store.delete_provider(&provider_id).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .expect("unbind with an open environment");
    store
        .put_provider_binding(binding(universe_id, 1_800))
        .await
        .expect("bind again");
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: environment.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 3_000,
        })
        .await
        .expect("begin close");
    store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: environment.environment_id,
            at_ms: 3_100,
        })
        .await
        .expect("close");
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .expect("delete binding");
    assert!(matches!(
        store
            .create_environment(create("r-2", "env-2", 4_000))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    store
        .delete_provider(&provider_id)
        .await
        .expect("delete provider");
}

// --- creates -----------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn request_ids_are_idempotent_only_for_identical_inputs() {
    let (_, store) = store().await;
    let first = store
        .create_environment(create("request-1", "environment-1", 2_000))
        .await
        .expect("first");
    assert_eq!(first.state, EnvironmentState::Provisioning);
    let source = first.provisioned().expect("provisioned");
    assert_eq!(source.next_attempt_at_ms, Some(2_000));
    assert_eq!(source.attempts, 0);

    // A retry with a fresh environment id and time converges.
    let retry = store
        .create_environment(create("request-1", "other-environment", 3_000))
        .await
        .expect("retry");
    assert_eq!(retry, first);

    let mut changed = create("request-1", "other-environment", 3_000);
    changed.idle = Some(IdlePolicy {
        pause_after_ms: Some(60_000),
        ..IdlePolicy::default()
    });
    assert!(matches!(
        store.create_environment(changed).await,
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));
    // Another kind cannot claim the same request id.
    assert!(matches!(
        store
            .create_external_environment(external("request-1", "ext", 3_000))
            .await,
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));
    assert!(matches!(
        store
            .create_environment(create("request-2", "environment-1", 3_000))
            .await,
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));

    let external_row = store
        .create_external_environment(external("ext-1", "ext-env", 4_000))
        .await
        .expect("external");
    assert_eq!(external_row.state, EnvironmentState::Open);
    assert_eq!(
        store
            .create_external_environment(external("ext-1", "ext-env-2", 5_000))
            .await
            .expect("external retry"),
        external_row
    );
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_idle_overrides_are_refused() {
    let (_, store) = store().await;
    let mut request = create("request-1", "environment-1", 2_000);
    request.idle = Some(IdlePolicy {
        pause_after_ms: Some(30),
        stop_after_ms: Some(10),
        ..IdlePolicy::default()
    });
    assert!(matches!(
        store.create_environment(request).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn external_environment_persists_its_endpoint() {
    let store = InMemoryEnvironmentRegistryStore::new();
    let environment = store
        .create_external_environment(CreateExternalEnvironment {
            endpoint: endpoint("unix:///run/lightspeed/envd.sock"),
            ..external("external-request", "external-environment", 1_000)
        })
        .await
        .expect("create external environment");
    let EnvironmentSource::External { endpoint } = &environment.source else {
        panic!("external source")
    };
    assert_eq!(endpoint.as_str(), "unix:///run/lightspeed/envd.sock");
    assert_eq!(
        environment.display_status(),
        EnvironmentDisplayStatus::Ready
    );
    assert_eq!(environment.use_gate(1_000), EnvironmentUse::Use);
}

// --- provisioned lifecycle ---------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn provisioning_opens_after_the_handshake_and_records_the_build() {
    let (_, store) = store().await;
    let created = store
        .create_environment(create("request-1", "environment-1", 2_000))
        .await
        .expect("create");
    let scheduled = store
        .schedule_environment_attempt(ScheduleEnvironmentAttempt {
            environment_id: created.environment_id.clone(),
            expected_state: EnvironmentState::Provisioning,
            next_attempt_at_ms: 4_000,
            attempts: 1,
            state_message: Some(format!("connect failed\u{7}{}", "x".repeat(2_000))),
            at_ms: 2_000,
        })
        .await
        .expect("schedule");
    let message = scheduled.state_message.as_deref().expect("message");
    assert!(message.len() <= STATE_MESSAGE_MAX_BYTES);
    assert!(!message.contains('\u{7}'));
    assert_eq!(
        scheduled.provisioned().unwrap().next_attempt_at_ms,
        Some(4_000)
    );

    let opened = open_provisioned(&store, "environment-2").await;
    assert_eq!(opened.state, EnvironmentState::Open);
    assert_eq!(opened.state_message, None);
    assert_eq!(opened.state_changed_at_ms, 2_200);
    assert_eq!(opened.daemon_build, Some(build("0.5.0")));
    let source = opened.provisioned().unwrap();
    assert_eq!(source.next_attempt_at_ms, None);
    assert_eq!(
        source.provider_target_id,
        Some(target("target-environment-2"))
    );

    // Opening twice, or scheduling an open row, is skipped.
    let again = store
        .open_environment(OpenEnvironment {
            environment_id: opened.environment_id.clone(),
            daemon_build: build("9.9.9"),
            at_ms: 3_000,
        })
        .await
        .expect("skipped");
    assert_eq!(again, opened);
    let unscheduled = store
        .schedule_environment_attempt(ScheduleEnvironmentAttempt {
            environment_id: opened.environment_id.clone(),
            expected_state: EnvironmentState::Provisioning,
            next_attempt_at_ms: 5_000,
            attempts: 2,
            state_message: None,
            at_ms: 3_000,
        })
        .await
        .expect("skipped");
    assert_eq!(unscheduled, opened);
}

#[tokio::test(flavor = "current_thread")]
async fn work_lists_due_rows_earliest_first() {
    let (_, store) = store().await;
    for (request, environment, at) in [("r-a", "env-a", 3_000), ("r-b", "env-b", 1_500)] {
        store
            .create_environment(create(request, environment, at))
            .await
            .expect("create");
    }
    store
        .schedule_environment_attempt(ScheduleEnvironmentAttempt {
            environment_id: EnvironmentId::new("env-a"),
            expected_state: EnvironmentState::Provisioning,
            next_attempt_at_ms: 2_500,
            attempts: 1,
            state_message: None,
            at_ms: 3_000,
        })
        .await
        .expect("schedule");
    let open = open_provisioned(&store, "env-open").await;

    let due = store.list_environment_work(2_600, 10).await.expect("work");
    let ids: Vec<&str> = due
        .iter()
        .map(|record| record.environment_id.as_str())
        .collect();
    assert_eq!(ids, ["env-b", "env-a"]);
    assert_eq!(
        store.list_environment_work(2_600, 1).await.unwrap().len(),
        1
    );
    assert!(
        store
            .list_environment_work(1_000, 10)
            .await
            .unwrap()
            .is_empty()
    );

    let open_rows = store.list_open_provisioned_environments().await.unwrap();
    assert_eq!(open_rows.len(), 1);
    assert_eq!(open_rows[0].environment_id, open.environment_id);
}

#[tokio::test(flavor = "current_thread")]
async fn failing_applies_to_provisioning_and_open_rows_only() {
    let (_, store) = store().await;
    let created = store
        .create_environment(create("request-1", "environment-1", 2_000))
        .await
        .expect("create");
    let failed = store
        .fail_environment(FailEnvironment {
            environment_id: created.environment_id.clone(),
            message: "protocol mismatch: local 4, remote 3".to_owned(),
            daemon_build: Some(DaemonBuild {
                version: None,
                git_sha: None,
                protocol_version: 3,
                protocol_revision: 0,
                os: None,
            }),
            at_ms: 3_000,
        })
        .await
        .expect("fail");
    assert_eq!(failed.state, EnvironmentState::Failed);
    assert_eq!(failed.provisioned().unwrap().next_attempt_at_ms, None);
    assert_eq!(failed.daemon_build.as_ref().unwrap().protocol_version, 3);
    assert_eq!(
        failed.use_gate(3_000),
        EnvironmentUse::Gone {
            reason: EnvironmentGoneReason::Failed,
            message: Some("protocol mismatch: local 4, remote 3".to_owned()),
        }
    );
    // A failed row cannot fail again; it can close.
    let again = store
        .fail_environment(FailEnvironment {
            environment_id: created.environment_id.clone(),
            message: "other".to_owned(),
            daemon_build: None,
            at_ms: 3_500,
        })
        .await
        .expect("skipped");
    assert_eq!(again, failed);
    let closing = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: created.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 4_000,
        })
        .await
        .expect("close failed row");
    assert_eq!(closing.state, EnvironmentState::Closing);
    assert_eq!(closing.state_message, None);

    let external_row = store
        .create_external_environment(external("ext", "ext-env", 2_000))
        .await
        .expect("external");
    assert!(matches!(
        store
            .fail_environment(FailEnvironment {
                environment_id: external_row.environment_id,
                message: "x".to_owned(),
                daemon_build: None,
                at_ms: 3_000,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn a_close_wins_over_work_that_was_in_flight() {
    let (_, store) = store().await;
    let created = store
        .create_environment(create("request-1", "environment-1", 2_000))
        .await
        .expect("create");
    let closing = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: created.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 2_500,
        })
        .await
        .expect("begin close");
    assert_eq!(closing.state, EnvironmentState::Closing);
    assert_eq!(
        closing.close_reason,
        Some(EnvironmentCloseReason::Requested)
    );
    assert_eq!(
        closing.provisioned().unwrap().next_attempt_at_ms,
        Some(2_500)
    );

    // The create that was in flight answers: the target id is recorded so
    // the close can address it, but the row stays closing.
    let observed = store
        .record_target_observation(observation(
            &created.environment_id,
            Some("ls-3f2a"),
            observed(TargetPhase::Active, Some(PowerState::Running), 3_000),
        ))
        .await
        .expect("observe");
    assert_eq!(observed.state, EnvironmentState::Closing);
    assert_eq!(
        observed.provisioned().unwrap().provider_target_id,
        Some(target("ls-3f2a"))
    );
    for skipped in [
        store
            .open_environment(OpenEnvironment {
                environment_id: created.environment_id.clone(),
                daemon_build: build("0.5.0"),
                at_ms: 3_100,
            })
            .await
            .expect("open skipped"),
        store
            .fail_environment(FailEnvironment {
                environment_id: created.environment_id.clone(),
                message: "late".to_owned(),
                daemon_build: None,
                at_ms: 3_200,
            })
            .await
            .expect("fail skipped"),
        store
            .begin_close_environment(BeginCloseEnvironment {
                environment_id: created.environment_id.clone(),
                reason: EnvironmentCloseReason::KeyRevoked,
                at_ms: 3_300,
            })
            .await
            .expect("close skipped"),
    ] {
        assert_eq!(skipped.state, EnvironmentState::Closing);
        assert_eq!(
            skipped.close_reason,
            Some(EnvironmentCloseReason::Requested)
        );
    }

    // The provision step that read the row while provisioning reschedules
    // it: skipped, so the close keeps its own schedule and message.
    let rescheduled = store
        .schedule_environment_attempt(ScheduleEnvironmentAttempt {
            environment_id: created.environment_id.clone(),
            expected_state: EnvironmentState::Provisioning,
            next_attempt_at_ms: 300_000,
            attempts: 3,
            state_message: Some("waiting for the provider".to_owned()),
            at_ms: 3_400,
        })
        .await
        .expect("schedule skipped");
    assert_eq!(rescheduled.state, EnvironmentState::Closing);
    assert_eq!(rescheduled.state_message, None);
    let source = rescheduled.provisioned().unwrap();
    assert_eq!(source.next_attempt_at_ms, Some(2_500));
    assert_eq!(source.attempts, 0);
    // The close step's own reschedule still applies.
    let close_retry = store
        .schedule_environment_attempt(ScheduleEnvironmentAttempt {
            environment_id: created.environment_id.clone(),
            expected_state: EnvironmentState::Closing,
            next_attempt_at_ms: 3_600,
            attempts: 1,
            state_message: None,
            at_ms: 3_500,
        })
        .await
        .expect("schedule close retry");
    assert_eq!(
        close_retry.provisioned().unwrap().next_attempt_at_ms,
        Some(3_600)
    );

    let closed = store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: created.environment_id.clone(),
            at_ms: 4_000,
        })
        .await
        .expect("finish");
    assert_eq!(closed.state, EnvironmentState::Closed);
    assert_eq!(closed.closed_at_ms, Some(4_000));
    assert_eq!(closed.close_reason, Some(EnvironmentCloseReason::Requested));
    assert_eq!(closed.provisioned().unwrap().next_attempt_at_ms, None);
    let finished_again = store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: created.environment_id,
            at_ms: 5_000,
        })
        .await
        .expect("skipped");
    assert_eq!(finished_again, closed);
}

#[tokio::test(flavor = "current_thread")]
async fn observations_keep_the_target_id_and_never_go_back_in_time() {
    let (_, store) = store().await;
    let created = store
        .create_environment(create("request-1", "environment-1", 2_000))
        .await
        .expect("create");
    let pending = store
        .record_target_observation(observation(
            &created.environment_id,
            None,
            observed(TargetPhase::Provisioning, None, 2_500),
        ))
        .await
        .expect("no id yet");
    assert_eq!(pending.provisioned().unwrap().provider_target_id, None);

    // Natural provider ids are opaque: slashes and colons are fine.
    let natural = "arn:aws:ec2:eu-west-1:123456789012:instance/i-0abc";
    store
        .record_target_observation(observation(
            &created.environment_id,
            Some(natural),
            observed(TargetPhase::Active, Some(PowerState::Running), 3_000),
        ))
        .await
        .expect("id assigned");
    let stale = store
        .record_target_observation(RecordTargetObservation {
            public_endpoint: Some("https://stale.example".to_owned()),
            ingress_access: Some(IngressAccess::Universe),
            ..observation(
                &created.environment_id,
                None,
                observed(TargetPhase::Provisioning, None, 2_800),
            )
        })
        .await
        .expect("stale");
    let source = stale.provisioned().unwrap();
    assert_eq!(source.provider_target_id, Some(target(natural)));
    assert_eq!(source.observed.as_ref().unwrap().phase, TargetPhase::Active);
    assert_eq!(source.public_endpoint, None);
    assert_eq!(source.ingress_access, None);
    assert_eq!(stale.state, EnvironmentState::Provisioning);

    assert!(matches!(
        store
            .record_target_observation(observation(
                &created.environment_id,
                Some("another-target"),
                observed(TargetPhase::Active, None, 4_000),
            ))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    // Power without the active phase is not a valid observation.
    assert!(matches!(
        store
            .record_target_observation(observation(
                &created.environment_id,
                None,
                observed(TargetPhase::Unknown, Some(PowerState::Paused), 4_000),
            ))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    // Another live row of the provider cannot claim the same target.
    let other = store
        .create_environment(create("request-2", "environment-2", 2_000))
        .await
        .expect("other");
    assert!(matches!(
        store
            .record_target_observation(observation(
                &other.environment_id,
                Some(natural),
                observed(TargetPhase::Active, None, 4_000),
            ))
            .await,
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn the_provider_ending_a_target_closes_open_and_failed_rows() {
    let (_, store) = store().await;
    let open = open_provisioned(&store, "env-open").await;
    let ended = store
        .end_provisioned_environment(EndProvisionedEnvironment {
            environment_id: open.environment_id.clone(),
            at_ms: 5_000,
        })
        .await
        .expect("end");
    assert_eq!(ended.state, EnvironmentState::Closed);
    assert_eq!(
        ended.close_reason,
        Some(EnvironmentCloseReason::ProviderEnded)
    );
    assert_eq!(ended.closed_at_ms, Some(5_000));

    let provisioning = store
        .create_environment(create("r-p", "env-p", 2_000))
        .await
        .expect("create");
    let skipped = store
        .end_provisioned_environment(EndProvisionedEnvironment {
            environment_id: provisioning.environment_id.clone(),
            at_ms: 5_000,
        })
        .await
        .expect("skipped");
    assert_eq!(skipped, provisioning);
}

#[tokio::test(flavor = "current_thread")]
async fn a_closed_environment_keeps_no_public_endpoint() {
    let (_, store) = store().await;
    let with_endpoint =
        |environment_id: &EnvironmentId, target: ObservedTarget| RecordTargetObservation {
            public_endpoint: Some("https://env.example.test".to_owned()),
            ingress_access: Some(IngressAccess::Universe),
            ..observation(environment_id, None, target)
        };

    // The provider ending the target clears the endpoint.
    let open = open_provisioned(&store, "env-ended").await;
    let exposed = store
        .record_target_observation(with_endpoint(
            &open.environment_id,
            observed(TargetPhase::Active, Some(PowerState::Running), 4_000),
        ))
        .await
        .expect("observe");
    assert_eq!(
        exposed.provisioned().unwrap().public_endpoint.as_deref(),
        Some("https://env.example.test")
    );
    assert_eq!(
        exposed.provisioned().unwrap().ingress_access,
        Some(IngressAccess::Universe)
    );
    let ended = store
        .end_provisioned_environment(EndProvisionedEnvironment {
            environment_id: open.environment_id.clone(),
            at_ms: 5_000,
        })
        .await
        .expect("end");
    assert_eq!(ended.provisioned().unwrap().public_endpoint, None);
    assert_eq!(ended.provisioned().unwrap().ingress_access, None);
    // A late observation does not bring it back.
    let late = store
        .record_target_observation(with_endpoint(
            &open.environment_id,
            observed(TargetPhase::Closed, None, 6_000),
        ))
        .await
        .expect("late observation");
    assert_eq!(late.state, EnvironmentState::Closed);
    assert_eq!(late.provisioned().unwrap().public_endpoint, None);

    // So does finishing a requested close; closing keeps it until then.
    let created = store
        .create_environment(create("r-close", "env-close", 2_000))
        .await
        .expect("create");
    store
        .record_target_observation(RecordTargetObservation {
            provider_target_id: Some(target("ls-close")),
            ..with_endpoint(
                &created.environment_id,
                observed(TargetPhase::Active, Some(PowerState::Running), 3_000),
            )
        })
        .await
        .expect("observe");
    let closing = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: created.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 3_500,
        })
        .await
        .expect("begin close");
    assert!(closing.provisioned().unwrap().public_endpoint.is_some());
    let closed = store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: created.environment_id,
            at_ms: 4_000,
        })
        .await
        .expect("finish");
    assert_eq!(closed.provisioned().unwrap().public_endpoint, None);
}

// --- display status and the use gate ----------------------------------------

#[test]
fn display_status_refines_open_rows_by_observation() {
    let mut record = create("r", "e", 1_000).record().expect("record");
    assert_eq!(
        record.display_status(),
        EnvironmentDisplayStatus::Provisioning
    );
    record.state = EnvironmentState::Open;
    if let EnvironmentSource::Provisioned(source) = &mut record.source {
        source.next_attempt_at_ms = None;
    }
    assert_eq!(record.display_status(), EnvironmentDisplayStatus::Ready);
    for (phase, power, status) in [
        (TargetPhase::Active, None, EnvironmentDisplayStatus::Ready),
        (
            TargetPhase::Active,
            Some(PowerState::Running),
            EnvironmentDisplayStatus::Ready,
        ),
        (
            TargetPhase::Active,
            Some(PowerState::Paused),
            EnvironmentDisplayStatus::Paused,
        ),
        (
            TargetPhase::Active,
            Some(PowerState::Suspended),
            EnvironmentDisplayStatus::Suspended,
        ),
        (
            TargetPhase::Active,
            Some(PowerState::Stopped),
            EnvironmentDisplayStatus::Stopped,
        ),
        (
            TargetPhase::Provisioning,
            None,
            EnvironmentDisplayStatus::Provisioning,
        ),
        (
            TargetPhase::Closing,
            None,
            EnvironmentDisplayStatus::Closing,
        ),
        (
            TargetPhase::Unknown,
            None,
            EnvironmentDisplayStatus::Unknown,
        ),
        (TargetPhase::Failed, None, EnvironmentDisplayStatus::Unknown),
        (TargetPhase::Closed, None, EnvironmentDisplayStatus::Unknown),
    ] {
        if let EnvironmentSource::Provisioned(source) = &mut record.source {
            source.observed = Some(observed(phase, power, 1_500));
        }
        record.validate().expect("valid");
        assert_eq!(record.display_status(), status, "{phase:?} {power:?}");
        // An observation never blocks use: the dial decides.
        assert_eq!(record.use_gate(2_000), EnvironmentUse::Use);
    }
    for (state, status) in [
        (EnvironmentState::Closing, EnvironmentDisplayStatus::Closing),
        (EnvironmentState::Closed, EnvironmentDisplayStatus::Closed),
        (EnvironmentState::Failed, EnvironmentDisplayStatus::Failed),
    ] {
        record.state = state;
        assert_eq!(record.display_status(), status);
    }
}

#[test]
fn the_use_gate_covers_every_state() {
    let provisioning = create("r", "e", 1_000).record().expect("record");
    assert_eq!(
        provisioning.use_gate(1_000),
        EnvironmentUse::Wait {
            reason: EnvironmentWaitReason::Provisioning,
            retry_after_ms: WAIT_RETRY_AFTER_MS,
            until_ms: None,
        }
    );
    for (state, reason, message) in [
        (
            EnvironmentState::Closing,
            EnvironmentGoneReason::Closing,
            None,
        ),
        (
            EnvironmentState::Closed,
            EnvironmentGoneReason::Closed,
            None,
        ),
        (
            EnvironmentState::Failed,
            EnvironmentGoneReason::Failed,
            Some("broken".to_owned()),
        ),
    ] {
        let record = EnvironmentRecord {
            state,
            state_message: message.clone(),
            ..provisioning.clone()
        };
        assert_eq!(
            record.use_gate(1_000),
            EnvironmentUse::Gone { reason, message }
        );
    }
}

fn registered_record(mode: RegisteredIdentityMode, connected: bool) -> EnvironmentRecord {
    let key = mint_registration_key(
        EnvironmentRegistrationKeyId::new("rk"),
        registration_policy(mode),
        1_000,
    )
    .expect("mint")
    .record;
    let mut record = register("rk", "env", &daemon_key(0x51), 1_000)
        .record(&key)
        .expect("record");
    if let EnvironmentSource::Registered(source) = &mut record.source {
        source.connected = connected;
        source.connection_changed_at_ms = 10_000;
    }
    record
}

#[test]
fn a_disconnected_registered_daemon_is_waited_for_by_identity_mode() {
    let connected = registered_record(RegisteredIdentityMode::Persistent, true);
    assert_eq!(connected.use_gate(10_000), EnvironmentUse::Use);
    assert_eq!(connected.display_status(), EnvironmentDisplayStatus::Ready);

    let persistent = registered_record(RegisteredIdentityMode::Persistent, false);
    assert_eq!(persistent.display_status(), EnvironmentDisplayStatus::Away);
    let until = 10_000 + REGISTERED_RECONNECT_WAIT_MS;
    assert_eq!(
        persistent.use_gate(until - 1),
        EnvironmentUse::Wait {
            reason: EnvironmentWaitReason::Disconnected,
            retry_after_ms: WAIT_RETRY_AFTER_MS,
            until_ms: Some(until),
        }
    );
    assert_eq!(
        persistent.use_gate(until + 12_500),
        EnvironmentUse::Gone {
            reason: EnvironmentGoneReason::Away,
            message: Some("daemon away for 2m12s".to_owned()),
        }
    );

    let ephemeral = registered_record(RegisteredIdentityMode::Ephemeral, false);
    assert!(matches!(
        ephemeral.use_gate(10_001),
        EnvironmentUse::Gone {
            reason: EnvironmentGoneReason::Away,
            ..
        }
    ));
}

#[test]
fn away_spans_read_as_compact_durations() {
    for (ms, expected) in [
        (-5, "0s"),
        (999, "0s"),
        (45_000, "45s"),
        (120_000, "2m"),
        (192_000, "3m12s"),
        (3_600_000, "1h"),
        (3_900_000, "1h5m"),
    ] {
        assert_eq!(compact_duration(ms), expected);
    }
}

#[test]
fn route_refusals_map_to_wait_or_gone() {
    let failed = DataRouteRefusal::Failed {
        message: DescriptiveText::new("disk full").unwrap(),
    };
    for (refusal, expected) in [
        (
            DataRouteRefusal::Waking {},
            EnvironmentUse::Wait {
                reason: EnvironmentWaitReason::Waking,
                retry_after_ms: 5_000,
                until_ms: None,
            },
        ),
        (
            DataRouteRefusal::Booting {},
            EnvironmentUse::Wait {
                reason: EnvironmentWaitReason::Booting,
                retry_after_ms: 5_000,
                until_ms: None,
            },
        ),
        (
            DataRouteRefusal::Provisioning {},
            EnvironmentUse::Wait {
                reason: EnvironmentWaitReason::Provisioning,
                retry_after_ms: 5_000,
                until_ms: None,
            },
        ),
        (
            DataRouteRefusal::Disconnected {},
            EnvironmentUse::Wait {
                reason: EnvironmentWaitReason::Disconnected,
                retry_after_ms: 5_000,
                until_ms: None,
            },
        ),
        (
            DataRouteRefusal::Away {},
            EnvironmentUse::Gone {
                reason: EnvironmentGoneReason::Away,
                message: None,
            },
        ),
        (
            DataRouteRefusal::Gone {},
            EnvironmentUse::Gone {
                reason: EnvironmentGoneReason::Closed,
                message: None,
            },
        ),
        (
            failed,
            EnvironmentUse::Gone {
                reason: EnvironmentGoneReason::Failed,
                message: Some("disk full".to_owned()),
            },
        ),
    ] {
        assert_eq!(
            EnvironmentUse::from_route_refusal(&refusal, Some(5_000)),
            expected
        );
    }
    assert_eq!(
        EnvironmentUse::from_route_refusal(&DataRouteRefusal::Waking {}, None),
        EnvironmentUse::Wait {
            reason: EnvironmentWaitReason::Waking,
            retry_after_ms: WAIT_RETRY_AFTER_MS,
            until_ms: None,
        }
    );

    // A registered row that reads connected but has no control handle.
    let ephemeral = registered_record(RegisteredIdentityMode::Ephemeral, true);
    assert_eq!(
        ephemeral.bound_route_refusal(&DataRouteRefusal::Disconnected {}, None),
        EnvironmentUse::Gone {
            reason: EnvironmentGoneReason::Away,
            message: Some("daemon is not connected".to_owned()),
        }
    );
    let persistent = registered_record(RegisteredIdentityMode::Persistent, true);
    assert_eq!(
        persistent.bound_route_refusal(&DataRouteRefusal::Disconnected {}, Some(1_000)),
        EnvironmentUse::Wait {
            reason: EnvironmentWaitReason::Disconnected,
            retry_after_ms: 1_000,
            until_ms: None,
        }
    );
    assert_eq!(
        ephemeral.bound_route_refusal(&DataRouteRefusal::Booting {}, None),
        EnvironmentUse::from_route_refusal(&DataRouteRefusal::Booting {}, None)
    );
}

// --- registration keys -------------------------------------------------------

fn registration_policy(mode: RegisteredIdentityMode) -> RegistrationKeyPolicy {
    RegistrationKeyPolicy {
        display_name: "fleet".to_owned(),
        identity_mode: mode,
        max_active_environments: None,
        ephemeral_disconnect_grace_ms: None,
        offline_close_after_ms: None,
        declared_only: false,
        expires_at_ms: None,
    }
}

/// The secret hash [`minted_key`] stores for key `id`, so [`register`] can
/// present it.
fn key_secret_hash(id: &str) -> String {
    registration_key_hash(&format!("{REGISTRATION_KEY_SECRET_PREFIX}test-{id}"))
}

async fn minted_key(
    store: &InMemoryEnvironmentRegistryStore,
    id: &str,
    policy: RegistrationKeyPolicy,
) -> MintedRegistrationKey {
    let mut minted =
        mint_registration_key(EnvironmentRegistrationKeyId::new(id), policy, 1_000).expect("mint");
    minted.secret.secret_hash = key_secret_hash(id);
    store
        .create_registration_key(CreateEnvironmentRegistrationKey {
            secret_hash: minted.secret.secret_hash.clone(),
            record: minted.record.clone(),
        })
        .await
        .expect("create key");
    minted
}

fn daemon_key(seed: u8) -> String {
    (0..32).map(|_| format!("{seed:02x}")).collect()
}

fn register(
    key: &str,
    environment: &str,
    public_key: &str,
    at: i64,
) -> CreateRegisteredEnvironment {
    CreateRegisteredEnvironment {
        registration_key_id: EnvironmentRegistrationKeyId::new(key),
        secret_hash: key_secret_hash(key),
        environment_id: EnvironmentId::new(environment),
        daemon_public_key: public_key.to_owned(),
        display_name: Some("worker".to_owned()),
        metadata: BTreeMap::new(),
        daemon_build: build("0.1.0"),
        created_at_ms: at,
    }
}

#[test]
fn daemon_ids_derive_from_the_public_key() {
    let public_key = [7u8; 32];
    let daemon_id = EnvironmentDaemonId::from_public_key(&public_key);
    assert!(daemon_id.as_str().starts_with(DAEMON_ID_PREFIX));
    assert_eq!(daemon_id.as_str().len(), DAEMON_ID_PREFIX.len() + 64);
    assert_eq!(daemon_id, EnvironmentDaemonId::from_public_key(&public_key));
    assert_ne!(daemon_id, EnvironmentDaemonId::from_public_key(&[8u8; 32]));
    assert!(validate_daemon_public_key(&daemon_key(0xab)).is_ok());
    assert!(validate_daemon_public_key("ABCD").is_err());

    let record = registered_record(RegisteredIdentityMode::Persistent, true);
    assert_eq!(
        record.registered().unwrap().daemon_id(),
        Some(EnvironmentDaemonId::from_public_key(&[0x51u8; 32]))
    );
}

#[test]
fn minted_registration_keys_return_the_secret_once_and_redact_debug() {
    let minted = mint_registration_key(
        EnvironmentRegistrationKeyId::new("rk-1"),
        registration_policy(RegisteredIdentityMode::Ephemeral),
        5,
    )
    .expect("mint");
    let secret = minted.secret.secret.expose().to_owned();
    assert!(secret.starts_with(REGISTRATION_KEY_SECRET_PREFIX));
    assert_eq!(minted.secret.secret_hash, registration_key_hash(&secret));
    assert_eq!(minted.record.key_prefix, minted.secret.key_prefix);
    assert_eq!(
        minted.record.key_prefix.len(),
        REGISTRATION_KEY_DISPLAY_PREFIX_LEN
    );
    assert!(secret.starts_with(&minted.record.key_prefix));
    assert_eq!(minted.record.updated_at_ms, 5);
    let debug = format!("{minted:?}");
    assert!(!debug.contains(&secret[REGISTRATION_KEY_DISPLAY_PREFIX_LEN..]));
    assert!(
        mint_registration_key(
            EnvironmentRegistrationKeyId::new("rk-2"),
            RegistrationKeyPolicy {
                display_name: " padded ".to_owned(),
                ..registration_policy(RegisteredIdentityMode::Persistent)
            },
            5,
        )
        .is_err()
    );
}

#[test]
fn offline_close_applies_only_to_persistent_keys() {
    let policy = |mode, offline| RegistrationKeyPolicy {
        offline_close_after_ms: offline,
        ..registration_policy(mode)
    };
    let id = || EnvironmentRegistrationKeyId::new("rk");
    mint_registration_key(
        id(),
        policy(RegisteredIdentityMode::Persistent, Some(60_000)),
        1,
    )
    .expect("persistent");
    for refused in [
        policy(RegisteredIdentityMode::Ephemeral, Some(60_000)),
        policy(RegisteredIdentityMode::Persistent, Some(0)),
    ] {
        assert!(matches!(
            mint_registration_key(id(), refused, 1),
            Err(EnvironmentRegistryError::InvalidInput { .. })
        ));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn key_settings_replace_the_editable_policy() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "rk",
        RegistrationKeyPolicy {
            max_active_environments: Some(3),
            ..registration_policy(RegisteredIdentityMode::Persistent)
        },
    )
    .await;
    let settings = RegistrationKeySettings {
        display_name: "renamed fleet".to_owned(),
        max_active_environments: None,
        ephemeral_disconnect_grace_ms: None,
        offline_close_after_ms: Some(3_600_000),
        declared_only: false,
        expires_at_ms: Some(99_000),
    };
    let updated = store
        .update_registration_key(UpdateEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("rk"),
            settings: settings.clone(),
            updated_at_ms: 2_000,
        })
        .await
        .expect("update");
    assert_eq!(updated.display_name, "renamed fleet");
    assert_eq!(updated.max_active_environments, None);
    assert_eq!(updated.offline_close_after_ms, Some(3_600_000));
    assert_eq!(updated.identity_mode, RegisteredIdentityMode::Persistent);
    assert_eq!(updated.updated_at_ms, 2_000);

    let refused = store
        .update_registration_key(UpdateEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("rk"),
            settings: RegistrationKeySettings {
                display_name: String::new(),
                ..settings
            },
            updated_at_ms: 3_000,
        })
        .await;
    assert!(matches!(
        refused,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    assert_eq!(
        store
            .read_registration_key(&EnvironmentRegistrationKeyId::new("rk"))
            .await
            .unwrap(),
        updated
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rotation_retires_the_live_secret_and_keeps_the_group() {
    let (_, store) = store().await;
    let minted = minted_key(
        &store,
        "rk",
        registration_policy(RegisteredIdentityMode::Persistent),
    )
    .await;
    let admitted = store
        .create_registered_environment(register("rk", "env-1", &daemon_key(0x61), 1_500))
        .await
        .expect("admit");

    let fresh = mint_registration_secret();
    let rotated = store
        .rotate_registration_key(RotateEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("rk"),
            secret_hash: fresh.secret_hash.clone(),
            key_prefix: fresh.key_prefix.clone(),
            rotated_at_ms: 2_000,
        })
        .await
        .expect("rotate");
    assert_eq!(rotated.key_prefix, fresh.key_prefix);
    assert_eq!(rotated.updated_at_ms, 2_000);
    assert!(
        store
            .resolve_registration_key(&minted.secret.secret_hash)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .resolve_registration_key(&fresh.secret_hash)
            .await
            .unwrap()
            .map(|key| key.registration_key_id),
        Some(EnvironmentRegistrationKeyId::new("rk"))
    );
    // The admitted daemon still belongs to the key's group.
    let usage = store
        .registration_key_usage(&EnvironmentRegistrationKeyId::new("rk"))
        .await
        .unwrap();
    assert_eq!(usage.active, 1);
    assert_eq!(
        store
            .read_environment(&admitted.environment_id)
            .await
            .unwrap()
            .registration_key_id(),
        Some(&EnvironmentRegistrationKeyId::new("rk"))
    );
    // An admission that resolved the key before the rotation committed
    // presents the retired secret and is refused; the live one admits.
    assert!(matches!(
        store
            .create_registered_environment(register("rk", "env-2", &daemon_key(0x62), 2_100))
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable {
            reason: "rotated",
            ..
        })
    ));
    let admitted_fresh = store
        .create_registered_environment(CreateRegisteredEnvironment {
            secret_hash: fresh.secret_hash.clone(),
            ..register("rk", "env-2", &daemon_key(0x62), 2_100)
        })
        .await
        .expect("admit with the live secret");
    assert_eq!(admitted_fresh.state, EnvironmentState::Open);

    // A retired secret cannot come back.
    assert!(matches!(
        store
            .rotate_registration_key(RotateEnvironmentRegistrationKey {
                registration_key_id: EnvironmentRegistrationKeyId::new("rk"),
                secret_hash: minted.secret.secret_hash.clone(),
                key_prefix: minted.secret.key_prefix.clone(),
                rotated_at_ms: 3_000,
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));

    store
        .revoke_registration_key(RevokeEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("rk"),
            revoked_at_ms: 4_000,
        })
        .await
        .expect("revoke");
    let another = mint_registration_secret();
    assert!(matches!(
        store
            .rotate_registration_key(RotateEnvironmentRegistrationKey {
                registration_key_id: EnvironmentRegistrationKeyId::new("rk"),
                secret_hash: another.secret_hash,
                key_prefix: another.key_prefix,
                rotated_at_ms: 5_000,
            })
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable {
            reason: "revoked",
            ..
        })
    ));
}

// --- registered environments -------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn registered_admission_is_keyed_by_daemon_identity() {
    let (_, store) = store().await;
    let minted = minted_key(
        &store,
        "rk-eph",
        registration_policy(RegisteredIdentityMode::Ephemeral),
    )
    .await;
    assert_eq!(
        store
            .resolve_registration_key(&minted.secret.secret_hash)
            .await
            .expect("resolve")
            .map(|key| key.registration_key_id),
        Some(EnvironmentRegistrationKeyId::new("rk-eph"))
    );
    assert!(
        store
            .resolve_registration_key(&"0".repeat(64))
            .await
            .expect("resolve")
            .is_none()
    );

    let public_key = daemon_key(0x11);
    let created = store
        .create_registered_environment(register("rk-eph", "env-a", &public_key, 2_000))
        .await
        .expect("register");
    assert_eq!(created.state, EnvironmentState::Open);
    assert_eq!(created.request_id, None);
    assert_eq!(created.daemon_build, Some(build("0.1.0")));
    let source = created.registered().expect("registered");
    assert!(source.connected);
    assert_eq!(source.identity_mode, RegisteredIdentityMode::Ephemeral);
    assert_eq!(source.connection_changed_at_ms, 2_000);
    assert_eq!(source.last_seen_at_ms, 2_000);

    // A retried first registration converges on the same environment.
    let retried = store
        .create_registered_environment(register("rk-eph", "env-b", &public_key, 2_500))
        .await
        .expect("retry");
    assert_eq!(retried, created);
    assert_eq!(
        store
            .read_environment_by_daemon_public_key(&public_key)
            .await
            .expect("read")
            .map(|record| record.environment_id),
        Some(created.environment_id.clone())
    );

    let closed = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: created.environment_id.clone(),
            reason: EnvironmentCloseReason::Departed,
            at_ms: 3_000,
        })
        .await
        .expect("close");
    assert_eq!(closed.state, EnvironmentState::Closed);
    assert_eq!(closed.close_reason, Some(EnvironmentCloseReason::Departed));
    assert_eq!(closed.closed_at_ms, Some(3_000));

    // The identity is spent: a reconnect is refused, a fresh admission
    // returns the closed row.
    assert!(matches!(
        store
            .mark_registered_connected(MarkRegisteredConnected {
                environment_id: created.environment_id.clone(),
                daemon_build: build("0.2.0"),
                at_ms: 4_000,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    let spent = store
        .create_registered_environment(register("rk-eph", "env-c", &public_key, 5_000))
        .await
        .expect("spent");
    assert_eq!(spent.environment_id, created.environment_id);
    assert_eq!(spent.state, EnvironmentState::Closed);
}

#[tokio::test(flavor = "current_thread")]
async fn connection_writes_happen_on_transitions_and_coarse_stamps() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "rk",
        registration_policy(RegisteredIdentityMode::Persistent),
    )
    .await;
    let created = store
        .create_registered_environment(register("rk", "env", &daemon_key(0x71), 10_000))
        .await
        .expect("register");
    let id = created.environment_id.clone();
    let stamp = |at_ms| StampRegisteredSeen {
        environment_id: id.clone(),
        at_ms,
    };
    assert!(
        !store
            .stamp_registered_seen(stamp(10_000 + REGISTERED_LIVENESS_STAMP_MS - 1))
            .await
            .unwrap()
    );
    assert!(
        store
            .stamp_registered_seen(stamp(10_000 + REGISTERED_LIVENESS_STAMP_MS))
            .await
            .unwrap()
    );

    let away = store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: id.clone(),
            at_ms: 400_000,
        })
        .await
        .expect("disconnect");
    let source = away.registered().unwrap();
    assert!(!source.connected);
    assert_eq!(source.connection_changed_at_ms, 400_000);
    assert_eq!(
        source.last_seen_at_ms,
        10_000 + REGISTERED_LIVENESS_STAMP_MS
    );
    // A superseded connection's late disconnect writes nothing, and a
    // disconnected row takes no stamps.
    let again = store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: id.clone(),
            at_ms: 500_000,
        })
        .await
        .expect("skipped");
    assert_eq!(again, away);
    assert!(
        !store
            .stamp_registered_seen(stamp(10_000_000))
            .await
            .unwrap()
    );

    let back = store
        .mark_registered_connected(MarkRegisteredConnected {
            environment_id: id.clone(),
            daemon_build: build("0.2.0"),
            at_ms: 600_000,
        })
        .await
        .expect("reconnect");
    let source = back.registered().unwrap();
    assert!(source.connected);
    assert_eq!(source.connection_changed_at_ms, 600_000);
    assert_eq!(source.last_seen_at_ms, 600_000);
    assert_eq!(back.daemon_build, Some(build("0.2.0")));

    assert_eq!(
        store.repair_registered_connections(700_000).await.unwrap(),
        1
    );
    let repaired = store.read_environment(&id).await.unwrap();
    let source = repaired.registered().unwrap();
    assert!(!source.connected);
    assert_eq!(source.connection_changed_at_ms, 700_000);
    assert_eq!(source.last_seen_at_ms, 600_000);
    assert_eq!(
        store.repair_registered_connections(800_000).await.unwrap(),
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn the_registered_sweep_disconnects_stale_rows_and_closes_by_key_policy() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "rk-eph",
        RegistrationKeyPolicy {
            ephemeral_disconnect_grace_ms: Some(60_000),
            ..registration_policy(RegisteredIdentityMode::Ephemeral)
        },
    )
    .await;
    minted_key(
        &store,
        "rk-off",
        RegistrationKeyPolicy {
            offline_close_after_ms: Some(600_000),
            ..registration_policy(RegisteredIdentityMode::Persistent)
        },
    )
    .await;
    minted_key(
        &store,
        "rk-keep",
        registration_policy(RegisteredIdentityMode::Persistent),
    )
    .await;
    let start = 1_000_000;
    for (key, environment, seed) in [
        ("rk-eph", "eph-stale", 0x81),
        ("rk-eph", "eph-away", 0x82),
        ("rk-off", "off-away", 0x83),
        ("rk-keep", "keep-away", 0x84),
        ("rk-keep", "keep-live", 0x85),
    ] {
        store
            .create_registered_environment(register(key, environment, &daemon_key(seed), start))
            .await
            .expect("register");
    }
    for environment in ["eph-away", "off-away", "keep-away"] {
        store
            .mark_registered_disconnected(MarkRegisteredDisconnected {
                environment_id: EnvironmentId::new(environment),
                at_ms: start,
            })
            .await
            .expect("disconnect");
    }
    // keep-live keeps stamping; eph-stale's gateway died silently.
    let now = start + REGISTERED_STALE_AFTER_MS + 1;
    store
        .stamp_registered_seen(StampRegisteredSeen {
            environment_id: EnvironmentId::new("keep-live"),
            at_ms: now - 1_000,
        })
        .await
        .expect("stamp");

    let sweep = store
        .sweep_registered_environments(now)
        .await
        .expect("sweep");
    assert_eq!(sweep.disconnected, [EnvironmentId::new("eph-stale")]);
    assert_eq!(
        sweep.closed,
        [
            (
                EnvironmentId::new("eph-away"),
                EnvironmentCloseReason::EphemeralGrace
            ),
            (
                EnvironmentId::new("eph-stale"),
                EnvironmentCloseReason::EphemeralGrace
            ),
            (
                EnvironmentId::new("off-away"),
                EnvironmentCloseReason::OfflineTimeout
            ),
        ]
    );
    let stale = store
        .read_environment(&EnvironmentId::new("eph-stale"))
        .await
        .unwrap();
    assert_eq!(stale.state, EnvironmentState::Closed);
    assert_eq!(stale.registered().unwrap().connection_changed_at_ms, start);
    for open in ["keep-away", "keep-live"] {
        assert_eq!(
            store
                .read_environment(&EnvironmentId::new(open))
                .await
                .unwrap()
                .state,
            EnvironmentState::Open
        );
    }
    let quiet = store
        .sweep_registered_environments(now)
        .await
        .expect("sweep");
    assert_eq!(quiet, RegisteredSweep::default());
}

#[tokio::test(flavor = "current_thread")]
async fn registration_key_policy_gates_admission_without_touching_reconnects() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "rk-cap",
        RegistrationKeyPolicy {
            max_active_environments: Some(1),
            ..registration_policy(RegisteredIdentityMode::Persistent)
        },
    )
    .await;
    let first = store
        .create_registered_environment(register("rk-cap", "env-1", &daemon_key(0x21), 2_000))
        .await
        .expect("first");
    let refused = store
        .create_registered_environment(register("rk-cap", "env-2", &daemon_key(0x22), 2_100))
        .await
        .expect_err("capacity");
    assert!(matches!(
        refused,
        EnvironmentRegistryError::RegistrationCapacityExhausted { limit: 1, .. }
    ));
    assert!(
        store
            .read_environment(&EnvironmentId::new("env-2"))
            .await
            .is_err()
    );

    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: first.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 3_000,
        })
        .await
        .expect("close");
    store
        .create_registered_environment(register("rk-cap", "env-2", &daemon_key(0x22), 3_200))
        .await
        .expect("capacity freed by close");

    let usage = store
        .registration_key_usage(&EnvironmentRegistrationKeyId::new("rk-cap"))
        .await
        .expect("usage");
    assert_eq!(usage.registered, 2);
    assert_eq!(usage.active, 1);
    assert_eq!(usage.last_registered_at_ms, Some(3_200));

    let revoked = store
        .revoke_registration_key(RevokeEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("rk-cap"),
            revoked_at_ms: 4_000,
        })
        .await
        .expect("revoke");
    assert_eq!(revoked.revoked_at_ms, Some(4_000));
    assert_eq!(
        revoked.status(4_500),
        EnvironmentRegistrationKeyStatus::Revoked
    );
    let again = store
        .revoke_registration_key(RevokeEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("rk-cap"),
            revoked_at_ms: 9_000,
        })
        .await
        .expect("revoke again");
    assert_eq!(again.revoked_at_ms, Some(4_000));
    assert!(matches!(
        store
            .create_registered_environment(register("rk-cap", "env-3", &daemon_key(0x23), 5_000))
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable {
            reason: "revoked",
            ..
        })
    ));
    // Known daemons never consult the key.
    store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: EnvironmentId::new("env-2"),
            at_ms: 5_400,
        })
        .await
        .expect("disconnect");
    let reconnect = store
        .mark_registered_connected(MarkRegisteredConnected {
            environment_id: EnvironmentId::new("env-2"),
            daemon_build: build("0.1.1"),
            at_ms: 5_500,
        })
        .await
        .expect("reconnect after revoke");
    assert!(reconnect.registered().unwrap().connected);

    minted_key(
        &store,
        "rk-exp",
        RegistrationKeyPolicy {
            expires_at_ms: Some(1_500),
            ..registration_policy(RegisteredIdentityMode::Ephemeral)
        },
    )
    .await;
    assert!(matches!(
        store
            .create_registered_environment(register("rk-exp", "env-4", &daemon_key(0x24), 2_000))
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable {
            reason: "expired",
            ..
        })
    ));
    assert_eq!(store.list_registration_keys().await.unwrap().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn metadata_is_caller_only_and_bounded() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "rk",
        registration_policy(RegisteredIdentityMode::Persistent),
    )
    .await;
    let mut full = register("rk", "env-full", &daemon_key(0x31), 1_000);
    full.metadata = (0..MAX_METADATA_ENTRIES as usize)
        .map(|index| (format!("caller.key{index}"), "v".to_owned()))
        .collect();
    store
        .create_registered_environment(full)
        .await
        .expect("full caller allowance");

    let mut over = register("rk", "env-over", &daemon_key(0x32), 1_000);
    over.metadata = (0..=MAX_METADATA_ENTRIES as usize)
        .map(|index| (format!("caller.key{index}"), "v".to_owned()))
        .collect();
    assert!(matches!(
        store.create_registered_environment(over).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    let mut reserved = register("rk", "env-reserved", &daemon_key(0x33), 1_000);
    reserved.metadata = BTreeMap::from([("lightspeed.envd.version".to_owned(), "1".to_owned())]);
    assert!(matches!(
        store.create_registered_environment(reserved).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
}

// --- updates and listing -----------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn updates_replace_name_and_metadata_until_closed() {
    let store = InMemoryEnvironmentRegistryStore::new();
    let created = store
        .create_external_environment(external("ext", "ext-env", 1_000))
        .await
        .expect("external");
    let update = |name: Option<&str>, at| UpdateEnvironment {
        environment_id: created.environment_id.clone(),
        display_name: name.map(str::to_owned),
        metadata: BTreeMap::from([("team".to_owned(), "infra".to_owned())]),
        updated_at_ms: at,
    };
    let updated = store
        .update_environment(update(Some("builder"), 2_000))
        .await
        .expect("update");
    assert_eq!(updated.display_name.as_deref(), Some("builder"));
    assert_eq!(
        updated.metadata.get("team").map(String::as_str),
        Some("infra")
    );
    assert_eq!(updated.updated_at_ms, 2_000);

    // A refused change leaves the stored record untouched.
    assert!(matches!(
        store.update_environment(update(Some(""), 2_500)).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    assert_eq!(
        store
            .read_environment(&created.environment_id)
            .await
            .unwrap(),
        updated
    );

    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: created.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 3_000,
        })
        .await
        .expect("close");
    assert!(matches!(
        store.update_environment(update(None, 4_000)).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn listing_pages_by_id_and_hides_closed_rows_by_default() {
    let (_, store) = store().await;
    for index in 0..5 {
        let mut request = create(&format!("r-{index}"), &format!("env-{index}"), 2_000);
        if index % 2 == 0 {
            request.metadata = BTreeMap::from([("job".to_owned(), "nightly".to_owned())]);
        }
        store.create_environment(request).await.expect("create");
    }
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: EnvironmentId::new("env-1"),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 3_000,
        })
        .await
        .expect("close");
    store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: EnvironmentId::new("env-1"),
            at_ms: 3_100,
        })
        .await
        .expect("closed");

    let ids = |page: &EnvironmentPage| -> Vec<String> {
        page.environments
            .iter()
            .map(|record| record.environment_id.to_string())
            .collect()
    };
    let first = store
        .list_environments(ListEnvironments {
            limit: 2,
            ..ListEnvironments::default()
        })
        .await
        .expect("page 1");
    assert_eq!(ids(&first), ["env-0", "env-2"]);
    assert_eq!(first.next_after, Some(EnvironmentId::new("env-2")));
    let second = store
        .list_environments(ListEnvironments {
            limit: 2,
            after: first.next_after.clone(),
            ..ListEnvironments::default()
        })
        .await
        .expect("page 2");
    assert_eq!(ids(&second), ["env-3", "env-4"]);
    assert_eq!(second.next_after, None);

    let with_closed = store
        .list_environments(ListEnvironments {
            include_closed: true,
            ..ListEnvironments::default()
        })
        .await
        .expect("all");
    assert_eq!(with_closed.environments.len(), 5);
    let only_closed = store
        .list_environments(ListEnvironments {
            state: Some(EnvironmentState::Closed),
            ..ListEnvironments::default()
        })
        .await
        .expect("closed");
    assert_eq!(ids(&only_closed), ["env-1"]);

    let tagged = store
        .list_environments(ListEnvironments {
            metadata: BTreeMap::from([("job".to_owned(), "nightly".to_owned())]),
            ..ListEnvironments::default()
        })
        .await
        .expect("metadata");
    assert_eq!(ids(&tagged), ["env-0", "env-2", "env-4"]);
    let mismatched = store
        .list_environments(ListEnvironments {
            metadata: BTreeMap::from([
                ("job".to_owned(), "nightly".to_owned()),
                ("trial".to_owned(), "1".to_owned()),
            ]),
            ..ListEnvironments::default()
        })
        .await
        .expect("mismatched");
    assert!(mismatched.environments.is_empty());

    for limit in [0, LIST_ENVIRONMENTS_MAX_LIMIT + 1] {
        assert!(matches!(
            store
                .list_environments(ListEnvironments {
                    limit,
                    ..ListEnvironments::default()
                })
                .await,
            Err(EnvironmentRegistryError::InvalidInput { .. })
        ));
    }
    assert_eq!(
        ListEnvironments::default().limit,
        LIST_ENVIRONMENTS_DEFAULT_LIMIT
    );
}

#[tokio::test(flavor = "current_thread")]
async fn registered_environments_list_by_key() {
    let (_, store) = store().await;
    for key in ["rk-a", "rk-b"] {
        minted_key(
            &store,
            key,
            registration_policy(RegisteredIdentityMode::Persistent),
        )
        .await;
    }
    let a = store
        .create_registered_environment(register("rk-a", "env-a", &daemon_key(0x31), 2_000))
        .await
        .expect("a");
    store
        .create_registered_environment(register("rk-b", "env-b", &daemon_key(0x32), 2_000))
        .await
        .expect("b");
    let by_key = store
        .list_environments(ListEnvironments {
            registration_key_id: Some(EnvironmentRegistrationKeyId::new("rk-a")),
            ..ListEnvironments::default()
        })
        .await
        .expect("list");
    assert_eq!(by_key.environments.len(), 1);
    assert_eq!(by_key.environments[0].environment_id, a.environment_id);
}

// --- declared registered environments ---------------------------------------

fn declare(key: &str, environment: &str, name: &str, at: i64) -> DeclareRegisteredEnvironment {
    DeclareRegisteredEnvironment {
        environment_id: EnvironmentId::new(environment),
        registration_key_id: EnvironmentRegistrationKeyId::new(key),
        name: name.to_owned(),
        display_name: None,
        metadata: BTreeMap::new(),
        declared_at_ms: at,
    }
}

fn bind(key: &str, environment: &str, public_key: &str, at: i64) -> BindRegisteredEnvironment {
    BindRegisteredEnvironment {
        environment_id: EnvironmentId::new(environment),
        registration_key_id: EnvironmentRegistrationKeyId::new(key),
        secret_hash: key_secret_hash(key),
        daemon_public_key: public_key.to_owned(),
        daemon_build: build("0.1.0"),
        bound_at_ms: at,
    }
}

fn already_exists(error: EnvironmentRegistryError) -> &'static str {
    match error {
        EnvironmentRegistryError::AlreadyExists { kind, .. } => kind,
        other => panic!("expected AlreadyExists, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_declared_environment_exists_before_its_daemon_and_converges() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "runners",
        registration_policy(RegisteredIdentityMode::Persistent),
    )
    .await;
    minted_key(
        &store,
        "scratch",
        registration_policy(RegisteredIdentityMode::Ephemeral),
    )
    .await;

    let (declared, outcome) = store
        .declare_registered_environment(declare("runners", "build-box", "runner-0", 2_000))
        .await
        .expect("declare");
    assert_eq!(outcome, DeclaredOutcome::Created);
    assert_eq!(declared.environment_id, EnvironmentId::new("build-box"));
    assert_eq!(declared.state, EnvironmentState::Open);
    let source = declared.registered().expect("registered");
    assert!(source.awaits_daemon());
    assert!(!source.connected);
    assert_eq!(source.daemon_id(), None);
    assert_eq!(source.registration_name.as_deref(), Some("runner-0"));
    assert_eq!(
        store
            .read_declared_environment(&EnvironmentRegistrationKeyId::new("runners"), "runner-0")
            .await
            .expect("read")
            .map(|record| record.environment_id),
        Some(EnvironmentId::new("build-box"))
    );
    // Used before its machine arrived, it is waited for like a persistent
    // machine whose daemon is away, and then says what it is waiting for.
    assert_eq!(
        declared.use_gate(2_000 + 1_000),
        EnvironmentUse::Wait {
            reason: EnvironmentWaitReason::Disconnected,
            retry_after_ms: WAIT_RETRY_AFTER_MS,
            until_ms: Some(2_000 + REGISTERED_RECONNECT_WAIT_MS),
        }
    );
    assert_eq!(
        declared.use_gate(2_000 + REGISTERED_RECONNECT_WAIT_MS + 60_000),
        EnvironmentUse::Gone {
            reason: EnvironmentGoneReason::Away,
            message: Some("no daemon has registered for it; waiting for 3m".to_owned()),
        }
    );
    assert_eq!(declared.display_status(), EnvironmentDisplayStatus::Away);

    // Declaring again changes nothing; the display name and metadata follow
    // the declaration.
    let (_, outcome) = store
        .declare_registered_environment(declare("runners", "build-box", "runner-0", 3_000))
        .await
        .expect("redeclare");
    assert_eq!(outcome, DeclaredOutcome::Unchanged);
    let (renamed, outcome) = store
        .declare_registered_environment(DeclareRegisteredEnvironment {
            display_name: Some("Build box".to_owned()),
            ..declare("runners", "build-box", "runner-0", 4_000)
        })
        .await
        .expect("rename");
    assert_eq!(outcome, DeclaredOutcome::Updated);
    assert_eq!(renamed.display_name.as_deref(), Some("Build box"));
    assert_eq!(renamed.updated_at_ms, 4_000);

    // The key and the name are fixed, and a name fills one open environment
    // of its key.
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare("runners", "build-box", "runner-1", 5_000))
                .await
                .expect_err("another name under the id")
        ),
        "environment"
    );
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare("runners", "other-box", "runner-0", 5_000))
                .await
                .expect_err("the name is taken")
        ),
        "registration_name"
    );
    // An id that belongs to another kind of environment is not a declaration.
    open_provisioned(&store, "provisioned-box").await;
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare(
                    "runners",
                    "provisioned-box",
                    "runner-2",
                    6_000
                ))
                .await
                .expect_err("a provisioned environment holds the id")
        ),
        "environment"
    );

    // An ephemeral environment is closed while its daemon is away, so only a
    // persistent key has declared environments.
    assert!(matches!(
        store
            .declare_registered_environment(declare("scratch", "scratch-box", "runner-0", 6_000))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    for name in ["", "line\nbreak", &"n".repeat(129)] {
        assert!(
            validate_registration_name(name).is_err(),
            "name {name:?} is refused"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_first_daemon_binds_a_declared_environment_and_only_release_frees_it() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "runners",
        registration_policy(RegisteredIdentityMode::Persistent),
    )
    .await;
    let id = EnvironmentId::new("build-box");
    store
        .declare_registered_environment(declare("runners", "build-box", "runner-0", 2_000))
        .await
        .expect("declare");

    // No daemon is bound, so no connection can be recorded.
    assert!(
        store
            .mark_registered_connected(MarkRegisteredConnected {
                environment_id: id.clone(),
                daemon_build: build("0.1.0"),
                at_ms: 2_500,
            })
            .await
            .is_err()
    );

    let first = daemon_key(0x41);
    let bound = store
        .bind_registered_environment(bind("runners", "build-box", &first, 3_000))
        .await
        .expect("bind");
    assert_eq!(bound.environment_id, id);
    let source = bound.registered().expect("registered");
    assert!(source.connected);
    assert!(!source.awaits_daemon());
    assert_eq!(source.daemon_public_key.as_deref(), Some(first.as_str()));
    assert_eq!(source.registration_name.as_deref(), Some("runner-0"));
    assert_eq!(
        store
            .read_environment_by_daemon_public_key(&first)
            .await
            .expect("by key")
            .map(|record| record.environment_id),
        Some(id.clone())
    );

    // Another identity never displaces the bound one.
    let second = daemon_key(0x42);
    assert_eq!(
        already_exists(
            store
                .bind_registered_environment(bind("runners", "build-box", &second, 4_000))
                .await
                .expect_err("bound to another identity")
        ),
        "daemon_identity"
    );
    // A retired secret binds nothing.
    assert!(matches!(
        store
            .bind_registered_environment(BindRegisteredEnvironment {
                secret_hash: registration_key_hash("lsrk_another-secret"),
                ..bind("runners", "build-box", &first, 4_000)
            })
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable { .. })
    ));

    let (released, was_bound) = store
        .release_registered_environment(ReleaseRegisteredEnvironment {
            environment_id: id.clone(),
            released_at_ms: 5_000,
        })
        .await
        .expect("release");
    assert!(was_bound);
    assert_eq!(released.state, EnvironmentState::Open);
    assert!(released.registered().unwrap().awaits_daemon());
    assert!(!released.registered().unwrap().connected);
    assert_eq!(released.daemon_build, None);
    assert_eq!(
        store
            .read_environment_by_daemon_public_key(&first)
            .await
            .expect("by key"),
        None
    );
    let (_, was_bound) = store
        .release_registered_environment(ReleaseRegisteredEnvironment {
            environment_id: id.clone(),
            released_at_ms: 5_500,
        })
        .await
        .expect("release again");
    assert!(!was_bound);

    let rebound = store
        .bind_registered_environment(bind("runners", "build-box", &second, 6_000))
        .await
        .expect("rebind");
    assert_eq!(rebound.environment_id, id);
    assert_eq!(
        rebound.registered().unwrap().daemon_public_key.as_deref(),
        Some(second.as_str())
    );

    // An undeclared machine is nothing without its daemon: it is closed, not
    // released.
    store
        .create_registered_environment(register("runners", "self-registered", &first, 7_000))
        .await
        .expect("self-register");
    assert!(matches!(
        store
            .release_registered_environment(ReleaseRegisteredEnvironment {
                environment_id: EnvironmentId::new("self-registered"),
                released_at_ms: 8_000,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn a_waiting_declared_environment_is_never_swept_and_counts_against_its_key() {
    let (_, store) = store().await;
    minted_key(
        &store,
        "runners",
        RegistrationKeyPolicy {
            max_active_environments: Some(2),
            offline_close_after_ms: Some(600_000),
            ..registration_policy(RegisteredIdentityMode::Persistent)
        },
    )
    .await;
    let start = 1_000_000;
    for (environment, name) in [("waiting", "runner-0"), ("bound", "runner-1")] {
        store
            .declare_registered_environment(declare("runners", environment, name, start))
            .await
            .expect("declare");
    }
    // Declared environments are open environments of the key.
    assert!(matches!(
        store
            .declare_registered_environment(declare("runners", "third", "runner-2", start))
            .await,
        Err(EnvironmentRegistryError::RegistrationCapacityExhausted { .. })
    ));
    assert!(matches!(
        store
            .create_registered_environment(register(
                "runners",
                "self-registered",
                &daemon_key(0x53),
                start
            ))
            .await,
        Err(EnvironmentRegistryError::RegistrationCapacityExhausted { .. })
    ));

    store
        .bind_registered_environment(bind("runners", "bound", &daemon_key(0x51), start))
        .await
        .expect("bind");
    store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: EnvironmentId::new("bound"),
            at_ms: start,
        })
        .await
        .expect("disconnect");

    // Long after the key's offline limit: the machine that went away is
    // closed, the one that never arrived keeps waiting.
    let later = start + 10 * 600_000;
    let sweep = store
        .sweep_registered_environments(later)
        .await
        .expect("sweep");
    assert_eq!(sweep.disconnected, []);
    assert_eq!(
        sweep.closed,
        [(
            EnvironmentId::new("bound"),
            EnvironmentCloseReason::OfflineTimeout
        )]
    );
    assert_eq!(
        store
            .read_environment(&EnvironmentId::new("waiting"))
            .await
            .unwrap()
            .state,
        EnvironmentState::Open
    );

    // Closing frees the name for a new declaration; the id stays taken.
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare("runners", "bound", "runner-1", later))
                .await
                .expect_err("a closed environment holds the id")
        ),
        "environment"
    );
    let (again, outcome) = store
        .declare_registered_environment(declare("runners", "bound-2", "runner-1", later))
        .await
        .expect("the name is free again");
    assert_eq!(outcome, DeclaredOutcome::Created);
    assert!(again.registered().unwrap().awaits_daemon());

    // A released environment waits like one that was never bound.
    store
        .bind_registered_environment(bind("runners", "bound-2", &daemon_key(0x52), later))
        .await
        .expect("bind");
    store
        .release_registered_environment(ReleaseRegisteredEnvironment {
            environment_id: EnvironmentId::new("bound-2"),
            released_at_ms: later,
        })
        .await
        .expect("release");
    let quiet = store
        .sweep_registered_environments(later + 10 * 600_000)
        .await
        .expect("sweep");
    assert_eq!(quiet, RegisteredSweep::default());
}

#[tokio::test(flavor = "current_thread")]
async fn only_a_persistent_key_can_be_set_to_admit_declared_environments_only() {
    let (_, store) = store().await;
    assert!(
        mint_registration_key(
            EnvironmentRegistrationKeyId::new("rk-eph"),
            RegistrationKeyPolicy {
                declared_only: true,
                ..registration_policy(RegisteredIdentityMode::Ephemeral)
            },
            5,
        )
        .is_err()
    );
    let minted = minted_key(
        &store,
        "runners",
        RegistrationKeyPolicy {
            declared_only: true,
            ..registration_policy(RegisteredIdentityMode::Persistent)
        },
    )
    .await;
    assert!(minted.record.declared_only);
    let updated = store
        .update_registration_key(UpdateEnvironmentRegistrationKey {
            registration_key_id: EnvironmentRegistrationKeyId::new("runners"),
            settings: RegistrationKeySettings {
                display_name: "fleet".to_owned(),
                max_active_environments: None,
                ephemeral_disconnect_grace_ms: None,
                offline_close_after_ms: None,
                declared_only: false,
                expires_at_ms: None,
            },
            updated_at_ms: 2_000,
        })
        .await
        .expect("update");
    assert!(!updated.declared_only);
}

#[test]
fn states_and_close_reasons_round_trip_their_stored_names() {
    for state in [
        EnvironmentState::Provisioning,
        EnvironmentState::Open,
        EnvironmentState::Closing,
        EnvironmentState::Closed,
        EnvironmentState::Failed,
    ] {
        assert_eq!(EnvironmentState::parse(state.as_str()), Some(state));
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!(state.as_str())
        );
    }
    for reason in [
        EnvironmentCloseReason::Requested,
        EnvironmentCloseReason::KeyRevoked,
        EnvironmentCloseReason::EphemeralGrace,
        EnvironmentCloseReason::Departed,
        EnvironmentCloseReason::OfflineTimeout,
        EnvironmentCloseReason::ProviderEnded,
    ] {
        assert_eq!(EnvironmentCloseReason::parse(reason.as_str()), Some(reason));
        assert_eq!(
            serde_json::to_value(reason).unwrap(),
            serde_json::json!(reason.as_str())
        );
    }
    assert_eq!(EnvironmentState::parse("ready"), None);
}

#[test]
fn only_retrievable_credentials_may_supply_a_variable() {
    let credential_id = CredentialId::new("cred_repo");
    assert_eq!(
        require_bindable_credential(&credential_id, CredentialExposure::Retrievable),
        Ok(())
    );
    assert_eq!(
        require_bindable_credential(&credential_id, CredentialExposure::Brokered),
        Err(EnvironmentVariableSourceRefusal::BrokeredCredential { credential_id })
    );
}

#[test]
fn only_a_model_api_key_provider_credential_may_supply_a_variable() {
    let provider_id = CredentialProviderId::new("model:openai");
    assert_eq!(
        require_bindable_provider(&provider_id, CredentialProviderKind::ModelApiKey, true),
        Ok(())
    );
    // A provider whose vault keeps its key from machines is refused.
    assert_eq!(
        require_bindable_provider(&provider_id, CredentialProviderKind::ModelApiKey, false),
        Err(EnvironmentVariableSourceRefusal::ProviderNotBindable {
            provider_id: provider_id.clone(),
        })
    );

    // A GitHub App's credential is its private key; the refusal names the
    // credential to use in its place.
    let github = CredentialProviderId::new("github");
    assert_eq!(
        require_bindable_provider(&github, CredentialProviderKind::GitHubApp, true),
        Err(EnvironmentVariableSourceRefusal::GitHubAppProvider {
            provider_id: github,
        })
    );

    for kind in [
        CredentialProviderKind::StaticToken,
        CredentialProviderKind::McpOAuth,
        CredentialProviderKind::CustomOAuth,
        CredentialProviderKind::ModelOAuth,
        CredentialProviderKind::ModelEndpoint,
    ] {
        assert_eq!(
            require_bindable_provider(&provider_id, kind, true),
            Err(EnvironmentVariableSourceRefusal::NotModelApiKeyProvider {
                provider_id: provider_id.clone(),
            }),
            "{kind:?}"
        );
    }
}

fn plain(value: &str) -> EnvironmentVariableDraft {
    EnvironmentVariableDraft {
        source: EnvironmentVariableSource::Value {
            value: value.to_owned(),
        },
        delivery: EnvironmentVariableDelivery::Value,
        description: None,
        metadata: BTreeMap::new(),
    }
}

fn put_variables(
    environment: &str,
    variables: &[(&str, &str)],
    at_ms: i64,
) -> PutEnvironmentVariables {
    PutEnvironmentVariables {
        environment_id: EnvironmentId::new(environment),
        variables: variables
            .iter()
            .map(|(name, value)| ((*name).to_owned(), plain(value)))
            .collect(),
        create_only: false,
        at_ms,
    }
}

#[test]
fn a_secret_names_its_vault_and_a_plain_value_has_none() {
    let vault_id = Uuid::from_u128(9);
    let secret = EnvironmentVariableSource::Credential {
        credential_id: CredentialId::new("cred_repo"),
        vault_id,
    };
    assert_eq!(secret.vault_id(), Some(vault_id));
    assert!(secret.is_secret());
    let provider = EnvironmentVariableSource::ProviderKey {
        provider_id: CredentialProviderId::new("model:openai"),
        vault_id,
    };
    assert_eq!(provider.vault_id(), Some(vault_id));
    let value = plain("eu-west-1").source;
    assert_eq!(value.vault_id(), None);
    assert!(!value.is_secret());
}

#[test]
fn reserved_and_malformed_variable_names_cannot_be_set() {
    for name in ["AWS_REGION", "_x", "a1", "HOMEPAGE", "MY_PATH"] {
        assert!(validate_settable_variable_name(name).is_ok(), "{name}");
    }
    for name in [
        "PATH",
        "Path",
        "HOME",
        "LIGHTSPEED_TOKEN",
        "lightspeed_x",
        "",
        "1A",
        "A-B",
        "A B",
        "Ä",
        &"A".repeat(129),
    ] {
        assert!(validate_settable_variable_name(name).is_err(), "{name}");
    }
}

#[test]
fn a_file_cannot_have_the_name_of_a_windows_device() {
    let draft = |delivery| EnvironmentVariableDraft {
        source: EnvironmentVariableSource::Value {
            value: "x".to_owned(),
        },
        delivery,
        description: None,
        metadata: BTreeMap::new(),
    };
    for name in ["AUX", "con", "NUL", "COM1", "lpt9"] {
        let refused = draft(EnvironmentVariableDelivery::File).validate(name);
        assert!(refused.is_err(), "{name}");
        let value = draft(EnvironmentVariableDelivery::Value).validate(name);
        assert!(value.is_ok(), "{name}");
    }
    for name in ["AUX_FILE", "COM", "COM10", "CONSOLE"] {
        let file = draft(EnvironmentVariableDelivery::File).validate(name);
        assert!(file.is_ok(), "{name}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn variables_are_set_together_or_not_at_all() {
    let (_, store) = store().await;
    let environment = open_provisioned(&store, "env-1").await.environment_id;
    let written = store
        .put_variables(put_variables("env-1", &[("B", "2"), ("A", "1")], 3_000))
        .await
        .expect("put");
    assert_eq!(
        written
            .iter()
            .map(|record| record.name.as_str())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    // One bad entry keeps the good one from being written.
    assert!(
        store
            .put_variables(put_variables("env-1", &[("C", "3"), ("PATH", "/x")], 3_100))
            .await
            .is_err()
    );
    // A second writer that only means to create does not replace the first.
    assert!(matches!(
        store
            .put_variables(PutEnvironmentVariables {
                create_only: true,
                ..put_variables("env-1", &[("A", "other"), ("D", "4")], 3_200)
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists { id, .. }) if id == "env-1/A"
    ));
    let listed = store.list_variables(&environment).await.expect("list");
    assert_eq!(listed, written);

    // Replacing keeps when it was created.
    let replaced = store
        .put_variables(put_variables("env-1", &[("A", "new")], 4_000))
        .await
        .expect("replace");
    assert_eq!(
        (replaced[0].created_at_ms, replaced[0].updated_at_ms),
        (3_000, 4_000)
    );
    store
        .delete_variable(&environment, "B")
        .await
        .expect("delete");
    assert!(matches!(
        store.delete_variable(&environment, "B").await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn names_that_differ_only_in_case_do_not_share_a_machine() {
    let (_, store) = store().await;
    open_provisioned(&store, "env-1").await;
    store
        .put_variables(put_variables("env-1", &[("Token", "1")], 3_000))
        .await
        .expect("put");
    assert!(
        store
            .put_variables(put_variables("env-1", &[("TOKEN", "2")], 3_100))
            .await
            .is_err()
    );
    assert!(
        store
            .put_variables(put_variables("env-1", &[("x", "1"), ("X", "2")], 3_200))
            .await
            .is_err()
    );
    store
        .put_variables(put_variables("env-1", &[("Token", "2")], 3_300))
        .await
        .expect("the same name is replaced");
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_environment_has_its_variables_and_network_from_the_start() {
    let (_, store) = store().await;
    let request = CreateEnvironment {
        variables: [("AWS_REGION".to_owned(), plain("eu-west-1"))].into(),
        network: Some(EnvironmentNetworkDraft {
            access: NetworkAccess::Restricted,
            destinations: [destination("ledger", "ledger-db.internal", &[1521])].into(),
        }),
        ..create("r-1", "env-1", 2_000)
    };
    let created = store
        .create_environment(request.clone())
        .await
        .expect("create");
    let network = store
        .read_network(&created.environment_id)
        .await
        .expect("network");
    assert_eq!(network.revision, 1);
    assert_eq!(network.access, NetworkAccess::Restricted);
    assert_eq!(network.next_attempt_at_ms, Some(2_000));
    // While the machine is being created, its creation carries the network.
    assert!(store.list_network_work(9_000, 10).await.unwrap().is_empty());

    // A retry returns the environment and leaves later changes alone.
    store
        .put_variables(put_variables(
            "env-1",
            &[("AWS_REGION", "us-east-1")],
            3_000,
        ))
        .await
        .expect("change");
    store.create_environment(request).await.expect("retry");
    let variables = store
        .list_variables(&created.environment_id)
        .await
        .expect("variables");
    assert_eq!(variables.len(), 1);
    assert_eq!(variables[0].source, plain("us-east-1").source);
}

fn destination(
    name: &str,
    host: &str,
    ports: &[u16],
) -> (DestinationName, EnvironmentDestinationDraft) {
    (
        DestinationName::new(name).unwrap(),
        EnvironmentDestinationDraft {
            host: NetworkHost::new(host).unwrap(),
            ports: ports.to_vec(),
            description: None,
            metadata: BTreeMap::new(),
        },
    )
}

fn network_change(environment: &str, at_ms: i64) -> ChangeEnvironmentNetwork {
    ChangeEnvironmentNetwork {
        environment_id: EnvironmentId::new(environment),
        access: None,
        put: BTreeMap::new(),
        create_only: false,
        remove: BTreeSet::new(),
        at_ms,
    }
}

fn reported(revision: u64) -> NetworkObservation {
    NetworkObservation {
        revision,
        access: NetworkAccess::Restricted,
        destinations: Vec::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_network_change_is_owed_until_the_provider_reports_its_revision() {
    let (_, store) = store().await;
    let environment = open_provisioned(&store, "env-1").await.environment_id;
    assert_eq!(
        store.read_network(&environment).await.unwrap(),
        EnvironmentNetworkRecord::unset(environment.clone())
    );

    let changed = store
        .change_network(ChangeEnvironmentNetwork {
            access: Some(NetworkAccess::Restricted),
            put: [destination("wiki", "wiki.example.com", &[])].into(),
            ..network_change("env-1", 3_000)
        })
        .await
        .expect("restrict");
    assert_eq!(changed.revision, 1);
    assert_eq!(
        changed.destinations.values().next().unwrap().ports,
        [DEFAULT_DESTINATION_PORT]
    );
    assert_eq!(store.list_network_work(2_999, 10).await.unwrap(), []);
    assert_eq!(store.list_network_work(3_000, 10).await.unwrap().len(), 1);

    // A failed attempt waits, with a reason people can read.
    let waiting = store
        .schedule_network_attempt(ScheduleNetworkAttempt {
            environment_id: environment.clone(),
            revision: 1,
            next_attempt_at_ms: Some(5_000),
            attempts: 1,
            message: Some("the provider did not answer".to_owned()),
        })
        .await
        .expect("schedule");
    assert_eq!(waiting.attempts, 1);
    assert_eq!(store.list_network_work(4_000, 10).await.unwrap(), []);

    // A newer change is due at once, and the outcome of the older attempt no
    // longer matters.
    store
        .change_network(ChangeEnvironmentNetwork {
            put: [destination("db", "10.0.0.5", &[5432, 5432, 5433])].into(),
            ..network_change("env-1", 4_000)
        })
        .await
        .expect("add");
    store
        .schedule_network_attempt(ScheduleNetworkAttempt {
            environment_id: environment.clone(),
            revision: 1,
            next_attempt_at_ms: None,
            attempts: 0,
            message: None,
        })
        .await
        .expect("late outcome");
    let current = store.read_network(&environment).await.unwrap();
    assert_eq!(
        (current.revision, current.next_attempt_at_ms),
        (2, Some(4_000))
    );
    assert_eq!(
        current.destinations[&DestinationName::new("db").unwrap()].ports,
        [5432, 5433]
    );

    for (revision, owed) in [(1, true), (2, false)] {
        store
            .record_target_observation(observation(
                &environment,
                Some("target-env-1"),
                ObservedTarget {
                    network: Some(reported(revision)),
                    ..observed(TargetPhase::Active, None, 6_000 + revision as i64)
                },
            ))
            .await
            .expect("report");
        assert_eq!(
            store
                .read_network(&environment)
                .await
                .unwrap()
                .next_attempt_at_ms
                .is_some(),
            owed,
            "revision {revision}"
        );
    }
}

#[test]
fn writing_what_is_there_already_changes_nothing() {
    let mut record = EnvironmentNetworkRecord::unset(EnvironmentId::new("env-1"));
    let change = |at_ms| ChangeEnvironmentNetwork {
        access: Some(NetworkAccess::Restricted),
        put: [destination("wiki", "wiki.example.com", &[443])].into(),
        ..network_change("env-1", at_ms)
    };
    assert!(change(1_000).apply(&mut record, true).unwrap());
    let before = record.clone();
    assert!(!change(2_000).apply(&mut record, true).unwrap());
    assert_eq!(record, before);
}

#[test]
fn nobody_is_owed_a_change_of_a_connected_machine() {
    let mut record = EnvironmentNetworkRecord::unset(EnvironmentId::new("env-1"));
    ChangeEnvironmentNetwork {
        access: Some(NetworkAccess::Restricted),
        ..network_change("env-1", 1_000)
    }
    .apply(&mut record, false)
    .unwrap();
    assert_eq!(record.access, NetworkAccess::Restricted);
    assert_eq!((record.revision, record.next_attempt_at_ms), (1, None));
}

#[test]
fn a_destination_is_created_once_and_removed_by_name() {
    let mut record = EnvironmentNetworkRecord::unset(EnvironmentId::new("env-1"));
    let create = || ChangeEnvironmentNetwork {
        put: [destination("wiki", "wiki.example.com", &[443])].into(),
        create_only: true,
        ..network_change("env-1", 1_000)
    };
    create().apply(&mut record, true).unwrap();
    assert!(matches!(
        create().apply(&mut record, true),
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));
    let remove = |name: &str| ChangeEnvironmentNetwork {
        remove: [DestinationName::new(name).unwrap()].into(),
        ..network_change("env-1", 2_000)
    };
    assert!(matches!(
        remove("other").apply(&mut record, true),
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
    assert!(remove("wiki").apply(&mut record, true).unwrap());
    assert!(record.destinations.is_empty());
    // Setting and removing one name at once has no meaning.
    assert!(matches!(
        ChangeEnvironmentNetwork {
            put: [destination("wiki", "wiki.example.com", &[443])].into(),
            ..remove("wiki")
        }
        .apply(&mut record, true),
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    // A port nobody can connect to is refused.
    assert!(
        ChangeEnvironmentNetwork {
            put: [destination("bad", "10.0.0.1", &[0])].into(),
            ..network_change("env-1", 3_000)
        }
        .apply(&mut record, true)
        .is_err()
    );
}

#[test]
fn universe_deletion_takes_over_a_close_without_resetting_its_progress() {
    let mut record = create("request", "environment", 1_000).record().unwrap();
    let close = BeginCloseEnvironment {
        environment_id: record.environment_id.clone(),
        reason: EnvironmentCloseReason::Requested,
        at_ms: 2_000,
    };
    assert!(close.apply(&mut record).unwrap());
    record.provisioned_mut().unwrap().attempts = 2;
    record.provisioned_mut().unwrap().next_attempt_at_ms = Some(4_000);
    record.state_message = Some("provider is still closing".into());
    record.updated_at_ms = 2_500;
    let before = record.clone();
    let deletion = BeginCloseEnvironment {
        reason: EnvironmentCloseReason::UniverseDeleted,
        at_ms: 3_000,
        ..close
    };
    assert!(deletion.apply(&mut record).unwrap());
    let mut expected = before;
    expected.close_reason = Some(EnvironmentCloseReason::UniverseDeleted);
    expected.updated_at_ms = 3_000;
    assert_eq!(record, expected);
    assert_eq!(record.state, EnvironmentState::Closing);
    assert_eq!(record.provisioned().unwrap().attempts, 2);
    assert!(
        !BeginCloseEnvironment {
            at_ms: 5_000,
            ..deletion
        }
        .apply(&mut record)
        .unwrap()
    );
    assert_eq!(record, expected);
}

#[test]
fn deletion_close_preserves_newer_timestamps_and_never_changes_closed_rows() {
    let mut record = create("request", "environment", 1_000).record().unwrap();
    let close = BeginCloseEnvironment {
        environment_id: record.environment_id.clone(),
        reason: EnvironmentCloseReason::Requested,
        at_ms: 2_000,
    };
    assert!(close.apply(&mut record).unwrap());
    record.updated_at_ms = 4_000;
    let mut already_closed = record.clone();
    assert!(
        FinishCloseEnvironment {
            environment_id: record.environment_id.clone(),
            at_ms: 5_000,
        }
        .apply(&mut already_closed)
        .unwrap()
    );
    let closed_before = already_closed.clone();
    let deletion = BeginCloseEnvironment {
        reason: EnvironmentCloseReason::UniverseDeleted,
        at_ms: 3_000,
        ..close
    };
    assert!(deletion.apply(&mut record).unwrap());
    assert_eq!(record.updated_at_ms, 4_000);
    assert!(!deletion.apply(&mut already_closed).unwrap());
    assert_eq!(already_closed, closed_before);
}

#[tokio::test(flavor = "current_thread")]
async fn registering_a_provider_grants_no_implicit_access() {
    let universe_id = Uuid::new_v4();
    let store = InMemoryEnvironmentRegistryStore::for_universe(universe_id);
    store.put_provider(provider()).await.expect("provider");
    assert!(
        store
            .list_provider_bindings(universe_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        store
            .create_environment(create("r-1", "env-1", 2_000))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    assert!(matches!(
        store
            .create_environment(CreateEnvironment {
                provider_id: EnvironmentProviderId::new("missing"),
                ..create("r-2", "env-2", 2_100)
            })
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
}

#[test]
fn a_daemon_names_its_system_in_its_target() {
    for (target, os) in [
        ("x86_64-unknown-linux-musl", DaemonOs::Linux),
        ("aarch64-apple-darwin", DaemonOs::Macos),
        ("x86_64-pc-windows-msvc", DaemonOs::Windows),
        ("x86_64-unknown-freebsd", DaemonOs::Other),
    ] {
        let daemon = ImplementationInfo::new("lightspeed-envd")
            .and_then(|info| info.with_target(target))
            .unwrap();
        assert_eq!(DaemonBuild::from_implementation(&daemon, 8, 0).os, Some(os));
        assert_eq!(DaemonOs::parse(os.as_str()), Some(os));
    }
    let unnamed = ImplementationInfo::new("other-daemon").unwrap();
    assert_eq!(DaemonBuild::from_implementation(&unnamed, 8, 0).os, None);
}
