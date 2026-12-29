use super::*;

impl Cache {
    pub(crate) fn seed(
        &self,
        envs: Vec<Environment>,
        pods: Vec<Pod>,
        claims: Vec<Claim>,
        services: Vec<Service>,
        sets: Vec<StatefulSet>,
        policies: Vec<NetworkPolicy>,
    ) {
        fn indexed<K: ResourceExt>(items: Vec<K>) -> HashMap<String, K> {
            items
                .into_iter()
                .map(|value| (value.name_any(), value))
                .collect()
        }
        let mut state = self.0.state.write().unwrap();
        // The fake store edits status in place without advancing resourceVersion.
        *state = State::default();
        let now = Instant::now();
        state.install(indexed(envs), now);
        state.install(indexed(pods), now);
        state.install(indexed(claims), now);
        state.install(indexed(services), now);
        state.install(indexed(sets), now);
        state.install(indexed(policies), now);
        self.0.work.notify_one();
    }

    pub(crate) fn mark_stale(&self) {
        self.0.state.write().unwrap().health[0].listed = Some(Instant::now() - MAX_AGE);
    }
}

use std::{convert::Infallible, sync::Mutex};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State as AxumState,
    http::Uri,
    response::{IntoResponse, Response},
};
use futures_util::{FutureExt, stream};
use kube::Client;
use serde_json::json;
use tokio::{sync::mpsc, task::yield_now, time::advance};

use crate::{
    Kubernetes,
    tests::{config, request},
};

fn environment(version: &str) -> Environment {
    let mut cr = Environment::approved(&request().owner, config().templates.remove(0), None);
    cr.metadata.uid = Some("target-uid".into());
    cr.metadata.resource_version = Some(version.into());
    cr
}

fn member(uid: &str, version: &str) -> Pod {
    let mut pod = Pod::default();
    pod.metadata = crate::pod::child_metadata(&environment("1"));
    pod.metadata.uid = Some(uid.into());
    pod.metadata.resource_version = Some(version.into());
    pod
}

#[tokio::test]
async fn child_changes_coalesce_by_target_uid_and_stale_deletes_cannot_remove_replacements() {
    let cache = Cache::default();
    let cr = environment("1");
    let name = cr.name_any();
    cache.seed(vec![cr.clone()], vec![], vec![], vec![], vec![], vec![]);
    assert_eq!(cache.next().await, name);
    let mut state = cache.0.state.write().unwrap();
    let mut pod = member("one", "2");
    let key = pod.name_any();
    state.event(pod.clone(), false).unwrap();
    state.event(member("two", "3"), false).unwrap();
    state.event(pod.clone(), true).unwrap();
    assert_eq!(state.pods[&key].uid().unwrap(), "two");
    assert_eq!(state.queue.pop_front(), Some(name.clone()));
    assert!(state.queue.is_empty());
    state.queued.clear();

    // StatefulSet members carry the CR UID label and a set owner reference.
    pod.metadata.resource_version = Some("4".into());
    pod.metadata.name = Some(format!("{key}-0"));
    let owner = &mut pod.metadata.owner_references.as_mut().unwrap()[0];
    owner.kind = "StatefulSet".into();
    owner.api_version = "apps/v1".into();
    owner.name = key;
    owner.uid = "set-uid".into();
    state.event(pod.clone(), false).unwrap();
    assert_eq!(state.queue.pop_front(), Some(name));
    state.queued.clear();
    state.event(cr, true).unwrap();
    state.queue.clear();
    state.queued.clear();
    state.event(pod, true).unwrap();
    assert!(state.queue.is_empty());
}

