use environment_protocol::data::folder::LeftBehindReason;

use super::*;

fn id(value: &str) -> VfsWorkspaceId {
    VfsWorkspaceId::new(value)
}

fn draft(path: Option<&str>) -> EnvironmentWorkspaceDraft {
    EnvironmentWorkspaceDraft {
        path: path.map(|path| parse_folder_path(path).unwrap()),
        access: FolderAccess::Edit,
        description: None,
        patterns: Vec::new(),
        limits: WorkspaceLimits::default(),
        metadata: BTreeMap::new(),
    }
}

fn put(
    workspaces: Vec<(&str, EnvironmentWorkspaceDraft)>,
    existing: &[EnvironmentWorkspaceRecord],
) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
    let numbers: Vec<u64> = (10..10 + workspaces.len() as u64).collect();
    PutEnvironmentWorkspaces {
        environment_id: EnvironmentId::new("machine"),
        workspaces: workspaces
            .into_iter()
            .map(|(workspace, draft)| (id(workspace), draft))
            .collect(),
        create_only: false,
        force: false,
        at_ms: 5,
    }
    .records(existing, &numbers)
}

fn refusal(result: Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError>) -> String {
    match result {
        Err(EnvironmentRegistryError::InvalidInput { message }) => message,
        other => panic!("expected a refusal: {other:?}"),
    }
}

fn finish(record: &EnvironmentWorkspaceRecord, epoch: u64) -> FinishWorkspaceSync {
    FinishWorkspaceSync {
        environment_id: record.environment_id.clone(),
        workspace_id: record.workspace_id.clone(),
        connection: record.connection,
        epoch,
        answers: record.sync.requested,
        all_saved: true,
        synced: WorkspaceSynced {
            state: epoch,
            revision: 3,
            snapshot_ref: BlobRef::from_bytes(b"tree"),
        },
        folder_path: "/home/agent/library".to_owned(),
        left_behind: Vec::new(),
        refused: Vec::new(),
        replaced: Vec::new(),
        at_ms: 20,
    }
}

#[test]
fn a_path_is_absolute_or_below_the_working_directory() {
    let written = |value: &str| folder_path_str(&parse_folder_path(value).unwrap()).to_owned();
    assert_eq!(written("/srv/library/"), "/srv/library");
    assert_eq!(written("./docs/library"), "docs/library");
    for value in ["", "/", ".", "./", "../library", "a/../b"] {
        assert!(parse_folder_path(value).is_err(), "{value:?}");
    }
}

#[test]
fn a_folder_gets_the_name_of_its_workspace_unless_another_one_has_it() {
    let name = |name: Option<&str>, taken: &[&str]| {
        let taken: Vec<_> = taken
            .iter()
            .map(|path| parse_folder_path(path).unwrap())
            .collect();
        folder_path_str(&default_folder_path(name, &id("ws_1"), &taken).unwrap()).to_owned()
    };
    assert_eq!(name(Some("Skill library"), &[]), "Skill-library");
    assert_eq!(name(Some("Skill library"), &["skill-library/old"]), "ws_1");
    assert_eq!(name(Some("Ablage für März"), &[]), "Ablage-für-März");
    for unusable in [None, Some(""), Some(".."), Some("///")] {
        assert_eq!(name(unusable, &[]), "ws_1");
    }
}

#[test]
fn folders_of_one_environment_do_not_overlap() {
    let existing = put(vec![("library", draft(Some("skills")))], &[]).unwrap();
    assert_eq!(existing[0].connection, 10);
    for path in ["skills", "Skills/more", "./skills"] {
        assert!(refusal(put(vec![("other", draft(Some(path)))], &existing)).contains("overlap"));
    }
    put(vec![("other", draft(Some("skills-2")))], &existing).unwrap();
    assert!(
        refusal(put(
            vec![("a", draft(Some("x/y"))), ("b", draft(Some("x")))],
            &[]
        ))
        .contains("overlap")
    );
}

