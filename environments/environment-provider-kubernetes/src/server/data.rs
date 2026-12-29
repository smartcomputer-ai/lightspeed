//! Resolve each dial and recheck the guest against a fresh watch snapshot.

use std::{sync::Arc, time::Duration};

use axum::Router;
use environment_protocol::{
    control::target::{TargetOwner, TargetRef},
    ids::ProviderTargetId,
    limits::MIN_INTERMEDIARY_IDLE_MS,
    routes::DataRouteRefusal,
};
use environment_provider::{
    Auth,
    data::{self, Connection, DialRefusal, Dialer},
};

use crate::relay::RouteLookup;

struct Routes(Arc<dyn RouteLookup>);

pub(super) fn router(routes: Arc<dyn RouteLookup>, auth: Auth) -> Router {
    data::router(
        auth,
        Duration::from_millis(MIN_INTERMEDIARY_IDLE_MS),
        Routes(routes),
    )
}

#[async_trait::async_trait]
impl Dialer for Routes {
    type Hold = ();

    async fn dial(
        &self,
        owner: TargetOwner,
        id: ProviderTargetId,
    ) -> Result<Connection<()>, DialRefusal> {
        let target = TargetRef {
            owner,
            target_id: Some(id),
        };
        let guest =
            tokio::time::timeout(data::MAX_HOLD, crate::relay::dial(self.0.as_ref(), target))
                .await
                .map_err(|_| DataRouteRefusal::Booting {})??;
        // Pods are not powered down, and a closing one ends its daemon, which
        // closes the connection.
        Ok(Connection::new(guest, ()))
    }
}
