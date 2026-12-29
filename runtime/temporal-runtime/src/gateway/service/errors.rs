use super::*;

pub(super) fn is_not_found(error: &AgentApiError) -> bool {
    matches!(error.kind, AgentApiErrorKind::NotFound)
}

pub(super) fn map_blob_store_error(error: BlobStoreError) -> AgentApiError {
    match error {
        BlobStoreError::NotFound { blob_ref } => {
            AgentApiError::internal(format!("stored run input blob disappeared: {blob_ref}"))
        }
        BlobStoreError::Store { message } => AgentApiError::internal(message),
    }
}

pub(in crate::gateway) fn map_blob_read_error(error: BlobStoreError) -> AgentApiError {
    match error {
        BlobStoreError::NotFound { blob_ref } => {
            AgentApiError::not_found(format!("blob not found: {blob_ref}"))
        }
        BlobStoreError::Store { message } => AgentApiError::internal(message),
    }
}

pub(super) fn map_vfs_manifest_blob_error(error: BlobStoreError) -> AgentApiError {
    match error {
        BlobStoreError::NotFound { blob_ref } => AgentApiError::invalid_request(format!(
            "a file's content is a missing blob: {blob_ref}"
        )),
        BlobStoreError::Store { message } => AgentApiError::internal(message),
    }
}

pub(super) fn map_vfs_commit_error(error: vfs::VfsError) -> AgentApiError {
    match error {
        vfs::VfsError::BlobStore(error) => map_blob_store_error(error),
        error => AgentApiError::invalid_request(error.to_string()),
    }
}

pub(super) fn map_vfs_read_error(error: vfs::VfsError) -> AgentApiError {
    match error {
        vfs::VfsError::BlobStore(error) => map_blob_read_error(error),
        error => AgentApiError::invalid_request(error.to_string()),
    }
}

pub(super) fn map_vfs_catalog_error(error: VfsCatalogError) -> AgentApiError {
    match error {
        VfsCatalogError::AlreadyExists { kind, id } => {
            AgentApiError::conflict(format!("vfs catalog {kind} already exists: {id}"))
        }
        VfsCatalogError::NotFound { kind, id } => {
            AgentApiError::not_found(format!("vfs catalog {kind} not found: {id}"))
        }
        VfsCatalogError::RevisionConflict { .. } | VfsCatalogError::Connected { .. } => {
            AgentApiError::conflict(error.to_string())
        }
        VfsCatalogError::InvalidInput { message } => AgentApiError::invalid_request(message),
        VfsCatalogError::Store { message } => AgentApiError::internal(message),
    }
}

pub(super) fn map_input_blob_store_error(error: BlobStoreError) -> AgentApiError {
    match error {
        BlobStoreError::NotFound { blob_ref } => AgentApiError::invalid_request(format!(
            "session/runs/start input blob not found: {blob_ref}"
        )),
        // A store failure says nothing about the input and may heal on retry.
        BlobStoreError::Store { message } => AgentApiError::internal(message),
    }
}

pub(super) fn map_workflow_start_error(error: WorkflowStartError) -> AgentApiError {
    match error {
        WorkflowStartError::AlreadyStarted { .. } => {
            AgentApiError::conflict("agent session workflow already exists")
        }
        WorkflowStartError::PayloadConversion(error) => AgentApiError::internal(error.to_string()),
        WorkflowStartError::Rpc(status) => AgentApiError::internal(status.to_string()),
        _ => AgentApiError::internal(error.to_string()),
    }
}

pub(super) fn map_workflow_query_error(error: WorkflowQueryError) -> AgentApiError {
    match error {
        WorkflowQueryError::NotFound(_) => AgentApiError::not_found("agent workflow not found"),
        WorkflowQueryError::Rejected { status } => {
            AgentApiError::internal(format!("query rejected for workflow status {status:?}"))
        }
        WorkflowQueryError::PayloadConversion(error) => AgentApiError::internal(error.to_string()),
        WorkflowQueryError::Rpc(status) => AgentApiError::internal(status.to_string()),
        WorkflowQueryError::Other(error) => AgentApiError::internal(error.to_string()),
        _ => AgentApiError::internal(error.to_string()),
    }
}

pub(super) fn map_workflow_interaction_error(error: WorkflowInteractionError) -> AgentApiError {
    match error {
        WorkflowInteractionError::NotFound(_) => {
            AgentApiError::not_found("agent workflow not found")
        }
        WorkflowInteractionError::PayloadConversion(error) => {
            AgentApiError::internal(error.to_string())
        }
        WorkflowInteractionError::Rpc(status) => AgentApiError::internal(status.to_string()),
        WorkflowInteractionError::Other(error) => AgentApiError::internal(error.to_string()),
        _ => AgentApiError::internal(error.to_string()),
    }
}
