use std::time::Duration;

use serde_json::json;
use tokio::time::{Instant, sleep, timeout};

use crate::{
    Backend, Kubernetes,
    resource::name,
    tests::{Cluster, config, persistent_config, provider, request, schedule, sync_cache},
};

// Deliver just the current snapshot and reconcile the key, without a sweep.
async fn deliver(backend: &Kubernetes, cluster: &Cluster) -> Option<Instant> {
    sync_cache(backend, cluster);
    backend
        .reconcile_event(&name(&request().owner))
        .await
        .unwrap()
}

#[tokio::test]
async fn stable_keys_need_no_api_reads_and_missing_cached_children_cannot_cause_failure() {
    for persistent in [false, true] {
        let cluster = Cluster::default();
        let backend = provider(
            &cluster,
            if persistent {
                persistent_config()
            } else {
                config()
            },
        );
        backend.create(request()).await.unwrap();
        deliver(&backend, &cluster).await;
        if persistent {
            deliver(&backend, &cluster).await;
            schedule(&mut cluster.lock().unwrap(), "replica", "10.1.1.1");
            deliver(&backend, &cluster).await;
        }
        let key = name(&request().owner);
        sync_cache(&backend, &cluster);
        let before = cluster.lock().unwrap().api_reads;
        for _ in 0..5 {
            backend.reconcile_event(&key).await.unwrap();
        }
        assert_eq!(cluster.lock().unwrap().api_reads, before);

        backend.sweep().await.unwrap();
        assert_eq!(cluster.lock().unwrap().api_reads, before + 6);
        let before = cluster.lock().unwrap().api_reads;

        // Watch streams are independent. The CR's UID binding can arrive
        // before any of the associated objects are visible to the cache.
        let cr = cluster.lock().unwrap().environment.clone().unwrap();
        backend.cache.seed(
            vec![serde_json::from_value(cr.clone()).unwrap()],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        );
        backend.reconcile_event(&key).await.unwrap();
        let store = cluster.lock().unwrap();
        assert!(store.api_reads > before);
        assert_eq!(store.environment.as_ref(), Some(&cr));
        assert!(store.pod.is_some());
        assert_eq!(store.launches, usize::from(!persistent));
    }
}

#[tokio::test]
async fn keyed_events_record_replacement_and_drive_workspace_cleanup() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    backend.create(request()).await.unwrap();
    deliver(&backend, &cluster).await;
    assert!(cluster.lock().unwrap().set.is_none());
    deliver(&backend, &cluster).await;
    for uid in ["original", "replacement"] {
        schedule(&mut cluster.lock().unwrap(), uid, "10.1.1.2");
        deliver(&backend, &cluster).await;
        assert_eq!(
            cluster.lock().unwrap().environment.as_ref().unwrap()["status"]["podUid"],
            uid
        );
    }
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["deletionTimestamp"] =
        json!("2026-01-01T00:00:00Z");
    for _ in 0..6 {
        deliver(&backend, &cluster).await;
    }
    let store = cluster.lock().unwrap();
    assert!(store.environment.is_none() && store.set.is_none() && store.pod.is_none());
    assert!(store.service.is_none() && store.claim.is_none());
    assert_eq!(store.claims, 1);
}

#[tokio::test]
async fn stale_create_event_cannot_launch_after_close() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, config());
    backend.create(request()).await.unwrap();
    sync_cache(&backend, &cluster);
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["deletionTimestamp"] =
        json!("2026-01-01T00:00:00Z");
    backend
        .reconcile_event(&name(&request().owner))
        .await
        .unwrap();
    let store = cluster.lock().unwrap();
    assert!(store.environment.is_none());
    assert_eq!(store.launches, 0);
}

#[tokio::test]
async fn retry_after_status_conflict_adopts_existing_pod_without_another_event() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, config());
    backend.create(request()).await.unwrap();
    cluster.lock().unwrap().fail_status_once = true;
    sync_cache(&backend, &cluster);
    backend.cache.enqueue(name(&request().owner));
    let started = Instant::now();
    let recorded = async {
        loop {
            if cluster.lock().unwrap().environment.as_ref().unwrap()["status"]["podUid"]
                == "pod-uid"
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = backend.events() => panic!("worker stopped"),
        result = timeout(Duration::from_secs(5), recorded) => result.unwrap(),
    }
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(cluster.lock().unwrap().launches, 1);
}

#[tokio::test]
async fn startup_deadline_is_scheduled_only_until_first_workspace_launch() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    backend.create(request()).await.unwrap();
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
        json!("2099-01-01T00:00:00Z");
    let deadline = deliver(&backend, &cluster).await.unwrap();
    assert!(deadline > Instant::now());
    deliver(&backend, &cluster).await;
    schedule(&mut cluster.lock().unwrap(), "replica", "10.1.1.1");
    deliver(&backend, &cluster).await;
    assert!(deliver(&backend, &cluster).await.is_none());
}
