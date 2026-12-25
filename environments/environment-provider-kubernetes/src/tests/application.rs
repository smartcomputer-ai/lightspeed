use super::*;
use environment_protocol::{
    application::{ApplicationRoute, hostname_label},
    control::ingress::IngressOrigin,
};
use environment_provider::application::ApplicationRoutes;

fn enabled(persistent: bool) -> Config {
    let mut cfg = if persistent {
        persistent_config()
    } else {
        config()
    };
    cfg.application_base_url = Some("https://apps.example.com:8443/".into());
    cfg.templates[0].application_port = Some(8080);
    cfg
}

fn ensure(origin: IngressOrigin) -> EnsureIngressParams {
    EnsureIngressParams {
        target: target(),
        origin,
    }
}

fn route(origin: IngressOrigin) -> ApplicationRoute {
    let owner = request().owner;
    let label = hostname_label(
        owner.universe_id.as_str(),
        owner.environment_id.as_str(),
        origin == IngressOrigin::Isolated,
    );
    ApplicationRoute {
        universe_id: owner.universe_id.to_string(),
        environment_id: owner.environment_id.to_string(),
        target_id: "cr-uid".into(),
        hostname: format!("{label}.apps.example.com"),
    }
}

async fn running(persistent: bool) -> (Cluster, Kubernetes) {
    let cluster = Cluster::default();
    let backend = provider(&cluster, enabled(persistent));
    backend.create(request()).await.unwrap();
    backend.sweep().await.unwrap();
    if persistent {
        backend.sweep().await.unwrap();
        schedule(&mut cluster.lock().unwrap(), "first", "10.0.0.1");
        backend.sweep().await.unwrap();
    } else {
        cluster.lock().unwrap().pod.as_mut().unwrap()["status"] =
            json!({"phase":"Running","podIP":"10.0.0.1"});
    }
    assert_eq!(
        cluster.lock().unwrap().pod.as_ref().unwrap()["metadata"]["labels"][pod::APPLICATION_PORT],
        "8080"
    );
    sync_cache(&backend, &cluster);
    (cluster, backend)
}

#[test]
fn application_config_requires_https_dns_and_a_non_daemon_port() {
    let mut cfg = enabled(false);
    for port in [1024, 65535] {
        cfg.templates[0].application_port = Some(port);
        cfg.validate().unwrap();
    }
    for port in [0, 1023, 19091] {
        cfg.templates[0].application_port = Some(port);
        assert!(cfg.validate().is_err());
    }
    cfg.templates[0].application_port = Some(8080);
    cfg.application_base_url = None;
    assert!(cfg.validate().is_err());
    for bad in [
        "http://apps.example.com",
        "https://127.0.0.1",
        "https://[::1]",
        "https://apps.example.com:0",
        "https://user@apps.example.com",
        "https://*.example.com",
        "https://a.example/path",
        "https://example.com/..",
        "https://a.example/?query",
        "https://a.example/#frag",
        "https://-a.example",
        "https://a..example",
    ] {
        cfg.application_base_url = Some(bad.into());
        assert!(cfg.validate().is_err(), "{bad}");
    }
}

#[tokio::test]
async fn old_snapshots_do_not_gain_publish_permission() {
    let cluster = Cluster::default();
    let disabled = provider(&cluster, config());
    assert!(!disabled.ingress_enabled());
    let list = ListTemplatesParams {
        universe_id: request().owner.universe_id,
    };
    assert!(!disabled.list(list.clone()).await.unwrap().templates[0].public_ingress);
    disabled.create(request()).await.unwrap();
    assert_eq!(
        disabled
            .ensure_ingress(ensure(IngressOrigin::Original))
            .await
            .unwrap_err()
            .kind(),
        ProtocolErrorKind::CapabilityUnavailable
    );
    let enabled = provider(&cluster, enabled(false));
    assert!(enabled.ingress_enabled());
    assert!(enabled.list(list).await.unwrap().templates[0].public_ingress);
    assert!(matches!(
        enabled
            .ensure_ingress(ensure(IngressOrigin::Original))
            .await
            .unwrap_err()
            .data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::IngressUnsupported
        }
    ));
    assert_eq!(cluster.lock().unwrap().publication_patches, 0);
}

