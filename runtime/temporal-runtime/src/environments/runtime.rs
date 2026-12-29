//! The machine of a session as its tools use it.

use std::sync::Arc;

use environments::EnvironmentRecord;
use tools::environment::{EnvironmentToolContext, process::ProcessExecutor};

use super::connections::ConnectionLease;

#[derive(Clone)]
pub struct RuntimeEnvironment {
    resource: EnvironmentRecord,
    tool_context: EnvironmentToolContext,
    /// Held for as long as the tools of this environment are in use.
    connection: Option<Arc<ConnectionLease>>,
}

impl RuntimeEnvironment {
    /// Wraps a negotiated tool context for one registry environment. The
    /// filesystem and process capabilities were already gated by the
    /// data-plane capability negotiation that produced `tool_context`; this
    /// only stamps the environment identity.
    pub fn from_resource(
        resource: EnvironmentRecord,
        tool_context: EnvironmentToolContext,
    ) -> Self {
        let environment_id = resource.environment_id.as_str().to_owned();
        let tool_context = tool_context.with_environment_id(environment_id);

        Self {
            resource,
            tool_context,
            connection: None,
        }
    }

    pub fn with_connection(mut self, connection: ConnectionLease) -> Self {
        self.connection = Some(Arc::new(connection));
        self
    }

    /// Start processes through another executor.
    pub(crate) fn wrap_process(
        &mut self,
        wrap: impl FnOnce(Arc<dyn ProcessExecutor>) -> Arc<dyn ProcessExecutor>,
    ) {
        let process = self.tool_context.process.take();
        self.tool_context.process = process.map(wrap);
    }

    pub fn environment_id(&self) -> &str {
        self.resource.environment_id.as_str()
    }

    pub fn resource(&self) -> &EnvironmentRecord {
        &self.resource
    }

    pub fn tool_context(&self) -> &EnvironmentToolContext {
        &self.tool_context
    }
}

/// Why a call cannot use the session's machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentBlocker {
    /// The environment exists but cannot serve calls yet (provisioning,
    /// waking, booting, or a registered daemon reconnecting); the call must
    /// wait rather than fail.
    NotReady {
        environment_id: String,
        reason: environments::EnvironmentWaitReason,
    },
    /// The environment cannot serve calls (failed, closed, or not allowed); the
    /// call fails with this message.
    Unavailable { message: String },
    /// Nothing answered, which a later attempt may change.
    Unreachable { message: String },
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use environment_protocol::ids::ProviderTargetId;
    use environments::{
        EnvironmentProviderId, EnvironmentProvisionRequestId, EnvironmentSource, EnvironmentState,
        EnvironmentTemplateId, ProvisionedSource,
    };
    use harness::storage::InMemoryBlobStore;
    use tools::fs::{FsPath, FsToolContext, InMemoryFileSystem};

    use super::*;

    fn resource() -> EnvironmentRecord {
        EnvironmentRecord {
            environment_id: harness::EnvironmentId::new("environment-a"),
            request_id: Some(EnvironmentProvisionRequestId::new("request-a")),
            source: EnvironmentSource::Provisioned(ProvisionedSource {
                provider_id: EnvironmentProviderId::new("provider-a"),
                template_id: EnvironmentTemplateId::new("template-a"),
                idle: None,
                provider_target_id: Some(ProviderTargetId::new("target-a").unwrap()),
                observed: None,
                public_endpoint: None,
                ingress_access: None,
                next_attempt_at_ms: None,
                attempts: 0,
            }),
            display_name: None,
            metadata: BTreeMap::from([("fsRoot".to_owned(), "/sandbox".to_owned())]),
            state: EnvironmentState::Open,
            state_message: None,
            close_reason: None,
            state_changed_at_ms: 1,
            daemon_build: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            closed_at_ms: None,
        }
    }

    #[test]
    fn environment_keeps_negotiated_filesystem_context() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let fs = FsToolContext::new(Arc::new(InMemoryFileSystem::full_access()), blobs.clone())
            .with_cwd(FsPath::new("/sandbox/project").expect("cwd"));
        let context = EnvironmentToolContext::new(None, blobs).with_filesystem(fs);

        let environment = RuntimeEnvironment::from_resource(resource(), context);
        let filesystem = environment
            .tool_context()
            .filesystem
            .as_ref()
            .expect("filesystem context survives runtime wrapping");
        assert_eq!(
            filesystem.fs_cwd,
            Some(FsPath::new("/sandbox/project").expect("cwd"))
        );
        assert_eq!(
            environment.tool_context().environment_id.as_deref(),
            Some("environment-a")
        );
    }

    #[test]
    fn environment_without_negotiated_filesystem_stays_without_one() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let context = EnvironmentToolContext::new(None, blobs);

        let environment = RuntimeEnvironment::from_resource(resource(), context);
        assert!(environment.tool_context().filesystem.is_none());
    }
}
