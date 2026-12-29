//! Workspace trees and revisions against PostgreSQL. All contents are inline, so
//! no object store is needed.

use std::time::{Duration, Instant};

use harness::{
    BlobRef,
    storage::{BlobEdge, BlobGraphStore, BlobStore, BlobStoreError},
};
use sqlx::postgres::PgPoolOptions;
use store_pg::{PgStore, PgStoreConfig};
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, EditedTree, NewRevision, RevisionAuthor,
    RevisionKind, TreeEdit, VfsCatalogError, VfsFile, VfsPath, VfsWorkspaceId, VfsWorkspaceStore,
};

async fn live_store() -> PgStore {
    let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").expect(
        "LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh",
    );
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect to live Postgres");
    PgStore::migrate(&pool).await.expect("migrate");
    let store = PgStore::new(pool, PgStoreConfig::new(Uuid::new_v4()));
    store.ensure_universe().await.expect("universe");
    store
}

async fn delete_universe(store: &PgStore) {
    assert!(
        store_pg::delete_universe(store.pool(), store.config().universe_id)
            .await
            .expect("a universe with workspaces and revisions can be deleted")
    );
}

fn path(value: &str) -> VfsPath {
    VfsPath::parse(value).unwrap()
}

async fn edit(store: &PgStore, base: Option<&BlobRef>, at: &str, content: &str) -> EditedTree {
    let file = VfsFile {
        blob_ref: store
            .put_bytes(content.as_bytes().to_vec())
            .await
            .expect("put content"),
        size_bytes: content.len() as u64,
        media_type: None,
        executable: false,
    };
    vfs::edit_tree(
        store,
        Some(store),
        base,
        vec![TreeEdit::file(path(at), file)],
    )
    .await
    .expect("edit tree")
}

fn commit(id: &VfsWorkspaceId, expected: u64, at_ms: i64, tree: EditedTree) -> CommitWorkspace {
    CommitWorkspace {
        workspace_id: id.clone(),
        expected_revision: Some(expected),
        display_name: None,
        revisions: vec![NewRevision::change(
            tree,
            RevisionAuthor::Session {
                id: "session".into(),
            },
        )],
        updated_at_ms: at_ms,
    }
}