#[tokio::test]
async fn publication_survives_restart_switches_origin_and_revokes_idempotently() {
    let (cluster, backend) = running(false).await;
    let original = route(IngressOrigin::Original);
    assert_eq!(
        backend.destination(original.clone()).await,
        Err(StatusCode::NOT_FOUND)
    );
    let first = backend
        .ensure_ingress(ensure(IngressOrigin::Original))
        .await
        .unwrap();
    assert_eq!(
        first.ingress.as_ref().unwrap().endpoint.as_str(),
        format!("https://{}:8443", original.hostname)
    );
    assert_eq!(
        backend
            .ensure_ingress(ensure(IngressOrigin::Original))
            .await
            .unwrap(),
        first
    );
    assert_eq!(cluster.lock().unwrap().publication_patches, 1);
    let restarted = provider(&cluster, enabled(false));
    sync_cache(&restarted, &cluster);
    assert_eq!(
        restarted
            .get(GetTargetParams { target: target() })
            .await
            .unwrap(),
        first
    );
    assert_eq!(
        restarted.destination(original.clone()).await.unwrap(),
        "10.0.0.1:8080".parse().unwrap()
    );
    for wrong in [
        ApplicationRoute {
            target_id: "stale".into(),
            ..original.clone()
        },
        ApplicationRoute {
            environment_id: "different".into(),
            ..original.clone()
        },
        ApplicationRoute {
            universe_id: "other".into(),
            ..original.clone()
        },
        ApplicationRoute {
            hostname: "wrong.example.com".into(),
            ..original.clone()
        },
    ] {
        assert_eq!(
            restarted.destination(wrong).await,
            Err(StatusCode::NOT_FOUND)
        );
    }
    let isolated = route(IngressOrigin::Isolated);
    let switched = restarted
        .ensure_ingress(ensure(IngressOrigin::Isolated))
        .await
        .unwrap();
    assert_eq!(
        switched.ingress.unwrap().endpoint.as_str(),
        format!("https://{}:8443", isolated.hostname)
    );
    assert_eq!(
        restarted.destination(original).await,
        Err(StatusCode::NOT_FOUND)
    );
    assert!(restarted.destination(isolated.clone()).await.is_ok());
    sync_cache(&backend, &cluster);
    for _ in 0..2 {
        assert!(
            backend
                .remove_ingress(RemoveIngressParams { target: target() })
                .await
                .unwrap()
                .ingress
                .is_none()
        );
    }
    assert_eq!(cluster.lock().unwrap().publication_patches, 3);
    assert_eq!(
        backend.destination(isolated).await,
        Err(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn publication_conflicts_rotation_and_revocation_fail_closed() {
    let (cluster, backend) = running(false).await;
    let original = route(IngressOrigin::Original);
    cluster.lock().unwrap().conflict_once = true;
    assert_eq!(
        backend
            .ensure_ingress(ensure(IngressOrigin::Original))
            .await
            .unwrap_err()
            .kind(),
        ProtocolErrorKind::Unavailable
    );
    assert!(backend.destination(original.clone()).await.is_err());
    backend
        .ensure_ingress(ensure(IngressOrigin::Original))
        .await
        .unwrap();
    let mut rotated = enabled(false);
    rotated.application_base_url = Some("https://new.example.com".into());
    let mut changed = enabled(false);
    changed.templates[0].application_port = Some(8090);
    for cfg in [config(), rotated, changed] {
        let restarted = provider(&cluster, cfg);
        sync_cache(&restarted, &cluster);
        assert!(restarted.destination(original.clone()).await.is_err());
        assert!(
            restarted
                .get(GetTargetParams { target: target() })
                .await
                .unwrap()
                .ingress
                .is_none()
        );
    }
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["annotations"] = json!({});
    sync_cache(&backend, &cluster);
    assert_eq!(
        backend.destination(original).await,
        Err(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn published_workspace_routes_only_to_the_live_owned_replica() {
    let (cluster, backend) = running(true).await;
    backend
        .ensure_ingress(ensure(IngressOrigin::Isolated))
        .await
        .unwrap();
    let isolated = route(IngressOrigin::Isolated);
    cluster.lock().unwrap().pod = None;
    sync_cache(&backend, &cluster);
    assert!(backend.destination(isolated.clone()).await.is_err());
    schedule(&mut cluster.lock().unwrap(), "replacement", "10.0.0.2");
    sync_cache(&backend, &cluster);
    assert_eq!(
        backend.destination(isolated.clone()).await.unwrap(),
        "10.0.0.2:8080".parse().unwrap()
    );
    cluster.lock().unwrap().pod.as_mut().unwrap()["metadata"]["ownerReferences"][0]["uid"] =
        json!("foreign-set");
    sync_cache(&backend, &cluster);
    assert!(backend.destination(isolated.clone()).await.is_err());
    schedule(&mut cluster.lock().unwrap(), "replacement", "10.0.0.2");
    sync_cache(&backend, &cluster);
    backend
        .close(CloseTargetParams { target: target() })
        .await
        .unwrap();
    assert_eq!(
        backend.destination(isolated).await,
        Err(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn shared_router_authenticates_the_current_provider_ticket_before_lookup() {
    use environment_protocol::application::issue_ticket;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Error, client::IntoClientRequest},
    };

    let cluster = Cluster::default();
    let service = Router::new().fallback(api).with_state(cluster.clone());
    let backend = Kubernetes::new(
        Client::new(service, "workloads"),
        enabled(false),
        "rotated-key".into(),
    )
    .unwrap();
    sync_cache(&backend, &cluster);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/application", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, backend.application_router())
            .await
            .unwrap()
    });
    // A valid ticket reaches lookup of the nonexistent target. The old key
    // fails authentication even when the caller presents the controller bearer.
    for (key, expected) in [
        ("provider-key", StatusCode::UNAUTHORIZED),
        ("rotated-key", StatusCode::NOT_FOUND),
    ] {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let ticket = issue_ticket(key, "one", "a:1", "cr-uid", "apps.example.com", now);
        let mut req = url.as_str().into_client_request().unwrap();
        req.headers_mut()
            .insert("x-lightspeed-route", ticket.parse().unwrap());
        req.headers_mut()
            .insert("x-lightspeed-path", "/".parse().unwrap());
        req.headers_mut()
            .insert("authorization", "Bearer rotated-key".parse().unwrap());
        let Err(Error::Http(response)) = connect_async(req).await else {
            panic!("expected an HTTP refusal")
        };
        assert_eq!(response.status(), expected);
    }
    server.abort();
}

#[tokio::test]
async fn stale_or_foreign_targets_cannot_change_publication() {
    let (cluster, backend) = running(false).await;
    let mut stale = ensure(IngressOrigin::Original);
    stale.target.target_id = Some(ProviderTargetId::new("other-uid").unwrap());
    assert_eq!(
        backend.ensure_ingress(stale).await.unwrap_err().kind(),
        ProtocolErrorKind::NotFound
    );
    let mut foreign = target();
    foreign.owner.environment_id = EnvironmentId::new("other-owner").unwrap();
    assert!(matches!(
        backend
            .remove_ingress(RemoveIngressParams { target: foreign })
            .await
            .unwrap_err()
            .data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::OwnerMismatch
        }
    ));
    assert_eq!(cluster.lock().unwrap().publication_patches, 0);
    backend
        .ensure_ingress(ensure(IngressOrigin::Original))
        .await
        .unwrap();
    cluster.lock().unwrap().pod.as_mut().unwrap()["metadata"]["uid"] = json!("reused");
    sync_cache(&backend, &cluster);
    assert!(
        backend
            .destination(route(IngressOrigin::Original))
            .await
            .is_err()
    );
    let mut revoked = enabled(false);
    revoked.templates[0].application_port = None;
    let revoked = provider(&cluster, revoked);
    assert!(
        revoked
            .remove_ingress(RemoveIngressParams { target: target() })
            .await
            .unwrap()
            .ingress
            .is_none()
    );
    assert_eq!(cluster.lock().unwrap().publication_patches, 2);
}

#[tokio::test]
async fn routing_and_readiness_require_fresh_snapshots_without_api_reads() {
    for persistent in [false, true] {
        let (cluster, backend) = running(persistent).await;
        backend
            .ensure_ingress(ensure(IngressOrigin::Original))
            .await
            .unwrap();
        let original = route(IngressOrigin::Original);
        let reads = cluster.lock().unwrap().api_reads;
        for _ in 0..16 {
            assert!(backend.ready().await);
            assert_eq!(
                backend.route(target()).await.unwrap(),
                "10.0.0.1:19091".parse().unwrap()
            );
            assert_eq!(
                backend.destination(original.clone()).await.unwrap(),
                "10.0.0.1:8080".parse().unwrap()
            );
        }
        let cold = provider(&cluster, enabled(persistent));
        backend.cache.mark_stale();
        for unavailable in [&cold, &backend] {
            assert!(!unavailable.ready().await);
            assert_eq!(
                unavailable.route(target()).await,
                Err(DataRouteRefusal::Booting {})
            );
            assert_eq!(
                unavailable.destination(original.clone()).await,
                Err(StatusCode::SERVICE_UNAVAILABLE)
            );
        }
        sync_cache(&backend, &cluster);
        assert!(backend.ready().await);
        assert!(backend.destination(original).await.is_ok());
        assert_eq!(cluster.lock().unwrap().api_reads, reads);
        backend
            .get(GetTargetParams { target: target() })
            .await
            .unwrap();
        assert!(cluster.lock().unwrap().api_reads > reads);
    }
}

#[tokio::test]
async fn stale_close_preserves_current_routes_and_successful_close_fences_both() {
    let (cluster, backend) = running(false).await;
    backend
        .ensure_ingress(ensure(IngressOrigin::Original))
        .await
        .unwrap();
    let original = route(IngressOrigin::Original);
    let mut stale = target();
    stale.target_id = Some(ProviderTargetId::new("other").unwrap());
    assert_eq!(
        backend.route(stale.clone()).await,
        Err(DataRouteRefusal::Gone {})
    );
    backend
        .close(CloseTargetParams { target: stale })
        .await
        .unwrap();
    assert!(backend.route(target()).await.is_ok());
    assert!(backend.destination(original.clone()).await.is_ok());
    backend
        .close(CloseTargetParams { target: target() })
        .await
        .unwrap();
    let reads = cluster.lock().unwrap().api_reads;
    assert_eq!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Gone {})
    );
    assert_eq!(
        backend.destination(original).await,
        Err(StatusCode::NOT_FOUND)
    );
    assert_eq!(cluster.lock().unwrap().api_reads, reads);
}

#[tokio::test]
async fn close_while_watch_lags_fences_an_already_deleted_target() {
    let (cluster, backend) = running(false).await;
    backend
        .ensure_ingress(ensure(IngressOrigin::Original))
        .await
        .unwrap();
    let original = route(IngressOrigin::Original);
    cluster.lock().unwrap().environment = None;
    let reads = cluster.lock().unwrap().api_reads;
    assert!(backend.route(target()).await.is_ok());
    assert!(backend.destination(original.clone()).await.is_ok());
    assert_eq!(cluster.lock().unwrap().api_reads, reads);
    let obs = backend
        .close(CloseTargetParams { target: target() })
        .await
        .unwrap();
    assert_eq!(obs.phase, TargetPhase::Closed);
    assert_eq!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Gone {})
    );
    assert_eq!(
        backend.destination(original).await,
        Err(StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn new_connections_check_the_live_pod_even_when_the_watch_looks_healthy() {
    for persistent in [false, true] {
        let (cluster, backend) = running(persistent).await;
        backend
            .ensure_ingress(ensure(IngressOrigin::Original))
            .await
            .unwrap();
        let route = route(IngressOrigin::Original);
        let reads = cluster.lock().unwrap().api_reads;
        let address = backend.destination(route.clone()).await.unwrap();
        let data = backend.route(target()).await.unwrap();
        let guard = backend.connection_guard(&route, address).unwrap().unwrap();
        assert!(backend.connection_guard(&route, data).is_err());
        assert_eq!(cluster.lock().unwrap().api_reads, reads);
        guard.verify().await.unwrap();
        backend.verify_route(target(), data).await.unwrap();
        assert_eq!(cluster.lock().unwrap().api_reads, reads + 2);

        // Only change the live API. The stale snapshot continues to select
        // the old endpoint, but neither new connection may forward traffic.
        let original = cluster.lock().unwrap().pod.clone().unwrap();
        assert_eq!(
            guard.identity(),
            original["metadata"]["uid"].as_str().unwrap()
        );
        for (pointer, value) in [
            ("/metadata/uid", "replacement"),
            ("/metadata/ownerReferences/0/uid", "foreign"),
            ("/status/podIP", "10.0.0.2"),
            ("/status/phase", "Failed"),
        ] {
            let mut pod = original.clone();
            *pod.pointer_mut(pointer).unwrap() = json!(value);
            cluster.lock().unwrap().pod = Some(pod);
            assert_eq!(guard.verify().await, Err(StatusCode::SERVICE_UNAVAILABLE));
            assert_eq!(
                backend.verify_route(target(), data).await,
                Err(DataRouteRefusal::Booting {})
            );
        }
        let mut terminating = original;
        terminating["metadata"]["deletionTimestamp"] = json!(NOW);
        for pod in [Some(terminating), None] {
            cluster.lock().unwrap().pod = pod;
            assert_eq!(guard.verify().await, Err(StatusCode::SERVICE_UNAVAILABLE));
            assert_eq!(
                backend.verify_route(target(), data).await,
                Err(DataRouteRefusal::Booting {})
            );
        }
        assert_eq!(cluster.lock().unwrap().api_reads, reads + 14);
    }
}

#[tokio::test]
async fn same_address_replacement_changes_pool_identity_and_revocation_denies_guards() {
    let (cluster, backend) = running(true).await;
    backend
        .ensure_ingress(ensure(IngressOrigin::Original))
        .await
        .unwrap();
    let route = route(IngressOrigin::Original);
    let address = backend.destination(route.clone()).await.unwrap();
    let first = backend.connection_guard(&route, address).unwrap().unwrap();
    schedule(&mut cluster.lock().unwrap(), "second", "10.0.0.1");
    sync_cache(&backend, &cluster);
    let second = backend.connection_guard(&route, address).unwrap().unwrap();
    assert_ne!(first.identity(), second.identity());
    assert_eq!(first.verify().await, Err(StatusCode::SERVICE_UNAVAILABLE));
    second.verify().await.unwrap();
    backend
        .remove_ingress(RemoveIngressParams { target: target() })
        .await
        .unwrap();
    assert!(matches!(
        backend.connection_guard(&route, address),
        Err(StatusCode::NOT_FOUND)
    ));
    backend.cache.mark_stale();
    assert!(matches!(
        backend.connection_guard(&route, address),
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
}