#[test]
fn a_change_keeps_the_connection_and_its_path() {
    let mut existing = put(vec![("library", draft(Some("skills")))], &[]).unwrap();
    assert!(refusal(put(vec![("library", draft(Some("other")))], &existing)).contains("skills"));

    // A description is not worth a sync.
    let mut described = draft(None);
    described.description = Some("what we know".to_owned());
    let changed = put(vec![("library", described.clone())], &existing).unwrap();
    assert_eq!(changed[0].connection, existing[0].connection);
    assert_eq!(changed[0].path, existing[0].path);
    assert_eq!(changed[0].sync, existing[0].sync);

    described.access = FolderAccess::Read;
    let changed = put(vec![("library", described)], &existing).unwrap();
    assert_eq!(changed[0].sync.requested, existing[0].sync.requested + 1);

    existing[0].disconnect_by_ms = Some(6);
    assert!(matches!(
        put(vec![("library", draft(None))], &existing),
        Err(EnvironmentRegistryError::Busy { .. })
    ));
}

#[test]
fn the_number_of_workspaces_and_their_settings_are_limited() {
    let names: Vec<_> = (0..=MAX_ENVIRONMENT_WORKSPACES)
        .map(|index| format!("w{index}"))
        .collect();
    let all: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), draft(Some(name))))
        .collect();
    assert!(refusal(put(all, &[])).contains("at most"));

    let mut wrong = draft(Some("a"));
    wrong.patterns = vec!["one\ntwo".to_owned()];
    assert!(refusal(put(vec![("a", wrong)], &[])).contains("pattern"));
    let mut wrong = draft(Some("a"));
    wrong.limits.max_new_files = 0;
    assert!(refusal(put(vec![("a", wrong)], &[])).contains("limits"));
}

#[test]
fn only_the_latest_sync_of_the_same_connection_counts() {
    let mut record = put(vec![("library", draft(Some("skills")))], &[])
        .unwrap()
        .remove(0);
    record.sync.epoch = 2;
    let untouched = record.clone();
    assert!(!record.finish(&finish(&untouched, 1)));
    let mut other = finish(&untouched, 2);
    other.connection += 1;
    assert!(!record.finish(&other));
    assert_eq!(record, untouched);

    assert!(record.finish(&finish(&untouched, 2)));
    assert_eq!(record.sync.status, WorkspaceSyncStatus::UpToDate);
    assert!(!record.has_open_request());
    assert!(record.needs_last_sync());

    // A failure keeps what was synced, and since when it is not up to date.
    let failure = |at_ms, status| FailWorkspaceSync {
        environment_id: untouched.environment_id.clone(),
        workspace_id: untouched.workspace_id.clone(),
        connection: untouched.connection,
        epoch: 2,
        answers: 1,
        status,
        message: "the disk is full".to_owned(),
        revision: Some(4),
        replaced: Vec::new(),
        at_ms,
    };
    assert!(record.fail(&failure(30, WorkspaceSyncStatus::Waiting)));
    assert!(record.fail(&failure(40, WorkspaceSyncStatus::Stopped)));
    assert_eq!(record.sync.outdated_since_ms, Some(30));
    assert_eq!(record.sync.since_ms, 40);
    assert_eq!(record.sync.synced.as_ref().unwrap().revision, 3);
    assert!(record.finish(&finish(&untouched, 2)));
    assert_eq!(record.sync.outdated_since_ms, None);
    assert_eq!(record.sync.failed_revision, None);
}

#[test]
fn a_folder_that_misses_files_is_not_up_to_date_and_names_them() {
    let mut record = put(vec![("library", draft(Some("skills")))], &[])
        .unwrap()
        .remove(0);
    let mut incomplete = finish(&record, 0);
    let refused = |path: &str| WorkspaceRefusedChange {
        path: path.to_owned(),
        message: "Permission denied".to_owned(),
    };
    incomplete.refused = ["a", "b", "c", "d"].map(refused).into();
    assert!(record.finish(&incomplete));
    assert_eq!(record.sync.status, WorkspaceSyncStatus::Waiting);
    let message = record.sync.message.clone().unwrap();
    assert!(message.starts_with("4 files or folders"), "{message}");
    assert!(message.contains("a (Permission denied)") && !message.contains("d ("));
    assert!(!record.sync.has_failed());
    assert!(!record.has_open_request());

    // Whoever waited hears that not everything is saved.
    record.sync.requested += 1;
    let mut unsaved = finish(&record, 0);
    unsaved.all_saved = false;
    assert!(record.finish(&unsaved));
    assert_eq!(record.sync.failed, record.sync.requested);
    assert!(record.sync.completed < record.sync.requested);
}

fn change(record: &EnvironmentWorkspaceRecord, access: FolderAccess) -> WorkspaceSyncState {
    let mut draft = draft(None);
    draft.access = access;
    let changed = put(vec![("library", draft)], std::slice::from_ref(record));
    changed.unwrap().remove(0).sync
}

