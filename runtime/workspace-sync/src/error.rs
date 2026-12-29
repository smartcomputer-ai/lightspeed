//! Why a sync did not finish, sorted by what a caller can do about it.

use environment_client::ClientError;
use environment_protocol::error::{
    ErrorData, PreconditionReason, ProtocolError, ProtocolErrorKind,
};
use harness::storage::BlobStoreError;
use thiserror::Error;
use vfs::{VfsCatalogError, VfsError};

use crate::{ReplacedFile, SyncStats};

/// A sync that did not finish. The next one continues where it stopped.
#[derive(Debug, Error)]
#[error("{failure}")]
pub struct SyncError {
    #[source]
    pub failure: SyncFailure,
    /// Files that were already replaced on the machine. The next sync does not
    /// report them again.
    pub replaced: Vec<ReplacedFile>,
    pub stats: SyncStats,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SyncFailure {
    /// The machine cannot be reached, or it is too busy. Try again later.
    #[error("the machine cannot be reached: {0}")]
    MachineUnreachable(String),

    /// The folder changed under the sync in a way that needs a new start. Try
    /// again at once.
    #[error("the sync was interrupted: {0}")]
    Interrupted(String),

    /// The machine knows nothing of the state that the caller has stored: the folder is a
    /// new one, or the daemon has lost its memory. Nothing was changed. Nobody should
    /// rely on the folder until a sync without that state has finished.
    #[error("the folder has to be filled again")]
    FolderIsFresh,

    /// The caller cancelled it.
    #[error("the sync was cancelled")]
    Cancelled,

    /// A sync with a higher epoch has started, or the folder is connected under
    /// a higher number. Leave it to them.
    #[error("somebody else syncs this folder")]
    Superseded,

    /// The machine cannot read or write the folder at the moment. Try again later.
    #[error("the folder cannot be used at the moment: {0}")]
    FolderUnavailable(String),

    /// The machine refuses this folder or its settings, for example because it is
    /// not empty (`notEmpty`). Somebody has to change something.
    #[error("the machine refuses the folder: {message}")]
    FolderRefused {
        reason: Option<PreconditionReason>,
        message: String,
    },

    /// The daemon of the machine cannot do this. It needs an update.
    #[error("the daemon of the machine cannot sync this folder: {0}")]
    Unsupported(String),

    #[error("the workspace does not exist any more")]
    WorkspaceGone,

    /// Too many files, or too deep. Nothing was changed on either side. Somebody has
    /// to remove something, or raise the limit.
    #[error("the folder exceeds its limit for {limit}: {value} is more than {max}")]
    LimitExceeded {
        limit: &'static str,
        value: u64,
        max: u64,
    },

    /// The blob store or the database failed. Try again later.
    #[error("the storage failed: {0}")]
    Storage(String),
}

impl From<BlobStoreError> for SyncFailure {
    fn from(error: BlobStoreError) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<VfsError> for SyncFailure {
    fn from(error: VfsError) -> Self {
        match error {
            VfsError::LimitExceeded { limit, value, max } => {
                Self::LimitExceeded { limit, value, max }
            }
            error => Self::Storage(error.to_string()),
        }
    }
}

impl From<VfsCatalogError> for SyncFailure {
    fn from(error: VfsCatalogError) -> Self {
        match error {
            VfsCatalogError::NotFound {
                kind: "workspace", ..
            } => Self::WorkspaceGone,
            error => Self::Storage(error.to_string()),
        }
    }
}

impl From<ClientError> for SyncFailure {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Protocol(error) => from_protocol(error),
            error @ (ClientError::VersionMismatch { .. } | ClientError::WrongPlane { .. }) => {
                Self::Unsupported(error.to_string())
            }
            error => Self::MachineUnreachable(error.to_string()),
        }
    }
}

fn from_protocol(error: ProtocolError) -> SyncFailure {
    let message = error.to_string();
    if let ErrorData::FailedPrecondition { reason } = &error.data {
        return match reason {
            PreconditionReason::FolderSuperseded => SyncFailure::Superseded,
            // The folder was replaced since the scan, or parts of a content met.
            PreconditionReason::FolderNotReady | PreconditionReason::DigestMismatch => {
                SyncFailure::Interrupted(message)
            }
            reason => SyncFailure::FolderRefused {
                reason: Some(*reason),
                message,
            },
        };
    }
    match error.kind() {
        ProtocolErrorKind::CapabilityUnavailable | ProtocolErrorKind::MethodNotFound => {
            SyncFailure::Unsupported(message)
        }
        ProtocolErrorKind::PermissionDenied
        | ProtocolErrorKind::InvalidParams
        | ProtocolErrorKind::AlreadyExists => SyncFailure::FolderRefused {
            reason: None,
            message,
        },
        // The daemon forgot the folder or the comparison in between.
        ProtocolErrorKind::NotFound | ProtocolErrorKind::Expired | ProtocolErrorKind::Aborted => {
            SyncFailure::Interrupted(message)
        }
        _ => SyncFailure::MachineUnreachable(message),
    }
}
