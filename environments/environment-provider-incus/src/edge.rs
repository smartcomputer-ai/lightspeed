//! Incus application destination lookup for the shared gateway relay.

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    extract::{State, WebSocketUpgrade, ws::rejection::WebSocketUpgradeRejection},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use environment_protocol::{
    control::target::TargetOwner,
    ids::{EnvironmentId, UniverseId},
};
use environment_provider::application::{ApplicationRoute, ApplicationRoutes, Relay};

use crate::{IncusBackend, incus::InstanceStatus, policy, server::App};

#[async_trait]
impl<B: IncusBackend> ApplicationRoutes for App<B> {
    async fn destination(&self, route: ApplicationRoute) -> Result<SocketAddr, StatusCode> {
        let missing = StatusCode::NOT_FOUND;
        let owner = TargetOwner {
            universe_id: UniverseId::new(route.universe_id).map_err(|_| missing)?,
            environment_id: EnvironmentId::new(route.environment_id).map_err(|_| missing)?,
        };
        if self.config.ingress.is_none() || policy::instance_name(&owner) != route.target_id {
            return Err(missing);
        }
        // A ticket cannot keep a removed or reassigned ingress alive.
        let target = self
            .backend
            .get_owned(&owner.universe_id, &route.target_id)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
            .ok_or(missing)?;
        if target.owner != owner
            || target.name() != route.target_id
            || target.invalid_ingress
            || target.ingress_hostname.as_deref() != Some(route.hostname.as_str())
            || target.status != InstanceStatus::Running
        {
            return Err(missing);
        }
        let ip = target
            .ipv4_address
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .ok_or(missing)?;
        let port = target.ingress_port.filter(|p| *p != 0).ok_or(missing)?;
        Ok(SocketAddrV4::new(ip, port).into())
    }
}

pub(crate) async fn application<B: IncusBackend>(
    State(app): State<App<B>>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let credential = app
        .config
        .credential
        .as_ref()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Relay {
        credential: credential.expose(),
        dial_timeout: Duration::from_secs(app.config.dial_timeout_seconds),
        idle: Duration::from_secs(app.config.relay_idle_seconds),
        routes: &app,
    }
    .forward(upgrade, method, headers, body)
    .await
}

#[cfg(test)]
mod tests;