#[test]
fn only_force_replaces_a_connection_that_becomes_read_only() {
    let mut existing = put(vec![("library", draft(Some("skills")))], &[]).unwrap();
    let before = finish(&existing[0], 0);
    assert!(existing[0].finish(&before));
    let switch = |force, access| {
        let mut draft = draft(None);
        draft.access = access;
        PutEnvironmentWorkspaces {
            environment_id: EnvironmentId::new("machine"),
            workspaces: BTreeMap::from([(id("library"), draft)]),
            create_only: false,
            force,
            at_ms: 5,
        }
        .records(&existing, &[20])
        .unwrap()
        .remove(0)
    };
    assert_eq!(switch(true, FolderAccess::Edit), existing[0]);
    let ordinary = switch(false, FolderAccess::Read);
    assert_eq!(ordinary.connection, existing[0].connection);
    assert_eq!(ordinary.sync.synced, existing[0].sync.synced);
    assert_eq!(ordinary.sync.epoch, existing[0].sync.epoch + 1);
    let forced = switch(true, FolderAccess::Read);
    assert_eq!(forced.connection, 20);
    assert_eq!(forced.sync.synced, None);
    assert!(forced.sync.awaits_earlier_changes && forced.has_open_request());
    // Something may have changed there since the last sync.
    assert!(ordinary.sync.awaits_earlier_changes);
    existing[0].sync.established = false;
    assert!(!change(&existing[0], FolderAccess::Read).awaits_earlier_changes);
    assert!(change(&ordinary, FolderAccess::Read).awaits_earlier_changes);
    // What is there is an ordinary change again.
    assert!(!change(&ordinary, FolderAccess::Edit).awaits_earlier_changes);
}

#[test]
fn a_connection_that_nobody_finishes_disconnecting_is_ordinary_again() {
    let mut existing = put(vec![("library", draft(Some("skills")))], &[]).unwrap();
    // `put` writes at 5.
    existing[0].disconnect_by_ms = Some(6);
    assert!(matches!(
        put(vec![("library", draft(None))], &existing),
        Err(EnvironmentRegistryError::Busy { .. })
    ));
    existing[0].disconnect_by_ms = Some(5);
    assert!(put(vec![("library", draft(None))], &existing).is_ok());
}

#[test]
fn a_notice_names_some_files_and_counts_the_rest() {
    let file = |index| ReplacedWorkspaceFile {
        path: format!("{index}"),
        because: ReplacedBecause::Changed,
        kept_revision: None,
    };
    assert_eq!(ReplacedFiles::of(&[]), None);
    let files: Vec<_> = (0..MAX_NOTICE_FILES + 2).map(file).collect();
    let notice = ReplacedFiles::of(&files).unwrap();
    assert_eq!((notice.files.len(), notice.more), (MAX_NOTICE_FILES, 2));
}

#[test]
fn only_what_nobody_expects_to_be_left_out_is_worth_a_look() {
    let left = |reason, unreported_change| {
        let entry = LeftBehind {
            path: "data".to_owned(),
            reason,
            file_count: 3,
            file_count_truncated: false,
            unreported_change,
        };
        may_lose_work(&[entry], &[])
    };
    for reason in [LeftBehindReason::Generated, LeftBehindReason::Ignored] {
        assert!(!left(reason, false) && !left(reason, true));
    }
    assert!(left(LeftBehindReason::TooManyNew, false));
    assert!(left(LeftBehindReason::Unreadable, false));
    assert!(!left(LeftBehindReason::NotAFile, false));
    assert!(left(LeftBehindReason::NotAFile, true));
    let refused = WorkspaceRefusedChange {
        path: "guide.md".to_owned(),
        message: "Permission denied".to_owned(),
    };
    assert!(may_lose_work(&[], &[refused]));
}

#[test]
fn a_new_folder_counts_as_never_complete_and_still_needs_its_last_sync() {
    let mut record = put(vec![("library", draft(Some("skills")))], &[])
        .unwrap()
        .remove(0);
    let first = finish(&record, 0);
    assert!(record.finish(&first));
    record.forget_synced(30);
    assert_eq!(record.sync.synced, None);
    assert_eq!(record.sync.status, WorkspaceSyncStatus::Syncing);
    // Its earlier changes may be there, and a switch to read-only would undo them.
    assert!(record.needs_last_sync());
}
