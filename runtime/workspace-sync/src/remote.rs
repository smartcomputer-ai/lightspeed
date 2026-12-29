//! The machine, as a sync sees it.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    data::{
        folder::{
            ApplyFolderChangesParams, ApplyFolderChangesResponse, ConnectFolderParams, ContentPart,
            FolderChange, FolderContent, FolderStatus, ListMissingContentParams,
            ListMissingContentResponse, ReadFolderContentParams, ReadFolderContentResponse,
            ScanFolderParams, ScanFolderResponse, WantedContent, WriteFolderContentParams,
            WriteFolderContentResponse,
        },
        handshake::{FolderCapabilities, FolderCeilings},
    },
    manifest::{
        FolderApply, FolderConnect, FolderListMissing, FolderReadContent, FolderScan,
        FolderWriteContent,
    },
    paths::ContentDigest,
};

use crate::{
    content::{LargeFiles, TransferLimits},
    error::SyncFailure,
};

/// The `folder/*` methods that a sync uses. [`DataClient`] implements them over
/// the data plane, tests implement them directly.
#[async_trait]
pub trait FolderRemote: Send + Sync {
    /// `None` if the daemon knows nothing about folders.
    fn capabilities(&self) -> Option<FolderCapabilities>;
    fn ceilings(&self) -> Option<FolderCeilings>;
    async fn connect(&self, params: &ConnectFolderParams) -> Result<FolderStatus, ClientError>;
    async fn scan(&self, params: &ScanFolderParams) -> Result<ScanFolderResponse, ClientError>;
    async fn read_content(
        &self,
        params: &ReadFolderContentParams,
    ) -> Result<ReadFolderContentResponse, ClientError>;
    async fn list_missing(
        &self,
        params: &ListMissingContentParams,
    ) -> Result<ListMissingContentResponse, ClientError>;
    async fn write_content(
        &self,
        params: &WriteFolderContentParams,
    ) -> Result<WriteFolderContentResponse, ClientError>;
    async fn apply(
        &self,
        params: &ApplyFolderChangesParams,
    ) -> Result<ApplyFolderChangesResponse, ClientError>;
}

/// For answers that need no work with files.
const SHORT: Duration = Duration::from_secs(30);
/// For a message full of contents over a slow line, or a page of changes.
const LONG: Duration = Duration::from_secs(5 * 60);
/// The first comparison reads every file.
const SCAN: Duration = Duration::from_secs(30 * 60);

#[async_trait]
impl FolderRemote for DataClient {
    fn capabilities(&self) -> Option<FolderCapabilities> {
        self.initialize_response().capabilities.folder.clone()
    }

    fn ceilings(&self) -> Option<FolderCeilings> {
        self.initialize_response().limits.folder
    }

    async fn connect(&self, params: &ConnectFolderParams) -> Result<FolderStatus, ClientError> {
        self.call_with_timeout::<FolderConnect>(params, SHORT).await
    }

    async fn scan(&self, params: &ScanFolderParams) -> Result<ScanFolderResponse, ClientError> {
        self.call_with_timeout::<FolderScan>(params, SCAN).await
    }

    async fn read_content(
        &self,
        params: &ReadFolderContentParams,
    ) -> Result<ReadFolderContentResponse, ClientError> {
        self.call_with_timeout::<FolderReadContent>(params, LONG)
            .await
    }

    async fn list_missing(
        &self,
        params: &ListMissingContentParams,
    ) -> Result<ListMissingContentResponse, ClientError> {
        self.call_with_timeout::<FolderListMissing>(params, LONG)
            .await
    }

    async fn write_content(
        &self,
        params: &WriteFolderContentParams,
    ) -> Result<WriteFolderContentResponse, ClientError> {
        self.call_with_timeout::<FolderWriteContent>(params, LONG)
            .await
    }

    async fn apply(
        &self,
        params: &ApplyFolderChangesParams,
    ) -> Result<ApplyFolderChangesResponse, ClientError> {
        self.call_with_timeout::<FolderApply>(params, LONG).await
    }
}

/// What a sync cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    /// Requests to the machine.
    pub messages: u64,
    /// Bytes of contents from the machine, and to it.
    pub received_bytes: u64,
    pub sent_bytes: u64,
    /// Entries that the machine reported.
    pub scanned_entries: u64,
    /// Changes that were made on the machine, or only in its common state.
    pub applied_changes: u64,
}

/// One folder on the machine. Counts what goes back and forth.
pub(crate) struct Machine<'a> {
    remote: &'a dyn FolderRemote,
    pub(crate) folder_id: &'a str,
    pub(crate) connection: u64,
    pub(crate) epoch: u64,
    pub(crate) ceilings: FolderCeilings,
    pub(crate) limits: TransferLimits,
    pub(crate) fetched: LargeFiles,
    pub(crate) sent: LargeFiles,
    messages: AtomicU64,
    received_bytes: AtomicU64,
    sent_bytes: AtomicU64,
    scanned_entries: AtomicU64,
    applied_changes: AtomicU64,
}

