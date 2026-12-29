//! Starts something that relies on connected folders, until they are in place.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use environment_protocol::data::folder::RequiredFolder;
use environments::{CommandFolder, EnvironmentId, EnvironmentRegistryError};
use harness::SessionId;
use tools::environment::process::{
    ContinueProcessRequest, ProcessError, ProcessExecResult, ProcessExecutor, ProcessOutput,
    ProcessRequest,
};

use super::gate::{FolderGate, FolderReadiness, ReadyFolders, ids_of};

impl FolderGate {
    /// The attempts to start something that relies on `folders`.
    pub(crate) fn starts<'a>(
        &'a self,
        environment_id: &'a EnvironmentId,
        session_id: Option<&'a SessionId>,
        folders: ReadyFolders,
    ) -> Starts<'a> {
        Starts {
            gate: self,
            environment_id,
            session_id,
            folders,
            refused: false,
        }
    }

    /// Let everything that starts through `inner` rely on `folders`. `told` says
    /// afterwards that the results have what the caller has to know.
    pub(crate) fn wrap_executor(
        &self,
        inner: Arc<dyn ProcessExecutor>,
        environment_id: EnvironmentId,
        session_id: SessionId,
        folders: ReadyFolders,
        told: Arc<AtomicBool>,
    ) -> Arc<dyn ProcessExecutor> {
        Arc::new(FolderProcessExecutor {
            inner,
            gate: self.clone(),
            environment_id,
            session_id,
            folders,
            told,
        })
    }
}

/// Something that is started, at most three times.
pub(crate) struct Starts<'a> {
    gate: &'a FolderGate,
    environment_id: &'a EnvironmentId,
    session_id: Option<&'a SessionId>,
    folders: ReadyFolders,
    /// The daemon has refused a start before.
    refused: bool,
}

impl Starts<'_> {
    /// What to name in the start.
    pub(crate) fn required(&self) -> Vec<RequiredFolder> {
        self.folders.required.clone()
    }

    /// The daemon says that one of [`Self::required`] is not in place, and nothing was
    /// started: sync them once more. If it says so again, the start goes without them.
    /// False if it cannot be started, for example because a folder has to be filled
    /// first. Then look at the folders again.
    pub(crate) async fn retry(&mut self) -> bool {
        if self.folders.required.is_empty() {
            return false;
        }
        if !std::mem::replace(&mut self.refused, true) {
            match self.sync_again().await {
                Ok(FolderReadiness::Ready(folders)) => {
                    self.folders = folders;
                    return true;
                }
                Ok(FolderReadiness::NotYet(_) | FolderReadiness::Never(_)) => return false,
                Err(error) => {
                    tracing::warn!(environment_id = %self.environment_id, %error, "could not sync connected folders again");
                }
            }
        }
        self.folders.required.clear();
        self.folders.outdated.push(
            "The connected folders keep changing, so files in them may not be up to date."
                .to_owned(),
        );
        true
    }

    async fn sync_again(&self) -> Result<FolderReadiness, EnvironmentRegistryError> {
        let looked = self.gate.look(self.environment_id, self.session_id).await?;
        let required = |folder: &CommandFolder| {
            let id = folder.workspace_id.as_str();
            self.folders.required.iter().any(|it| it.folder_id == id)
        };
        let folders = ids_of(&looked, |folder| {
            required(folder) || !folder.is_up_to_date()
        });
        self.gate
            .sync_and_look(self.environment_id, self.session_id, looked, folders, true)
            .await
    }

    /// It has started. Returns what its caller has to know.
    pub(crate) async fn started(self) -> Vec<String> {
        self.gate
            .news(self.environment_id, self.session_id, &self.folders)
            .await
    }
}

struct FolderProcessExecutor {
    inner: Arc<dyn ProcessExecutor>,
    gate: FolderGate,
    environment_id: EnvironmentId,
    session_id: SessionId,
    folders: ReadyFolders,
    told: Arc<AtomicBool>,
}

#[async_trait]
impl ProcessExecutor for FolderProcessExecutor {
    async fn run_process(&self, request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
        let mut starts = self.gate.starts(
            &self.environment_id,
            Some(&self.session_id),
            self.folders.clone(),
        );
        loop {
            let request = ProcessRequest {
                folders: starts.required(),
                ..request.clone()
            };
            match self.inner.run_process(request).await {
                Err(ProcessError::FoldersNotReady { message }) => {
                    if !starts.retry().await {
                        return Err(ProcessError::FoldersNotReady { message });
                    }
                }
                Err(error) => return Err(error),
                Ok(mut output) => {
                    output.workspace_notices = starts.started().await;
                    self.told.store(true, Ordering::Relaxed);
                    return Ok(output);
                }
            }
        }
    }

    async fn continue_process(
        &self,
        request: ContinueProcessRequest,
    ) -> ProcessExecResult<ProcessOutput> {
        self.inner.continue_process(request).await
    }
}
