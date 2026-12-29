//! Real HTTP watches with independent PostgreSQL publishers and listeners.
//! No workers, providers, or model credentials are used.
use std::{sync::Arc, time::Duration};

use bots::BotStore;
use environments::{
    CreateExternalEnvironment, EnvironmentEndpoint, EnvironmentId, EnvironmentProvisionRequestId,
    EnvironmentStore,
};
use harness::{
    CoreAgentCodec, CoreAgentEvent, CoreAgentJoins, RunId, SessionId, TurnEvent, TurnId,
    UncommittedCoreAgentEvent,
    storage::{
        AppendSessionEvents, BlobStore, CreateSession, DraftBlock, DraftItemKind, DraftSource,
        SessionDraftStore, SessionStore,
    },
};
use serde_json::{Value, json};
use store_pg::{
    PgAccessStore, PgStore, PgStoreConfig,
    changes::{Change, ChangeBus, ChangeKind},
};
use temporal_runtime::gateway::{GatewayAgentApi, GatewayRoutes, GatewayState, gateway_router};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, EditedTree, NewRevision, RevisionAuthor,
    VfsCatalogError, VfsTotals, VfsWorkspaceId, VfsWorkspaceStore,
};

struct Watch {
    response: reqwest::Response,
    pending: Vec<u8>,
}
impl Watch {
    async fn open(url: &str, universe: Uuid, params: Value) -> anyhow::Result<Self> {
        let mut watch = Self::connect(url, universe, "universe/watch", params).await?;
        assert_eq!(watch.next().await?["method"], "watch/reset");
        Ok(watch)
    }
    async fn connect(
        url: &str,
        universe: Uuid,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Self> {
        let parts = api::http_request(method, Some(&universe.to_string()), params)?;
        let response = reqwest::Client::new()
            .get(format!("{url}{}", parts.path))
            .header("accept", "text/event-stream")
            .send()
            .await?
            .error_for_status()?;
        anyhow::ensure!(response.headers()["content-type"] == "text/event-stream");
        Ok(Self {
            response,
            pending: Vec::new(),
        })
    }
    async fn next(&mut self) -> anyhow::Result<Value> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                while let Some(end) = self.pending.windows(2).position(|pair| pair == b"\n\n") {
                    let frame = String::from_utf8(self.pending.drain(..end + 2).collect())?;
                    if let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: ")) {
                        let event = frame
                            .lines()
                            .find_map(|line| line.strip_prefix("event: "))
                            .ok_or_else(|| anyhow::anyhow!("SSE event has no name"))?;
                        return Ok(
                            json!({"method":event,"params":serde_json::from_str::<Value>(data)?}),
                        );
                    }
                }
                let chunk = self
                    .response
                    .chunk()
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("watch ended"))?;
                self.pending.extend_from_slice(&chunk);
            }
        })
        .await?
    }
    async fn method(&mut self, method: &str) -> anyhow::Result<Value> {
        // A listener may reconnect while the stream is starting.
        loop {
            let event = self.next().await?;
            if event["method"] == "watch/reset" && method != "watch/reset" {
                continue;
            }
            anyhow::ensure!(event["method"] == method, "unexpected event: {event}");
            return Ok(event["params"].clone());
        }
    }
}
async fn api_call(url: &str, universe: Uuid, method: &str, params: Value) -> anyhow::Result<Value> {
    let parts = api::http_request(method, Some(&universe.to_string()), params)?;
    let mut request = reqwest::Client::new().request(
        reqwest::Method::from_bytes(parts.method.as_str().as_bytes())?,
        format!("{url}{}", parts.path),
    );
    if let Some(body) = parts.body {
        request = request.json(&body);
    }
    let response = request.send().await?;
    anyhow::ensure!(
        response.status().is_success(),
        "HTTP error {}",
        response.status()
    );
    Ok(response.json().await?)
}
async fn ready(bus: &ChangeBus) -> anyhow::Result<()> {
    let mut changes = bus.subscribe_all();
    tokio::time::timeout(Duration::from_secs(5), async {
        while changes.recv().await?.is_some() {}
        anyhow::Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL and Temporal; serialized; no model calls"]
async fn committed_rows_reach_http_watch_across_connections() -> anyhow::Result<()> {
    let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")?;
    let reader_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await?;
    PgStore::migrate(&reader_pool).await?;
    let writer_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await?;
    let universe = Uuid::new_v4();
    let reader_bus = ChangeBus::postgres(reader_pool.clone());
    ready(&reader_bus).await?;
    let writer_bus = ChangeBus::postgres(writer_pool.clone());
    ready(&writer_bus).await?;
    let reader = Arc::new(
        PgStore::new(reader_pool.clone(), PgStoreConfig::new(universe))
            .with_changes(reader_bus.clone()),
    );
    let writer =
        PgStore::new(writer_pool.clone(), PgStoreConfig::new(universe)).with_changes(writer_bus);
    writer.ensure_universe().await?;
    let api = GatewayAgentApi::builder(
        connect_temporal(&TemporalConnectionConfig::from_env()?).await?,
        reader,
    )
    .build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let router = gateway_router(
        Arc::new(GatewayState::for_api(Arc::new(api))),
        1024 * 1024,
        GatewayRoutes {
            public: false,
            api: true,
            environment: false,
        },
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let outcome = async {
        let refused: Value = reqwest::Client::new()
            .get(format!("{endpoint}/api/v1/universes/{universe}/events"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(refused["kind"], "invalidRequest");
        session_follow(&endpoint, universe, &writer).await?;
        let mut workspaces =
            Watch::open(&endpoint, universe, json!({"kinds":["workspace"]})).await?;
        let snapshot = writer.put_bytes(b"manifest one".to_vec()).await?;
        let workspace_id = VfsWorkspaceId::new("watched");
        let created = writer
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: Some("First".into()),
                base_snapshot_ref: None,
                head_snapshot_ref: snapshot.clone(),
                head_totals: VfsTotals::default(),
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await?;
        let changed = workspaces.method("workspaces/changed").await?;
        let listed = api_call(&endpoint, universe, "vfs/workspaces/list", json!({})).await?;
        assert_eq!(changed["workspace"], listed["workspaces"][0]);
        let next = writer.put_bytes(b"manifest two".to_vec()).await?;
        let request = CommitWorkspace {
            workspace_id: workspace_id.clone(),
            expected_revision: Some(created.revision),
            display_name: Some("Updated".into()),
            revisions: vec![NewRevision::change(
                EditedTree {
                    snapshot_ref: next.clone(),
                    totals: VfsTotals {
                        files: 1,
                        bytes: 10,
                    },
                },
                RevisionAuthor::System,
            )],
            updated_at_ms: 2,
        };
        writer.commit_workspace(request.clone()).await?;
        let changed = workspaces.method("workspaces/changed").await?;
        assert_eq!(changed["workspace"]["headSnapshotRef"], next.to_string());
        assert_eq!(changed["workspace"]["revision"], 1);
        assert!(matches!(
            writer.commit_workspace(request).await,
            Err(VfsCatalogError::RevisionConflict { .. })
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(600), workspaces.next())
                .await
                .is_err(),
            "failed CAS must not publish"
        );
        writer.delete_workspace(&workspace_id).await?;
        assert_eq!(
            workspaces.method("workspaces/removed").await?["workspaceId"],
            "watched"
        );

        // The same through the API: files, a name, and an earlier state.
        let call = async |method: &str, params: Value| -> anyhow::Result<Value> {
            Ok(api_call(&endpoint, universe, method, params).await?["workspace"].clone())
        };
        let content = writer.put_bytes(b"# Notes".to_vec()).await?;
        call("vfs/workspaces/create", json!({"workspaceId": "edited"})).await?;
        workspaces.method("workspaces/changed").await?;
        let put = json!({"workspaceId": "edited", "changes": [
            {"type": "put", "path": "/notes.md", "blobRef": content, "expected": {"type": "nothing"}},
        ]});
        let edited = call("vfs/workspaces/files/update", put.clone()).await?;
        assert_eq!((&edited["revision"], &edited["files"]), (&json!(1), &json!(1)));
        let changed = workspaces.method("workspaces/changed").await?;
        assert_eq!(changed["workspace"], edited);
        assert!(call("vfs/workspaces/files/update", put).await.is_err());
        let renamed = call(
            "vfs/workspaces/update",
            json!({"workspaceId": "edited", "snapshotRef": edited["headSnapshotRef"], "displayName": "Notes"}),
        )
        .await?;
        assert_eq!(renamed["revision"], 1, "a name is no revision");
        let changed = workspaces.method("workspaces/changed").await?;
        assert_eq!(changed["workspace"]["displayName"], "Notes");
        let restored = call(
            "vfs/workspaces/revisions/restore",
            json!({"workspaceId": "edited", "revision": 0, "expectedRevision": 1}),
        )
        .await?;
        assert_eq!((&restored["revision"], &restored["files"]), (&json!(2), &json!(0)));
        workspaces.method("workspaces/changed").await?;
        let page = api_call(
            &endpoint,
            universe,
            "vfs/workspaces/revisions/list",
            json!({"workspaceId": "edited", "limit": 1}),
        )
        .await?;
        assert_eq!(page["revisions"][0]["sourceRevision"], 0);
        assert_eq!(page["nextBefore"], 2);

        // Somebody computes a tree himself and uploads its lists as plain blobs.
        let own = harness::storage::InMemoryBlobStore::new();
        let file = vfs::VfsFile {
            blob_ref: content.clone(),
            size_bytes: 7,
            media_type: None,
            executable: false,
        };
        let edits = vec![vfs::TreeEdit::file(vfs::VfsPath::parse("/a/b/own.md")?, file)];
        let tree = vfs::edit_tree(&own, None, None, edits).await?.snapshot_ref;
        writer.put_bytes(own.read_bytes(&tree).await?).await?;
        let update = json!({"workspaceId": "edited", "snapshotRef": tree});
        assert!(
            call("vfs/workspaces/update", update.clone()).await.is_err(),
            "the lists below are missing"
        );
        for list in own.blob_refs() {
            writer.put_bytes(own.read_bytes(&list).await?).await?;
        }
        assert_eq!(call("vfs/workspaces/update", update).await?["files"], 1);
        workspaces.method("workspaces/changed").await?;
        let edges: i64 =
            sqlx::query_scalar("SELECT count(*) FROM cas_blob_edges WHERE universe_id = $1 AND child_digest = $2")
                .bind(universe)
                .bind(content.as_str().trim_start_matches("sha256:"))
                .fetch_one(writer.pool())
                .await?;
        assert_eq!(edges, 2, "of /notes.md and of /a/b/own.md");

        reader_bus.reset();
        workspaces.method("watch/reset").await?;

        let access = PgAccessStore::new(writer_pool.clone()).with_changes(writer.changes().clone());
        for (id, actor, visibility) in [
            ("own", "alice", api::Visibility::Restricted),
            ("private", "bob", api::Visibility::Restricted),
            ("shared", "bob", api::Visibility::Universe),
        ] {
            writer
                .create_session(CreateSession {
                    session_id: SessionId::new(id),
                    display_name_source: None,
                    display_name: None,
                    metadata: Default::default(),
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms: 1,
                })
                .await?;
            access
                .stamp_session(
                    universe,
                    id,
                    &api::Attribution::Actor { id: actor.into() },
                    Some(visibility),
                )
                .await?;
        }
        writer
            .create_session(CreateSession {
                session_id: SessionId::new("child"),
                display_name_source: None,
                display_name: None,
                metadata: Default::default(),
                origin: Some(harness::storage::SessionOrigin {
                    kind: harness::storage::SessionOriginKind::Subagent,
                    parent_session_id: SessionId::new("private"),
                    parent_run_id: 1,
                    root_session_id: SessionId::new("private"),
                    depth: 1,
                    invocation_id: "tool-call".into(),
                    agent: harness::storage::SubagentOriginAgent::Profile {
                        profile_id: "profile".into(),
                        profile_revision: 1,
                    },
                    limits: harness::SubagentLimits::default(),
                }),
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await?;
        // Drain publication of the setup before subscribing to changes under test.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut sessions = Watch::open(
            &endpoint,
            universe,
            json!({"kinds":["session"], "visibleTo":"alice"}),
        )
        .await?;
        for id in ["own", "private", "shared", "child"] {
            writer
                .set_session_display_name(&SessionId::new(id), Some("Renamed".into()), None)
                .await?;
        }
        let first = sessions.method("session/changed").await?;
        let second = sessions.method("session/changed").await?;
        let mut received = vec![
            first["session"]["id"].as_str().unwrap().to_owned(),
            second["session"]["id"].as_str().unwrap().to_owned(),
        ];
        received.sort();
        assert_eq!(received, ["own", "shared"]);
        let listed = api_call(
            &endpoint,
            universe,
            "session/list",
            json!({"visibleTo":"alice"}),
        )
        .await?;
        for event in [first, second] {
            assert!(
                listed["sessions"]
                    .as_array()
                    .unwrap()
                    .contains(&event["session"])
            );
        }
        let mut log_only = Change::new(universe, ChangeKind::Session, "own");
        log_only.seq = Some(3);
        writer.changes().publish(log_only);
        assert!(
            tokio::time::timeout(Duration::from_millis(600), sessions.next())
                .await
                .is_err(),
            "private and log-only rows must not leak"
        );
        access.share_session(universe, "private").await?;
        let shared_child = sessions.method("session/changed").await?;
        let shared_root = sessions.method("session/changed").await?;
        assert_eq!(shared_child["session"]["id"], "child");
        assert_eq!(shared_root["session"]["id"], "private");
        assert_eq!(
            shared_child["session"]["access"],
            shared_root["session"]["access"]
        );
        assert_eq!(
            shared_child["session"]["retention"]["rootSessionId"],
            "private"
        );
        writer
            .discard_unopened_session(&SessionId::new("own"))
            .await?;
        sessions.method("watch/reset").await?;

        let mut others =
            Watch::open(&endpoint, universe, json!({"kinds":["bot","environment"]})).await?;
        let bot_id = api::BotId::new("watched");
        writer
            .create_bot(
                bot_id.clone(),
                api::BotDocument {
                    display_name: None,
                    description: None,
                    profile_id: api::ProfileId::new("profile"),
                    brief: None,
                    runs_per_day: None,
                    breaker: None,
                    routed_session_close_after_ms: None,
                    self_config: false,
                    emit: false,
                    enabled: true,
                },
                1,
            )
            .await?;
        let event = others.method("bots/changed").await?;
        assert_eq!(
            event["bot"],
            api_call(&endpoint, universe, "bots/list", json!({})).await?["bots"][0]
        );
        writer.delete_bot(&bot_id).await?;
        assert_eq!(others.method("bots/removed").await?["botId"], "watched");
        writer
            .create_external_environment(CreateExternalEnvironment {
                request_id: EnvironmentProvisionRequestId::new("watched"),
                environment_id: EnvironmentId::new("watched"),
                endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:9200/envd")?,
                display_name: None,
                metadata: Default::default(),
                created_at_ms: 1,
            })
            .await?;
        let event = others.method("environments/changed").await?;
        assert_eq!(
            event["environment"],
            api_call(&endpoint, universe, "environments/list", json!({})).await?["environments"][0]
        );
        anyhow::Ok(())
    }
    .await;
    server.abort();
    let _ = server.await;
    store_pg::delete_universe(&writer_pool, universe).await?;
    writer_pool.close().await;
    reader_pool.close().await;
    outcome
}

async fn session_follow(endpoint: &str, universe: Uuid, writer: &PgStore) -> anyhow::Result<()> {
    let session_id = SessionId::new("followed");
    writer
        .create_session(CreateSession {
            session_id: session_id.clone(),
            display_name_source: None,
            display_name: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 0,
        })
        .await?;
    let run_id = RunId::new(1);
    let turn_id = TurnId::new(2);
    let stored = |event| {
        CoreAgentCodec.encode_uncommitted(&UncommittedCoreAgentEvent {
            observed_at_ms: 1,
            joins: CoreAgentJoins {
                run_id: Some(run_id),
                turn_id: Some(turn_id),
                ..Default::default()
            },
            event: CoreAgentEvent::Turn(event),
        })
    };
    writer
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![stored(TurnEvent::Started { run_id, turn_id })?],
        })
        .await?;
    let source = DraftSource::Native {
        run_id: 1,
        turn_id: 2,
        attempt: 1,
    };
    let block = |offset, text: &str| DraftBlock {
        item_id: "answer".into(),
        kind: DraftItemKind::Assistant,
        offset,
        text: text.into(),
    };
    writer
        .append_draft(&session_id, &source, block(0, "first"))
        .await?;

    writer
        .append_draft(
            &session_id,
            &source,
            DraftBlock {
                item_id: "private-wire".into(),
                kind: DraftItemKind::Native,
                offset: 0,
                text: "fixture".into(),
            },
        )
        .await?;
    assert!(
        writer
            .read_visible_draft_range(&session_id, &source, "private-wire", 0, 7)
            .await?
            .is_none()
    );

    let open = |after| {
        Watch::connect(
            endpoint,
            universe,
            "session/events/follow",
            json!({"sessionId":"followed","after":after}),
        )
    };
    let mut follow = open(0).await?;
    // The first frame carries the catch-up events and the drafts that hold at their cursor.
    let first = follow.method("session/follow/update").await?;
    assert_eq!(first["events"][0]["cursor"]["seq"], 1);
    assert_eq!(first["through"]["seq"], 1);
    let put = &first["drafts"][0];
    assert_eq!(first["drafts"].as_array().unwrap().len(), 1);
    assert_eq!(put["type"], "put");
    assert_eq!(put["item"]["text"], "first");
    let joins = &first["events"][0]["joins"];
    assert_eq!(joins["runId"], "run_1");
    assert_eq!(joins["turnId"], "turn_2");
    assert_eq!(put["item"]["runId"], joins["runId"]);
    assert_eq!(put["item"]["turnId"], joins["turnId"]);

    writer
        .append_draft(&session_id, &source, block(5, " second"))
        .await?;
    let grown = follow.method("session/follow/update").await?;
    assert_eq!(grown["events"], json!([]));
    assert_eq!(grown["through"]["seq"], 1);
    assert_eq!(grown["drafts"][0]["type"], "append");
    assert_eq!(grown["drafts"][0]["text"], " second");

    drop(follow);
    // A reconnect in the middle of a long message must receive the whole prefix even when a
    // chunk falls inside a multibyte UTF-8 scalar, without a frame containing the whole draft.
    let suffix = "猫".repeat(80_000);
    writer
        .append_draft(&session_id, &source, block(12, &suffix))
        .await?;
    let expected = format!("first second{suffix}");
    let mut follow = open(1).await?;
    let restored = follow.method("session/follow/update").await?;
    assert_eq!(restored["events"], json!([]));
    let put = &restored["drafts"][0];
    assert_eq!(put["type"], "put");
    let mut text = put["item"]["text"].as_str().unwrap().to_owned();
    assert!(text.starts_with("first second"));
    assert!(text.len() <= 64 * 1024);
    while text.len() < expected.len() {
        let update = follow.method("session/follow/update").await?;
        assert_eq!(update["through"]["seq"], 1);
        let change = &update["drafts"][0];
        assert_eq!(change["type"], "append");
        let suffix = change["text"].as_str().unwrap();
        assert!(!suffix.is_empty() && suffix.len() <= 64 * 1024);
        text.push_str(suffix);
    }
    assert_eq!(text, expected);
    let head = writer.load_session(&session_id).await?.unwrap().head;
    writer
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: head,
            events: vec![stored(TurnEvent::Cancelled { run_id, turn_id })?],
        })
        .await?;
    // The commit and the removal of the draft it replaces arrive in one frame.
    let committed = follow.method("session/follow/update").await?;
    assert_eq!(committed["through"]["seq"], 2);
    assert_eq!(committed["events"][0]["cursor"]["seq"], 2);
    assert_eq!(committed["drafts"][0]["type"], "remove");
    assert_eq!(committed["drafts"][0]["itemId"], "answer");
    assert!(
        writer
            .read_visible_draft_range(&session_id, &source, "answer", 0, 5)
            .await?
            .is_none()
    );
    Ok(())
}
