//! How activities reach an environment: its use gate, and which failures of a call
//! are worth another attempt.

use environment_client::ClientError;
use environment_protocol::error::ProtocolErrorKind;
use environments::{EnvironmentId, EnvironmentRecord};
use temporalio_common::error::ApplicationFailure;
use temporalio_sdk::activities::ActivityError;

use super::{common::activity_error, state::EnvironmentActivityDeps};

/// The environment through the single use gate before a call dials it:
/// the activity retries a wait (provisioning, or a daemon reconnecting) and
/// fails for good on an environment that is closing, closed, failed or away.
pub(super) async fn usable_instance(
    deps: &EnvironmentActivityDeps,
    environment_id: &EnvironmentId,
) -> Result<EnvironmentRecord, ActivityError> {
    use crate::environments::resolver::{EnvironmentResolveError, EnvironmentResolver};

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(activity_error)?
        .as_millis();
    EnvironmentResolver::new(deps.environments.clone())
        .resolve_for_connection(environment_id, i64::try_from(now_ms).unwrap_or(i64::MAX))
        .await
        .map_err(|error| match error {
            EnvironmentResolveError::NotReady { .. }
            | EnvironmentResolveError::Unreachable { .. }
            | EnvironmentResolveError::Store(environments::EnvironmentRegistryError::Store {
                ..
            }) => activity_error(error),
            other => ActivityError::application(
                ApplicationFailure::builder(anyhow::anyhow!("{other}"))
                    .type_name(temporal_workflow::ENVIRONMENT_GONE_ERROR_TYPE.to_owned())
                    .non_retryable(true)
                    .build(),
            ),
        })
}

/// Retry what may pass on a later attempt (transport trouble, busy or
/// unavailable daemons, server defects); refusals of the request itself,
/// such as `invalidParams` or `failedPrecondition {folderNotReady}`, and
/// version or plane mismatches fail the activity for good.
pub(super) fn client_activity_error(error: ClientError) -> ActivityError {
    client_activity_error_with(error, "")
}

/// [`client_activity_error`] with `note` after its message.
pub(super) fn client_activity_error_with(error: ClientError, note: &str) -> ActivityError {
    let transient = is_transient(&error);
    let error = if note.is_empty() {
        anyhow::Error::new(error)
    } else {
        anyhow::anyhow!("{error}{note}")
    };
    if transient {
        activity_error(error)
    } else {
        non_retryable_activity_error(error)
    }
}

fn is_transient(error: &ClientError) -> bool {
    error.is_retryable()
        || matches!(
            error,
            ClientError::Decode(_) | ClientError::InvalidMessage(_)
        )
        || error.protocol_kind() == Some(ProtocolErrorKind::Internal)
}

fn non_retryable_activity_error(error: impl Into<anyhow::Error>) -> ActivityError {
    ActivityError::application(ApplicationFailure::non_retryable(error.into()))
}