#[test]
fn local_writes_fence_older_watch_events_and_close_survives_delayed_delivery() {
    let cache = Cache::default();
    let name = environment("9").name_any();
    cache.seed(
        vec![environment("9")],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
    );
    cache.observe_local(&environment("11"));
    {
        let mut state = cache.0.state.write().unwrap();
        state.event(environment("10"), false).unwrap();
        assert_eq!(state.environments[&name].resource_version().unwrap(), "11");
        state.event(environment("11"), false).unwrap();
        state.event(environment("12"), false).unwrap();
    }
    cache.observe_local(&environment("11"));
    assert_eq!(
        cache
            .snapshot()
            .unwrap()
            .environment(&name)
            .unwrap()
            .resource_version()
            .unwrap(),
        "12"
    );
    cache.invalidate(&name);
    cache
        .0
        .state
        .write()
        .unwrap()
        .event(environment("13"), false)
        .unwrap();
    let snapshot = cache.snapshot().unwrap();
    assert!(snapshot.environment(&name).is_none());
    assert!(snapshot.raw_environment(&name).is_some());
    drop(snapshot);
    cache.seed(vec![], vec![], vec![], vec![], vec![], vec![]);
    assert!(cache.snapshot().unwrap().raw_environment(&name).is_none());
}

#[tokio::test(start_paused = true)]
async fn stale_kind_blocks_reads_and_work_even_if_other_streams_are_busy() {
    let cache = Cache::default();
    cache.seed(
        vec![environment("1")],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
    );
    advance(MAX_AGE).await;
    {
        let mut state = cache.0.state.write().unwrap();
        state.event(environment("2"), false).unwrap();
        for health in &mut state.health[1..] {
            health.listed = Some(Instant::now());
        }
    }
    assert!(cache.snapshot().is_none());
    assert!(cache.next().now_or_never().is_none());
    assert!(cache.metrics().contains("cache_ready 0\n"));
}

// Exercise kube's actual request and streaming decoder, without a cluster.
#[derive(Default)]
struct FakeApi {
    watches: HashMap<String, mpsc::UnboundedSender<String>>,
    lists: usize,
    checkpoints: usize,
    resumes: Vec<String>,
    paginate: bool,
    version: u64,
    stall: bool,
    pause_pods: Option<tokio::sync::oneshot::Receiver<()>>,
}

type Server = Arc<Mutex<FakeApi>>;

async fn api(AxumState(server): AxumState<Server>, uri: Uri) -> Response {
    let kind = uri.path().rsplit('/').next().unwrap();
    let query = uri.query().unwrap_or_default();
    assert!(query.contains("labelSelector="));
    let mut state = server.lock().unwrap();
    if query.contains("watch=true") {
        assert!(query.contains("timeoutSeconds=12") && query.contains("allowWatchBookmarks=true"));
        state.resumes.push(
            query
                .split('&')
                .find_map(|p| p.strip_prefix("resourceVersion="))
                .unwrap()
                .to_owned(),
        );
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        state.watches.insert(kind.into(), tx);
        let body = Body::from_stream(stream::unfold(rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|line| (Ok::<_, Infallible>(Bytes::from(line)), rx))
        }));
        return body.into_response();
    }
    if query.split('&').any(|p| p == "limit=1") {
        state.checkpoints += 1;
        return Json(json!({"metadata":{"resourceVersion":state.version.to_string()},"items":[]}))
            .into_response();
    }
    assert!(query.contains("limit=500"));
    state.lists += 1;
    if state.paginate && kind == "pods" {
        let mut pod = member("one", "1");
        pod.metadata.managed_fields = Some(vec![Default::default()]);
        let mut page = json!({"metadata":{"resourceVersion":"1"},"items":[pod]});
        if query.contains("continue=next") {
            page["items"][0]["metadata"]["name"] = json!("next-pod");
            page["items"][0]["metadata"]["uid"] = json!("two");
        } else {
            page["metadata"]["continue"] = json!("next");
        }
        return Json(page).into_response();
    }
    if state.stall {
        return Body::from_stream(stream::pending::<Result<Bytes, Infallible>>()).into_response();
    }
    let items = if kind == "lightspeedenvironments" {
        vec![environment("1")]
    } else {
        vec![]
    };
    let list = json!({"metadata":{"resourceVersion":state.version.to_string()},"items":items});
    if kind == "pods"
        && let Some(gate) = state.pause_pods.take()
    {
        return Body::from_stream(stream::once(async move {
            gate.await.unwrap();
            Ok::<_, Infallible>(Bytes::from(list.to_string()))
        }))
        .into_response();
    }
    Json(list).into_response()
}

