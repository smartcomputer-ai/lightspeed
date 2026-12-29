//! One sync against a machine in memory, case by case.

mod support;

use std::{collections::HashSet, sync::atomic::Ordering, time::Duration};

use environment_client::ClientError;
use environment_protocol::{
    data::{
        folder::{
            ApplyFolderChangesParams, ApplyFolderChangesResponse, ConnectFolderParams,
            FolderAccess, FolderStatus, LeftBehindReason, ListMissingContentParams,
            ListMissingContentResponse, ReadFolderContentParams, ReadFolderContentResponse,
            ScanFolderParams, ScanFolderResponse, WriteFolderContentParams,
            WriteFolderContentResponse,
        },
        fs::TreeContent,
        handshake::{FolderCapabilities, FolderCeilings},
    },
    error::{Capability, PreconditionReason, ProtocolError},
};
use support::{
    machine::{FakeMachine, Fault},
    world::{Connection, Workspace},
};
use tokio_util::sync::CancellationToken;
use vfs::{RevisionAuthor, RevisionKind, VfsWorkspaceStore as _};
use workspace_sync::{
    FolderRemote, ReplacedFile, SyncFailure, SyncOutcome, TransferLimits, Unsaved, UnsavedFile,
    WorkspaceChange, connect_folder,
};

/// A workspace with `docs/a`, and a machine that has it.
async fn synced(access: FolderAccess) -> (Workspace, FakeMachine, Connection) {
    let workspace = Workspace::new().await;
    workspace.write("docs/a", b"first").await;
    let machine = FakeMachine::default();
    let mut connection = Connection::new("machine", access);
    connection.connect(&machine).await;
    sync(&mut connection, &workspace, &machine).await;
    assert_eq!(machine.read("docs/a").unwrap(), b"first");
    (workspace, machine, connection)
}

async fn sync(
    connection: &mut Connection,
    workspace: &Workspace,
    machine: &FakeMachine,
) -> SyncOutcome {
    machine.connect_again(None);
    connection.sync(workspace, machine).await.unwrap()
}

async fn assert_same(workspace: &Workspace, machine: &FakeMachine) {
    assert_eq!(machine.tree(), workspace.tree().await);
    assert_eq!(machine.common(), workspace.tree().await);
}

