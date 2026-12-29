use environment_protocol::{
    control::{
        ingress::{EnsureIngressParams, RemoveIngressParams},
        network::SetTargetNetworkParams,
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, TargetObservation, TargetRef,
        },
        template::{ListTemplatesParams, ListTemplatesResponse},
    },
    error::{Capability, ProtocolError},
    routes::DataRouteRefusal,
};
#[async_trait::async_trait]
pub trait Backend: Send + Sync + 'static {
    fn metrics(&self) -> String {
        String::new()
    }

    fn ingress_enabled(&self) -> bool {
        false
    }

    /// Whether the network of a machine can be restricted.
    fn network_enforced(&self) -> bool {
        false
    }

    async fn set_network(
        &self,
        _params: SetTargetNetworkParams,
    ) -> Result<TargetObservation, ProtocolError> {
        Err(ProtocolError::capability_unavailable(
            Capability::Network,
            "nobody has confirmed that this cluster enforces network policies",
        ))
    }

    fn application_router(&self) -> axum::Router {
        axum::Router::new()
    }

    async fn ensure_ingress(
        &self,
        _params: EnsureIngressParams,
    ) -> Result<TargetObservation, ProtocolError> {
        Err(ProtocolError::capability_unavailable(
            Capability::Ingress,
            "application publishing is disabled",
        ))
    }

    async fn remove_ingress(
        &self,
        _params: RemoveIngressParams,
    ) -> Result<TargetObservation, ProtocolError> {
        Err(ProtocolError::capability_unavailable(
            Capability::Ingress,
            "application publishing is disabled",
        ))
    }

    async fn ready(&self) -> bool;
    async fn list(
        &self,
        params: ListTemplatesParams,
    ) -> Result<ListTemplatesResponse, ProtocolError>;
    async fn create(&self, params: CreateTargetParams) -> Result<TargetObservation, ProtocolError>;
    async fn get(&self, params: GetTargetParams) -> Result<TargetObservation, ProtocolError>;
    async fn close(&self, params: CloseTargetParams) -> Result<TargetObservation, ProtocolError>;
    async fn route(&self, target: TargetRef) -> Result<std::net::SocketAddr, DataRouteRefusal>;
    async fn verify_route(
        &self,
        target: TargetRef,
        address: std::net::SocketAddr,
    ) -> Result<(), DataRouteRefusal> {
        if self.route(target).await? == address {
            Ok(())
        } else {
            Err(DataRouteRefusal::Booting {})
        }
    }
}
mod backend;
mod cache;
pub mod config;
pub mod metrics;
mod names;
mod network;
mod persistent;
mod pod;
mod policy;
mod relay;
pub mod resource;
pub mod server;
pub use backend::Kubernetes;
pub use names::Resolver;
mod reconcile;

#[cfg(test)]
mod tests;