async fn settle() {
    for _ in 0..20 {
        yield_now().await;
    }
}

async fn running() -> (Server, Cache, tokio::task::JoinHandle<()>) {
    start(FakeApi::default()).await
}

async fn start(mut api_state: FakeApi) -> (Server, Cache, tokio::task::JoinHandle<()>) {
    api_state.version = 1;
    let server = Arc::new(Mutex::new(api_state));
    let service = Router::new().fallback(api).with_state(server.clone());
    let backend =
        Kubernetes::new(Client::new(service, "workloads"), config(), "key".into()).unwrap();
    let cache = backend.cache.clone();
    assert!(!cache.ready());
    let task = tokio::spawn(async move { backend.cache.run(&backend).await });
    settle().await;
    assert!(cache.ready(), "{}", cache.metrics());
    assert_eq!(server.lock().unwrap().watches.len(), 6);
    (server, cache, task)
}

#[tokio::test(start_paused = true)]
async fn watches_deliver_events_and_relist_after_eof_and_expired_version_with_backoff() {
    let (server, cache, task) = running().await;
    let name = environment("1").name_any();
    assert_eq!(cache.next().await, name);
    let pod = member("pod-uid", "2");
    let event = json!({"type":"ADDED","object":pod});
    server.lock().unwrap().watches["pods"]
        .send(format!("{event}\n"))
        .unwrap();
    settle().await;
    assert_eq!(cache.next().now_or_never(), Some(name.clone()));
    assert!(cache.snapshot().unwrap().pod(&pod.name_any()).is_some());

    {
        let mut api = server.lock().unwrap();
        api.watches.remove("pods");
        api.version = 3;
    }
    settle().await;
    assert!(!cache.ready());
    advance(Duration::from_millis(200)).await;
    settle().await;
    assert_eq!(server.lock().unwrap().lists, 6);
    advance(Duration::from_millis(60)).await;
    settle().await;
    assert!(cache.ready());
    assert!(cache.snapshot().unwrap().pod(&pod.name_any()).is_none());
    assert_eq!(cache.next().now_or_never(), Some(name));
    let expired = json!({"type":"ERROR","object":{"status":"Failure","reason":"Expired","message":"gone","code":410}});
    server.lock().unwrap().watches["pods"]
        .send(format!("{expired}\n"))
        .unwrap();
    settle().await;
    assert!(!cache.ready());
    advance(Duration::from_millis(300)).await;
    settle().await;
    assert_eq!(server.lock().unwrap().lists, 7);
    advance(Duration::from_millis(210)).await;
    settle().await;
    assert!(cache.ready());
    let metrics = cache.metrics();
    assert!(metrics.contains("watch_errors_total{resource=\"pods\"} 2"));
    assert!(!metrics.contains("target-uid"));
    task.abort();
    let _ = task.await;
    assert!(!cache.ready());
}

