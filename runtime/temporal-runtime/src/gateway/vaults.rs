//! Credential vaults at the gateway: the views of the deployment vault
//! methods and their refusals. The methods that manage a vault's contents
//! run on the gateway API bound to the vault (`service::vault_contents`).

use api::{AgentApiError, VaultView};
use store_pg::PgStoreError;

pub(super) fn vault_view(record: store_pg::VaultRecord) -> VaultView {
    VaultView {
        vault_id: record.vault_id.to_string(),
        handle: record.handle,
        display_name: record.display_name,
        metadata: record.metadata,
        universes: record.universes,
        created_at_ms: u64::try_from(record.created_at_ms).unwrap_or(0),
        updated_at_ms: u64::try_from(record.updated_at_ms).unwrap_or(0),
    }
}

/// Whether a store error is about vaults and lists rather than universes.
pub(super) fn is_vault_store_error(error: &PgStoreError) -> bool {
    matches!(
        error,
        PgStoreError::InvalidVault { .. }
            | PgStoreError::VaultNotFound { .. }
            | PgStoreError::VaultHandleTaken { .. }
            | PgStoreError::VaultIdTaken { .. }
            | PgStoreError::VaultAttached { .. }
            | PgStoreError::VaultStillReferenced { .. }
            | PgStoreError::VaultNotShared { .. }
            | PgStoreError::TooManyVaults { .. }
            | PgStoreError::UniverseIdTaken { .. }
            | PgStoreError::UniverseNotFound { .. }
    )
}

/// Vault refusals keep their message, which names the vault and, for a vault
/// still in use, the records that use it.
pub(super) fn map_vault_store_error(error: PgStoreError) -> AgentApiError {
    match error {
        PgStoreError::VaultNotFound { .. } | PgStoreError::UniverseNotFound { .. } => {
            AgentApiError::not_found(error.to_string())
        }
        PgStoreError::VaultHandleTaken { .. }
        | PgStoreError::VaultIdTaken { .. }
        | PgStoreError::VaultAttached { .. }
        | PgStoreError::VaultStillReferenced { .. }
        | PgStoreError::UniverseIdTaken { .. }
        | PgStoreError::UniverseDeleted { .. } => AgentApiError::conflict(error.to_string()),
        PgStoreError::InvalidVault { .. }
        | PgStoreError::VaultNotShared { .. }
        | PgStoreError::TooManyVaults { .. } => AgentApiError::invalid_request(error.to_string()),
        other => super::deployment::map_store_error(other),
    }
}

#[cfg(test)]
mod tests {
    use api::{AccessScope, AgentApiErrorKind};
    use uuid::Uuid;

    use super::*;
    use crate::gateway::request_context::{RequestContext, with_request_context};

    #[test]
    fn vault_refusals_map_to_their_kinds_and_name_what_uses_a_vault() {
        let vault_id = Uuid::from_u128(10);
        let cases = [
            (
                PgStoreError::VaultNotFound {
                    vault: "team".to_owned(),
                },
                AgentApiErrorKind::NotFound,
            ),
            (
                PgStoreError::VaultHandleTaken {
                    handle: "team".to_owned(),
                },
                AgentApiErrorKind::Conflict,
            ),
            (
                PgStoreError::VaultAttached {
                    vault_id,
                    universes: 2,
                },
                AgentApiErrorKind::Conflict,
            ),
            (
                PgStoreError::VaultNotShared { vault_id },
                AgentApiErrorKind::InvalidRequest,
            ),
            (
                PgStoreError::TooManyVaults { max: 8 },
                AgentApiErrorKind::InvalidRequest,
            ),
            (
                PgStoreError::InvalidVault {
                    message: "bad handle".to_owned(),
                },
                AgentApiErrorKind::InvalidRequest,
            ),
        ];
        for (error, kind) in cases {
            assert!(is_vault_store_error(&error));
            assert_eq!(map_vault_store_error(error).kind, kind);
        }

        let still_used = map_vault_store_error(PgStoreError::VaultStillReferenced {
            vault_id,
            references: vec![
                "MCP server tracker".to_owned(),
                "environment e1 variable TOKEN".to_owned(),
            ],
        });
        assert_eq!(still_used.kind, AgentApiErrorKind::Conflict);
        assert!(
            still_used
                .message
                .contains("MCP server tracker, environment e1 variable TOKEN"),
            "{}",
            still_used.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shared_vault_methods_admit_only_requests_that_address_the_deployment() {
        let universe = RequestContext::local(AccessScope::Universe {
            universe_id: Uuid::from_u128(1),
        });
        let refused = with_request_context(universe, async {
            super::super::deployment::admit(api::METHOD_DEPLOYMENT_VAULTS_LIST)
        })
        .await
        .expect_err("a universe-scoped request does not reach a shared vault");
        assert_eq!(refused.kind, AgentApiErrorKind::Forbidden);

        let deployment = RequestContext::local(AccessScope::Deployment);
        with_request_context(deployment, async {
            super::super::deployment::admit(api::METHOD_DEPLOYMENT_VAULTS_LIST)
        })
        .await
        .expect("a deployment request reaches the shared vaults");
    }
}
