//! Internal application relay. The gateway supplies a short-lived target
//! ticket independently of any Authorization header intended for the guest.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::{State, WebSocketUpgrade, ws::rejection::WebSocketUpgradeRejection},
    http::{HeaderMap, Method, StatusCode, header, uri::PathAndQuery},
    response::{IntoResponse, Response},
};
use environment_protocol::{
    application::{ApplicationRoute, verify_ticket},
    control::target::TargetOwner,
    ids::{EnvironmentId, UniverseId},
};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

use crate::{IncusBackend, incus::InstanceStatus, policy, relay, server::App};

mod headers;

const TICKET: &str = "x-lightspeed-route";
const PATH: &str = "x-lightspeed-path";

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn guest_path(headers: &HeaderMap) -> Option<&str> {
    let path = single(headers, PATH)?;
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(['\\', '#'])
        || !path.bytes().all(|b| b.is_ascii_graphic())
        || path.parse::<PathAndQuery>().is_err()
    {
        return None;
    }
    Some(path)
}

fn route<B>(app: &App<B>, headers: &HeaderMap) -> Option<ApplicationRoute> {
    let credential = app.config.credential.as_ref()?;
    let ticket = single(headers, TICKET)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    verify_ticket(credential.expose(), ticket, now)
}

async fn destination<B: IncusBackend>(
    app: &App<B>,
    route: ApplicationRoute,
) -> Result<SocketAddrV4, StatusCode> {
    let missing = StatusCode::NOT_FOUND;
    let owner = TargetOwner {
        universe_id: UniverseId::new(route.universe_id).map_err(|_| missing)?,
        environment_id: EnvironmentId::new(route.environment_id).map_err(|_| missing)?,
    };
    if app.config.ingress.is_none() || policy::instance_name(&owner) != route.target_id {
        return Err(missing);
    }
    // A ticket cannot keep a removed or reassigned ingress alive.
    let target = app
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
    Ok(SocketAddrV4::new(ip, port))
}

pub(crate) async fn application<B: IncusBackend>(
    State(app): State<App<B>>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let route = route(&app, &headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let path = guest_path(&headers).ok_or(StatusCode::BAD_REQUEST)?;
    let address = destination(&app, route).await?;
    let timeout = Duration::from_secs(app.config.dial_timeout_seconds);
    let mut clean = headers::relay_headers(&headers)?;
    if let Ok(mut upgrade) = upgrade {
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        clean.remove(header::CONTENT_LENGTH);
        request.headers_mut().extend(clean);
        let (guest, handshake) = tokio::time::timeout(timeout, connect_async(request))
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if let Some(protocol) = handshake.headers().get(header::SEC_WEBSOCKET_PROTOCOL) {
            upgrade.set_selected_protocol(protocol.clone());
        }
        return Ok(upgrade
            .on_upgrade(move |socket| relay::proxy(app.config, socket, guest))
            .into_response());
    }
    if method == Method::CONNECT || headers.contains_key(header::UPGRADE) {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Never reuse a connection after an address is reassigned to another VM.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout)
        .build()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let upstream = client
        .request(method, format!("http://{address}{path}"))
        .headers(clean)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let status = upstream.status();
    let response_headers =
        headers::relay_headers(upstream.headers()).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    Ok(response)
}

#[cfg(test)]
mod tests;