async fn numbers(store: &PgStore, id: &VfsWorkspaceId) -> Vec<u64> {
    store
        .list_revisions(id, None, 100)
        .await
        .expect("list revisions")
        .into_iter()
        .map(|revision| revision.revision)
        .collect()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_revisions_keep_their_states_until_they_were_replaced_long_ago() {
    let store = live_store().await;
    let first = edit(&store, None, "/notes/a.md", "first").await;
    let id = VfsWorkspaceId::new("revisions");
    store
        .create_workspace(CreateVfsWorkspaceRecord {
            workspace_id: id.clone(),
            display_name: None,
            base_snapshot_ref: None,
            head_snapshot_ref: first.snapshot_ref.clone(),
            head_totals: first.totals,
            author: RevisionAuthor::Principal { id: "ada".into() },
            created_at_ms: 100,
        })
        .await
        .expect("create workspace");

    // Two revisions in one commit: the version that lost, then the result.
    let lost = edit(&store, Some(&first.snapshot_ref), "/notes/a.md", "lost").await;
    let result = edit(&store, Some(&first.snapshot_ref), "/notes/b.md", "result").await;
    let mut request = commit(&id, 0, 200, result.clone());
    let mut kept = NewRevision::change(
        lost.clone(),
        RevisionAuthor::Environment { id: "env".into() },
    );
    kept.kind = RevisionKind::KeptVersion;
    request.revisions.insert(0, kept);
    let head = store.commit_workspace(request.clone()).await.unwrap();
    assert_eq!(
        (head.revision, &head.head_snapshot_ref),
        (2, &result.snapshot_ref)
    );
    assert_eq!(head.head_totals, result.totals);

    // A commit that comes too late or says nothing leaves nothing behind.
    assert!(matches!(
        store.commit_workspace(request.clone()).await,
        Err(VfsCatalogError::RevisionConflict {
            actual_revision: 2,
            ..
        })
    ));
    let mut missing = commit(&id, 2, 250, result.clone());
    missing.revisions.push(NewRevision {
        snapshot_ref: BlobRef::from_bytes(b"never stored"),
        ..missing.revisions[0].clone()
    });
    assert!(store.commit_workspace(missing).await.is_err());
    assert_eq!(numbers(&store, &id).await, [2, 1, 0]);

    let revision = store.read_revision(&id, 1).await.unwrap();
    assert_eq!(revision.kind, RevisionKind::KeptVersion);
    assert_eq!(revision.snapshot_ref, lost.snapshot_ref);
    assert_eq!(revision.totals, lost.totals);
    assert_eq!(revision.created_at_ms, 200);
    assert_eq!(
        store.read_revision(&id, 0).await.unwrap().author,
        RevisionAuthor::Principal { id: "ada".into() }
    );
    let page = store.list_revisions(&id, Some(2), 1).await.unwrap();
    assert_eq!(page, [revision]);
    for result in [
        store.read_revision(&id, 3).await.map(drop),
        store
            .list_revisions(&VfsWorkspaceId::new("missing"), None, 1)
            .await
            .map(drop),
    ] {
        assert!(matches!(result, Err(VfsCatalogError::NotFound { .. })));
    }

    let mut restore = commit(&id, 2, 300, first.clone());
    restore.revisions[0].kind = RevisionKind::Restore;
    assert!(matches!(
        store.commit_workspace(restore.clone()).await,
        Err(VfsCatalogError::InvalidInput { .. })
    ));
    restore.revisions[0].source_revision = Some(0);
    store.commit_workspace(restore).await.unwrap();
    assert_eq!(
        store.read_revision(&id, 3).await.unwrap().source_revision,
        Some(0)
    );

    // A new name alone is no revision.
    let mut rename = commit(&id, 3, 310, first.clone());
    rename.display_name = Some("Notes".into());
    let mut changes = store.changes().subscribe_all();
    let renamed = store.commit_workspace(rename).await.unwrap();
    assert_eq!((renamed.revision, renamed.updated_at_ms), (3, 310));
    assert_eq!(renamed.display_name.as_deref(), Some("Notes"));
    assert_eq!(renamed.head_totals, first.totals);
    let change = changes.try_recv().unwrap().unwrap();
    assert_eq!((change.id.as_str(), change.rev), (id.as_str(), Some(3)));
    assert_eq!(numbers(&store, &id).await, [3, 2, 1, 0]);
    // Neither is saying the same again, which nobody needs to hear of.
    let same = store
        .commit_workspace(commit(&id, 3, 320, first.clone()))
        .await;
    assert_eq!(same.unwrap(), renamed);
    assert!(changes.try_recv().is_err());

    // The sweep leaves every state alone that a revision has.
    sqlx::query("UPDATE cas_blobs SET created_at_ms = 1, touched_at_ms = 1 WHERE universe_id = $1")
        .bind(store.config().universe_id)
        .execute(store.pool())
        .await
        .unwrap();
    let candidates = store.list_sweep_candidates(1_000, &[], 100).await.unwrap();
    assert_eq!(candidates, []);

    // Revision 2 is older than the cutoff, but was the head until after it.
    assert_eq!(
        store.delete_revisions_replaced_before(250).await.unwrap(),
        2
    );
    assert_eq!(numbers(&store, &id).await, [3, 2]);
    // The head stays however old it is.
    assert_eq!(
        store.delete_revisions_replaced_before(1_000).await.unwrap(),
        1
    );
    assert_eq!(numbers(&store, &id).await, [3]);
    let mut swept = Vec::new();
    loop {
        let candidates: Vec<BlobRef> = store
            .list_sweep_candidates(1_000, &[], 100)
            .await
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.blob_ref)
            .collect();
        if candidates.is_empty() {
            break;
        }
        store
            .delete_dead_blobs(&candidates, 1_000, &[])
            .await
            .unwrap();
        swept.extend(candidates);
    }
    assert!(swept.contains(&lost.snapshot_ref));
    assert!(swept.contains(&BlobRef::from_bytes(b"result")));
    let (_, content) = vfs::read_tree_file(&store, &first.snapshot_ref, &path("/notes/a.md"))
        .await
        .unwrap();
    assert_eq!(content, b"first");

    delete_universe(&store).await;
}

