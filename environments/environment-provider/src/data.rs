//! A data route upgrades only after the provider has verified ownership
//! and connected to envd. No controller connection or registry is required.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::{Path, State, WebSocketUpgrade},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use environment_protocol::{
    control::target::TargetOwner,
    ids::{EnvironmentId, ProviderTargetId, UniverseId},
    limits::{MAX_DATA_ROUTE_HOLD_MS, MIN_INTERMEDIARY_IDLE_MS, RETRY_AFTER_MAX_SECS},
    routes::DataRouteRefusal,
};

use tokio_util::sync::CancellationToken;

use crate::{Auth, relay};

pub const MAX_HOLD: Duration = Duration::from_millis(MAX_DATA_ROUTE_HOLD_MS);
pub const DIAL_ATTEMPT: Duration = Duration::from_secs(1);
pub const HOLD_POLL: Duration = Duration::from_millis(250);
const RETRY_AFTER_SECS: u64 = 2;
const _: () = assert!(RETRY_AFTER_SECS >= 1 && RETRY_AFTER_SECS <= RETRY_AFTER_MAX_SECS);

pub enum DialRefusal {
    Refused(DataRouteRefusal),
    Backend,
}

impl From<DataRouteRefusal> for DialRefusal {
    fn from(value: DataRouteRefusal) -> Self {
        Self::Refused(value)
    }
}

pub struct Connection<G> {
    pub guest: relay::GuestSocket,
    /// Any provider-specific lease, kept until both sockets have closed.
    pub hold: G,
    /// Cancelled when the provider ends the connection, such as before it
    /// powers the target down.
    pub end: CancellationToken,
}

impl<G> Connection<G> {
    /// A connection that lasts as long as its sockets.
    pub fn new(guest: relay::GuestSocket, hold: G) -> Self {
        Self {
            guest,
            hold,
            end: CancellationToken::new(),
        }
    }
}

#[async_trait]
pub trait Dialer: Send + Sync + 'static {
    type Hold: Send + 'static;
    /// Resolve and connect within MAX_HOLD, returning a typed refusal on timeout.
    async fn dial(
        &self,
        owner: TargetOwner,
        id: ProviderTargetId,
    ) -> Result<Connection<Self::Hold>, DialRefusal>;
}

pub fn router<D: Dialer>(auth: Auth, idle: Duration, dialer: D) -> Router {
    auth.protect(
        Router::new()
            .route(
                "/routes/{universe}/{environment}/{target}",
                get(upgrade::<D>),
            )
            .with_state((
                idle.max(Duration::from_millis(MIN_INTERMEDIARY_IDLE_MS)),
                Arc::new(dialer),
            )),
    )
}

async fn upgrade<D: Dialer>(
    State((idle, dialer)): State<(Duration, Arc<D>)>,
    Path((universe, environment, target_id)): Path<(String, String, String)>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let owner = match (UniverseId::new(universe), EnvironmentId::new(environment)) {
        (Ok(universe_id), Ok(environment_id)) => TargetOwner {
            universe_id,
            environment_id,
        },
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Ok(id) = ProviderTargetId::new(target_id) else {
        return refuse(DataRouteRefusal::Gone {});
    };
    match dialer.dial(owner, id).await {
        Ok(Connection { guest, hold, end }) => {
            crate::with_limits(upgrade).on_upgrade(move |socket| async move {
                let _hold = hold;
                relay::proxy(idle, socket, guest, end).await;
            })
        }
        Err(DialRefusal::Refused(refusal)) => refuse(refusal),
        Err(DialRefusal::Backend) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

fn refuse(refusal: DataRouteRefusal) -> Response {
    let status = StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let retryable = refusal.is_retryable();
    let mut response = (status, Json(refusal)).into_response();
    if retryable {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(RETRY_AFTER_SECS));
    }
    response
}
