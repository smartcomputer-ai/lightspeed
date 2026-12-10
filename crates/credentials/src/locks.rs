//! Per-credential token renewal serialization.
//!
//! Renewal (OAuth refresh, on-demand minting) must be single-flight per
//! credential: with refresh-token rotation, a double refresh is destructive
//! because several authorization servers treat refresh-token reuse as theft
//! and revoke the whole grant chain. Adapters implement [`CredentialRefreshLock`];
//! `store-pg` uses a Postgres advisory lock so the guarantee holds across
//! processes. The broker acquires the lock around every renewal.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{CredentialId, CredentialRegistryError};

/// Held for the duration of a refresh; dropping it releases the lock.
pub struct CredentialLockGuard {
    _guard: Box<dyn std::any::Any + Send>,
}

impl CredentialLockGuard {
    pub fn new(guard: impl std::any::Any + Send) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

#[async_trait]
pub trait CredentialRefreshLock: Send + Sync {
    /// Acquire the exclusive refresh lock for `credential_id`, waiting until any
    /// concurrent holder releases it.
    async fn lock_credential(
        &self,
        credential_id: &CredentialId,
    ) -> Result<CredentialLockGuard, CredentialRegistryError>;
}

/// Process-local lock manager for tests and the in-memory stores. Production
/// deployments with multiple workers need a store-backed lock instead.
#[derive(Default)]
pub struct InMemoryCredentialLocks {
    locks: Mutex<BTreeMap<CredentialId, Arc<tokio::sync::Mutex<()>>>>,
}

impl InMemoryCredentialLocks {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CredentialRefreshLock for InMemoryCredentialLocks {
    async fn lock_credential(
        &self,
        credential_id: &CredentialId,
    ) -> Result<CredentialLockGuard, CredentialRegistryError> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .map_err(|_| CredentialRegistryError::Store {
                    message: "credential lock table poisoned".to_owned(),
                })?;
            locks.entry(credential_id.clone()).or_default().clone()
        };
        let guard = lock.lock_owned().await;
        Ok(CredentialLockGuard::new(guard))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_memory_locks_serialize_same_credential() {
        let locks = Arc::new(InMemoryCredentialLocks::new());
        let credential_id = CredentialId::new("cred_1");

        let guard = locks
            .lock_credential(&credential_id)
            .await
            .expect("first lock");

        let locks_clone = locks.clone();
        let credential_clone = credential_id.clone();
        let contender = tokio::spawn(async move {
            locks_clone
                .lock_credential(&credential_clone)
                .await
                .map(|_| ())
        });
        // The contender cannot finish while the guard is held.
        tokio::task::yield_now().await;
        assert!(!contender.is_finished());

        drop(guard);
        contender
            .await
            .expect("join contender")
            .expect("second lock");
    }

    #[tokio::test]
    async fn in_memory_locks_do_not_block_distinct_credentials() {
        let locks = InMemoryCredentialLocks::new();

        let _first = locks
            .lock_credential(&CredentialId::new("cred_1"))
            .await
            .expect("first credential lock");
        let _second = locks
            .lock_credential(&CredentialId::new("cred_2"))
            .await
            .expect("second credential lock");
    }
}