/// A runtime from before revisions can move the head after the migration, until it
/// is stopped.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_commit_records_the_head_before_it_if_nobody_has() {
    let store = live_store().await;
    let id = VfsWorkspaceId::new("moved");
    let first = edit(&store, None, "/a", "first").await;
    let unrecorded = edit(&store, None, "/a", "unrecorded").await;
    store
        .create_workspace(CreateVfsWorkspaceRecord {
            workspace_id: id.clone(),
            display_name: None,
            base_snapshot_ref: None,
            head_snapshot_ref: first.snapshot_ref.clone(),
            head_totals: first.totals,
            author: RevisionAuthor::System,
            created_at_ms: 1,
        })
        .await
        .unwrap();
    sqlx::query(
        "UPDATE vfs_workspaces SET revision = 1, head_snapshot_digest = $3, head_bytes = $4,
             updated_at_ms = 5
         WHERE universe_id = $1 AND workspace_id = $2",
    )
    .bind(store.config().universe_id)
    .bind(id.as_str())
    .bind(
        unrecorded
            .snapshot_ref
            .as_str()
            .trim_start_matches("sha256:"),
    )
    .bind(unrecorded.totals.bytes as i64)
    .execute(store.pool())
    .await
    .unwrap();
    store
        .commit_workspace(commit(&id, 1, 9, first))
        .await
        .unwrap();
    assert_eq!(numbers(&store, &id).await, [2, 1, 0]);
    let revision = store.read_revision(&id, 1).await.unwrap();
    assert_eq!(revision.snapshot_ref, unrecorded.snapshot_ref);
    assert_eq!(revision.totals, unrecorded.totals);
    assert_eq!(revision.created_at_ms, 5);
    assert_eq!(revision.author, RevisionAuthor::System);
    delete_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_blob_batches_are_the_same_as_single_blobs() {
    let store = live_store().await;
    let content = |number: usize| format!("content {number}").into_bytes();
    let existing = store.put_bytes(content(3)).await.unwrap();
    sqlx::query("UPDATE cas_blobs SET created_at_ms = 1, touched_at_ms = 1 WHERE universe_id = $1")
        .bind(store.config().universe_id)
        .execute(store.pool())
        .await
        .unwrap();

    // More than one statement carries, with repeated and empty contents.
    let mut contents: Vec<Vec<u8>> = (0..2_500).map(content).collect();
    contents.push(content(7));
    contents.push(Vec::new());
    let refs = store.put_many(contents.clone()).await.unwrap();
    let expected: Vec<BlobRef> = contents
        .iter()
        .map(|bytes| BlobRef::from_bytes(bytes))
        .collect();
    assert_eq!(refs, expected);
    assert_eq!(store.read_many(&refs).await.unwrap(), contents);
    let (created_at_ms, touched_at_ms) = store.blob_timestamps(&existing).await.unwrap().unwrap();
    assert_eq!(created_at_ms, 1);
    assert!(touched_at_ms > 1, "a batch renews the grace of what exists");

    let missing = BlobRef::from_bytes(b"missing");
    assert!(matches!(
        store.read_many(&[refs[0].clone(), missing.clone()]).await,
        Err(BlobStoreError::NotFound { blob_ref }) if blob_ref == missing
    ));
    assert_eq!(store.put_many(Vec::new()).await.unwrap(), []);
    delete_universe(&store).await;
}

/// Batches with the same contents in different orders must not block each other
/// for good.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_concurrent_batches_do_not_deadlock() {
    let store = live_store().await;
    for round in 0..5 {
        let tasks: Vec<_> = (0..6)
            .map(|task| {
                let store = store.clone();
                tokio::spawn(async move {
                    let mut contents: Vec<Vec<u8>> = (0..3_000)
                        .map(|number| format!("round {} {number}", round / 2).into_bytes())
                        .collect();
                    if task % 2 == 0 {
                        contents.reverse();
                    }
                    let mut refs = store.put_many(contents).await?;
                    if task % 3 == 0 {
                        refs.reverse();
                    }
                    store.retain_blobs(&refs).await?;
                    let parent = refs[0].clone();
                    let edges = refs[1..]
                        .iter()
                        .map(|child| BlobEdge::contains(parent.clone(), child.clone()))
                        .collect();
                    store.record_blob_edges(edges).await
                })
            })
            .collect();
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(60), task)
                .await
                .expect("batches finish")
                .unwrap()
                .unwrap();
        }
    }
    delete_universe(&store).await;
}

