//! A Pod IP can be recycled during a handshake. Check the owner, Pod UID
//! and address again before any client data may reach the socket.

use std::net::SocketAddr;

use environment_protocol::{control::target::TargetRef, routes::DataRouteRefusal};
use environment_provider::{
    data::{DIAL_ATTEMPT, HOLD_POLL},
    relay::{GuestSocket, dial_guest},
};

#[async_trait::async_trait]
pub(crate) trait RouteLookup: Send + Sync {
    async fn lookup(&self, target: TargetRef) -> Result<SocketAddr, DataRouteRefusal>;
    async fn verify(&self, target: TargetRef, address: SocketAddr) -> Result<(), DataRouteRefusal>;
}

pub(crate) async fn dial(
    routes: &dyn RouteLookup,
    target: TargetRef,
) -> Result<GuestSocket, DataRouteRefusal> {
    loop {
        let address = routes.lookup(target.clone()).await?;
        if let Ok(Ok(guest)) = tokio::time::timeout(DIAL_ATTEMPT, dial_guest(address)).await {
            // The envd handshake carries no client credentials. Confirm the
            // connected Pod live, then recheck for a close during the GET.
            routes.verify(target.clone(), address).await?;
            if routes.lookup(target.clone()).await? == address {
                return Ok(guest);
            }
        }
        tokio::time::sleep(HOLD_POLL).await;
    }
}
