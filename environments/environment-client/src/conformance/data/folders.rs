use super::*;
use environment_protocol::{
    data::{
        folder::{
            ApplyFolderChangesParams, AwaitedFolder, ConnectFolderParams, ContentPart,
            DisconnectFolderParams, ExpectedEntry, FolderAccess, FolderChange, FolderCondition,
            FolderContent, FolderEntry, FolderLimits, FolderPath, ListFoldersParams,
            ListMissingContentParams, NotApplied, NotAppliedReason, ReadFolderContentParams,
            RequiredFolder, ScanFolderParams, ScanFolderResponse, WaitFoldersParams, WantedContent,
            WriteFolderContentParams,
        },
        fs::TreeContent,
    },
    paths::ContentDigest,
};

const HELLO: &[u8] = b"hello";
const HELLO_DIGEST: &str =
    "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const CONNECTION: u64 = 7;

impl Context<'_> {
    /// A daemon that does not offer folders refuses all of it.
    pub(super) async fn no_folders(&self) -> Check {
        expect_kind(
            self.client.list_folders(&ListFoldersParams {}).await,
            ProtocolErrorKind::CapabilityUnavailable,
        )
    }

    pub(super) async fn folders(&self) -> Check {
        let folder_id = format!("conformance-{}", uuid::Uuid::new_v4().simple());
        let outcome = self.folder_sync(&folder_id).await;
        // Also after a failure: the daemon would keep it.
        let disconnected = call(self.client.disconnect_folder(&DisconnectFolderParams {
            folder_id,
            connection: u64::from(u32::MAX),
        }))
        .await;
        outcome.and(disconnected.map(drop))
    }

    fn connect_params(
        &self,
        folder_id: &str,
        connection: u64,
    ) -> Result<ConnectFolderParams, String> {
        Ok(ConnectFolderParams {
            folder_id: folder_id.to_owned(),
            connection,
            path: FolderPath::Absolute {
                path: self.path("connected ü")?,
            },
            adopt: false,
            access: FolderAccess::Edit,
            patterns: vec!["*.ignored".into()],
            limits: FolderLimits {
                max_entries: 100,
                max_new_files: 10,
                max_new_bytes: 1024,
                max_file_bytes: 1024,
            },
        })
    }

    async fn folder_scan(&self, folder_id: &str, epoch: u64) -> Result<ScanFolderResponse, String> {
        call(self.client.scan_folder(&ScanFolderParams {
            folder_id: folder_id.to_owned(),
            connection: CONNECTION,
            epoch,
            all: false,
            complete: false,
            cursor: None,
            limit: 100,
        }))
        .await
    }

    /// Finishes the sync `epoch` with the state of the same number.
    async fn folder_apply(
        &self,
        folder_id: &str,
        epoch: u64,
        changes: Vec<FolderChange>,
    ) -> Result<Vec<NotApplied>, String> {
        let params = ApplyFolderChangesParams {
            folder_id: folder_id.to_owned(),
            connection: CONNECTION,
            epoch,
            changes,
            finish: Some(epoch),
        };
        let answer = call(self.client.apply_folder_changes(&params)).await?;
        ensure(
            answer.status.state == Some(epoch) && answer.status.condition == FolderCondition::Known,
            "a finished folder is not known under its state",
        )?;
        let repeated = call(self.client.apply_folder_changes(&params)).await?;
        ensure(
            repeated.not_applied == answer.not_applied,
            "a repeated finish has another answer",
        )?;
        Ok(answer.not_applied)
    }

    async fn folder_sync(&self, folder_id: &str) -> Check {
        let digest = ContentDigest::parse(HELLO_DIGEST).expect("a digest");
        let hello = TreeContent::File {
            size_bytes: HELLO.len() as u64,
            executable: false,
            digest: Some(digest),
        };
        let tree = |path: &str| TreePath::new(path).expect("a tree path");
        let connect = self.connect_params(folder_id, CONNECTION)?;
        let connected = call(self.client.connect_folder(&connect)).await?;
        ensure(
            connected.condition == FolderCondition::Fresh && connected.state.is_none(),
            "a new folder has a common state",
        )?;
        expect_precondition(
            self.client
                .connect_folder(&self.connect_params(folder_id, CONNECTION - 1)?)
                .await,
            PreconditionReason::FolderSuperseded,
        )?;

        // From the runtime to the machine.
        let scan = self.folder_scan(folder_id, 1).await?;
        ensure(scan.entries.is_empty(), "an empty folder has entries")?;
        let missing = call(
            self.client
                .list_missing_folder_content(&ListMissingContentParams {
                    folder_id: folder_id.to_owned(),
                    connection: CONNECTION,
                    digests: vec![digest],
                }),
        )
        .await?;
        ensure(
            missing.digests == [digest],
            "an empty folder has a content already",
        )?;
        let send = |data: &[u8]| WriteFolderContentParams {
            folder_id: folder_id.to_owned(),
            connection: CONNECTION,
            epoch: 1,
            parts: vec![ContentPart {
                digest,
                size_bytes: HELLO.len() as u64,
                offset: 0,
                data: data.into(),
            }],
        };
        expect_precondition(
            self.client.write_folder_content(&send(b"other")).await,
            PreconditionReason::DigestMismatch,
        )?;
        call(self.client.write_folder_content(&send(HELLO))).await?;
        let change = |path: &str, expected, target| FolderChange {
            path: tree(path),
            expected,
            target,
        };
        let refused = self
            .folder_apply(
                folder_id,
                1,
                vec![
                    change(
                        "dir",
                        ExpectedEntry::Absent {},
                        Some(TreeContent::Directory {}),
                    ),
                    change("dir/hello", ExpectedEntry::Absent {}, Some(hello.clone())),
                ],
            )
            .await?;
        ensure(refused.is_empty(), format!("not applied: {refused:?}"))?;
        let read = call(self.client.read_file(&ReadFileParams {
            path: self.path("connected ü/dir/hello")?,
            offset: 0,
            max_bytes: 64,
        }))
        .await?;
        ensure(read.data.as_slice() == HELLO, "a file has other bytes")?;
        self.folder_required(folder_id).await?;

        // And back.
        self.write("connected ü/dir/hello", b"HELLO").await?;
        self.write("connected ü/x.ignored", b"x").await?;
        let scan = self.folder_scan(folder_id, 2).await?;
        let [
            FolderEntry {
                path,
                common: Some(common),
                current: Some(current),
            },
        ] = scan.entries.as_slice()
        else {
            return Err(format!("one changed file was reported as {scan:?}"));
        };
        ensure(
            *path == tree("dir/hello") && *common == hello && *current != hello,
            "a changed file was reported wrongly",
        )?;
        ensure(
            scan.left_behind.len() == 1 && scan.left_behind[0].path == "x.ignored",
            "what stays behind was not reported",
        )?;
        let TreeContent::File {
            digest: Some(changed),
            ..
        } = current
        else {
            return Err("a file was reported without its digest".into());
        };
        let wanted = |digest| WantedContent {
            path: path.clone(),
            digest,
            offset: 0,
        };
        let contents = call(self.client.read_folder_content(&ReadFolderContentParams {
            folder_id: folder_id.to_owned(),
            connection: CONNECTION,
            files: vec![wanted(*changed), wanted(digest)],
            max_bytes: 64,
        }))
        .await?;
        ensure(
            matches!(
                contents.contents.as_slice(),
                [
                    FolderContent::Data { data, truncated: false },
                    FolderContent::Changed {}
                ] if data.as_slice() == b"HELLO"
            ),
            "the contents are not those of the scan",
        )?;
        let refused = self
            .folder_apply(
                folder_id,
                2,
                vec![change("dir/hello", ExpectedEntry::Common {}, None)],
            )
            .await?;
        ensure(
            refused.len() == 1 && refused[0].reason == NotAppliedReason::Changed,
            "a local change was removed",
        )?;

        // A folder that is gone is no removal of its files.
        call(self.client.remove(&RemoveParams {
            path: self.path("connected ü")?,
            recursive: true,
            force: false,
        }))
        .await?;
        let scan = self.folder_scan(folder_id, 3).await?;
        ensure(
            scan.status.condition == FolderCondition::Fresh && scan.entries.is_empty(),
            "a folder that is gone was reported as emptied",
        )?;
        expect_kind(
            self.client
                .scan_folder(&ScanFolderParams {
                    folder_id: folder_id.to_owned(),
                    connection: CONNECTION + 1,
                    epoch: 4,
                    all: false,
                    complete: false,
                    cursor: None,
                    limit: 100,
                })
                .await,
            ProtocolErrorKind::NotFound,
        )?;
        let waited = call(self.client.wait_folders(&WaitFoldersParams {
            folders: vec![AwaitedFolder {
                folder_id: folder_id.to_owned(),
                connection: CONNECTION - 1,
                change_count: scan.status.change_count,
            }],
            settle_ms: 0,
            wait_ms: 1_000,
        }))
        .await?;
        ensure(
            waited.gone == [folder_id],
            "nobody was told that a connection is over",
        )
    }

    /// Commands start only if a folder is as far as they need it.
    async fn folder_required(&self, folder_id: &str) -> Check {
        if self.initialized.capabilities.process.is_none() {
            return Ok(());
        }
        let params = |state| {
            let mut command = shell(
                self.script("exit 0", "exit 0"),
                ExecInput::None {},
                self.work,
            );
            command.folders = vec![RequiredFolder {
                folder_id: folder_id.to_owned(),
                connection: CONNECTION,
                state,
            }];
            StartProcessParams {
                process_id: ProcessId::new(format!(
                    "conformance-{}",
                    uuid::Uuid::new_v4().simple()
                ))
                .expect("generated id"),
                command,
                pty: None,
            }
        };
        let too_early = params(2);
        expect_precondition(
            self.client.start_process(&too_early).await,
            PreconditionReason::FolderNotReady,
        )?;
        let mut in_time = params(1);
        // Nothing ran under this id, so it is still free.
        in_time.process_id = too_early.process_id;
        call(self.client.start_process(&in_time)).await?;
        self.read_to_exit(&in_time.process_id).await.map(drop)
    }
}