#[tokio::test(start_paused = true)]
async fn silent_watch_is_renewed_without_requeuing_unchanged_objects_and_stalls_fail_closed() {
    let (server, cache, task) = running().await;
    cache.next().await;
    advance(Duration::from_secs(21)).await;
    settle().await;
    assert_eq!(server.lock().unwrap().lists, 12);
    assert!(cache.ready());
    assert!(cache.next().now_or_never().is_none());
    server.lock().unwrap().stall = true;
    advance(Duration::from_secs(21)).await;
    settle().await;
    advance(Duration::from_millis(8200)).await;
    settle().await;
    assert!(cache.snapshot().is_none());
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn refresh_cannot_undo_a_concurrent_watch_event() {
    let (server, cache, task) = running().await;
    let (release, wait) = tokio::sync::oneshot::channel();
    let old = {
        let mut api = server.lock().unwrap();
        api.pause_pods = Some(wait);
        api.watches["pods"].clone()
    };
    advance(Duration::from_secs(21)).await;
    settle().await;
    assert!(server.lock().unwrap().pause_pods.is_none());
    let pod = member("latest", "2");
    let event = json!({"type":"ADDED", "object":pod});
    old.send(format!("{event}\n")).unwrap();
    settle().await;
    release.send(()).unwrap();
    settle().await;
    assert!(cache.snapshot().unwrap().pod(&pod.name_any()).is_some());

    // The old watch stays active until a new list catches up.
    let deleted = json!({"type":"DELETED","object":member("latest","3")});
    old.send(format!("{deleted}\n")).unwrap();
    settle().await;
    assert!(cache.snapshot().unwrap().pod(&pod.name_any()).is_none());
    task.abort();
}

#[test]
fn a_delayed_local_response_cannot_resurrect_a_deleted_target() {
    let cache = Cache::default();
    let name = environment("1").name_any();
    cache.seed(
        vec![environment("1")],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
    );
    cache
        .0
        .state
        .write()
        .unwrap()
        .event(environment("3"), true)
        .unwrap();
    cache.observe_local(&environment("2"));
    assert!(cache.snapshot().unwrap().environment(&name).is_none());
}

fn bookmark(server: &Server, version: u64) {
    let event = json!({"type":"BOOKMARK","object":{"kind":"Pod","apiVersion":"v1","metadata":{"resourceVersion":version.to_string()}}});
    for tx in server.lock().unwrap().watches.values() {
        tx.send(format!("{event}\n")).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn bookmarks_renew_from_checkpoint_start_and_resume_from_applied_revision() {
    let (server, cache, task) = running().await;
    cache.next().await;
    cache.invalidate("closed");
    let epoch = Instant::now();
    for round in 1..=4 {
        advance(Duration::from_secs(10)).await;
        server.lock().unwrap().version = round + 2;
        bookmark(&server, round + 1);
        settle().await;
        assert!(cache.ready());
        {
            let state = cache.0.state.read().unwrap();
            assert_eq!(
                state.health[1].listed,
                Some(epoch + Duration::from_secs((round - 1) * 11))
            );
            assert_eq!(state.blocked.contains_key("closed"), round == 1);
        }
        advance(Duration::from_secs(1)).await;
        settle().await;
    }
    let api = server.lock().unwrap();
    assert_eq!(api.lists, 6);
    assert_eq!(api.checkpoints, 30);
    assert_eq!(api.resumes.len(), 30);
    for (index, group) in api.resumes.as_chunks::<6>().0.iter().enumerate() {
        assert!(group.iter().all(|rv| rv == &(index + 1).to_string()));
    }
    assert!(
        cache
            .metrics()
            .contains("cache_refreshes_total{resource=\"pods\"} 4")
    );
    assert!(cache.next().now_or_never().is_none());
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn lagging_bookmarks_trigger_inventory_instead_of_skipping_events() {
    let (server, cache, task) = running().await;
    server.lock().unwrap().version = 10;
    bookmark(&server, 2);
    settle().await;
    advance(Duration::from_secs(11)).await;
    settle().await;
    bookmark(&server, 9);
    settle().await;
    advance(Duration::from_secs(11)).await;
    settle().await;
    assert_eq!(server.lock().unwrap().lists, 12);
    assert_eq!(cache.0.state.read().unwrap().health[1].refreshes, 1);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn inventory_follows_continuation_and_strips_managed_fields() {
    let (server, cache, task) = start(FakeApi {
        paginate: true,
        ..Default::default()
    })
    .await;
    assert_eq!(server.lock().unwrap().lists, 7);
    let mut pod = member("two", "2");
    pod.metadata.name = Some("next-pod".into());
    pod.metadata.managed_fields = Some(vec![Default::default()]);
    let event = json!({"type":"MODIFIED","object":pod});
    server.lock().unwrap().watches["pods"]
        .send(format!("{event}\n"))
        .unwrap();
    settle().await;
    let snapshot = cache.snapshot().unwrap();
    assert!(
        snapshot
            .pod("ls-target-uid")
            .unwrap()
            .metadata
            .managed_fields
            .is_none()
    );
    let latest = snapshot.pod("next-pod").unwrap();
    assert_eq!(latest.resource_version().as_deref(), Some("2"));
    assert!(latest.metadata.managed_fields.is_none());
    task.abort();
}