/// A universe that is newer than the statistics of the database is the normal case
/// in a large installation. Finding one blob must not read all of its entries.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_blobs_of_a_new_universe_are_found_by_their_digest() {
    let fill = async || {
        let store = live_store().await;
        let contents = (0..3_000).map(|number: u32| number.to_be_bytes().to_vec());
        let refs = store.put_many(contents.collect()).await.unwrap();
        let edges = refs[1..]
            .iter()
            .map(|child| BlobEdge::contains(refs[0].clone(), child.clone()))
            .collect();
        store.record_blob_edges(edges).await.unwrap();
        store
    };
    let earlier = fill().await;
    sqlx::query("ANALYZE cas_blobs, cas_blob_edges")
        .execute(earlier.pool())
        .await
        .unwrap();
    let store = fill().await;
    for (table, column, index) in [
        ("cas_blobs", "digest", "cas_blobs_pkey"),
        ("cas_blob_edges", "parent_digest", "cas_blob_edges_pkey"),
        (
            "cas_blob_edges",
            "child_digest",
            "cas_blob_edges_child_digest_idx",
        ),
    ] {
        // As the checks of foreign keys do it.
        let query =
            format!("SELECT 1 FROM {table} WHERE universe_id = $1 AND {column} = $2 FOR KEY SHARE");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN {query}")))
            .bind(store.config().universe_id)
            .bind("a".repeat(64))
            .fetch_all(store.pool())
            .await
            .unwrap();
        assert!(
            plan.iter().any(|line| line.contains(index)),
            "{query}: {plan:#?}"
        );
    }
    for store in [store, earlier] {
        delete_universe(&store).await;
    }
}

/// Prints how long a workspace with many small files takes, and what one change
/// of it costs.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_many_small_files_are_stored_in_batches() {
    const FILES: usize = 50_000;
    let earlier = live_store().await;
    edit(&earlier, None, "/file", "small").await;
    sqlx::query("ANALYZE cas_blobs, cas_blob_edges, cas_session_roots")
        .execute(earlier.pool())
        .await
        .unwrap();
    let store = live_store().await;
    let content = |name: &str, number: usize| {
        let mut bytes = format!("{name} {number} ").into_bytes();
        bytes.resize(3_072, b'x');
        bytes
    };
    let at = |number: usize| {
        path(&format!(
            "/area-{:02}/folder-{:02}/file-{number:05}.txt",
            number / 5_000,
            number / 50 % 100
        ))
    };

    let started = Instant::now();
    for number in 0..FILES / 25 {
        store.put_bytes(content("single", number)).await.unwrap();
    }
    let single = started.elapsed() * 25;

    let started = Instant::now();
    let mut edits = Vec::with_capacity(FILES);
    for numbers in (0..FILES).collect::<Vec<_>>().chunks(1_000) {
        let contents = numbers.iter().map(|n| content("batch", *n)).collect();
        let refs = store.put_many(contents).await.unwrap();
        for (number, blob_ref) in numbers.iter().zip(refs) {
            edits.push(TreeEdit::file(
                at(*number),
                VfsFile {
                    blob_ref,
                    size_bytes: 3_072,
                    media_type: None,
                    executable: false,
                },
            ));
        }
    }
    let batched = started.elapsed();
    let started = Instant::now();
    let first = vfs::edit_tree(&store, Some(&store), None, edits)
        .await
        .unwrap();
    let tree = started.elapsed();
    println!("{FILES} files: one by one {single:?} (extrapolated), in batches {batched:?}");
    println!("their lists and edges: {tree:?}");

    let started = Instant::now();
    let second = edit(
        &store,
        Some(&first.snapshot_ref),
        at(12_345).as_str(),
        "changed",
    )
    .await;
    println!("change one file: {:?}", started.elapsed());
    let started = Instant::now();
    let differences = vfs::diff_trees(
        &store,
        Some(&first.snapshot_ref),
        Some(&second.snapshot_ref),
    )
    .await
    .unwrap();
    println!("find the change: {:?}", started.elapsed());
    assert_eq!(differences.len(), 1);
    let started = Instant::now();
    vfs::read_tree_file(&store, &second.snapshot_ref, &at(12_345))
        .await
        .unwrap();
    println!("read one file: {:?}", started.elapsed());
    let started = Instant::now();
    let listed = vfs::list_tree(&store, &second.snapshot_ref).await.unwrap();
    println!("list all files: {:?}", started.elapsed());
    assert_eq!(listed.len(), FILES + 1_010);
    // The statistics are from before this universe. Every blob has several foreign
    // keys to check, which must not read all entries of the universe each time.
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(60), delete_universe(&store))
        .await
        .expect("deleting a large universe is quick");
    println!("delete the universe: {:?}", started.elapsed());
    delete_universe(&earlier).await;
}