fn replaced(path: &str, workspace: WorkspaceChange, kept_revision: Option<u64>) -> ReplacedFile {
    ReplacedFile {
        path: path.to_owned(),
        workspace,
        kept_revision,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn changes_go_in_both_directions() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("docs/b", b"from the machine");
    machine.state().disk.set_executable("docs/b");
    workspace.write("c", b"from the workspace").await;

    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(outcome.replaced.is_empty());
    assert!(!outcome.again);
    assert_eq!(outcome.folder_path.as_str(), "/work/folder");
    assert_eq!(machine.read("c").unwrap(), b"from the workspace");
    assert_eq!(workspace.read("docs/b").await.unwrap(), b"from the machine");
    assert!(matches!(
        workspace.tree().await["docs/b"],
        TreeContent::File {
            executable: true,
            ..
        }
    ));
    assert_same(&workspace, &machine).await;

    let head = workspace.head().await;
    assert_eq!(outcome.synced.revision, head.revision);
    assert_eq!(outcome.synced.snapshot_ref, head.head_snapshot_ref);
    let revision = workspace.revisions().await.pop().unwrap();
    assert_eq!(revision.kind, RevisionKind::Change);
    assert_eq!(
        revision.author,
        RevisionAuthor::Environment {
            id: "machine".to_owned()
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_small_change_takes_few_messages() {
    let workspace = Workspace::new().await;
    let file = workspace.file(b"old").await;
    let paths: Vec<String> = (0..3_000).map(|n| format!("{}/{n}", n % 50)).collect();
    workspace
        .edit(
            paths
                .iter()
                .map(|path| (path.as_str(), Some(file.clone())))
                .collect(),
        )
        .await;
    let mut machine = FakeMachine::default();
    machine.ceilings.max_page_entries = 1_000;
    machine.ceilings.max_content_bytes = 1 << 20;
    let mut connection = Connection::new("machine", FolderAccess::Edit);
    connection.connect(&machine).await;
    let first = sync(&mut connection, &workspace, &machine).await;
    // Three pages of files and one of folders; the content only once.
    assert_eq!(
        machine.log(),
        [
            "connect",
            "scan",
            "writeContent",
            "apply",
            "apply",
            "apply",
            "apply"
        ]
    );
    assert_eq!(first.stats.sent_bytes, 3);
    assert_eq!(first.stats.applied_changes, 3_050);

    let nothing = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(machine.log(), ["connect", "scan"]);
    assert_eq!(nothing.stats.messages, 2);
    assert_eq!(nothing.synced, first.synced);

    machine.write("7/7", b"from the machine");
    let up = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(machine.log(), ["connect", "scan", "readContent", "apply"]);
    assert_eq!(up.stats.messages, 4);
    assert_eq!(up.stats.received_bytes, 16);
    assert_eq!(up.stats.sent_bytes, 0);
    assert_eq!(up.stats.scanned_entries, 1);

    workspace.write("8/8", b"from the workspace").await;
    let down = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(machine.log(), ["connect", "scan", "writeContent", "apply"]);
    assert_eq!(down.stats.messages, 4);
    assert_eq!(down.stats.sent_bytes, 18);
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_moved_file_is_not_sent() {
    let (workspace, mut machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.ceilings.max_content_bytes = 1 << 20;
    machine.ceilings.max_file_bytes = 1 << 20;
    let large = vec![7; 300 * 1024];
    machine.write("large", &large);
    sync(&mut connection, &workspace, &machine).await;

    let file = workspace.file(&large).await;
    workspace
        .edit(vec![("large", None), ("moved/large", Some(file))])
        .await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(outcome.stats.sent_bytes, 0);
    assert!(!outcome.again);
    assert_eq!(machine.read("moved/large").unwrap(), large);
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn large_files_go_in_parts() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let up: Vec<u8> = (0..1_000).map(|n| n as u8).collect();
    let down: Vec<u8> = (0..1_000).map(|n| (n / 3) as u8).collect();
    machine.write("up", &up);
    workspace.write("down", &down).await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(workspace.read("up").await.unwrap(), up);
    assert_eq!(machine.read("down").unwrap(), down);
    assert_eq!(outcome.stats.received_bytes, 1_000);
    assert_eq!(outcome.stats.sent_bytes, 1_000);
    // The machine can be far away, so nobody waits for each part.
    assert!(machine.most_under_way.load(Ordering::SeqCst) >= 4);
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_file_goes_on_where_it_stopped() {
    let (workspace, mut machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.ceilings.max_content_bytes = 64 * 1024;
    machine.ceilings.max_file_bytes = 1 << 20;
    let large: Vec<u8> = (0..1_000_000_u32).map(|n| (n >> 4) as u8).collect();
    workspace.write("large", &large).await;

    machine.connect_again(Some(Fault::Before(12)));
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert!(matches!(error.failure, SyncFailure::MachineUnreachable(_)));
    assert!(error.stats.sent_bytes > 200_000);
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(outcome.stats.sent_bytes < 850_000, "{:?}", outcome.stats);
    assert_eq!(machine.read("large").unwrap(), large);
    assert_same(&workspace, &machine).await;
}

/// Other machines could never write such a file.
#[tokio::test(flavor = "current_thread")]
async fn a_known_content_with_a_wrong_size_is_not_taken() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let before = workspace.head().await.revision;
    machine.write("copy", b"first");
    machine.write("other", b"other");
    let digest = support::machine::digest(b"first");
    machine.state().wrong_sizes.insert(digest, 3);
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(outcome.again);
    assert_eq!(workspace.read("copy").await, None);
    assert_eq!(workspace.read("other").await.unwrap(), b"other");
    assert_eq!(workspace.head().await.revision, before + 1);

    machine.state().wrong_sizes.clear();
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(!outcome.again);
    assert_eq!(workspace.read("copy").await.unwrap(), b"first");
    assert_same(&workspace, &machine).await;
}

/// The tree with the common state would have the size as well.
#[tokio::test(flavor = "current_thread")]
async fn a_common_state_with_a_wrong_size_is_not_stored() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    workspace.write("docs/a", b"second").await;
    machine.state().locked.insert("docs/a".to_owned());
    let digest = support::machine::digest(b"first");
    machine.state().wrong_sizes.insert(digest, 3);
    machine.connect_again(None);
    let all = workspace.sync().comparing_all();
    let outcome = connection.sync_with(all, &machine).await.unwrap();
    assert_eq!(outcome.refused.len(), 1);
    let common = workspace.tree_at(&outcome.synced.snapshot_ref).await;
    assert_eq!(common.keys().collect::<Vec<_>>(), ["docs"]);

    machine.state().locked.clear();
    machine.state().wrong_sizes.clear();
    machine.connect_again(None);
    let all = workspace.sync().comparing_all();
    let outcome = connection.sync_with(all, &machine).await.unwrap();
    assert_eq!(outcome.replaced, []);
    assert_eq!(machine.read("docs/a").unwrap(), b"second");
    assert_same(&workspace, &machine).await;
}

/// All room is taken, by other syncs with slow machines.
#[tokio::test(flavor = "current_thread")]
async fn a_sync_goes_on_without_room_for_more_messages() {
    let (workspace, mut machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.ceilings.max_page_entries = 100;
    let limits = TransferLimits::default();
    let _taken = limits.take_all();
    for n in 0..20_u8 {
        machine.write(&format!("up/{n}"), &[n; 40]);
        workspace.write(&format!("down/{n}"), &[100 + n; 40]).await;
    }
    machine.connect_again(None);
    machine.most_under_way.store(0, Ordering::SeqCst);
    let sync = workspace.sync().with_limits(limits.clone());
    let outcome = connection.sync_with(sync, &machine).await.unwrap();
    assert!(!outcome.again);
    assert_same(&workspace, &machine).await;
    assert_eq!(machine.most_under_way.load(Ordering::SeqCst), 1);

    // Large files go one after the other.
    for n in 0..6_u8 {
        machine.write(&format!("up/large-{n}"), &[n; 200]);
        let content = [100 + n; 200];
        workspace.write(&format!("down/large-{n}"), &content).await;
    }
    machine.most_under_way.store(0, Ordering::SeqCst);
    let sync = workspace.sync().with_limits(limits);
    let outcome = connection.sync_with(sync, &machine).await.unwrap();
    assert!(!outcome.again);
    assert_same(&workspace, &machine).await;
    assert_eq!(machine.most_under_way.load(Ordering::SeqCst), 1);
}

/// Machines that stop in the middle of large files do not hold up another one.
#[tokio::test(flavor = "current_thread")]
async fn a_slow_machine_holds_up_nobody_else() {
    for hangs_at in ["readContent", "writeContent"] {
        let limits = TransferLimits::default();
        let mut slow = Vec::new();
        for _ in 0..6 {
            let (workspace, mut machine, mut connection) = synced(FolderAccess::Edit).await;
            machine.hangs_at = Some(hangs_at);
            for n in 0..6_u8 {
                machine.write(&format!("up-{n}"), &[n; 200]);
                workspace.write(&format!("down-{n}"), &[100 + n; 200]).await;
            }
            let limits = limits.clone();
            let mut sync = Box::pin(async move {
                let sync = workspace.sync().with_limits(limits);
                connection.sync_with(sync, &machine).await
            });
            let waited = tokio::time::timeout(Duration::from_millis(50), &mut sync).await;
            assert!(waited.is_err(), "it does not hang");
            slow.push(sync);
        }

        let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
        for n in 0..6_u8 {
            machine.write(&format!("up-{n}"), &[n; 200]);
            workspace.write(&format!("down-{n}"), &[100 + n; 200]).await;
        }
        machine.write("small", b"small");
        let sync = workspace.sync().with_limits(limits);
        let sync = connection.sync_with(sync, &machine);
        let outcome = tokio::time::timeout(Duration::from_secs(10), sync).await;
        let outcome = outcome.expect("it waits for the others").unwrap();
        assert!(!outcome.again);
        assert_same(&workspace, &machine).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_version_that_loses_is_kept() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("docs/a", b"the machine's");
    machine.write("docs/new", b"also new");
    workspace.write("docs/a", b"the person's").await;

    let outcome = sync(&mut connection, &workspace, &machine).await;
    let kept = workspace.kept_versions().await;
    assert_eq!(kept.len(), 1);
    let kept = kept[0].revision;
    assert_eq!(
        outcome.replaced,
        [replaced("docs/a", WorkspaceChange::Changed, Some(kept))]
    );
    assert_eq!(machine.read("docs/a").unwrap(), b"the person's");
    // The revision has everything that the machine had.
    assert_eq!(
        workspace.read_at(kept, "docs/a").await.unwrap(),
        b"the machine's"
    );
    assert_eq!(
        workspace.read_at(kept, "docs/new").await.unwrap(),
        b"also new"
    );
    assert_eq!(workspace.head().await.revision, kept + 1);
    assert_same(&workspace, &machine).await;

    // Deleted in the workspace, changed on the machine.
    machine.write("docs/a", b"once more");
    workspace.remove("docs/a").await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    let kept = workspace.kept_versions().await[1].revision;
    assert_eq!(
        outcome.replaced,
        [replaced("docs/a", WorkspaceChange::Deleted, Some(kept))]
    );
    assert_eq!(machine.read("docs/a"), None);

    // Deleted on the machine, changed in the workspace: there is nothing to keep.
    machine.remove("docs/new");
    workspace.write("docs/new", b"newer").await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(
        outcome.replaced,
        [replaced("docs/new", WorkspaceChange::Changed, None)]
    );
    assert_eq!(workspace.kept_versions().await.len(), 2);
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_repeated_sync_keeps_a_version_once() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("docs/a", b"the machine's");
    workspace.write("docs/a", b"the person's").await;
    machine.state().locked.insert("docs/a".to_owned());
    for _ in 0..3 {
        let outcome = sync(&mut connection, &workspace, &machine).await;
        assert_eq!(outcome.refused.len(), 1);
        assert_eq!(outcome.refused[0].path, "docs/a");
        assert!(outcome.replaced.is_empty(), "it is still there");
        assert!(!outcome.again);
        assert_eq!(workspace.kept_versions().await.len(), 1);
    }
    machine.state().locked.clear();
    let outcome = sync(&mut connection, &workspace, &machine).await;
    let kept = workspace.kept_versions().await;
    assert_eq!(kept.len(), 1);
    assert_eq!(
        outcome.replaced,
        [replaced(
            "docs/a",
            WorkspaceChange::Changed,
            Some(kept[0].revision)
        )]
    );
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_read_folder_is_put_back() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Read).await;
    let before = workspace.head().await.revision;
    machine.write("docs/a", b"changed");
    machine.write("own", b"its own");
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(
        outcome.replaced,
        [replaced("docs/a", WorkspaceChange::ReadOnly, None)]
    );
    assert_eq!(machine.read("docs/a").unwrap(), b"first");
    assert_eq!(machine.read("own").unwrap(), b"its own");
    assert_eq!(workspace.head().await.revision, before);
}

#[tokio::test(flavor = "current_thread")]
async fn an_empty_disk_is_filled_and_deletes_nothing() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let before = workspace.head().await.revision;
    machine.replace_disk();
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(outcome.replaced.is_empty());
    assert_eq!(workspace.head().await.revision, before);
    assert_eq!(machine.read("docs/a").unwrap(), b"first");
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn after_lost_memory_the_workspace_counts() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    workspace.write("same", b"same").await;
    sync(&mut connection, &workspace, &machine).await;
    machine.write("docs/a", b"different");
    machine.write("own", b"only here");
    machine.remove("same");
    machine.lose_memory();
    let outcome = sync(&mut connection, &workspace, &machine).await;
    let kept = workspace.kept_versions().await[0].revision;
    assert_eq!(
        outcome.replaced,
        [
            replaced("docs/a", WorkspaceChange::Changed, Some(kept)),
            replaced("own", WorkspaceChange::Deleted, Some(kept)),
        ]
    );
    assert_eq!(workspace.read_at(kept, "own").await.unwrap(), b"only here");
    assert_eq!(workspace.read_at(kept, "same").await.unwrap(), b"same");
    assert_eq!(machine.read("own"), None);
    assert_eq!(machine.read("same").unwrap(), b"same");
    assert_same(&workspace, &machine).await;
}

/// The first connection was made and stored, the first sync filled a part of the
/// folder and was killed, and the daemon lost its memory.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_was_filled_in_part_is_taken_again() {
    let workspace = Workspace::new().await;
    for name in ["a", "b", "c", "d", "e", "f"] {
        workspace.write(name, name.as_bytes()).await;
    }
    let machine = FakeMachine::default();
    let mut connection = Connection::new("machine", FolderAccess::Edit);
    connection.connect(&machine).await;
    // The first page of changes is made, the second is not.
    machine.connect_again(Some(Fault::Before(7)));
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert!(matches!(error.failure, SyncFailure::MachineUnreachable(_)));
    assert!(!machine.tree().is_empty());
    assert!(connection.synced.is_none());
    machine.lose_memory();
    machine.connect_again(None);

    // A new connection would be refused, a sync of the known one is not.
    assert!(matches!(
        connect_folder(&machine, &connection.target).await,
        Err(SyncFailure::FolderRefused {
            reason: Some(PreconditionReason::NotEmpty),
            ..
        })
    ));
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(outcome.replaced.is_empty());
    assert!(workspace.kept_versions().await.is_empty());
    assert_same(&workspace, &machine).await;
}

/// Connecting only looks at the folder, so that nothing is in it before the
/// caller has stored the connection. Both can be repeated.
#[tokio::test(flavor = "current_thread")]
async fn connecting_leaves_the_folder_empty() {
    let workspace = Workspace::new().await;
    workspace.write("a", b"a").await;
    let machine = FakeMachine::default();
    let connection = Connection::new("machine", FolderAccess::Edit);
    connection.connect(&machine).await;
    connection.connect(&machine).await;
    machine.lose_memory();
    connection.connect(&machine).await;
    assert!(machine.tree().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn an_interrupted_sync_is_finished_wherever_it_stops() {
    for at in 0.. {
        for fault in [Fault::Before(at), Fault::After(at)] {
            let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
            for name in ["m1", "m2", "m3", "m4"] {
                machine.write(name, name.as_bytes());
            }
            for name in ["w1", "w2", "w3", "w4"] {
                workspace.write(name, name.as_bytes()).await;
            }
            machine.write("docs/a", b"the machine's");
            workspace.write("docs/a", b"the person's").await;

            machine.connect_again(Some(fault));
            let first = connection.sync(&workspace, &machine).await;
            let finished = first.is_ok();
            let mut reported = match first {
                Ok(outcome) => outcome.replaced,
                Err(error) => {
                    assert!(matches!(error.failure, SyncFailure::MachineUnreachable(_)));
                    error.replaced
                }
            };
            // The agent goes on in between.
            machine.write("m1", b"newer");
            reported.extend(sync(&mut connection, &workspace, &machine).await.replaced);

            assert_same(&workspace, &machine).await;
            assert_eq!(machine.read("m1").unwrap(), b"newer", "{fault:?}");
            assert_eq!(machine.read("docs/a").unwrap(), b"the person's");
            let kept = workspace.kept_versions().await;
            assert_eq!(kept.len(), 1, "{fault:?}");
            // The answer with the news can be lost, but not the version.
            assert!(reported.len() <= 1, "{fault:?}");
            if finished {
                assert!(at > 5, "the sync is too short to say anything");
                return;
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_change_during_the_sync_waits_for_the_next() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    workspace.write("docs/a", b"the person's").await;
    machine.write("b", b"b1");
    machine.connect_again(None);
    let mut messages = 0;
    machine.state().hook = Some(Box::new(move |disk| {
        messages += 1;
        // After the scan, before the content is read.
        if messages == 3 {
            disk.write("docs/a", b"in the last moment");
            disk.write("b", b"b2");
        }
    }));
    let outcome = connection.sync(&workspace, &machine).await.unwrap();
    assert!(outcome.again);
    assert!(outcome.replaced.is_empty());
    assert_eq!(machine.read("docs/a").unwrap(), b"in the last moment");
    assert_eq!(workspace.read("b").await, None);

    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(!outcome.again);
    let kept = outcome.replaced[0].kept_revision.unwrap();
    assert_eq!(
        workspace.read_at(kept, "docs/a").await.unwrap(),
        b"in the last moment"
    );
    assert_eq!(workspace.read("b").await.unwrap(), b"b2");
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_month_away_brings_no_old_file_back() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    for version in 0..40_u8 {
        workspace.write("docs/a", &[version]).await;
        workspace
            .write(&format!("f{}", version % 7), &[version])
            .await;
    }
    let before = workspace.head().await.revision;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert!(outcome.replaced.is_empty());
    assert_eq!(workspace.head().await.revision, before);
    assert_eq!(machine.read("docs/a").unwrap(), [39]);
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn what_the_machine_cannot_store_stays_in_the_workspace() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.state().refuses_names = HashSet::from(["aux".to_owned()]);
    workspace.write("aux", b"a name").await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(outcome.left_behind.len(), 1);
    assert_eq!(outcome.left_behind[0].path, "aux");
    assert_eq!(outcome.left_behind[0].reason, LeftBehindReason::NotStorable);
    assert!(!outcome.again);

    machine.write("b", b"b");
    sync(&mut connection, &workspace, &machine).await;
    assert_eq!(workspace.read("aux").await.unwrap(), b"a name");

    // The system can store it now.
    machine.state().refuses_names.clear();
    sync(&mut connection, &workspace, &machine).await;
    assert_eq!(machine.read("aux").unwrap(), b"a name");
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_file_that_is_too_large_for_the_machine_is_reported() {
    let (workspace, mut machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.ceilings.max_file_bytes = 100;
    workspace.write("large", &[1; 101]).await;
    workspace.write("small", &[1; 100]).await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(outcome.refused.len(), 1);
    assert_eq!(outcome.refused[0].path, "large");
    assert!(machine.read("small").is_some());
    // And does not count as deleted by the machine.
    sync(&mut connection, &workspace, &machine).await;
    assert!(workspace.read("large").await.is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn media_types_survive_a_change_on_the_machine() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let vfs::TreeEntry::File(file) = workspace.file(b"<p>").await else {
        unreachable!()
    };
    let page = vfs::TreeEntry::File(vfs::VfsFile {
        media_type: Some("text/html".to_owned()),
        ..file
    });
    workspace.edit(vec![("page", Some(page))]).await;
    sync(&mut connection, &workspace, &machine).await;
    machine.write("page", b"<h1>");
    sync(&mut connection, &workspace, &machine).await;
    let tree = workspace.head().await.head_snapshot_ref;
    let path = vfs::VfsPath::parse("page").unwrap();
    let entry = vfs::lookup_tree_path(&*workspace.blobs, &tree, &path)
        .await
        .unwrap();
    let file = entry.file().unwrap();
    assert_eq!(file.media_type.as_deref(), Some("text/html"));
    assert_eq!(file.size_bytes, 4);
}

#[tokio::test(flavor = "current_thread")]
async fn an_old_connection_changes_nothing() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let mut newer = Connection::new("machine", FolderAccess::Edit);
    newer.target.connection = 2;
    machine.state().disk.entries.clear();
    newer.connect(&machine).await;
    machine.write("late", b"late");
    let before = workspace.head().await.revision;
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert_eq!(error.failure, SyncFailure::Superseded);
    assert_eq!(workspace.head().await.revision, before);
}

#[tokio::test(flavor = "current_thread")]
async fn limits_and_missing_workspaces_have_their_own_errors() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("b", b"b");
    connection.target.max_files = 1;
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert_eq!(
        error.failure,
        SyncFailure::LimitExceeded {
            limit: "files",
            value: 2,
            max: 1
        }
    );
    assert_eq!(error.stats.messages, 2);

    workspace
        .store
        .delete_workspace(&workspace.id)
        .await
        .unwrap();
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert_eq!(error.failure, SyncFailure::WorkspaceGone);
}

/// The compiler checks it here, and not only where a sync is spawned.
#[tokio::test(flavor = "current_thread")]
async fn a_sync_can_be_spawned() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("b", b"b");
    let sync = workspace.sync();
    let synced = tokio::spawn(async move {
        let cancel = CancellationToken::new();
        let (target, last) = (&connection.target, connection.synced.as_ref());
        connection.epoch += 1;
        sync.sync_folder(&machine, target, last, connection.epoch, &cancel)
            .await
    });
    synced.await.unwrap().unwrap();
    assert_eq!(workspace.read("b").await.unwrap(), b"b");
}

#[tokio::test(flavor = "current_thread")]
async fn a_cancelled_sync_says_so() {
    let (workspace, machine, connection) = synced(FolderAccess::Edit).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = workspace
        .sync()
        .sync_folder(
            &machine,
            &connection.target,
            connection.synced.as_ref(),
            connection.epoch + 1,
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(error.failure, SyncFailure::Cancelled);
}

/// Answers nothing but an error.
struct Refusing(Option<FolderCapabilities>, ClientError);

#[async_trait::async_trait]
impl FolderRemote for Refusing {
    fn capabilities(&self) -> Option<FolderCapabilities> {
        self.0.clone()
    }
    fn ceilings(&self) -> Option<FolderCeilings> {
        Some(FakeMachine::default().ceilings)
    }
    async fn connect(&self, _: &ConnectFolderParams) -> Result<FolderStatus, ClientError> {
        Err(self.1.clone())
    }
    async fn scan(&self, _: &ScanFolderParams) -> Result<ScanFolderResponse, ClientError> {
        unreachable!()
    }
    async fn read_content(
        &self,
        _: &ReadFolderContentParams,
    ) -> Result<ReadFolderContentResponse, ClientError> {
        unreachable!()
    }
    async fn list_missing(
        &self,
        _: &ListMissingContentParams,
    ) -> Result<ListMissingContentResponse, ClientError> {
        unreachable!()
    }
    async fn write_content(
        &self,
        _: &WriteFolderContentParams,
    ) -> Result<WriteFolderContentResponse, ClientError> {
        unreachable!()
    }
    async fn apply(
        &self,
        _: &ApplyFolderChangesParams,
    ) -> Result<ApplyFolderChangesResponse, ClientError> {
        unreachable!()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn errors_say_who_can_do_something() {
    let edit = Some(FolderCapabilities { edit: true });
    let read = Some(FolderCapabilities { edit: false });
    let target = Connection::new("machine", FolderAccess::Edit).target;
    let connect = async |capabilities: &Option<FolderCapabilities>, error: ClientError| {
        connect_folder(&Refusing(capabilities.clone(), error), &target)
            .await
            .unwrap_err()
    };
    let protocol = |error| ClientError::Protocol(error);
    let closed = || ClientError::Transport("gone".to_owned());

    assert!(matches!(
        connect(&None, closed()).await,
        SyncFailure::Unsupported(_)
    ));
    assert!(matches!(
        connect(&read, closed()).await,
        SyncFailure::Unsupported(_)
    ));
    assert!(matches!(
        connect(&edit, closed()).await,
        SyncFailure::MachineUnreachable(_)
    ));
    assert!(matches!(
        connect(&edit, protocol(ProtocolError::unavailable("busy"))).await,
        SyncFailure::MachineUnreachable(_)
    ));
    let too_old = ProtocolError::capability_unavailable(Capability::Folder, "no folders");
    assert!(matches!(
        connect(&edit, protocol(too_old)).await,
        SyncFailure::Unsupported(_)
    ));
    let refused = ProtocolError::permission_denied(None, "outside");
    assert!(matches!(
        connect(&edit, protocol(refused)).await,
        SyncFailure::FolderRefused { reason: None, .. }
    ));
    let gone = ProtocolError::not_found("not connected");
    assert!(matches!(
        connect(&edit, protocol(gone)).await,
        SyncFailure::Interrupted(_)
    ));
}

/// The machine's change was committed, and then it was lost before it heard of it.
async fn interrupted_after_the_commit(
    change: impl Fn(&FakeMachine),
) -> (Workspace, FakeMachine, Connection) {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let before = workspace.head().await.revision;
    change(&machine);
    for at in 0.. {
        machine.connect_again(Some(Fault::Before(at)));
        connection.sync(&workspace, &machine).await.unwrap_err();
        if workspace.head().await.revision > before {
            break;
        }
    }
    (workspace, machine, connection)
}

#[tokio::test(flavor = "current_thread")]
async fn a_restored_state_is_not_undone_by_an_interrupted_sync() {
    type Change = fn(&FakeMachine);
    let changes: [Change; 3] = [
        |machine| machine.write("docs/a", b"the machine's"),
        |machine| machine.remove("docs"),
        |machine| machine.write("docs/new/b", b"the machine's"),
    ];
    for change in changes {
        let (workspace, machine, mut connection) = interrupted_after_the_commit(change).await;
        let revisions = workspace.revisions().await;
        let earlier = &revisions[revisions.len() - 2];
        workspace.restore(earlier).await;
        let restored = workspace.tree().await;

        sync(&mut connection, &workspace, &machine).await;
        assert_eq!(workspace.tree().await, restored);
        assert_same(&workspace, &machine).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn too_many_entries_are_refused_before_anything_is_changed() {
    let refused = |value, max| SyncFailure::LimitExceeded {
        limit: "files and folders",
        value,
        max,
    };
    // For a new folder. The three files alone would fit.
    let workspace = Workspace::new().await;
    for path in ["a/1", "b/2", "c/3"] {
        workspace.write(path, b"x").await;
    }
    let mut machine = FakeMachine::default();
    machine.ceilings.max_entries = 5;
    let mut connection = Connection::new("machine", FolderAccess::Edit);
    connection.connect(&machine).await;
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert_eq!(error.failure, refused(6, 5));
    assert!(machine.tree().is_empty());

    machine.ceilings.max_entries = 7;
    sync(&mut connection, &workspace, &machine).await;
    let before = workspace.head().await.revision;

    // From the machine, and from the workspace.
    machine.write("d/e/4", b"x");
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert_eq!(error.failure, refused(9, 7));
    assert_eq!(workspace.head().await.revision, before);
    machine.remove("d");
    workspace.write("f/5", b"x").await;
    let error = connection.sync(&workspace, &machine).await.unwrap_err();
    assert_eq!(error.failure, refused(8, 7));
    assert_eq!(machine.tree().len(), 6);

    workspace.remove("a").await;
    sync(&mut connection, &workspace, &machine).await;
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_file_that_changes_too_often_comes_with_the_last_sync() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    let mut held = false;
    for version in 0..10_u8 {
        machine.write("docs/a", &[version]);
        let outcome = sync(&mut connection, &workspace, &machine).await;
        held = !outcome.unsaved.is_empty();
        assert_eq!(outcome.left_behind.len(), usize::from(held));
    }
    assert!(held, "the machine did not hold the file back");
    assert_ne!(workspace.read("docs/a").await.unwrap(), [9]);

    machine.connect_again(None);
    let outcome = connection.sync_all(&workspace, &machine).await.unwrap();
    assert!(outcome.unsaved.is_empty());
    assert_eq!(workspace.read("docs/a").await.unwrap(), [9]);
    assert_same(&workspace, &machine).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_change_that_cannot_be_saved_is_told() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("docs/a", b"secret");
    machine.state().unreadable.insert("docs/a".to_owned());
    let outcome = connection.sync_all(&workspace, &machine).await.unwrap();
    let secret = UnsavedFile {
        path: "docs/a".to_owned(),
        reason: LeftBehindReason::Unreadable,
    };
    assert_eq!(
        outcome.unsaved,
        Unsaved {
            files: vec![secret],
            others: 0
        }
    );
    assert_eq!(workspace.read("docs/a").await.unwrap(), b"first");
    assert_eq!(machine.read("docs/a").unwrap(), b"secret");
}

/// The machine and somebody else have changed a file in turns, and both have the same.
async fn changed_in_turns() -> (Workspace, FakeMachine, Connection) {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("docs/a", b"the machine's");
    sync(&mut connection, &workspace, &machine).await;
    workspace.write("docs/a", b"somebody's").await;
    sync(&mut connection, &workspace, &machine).await;
    // The machine has had the first version before.
    workspace.write("docs/a", b"first").await;
    sync(&mut connection, &workspace, &machine).await;
    assert_same(&workspace, &machine).await;
    (workspace, machine, connection)
}

#[tokio::test(flavor = "current_thread")]
async fn comparing_everything_makes_no_conflicts() {
    let (workspace, machine, mut connection) = changed_in_turns().await;
    machine.write("docs/a", b"edited");
    let all = workspace.sync().comparing_all();
    let outcome = connection.sync_with(all, &machine).await.unwrap();
    assert_eq!(outcome.replaced, []);
    assert_eq!(workspace.read("docs/a").await.unwrap(), b"edited");
    assert_same(&workspace, &machine).await;

    let (workspace, machine, mut connection) = changed_in_turns().await;
    workspace.write("docs/a", b"edited").await;
    let all = workspace.sync().comparing_all();
    let outcome = connection.sync_with(all, &machine).await.unwrap();
    assert_eq!(outcome.replaced, []);
    assert!(workspace.kept_versions().await.is_empty());
    assert_same(&workspace, &machine).await;
}

/// The machine says nothing about folders that only have entries that stay there, but
/// it can name one that is in one of them.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_was_not_reported_does_not_replace_a_file() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    machine.write("a/b/node_modules/x", b"generated");
    machine.stands_in_the_way("a/b");
    workspace.write("a", b"a file").await;
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(workspace.read("a").await.unwrap(), b"a file");
    assert_eq!(outcome.refused.len(), 1);
    assert_eq!(machine.read("a/b/node_modules/x").unwrap(), b"generated");
}

/// A folder could be changed, and the machine was away when that ended.
#[tokio::test(flavor = "current_thread")]
async fn what_a_new_read_folder_replaces_can_be_kept() {
    let (workspace, machine, mut connection) = synced(FolderAccess::Edit).await;
    workspace.write("gone", b"comes back").await;
    sync(&mut connection, &workspace, &machine).await;
    machine.write("docs/a", b"changed here");
    machine.write("new", b"new here");
    machine.remove("gone");
    let head = workspace.head().await;

    connection.target.access = FolderAccess::Read;
    connection.target.connection = 2;
    connection.synced = None;
    machine.connect_again(None);
    let mut replaced = Vec::new();
    loop {
        let sync = workspace.sync().keeping_replaced();
        let outcome = connection.sync_with(sync, &machine).await.unwrap();
        replaced.extend(outcome.replaced);
        if !outcome.again {
            break;
        }
    }
    let [replaced] = &replaced[..] else {
        panic!("{replaced:?}");
    };
    assert_eq!(replaced.path, "docs/a");
    let kept = replaced.kept_revision.unwrap();
    assert_eq!(
        workspace.read_at(kept, "docs/a").await.unwrap(),
        b"changed here"
    );
    assert_eq!(workspace.kept_versions().await.len(), 1);
    // The workspace has not changed.
    let now = workspace.head().await;
    assert_eq!(now.revision, kept + 1);
    assert_eq!(now.head_snapshot_ref, head.head_snapshot_ref);
    assert_eq!(machine.read("docs/a").unwrap(), b"first");
    assert_eq!(machine.read("gone").unwrap(), b"comes back");
    assert_eq!(machine.read("new").unwrap(), b"new here");

    // From now on the folder is only put back.
    machine.write("docs/a", b"once more");
    let outcome = sync(&mut connection, &workspace, &machine).await;
    assert_eq!(outcome.replaced[0].kept_revision, None);
    assert_eq!(workspace.head().await.revision, now.revision);
}