impl<'a> Machine<'a> {
    pub(crate) fn new(
        remote: &'a dyn FolderRemote,
        folder_id: &'a str,
        connection: u64,
        epoch: u64,
        ceilings: FolderCeilings,
        limits: TransferLimits,
    ) -> Self {
        let (fetched, sent) = limits.large_files();
        Self {
            remote,
            folder_id,
            connection,
            epoch,
            // A daemon that says zero would stop every loop over pages.
            ceilings: FolderCeilings {
                max_page_entries: ceilings.max_page_entries.max(1),
                max_content_bytes: ceilings.max_content_bytes.max(1),
                ..ceilings
            },
            limits,
            fetched,
            sent,
            messages: AtomicU64::new(0),
            received_bytes: AtomicU64::new(0),
            sent_bytes: AtomicU64::new(0),
            scanned_entries: AtomicU64::new(0),
            applied_changes: AtomicU64::new(0),
        }
    }

    pub(crate) fn stats(&self) -> SyncStats {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        SyncStats {
            messages: read(&self.messages),
            received_bytes: read(&self.received_bytes),
            sent_bytes: read(&self.sent_bytes),
            scanned_entries: read(&self.scanned_entries),
            applied_changes: read(&self.applied_changes),
        }
    }

    fn count_message(&self) {
        self.messages.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) async fn connect(
        &self,
        params: &ConnectFolderParams,
    ) -> Result<FolderStatus, SyncFailure> {
        self.count_message();
        Ok(self.remote.connect(params).await?)
    }

    pub(crate) async fn scan(
        &self,
        all: bool,
        complete: bool,
        cursor: Option<String>,
    ) -> Result<ScanFolderResponse, SyncFailure> {
        self.count_message();
        let page = self
            .remote
            .scan(&ScanFolderParams {
                folder_id: self.folder_id.to_owned(),
                connection: self.connection,
                epoch: self.epoch,
                all,
                complete,
                cursor,
                limit: self.ceilings.max_page_entries,
            })
            .await?;
        self.scanned_entries
            .fetch_add(page.entries.len() as u64, Ordering::Relaxed);
        Ok(page)
    }

    pub(crate) async fn read_content(
        &self,
        files: Vec<WantedContent>,
        max_bytes: u64,
    ) -> Result<Vec<FolderContent>, SyncFailure> {
        self.count_message();
        let wanted = files.len();
        let contents = self
            .remote
            .read_content(&ReadFolderContentParams {
                folder_id: self.folder_id.to_owned(),
                connection: self.connection,
                files,
                max_bytes,
            })
            .await?
            .contents;
        if contents.is_empty() || contents.len() > wanted {
            return Err(SyncFailure::MachineUnreachable(format!(
                "the daemon answered {} of {wanted} contents",
                contents.len()
            )));
        }
        let received: usize = contents
            .iter()
            .map(|content| match content {
                FolderContent::Data { data, .. } => data.len(),
                _ => 0,
            })
            .sum();
        self.received_bytes
            .fetch_add(received as u64, Ordering::Relaxed);
        Ok(contents)
    }

    pub(crate) async fn list_missing(
        &self,
        digests: Vec<ContentDigest>,
    ) -> Result<ListMissingContentResponse, SyncFailure> {
        self.count_message();
        Ok(self
            .remote
            .list_missing(&ListMissingContentParams {
                folder_id: self.folder_id.to_owned(),
                connection: self.connection,
                digests,
            })
            .await?)
    }

    pub(crate) async fn write_content(&self, parts: Vec<ContentPart>) -> Result<(), SyncFailure> {
        self.count_message();
        let sent: usize = parts.iter().map(|part| part.data.len()).sum();
        self.remote
            .write_content(&WriteFolderContentParams {
                folder_id: self.folder_id.to_owned(),
                connection: self.connection,
                epoch: self.epoch,
                parts,
            })
            .await?;
        self.sent_bytes.fetch_add(sent as u64, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) async fn apply(
        &self,
        changes: Vec<FolderChange>,
        finish: Option<u64>,
    ) -> Result<ApplyFolderChangesResponse, SyncFailure> {
        self.count_message();
        let count = changes.len();
        let response = self
            .remote
            .apply(&ApplyFolderChangesParams {
                folder_id: self.folder_id.to_owned(),
                connection: self.connection,
                epoch: self.epoch,
                changes,
                finish,
            })
            .await?;
        let made = count.saturating_sub(response.not_applied.len());
        self.applied_changes
            .fetch_add(made as u64, Ordering::Relaxed);
        Ok(response)
    }
}
