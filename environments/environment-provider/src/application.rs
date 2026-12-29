//! Internal application relay. The gateway supplies a short-lived target
//! ticket independently of any Authorization header intended for the guest.

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    extract::{State, WebSocketUpgrade, ws::rejection::WebSocketUpgradeRejection},
    http::{HeaderMap, Method, StatusCode, header, uri::PathAndQuery},
    response::{IntoResponse, Response},
};
pub use environment_protocol::application::ApplicationRoute;
use environment_protocol::{application::verify_ticket, limits::MIN_INTERMEDIARY_IDLE_MS};
use tokio_tungstenite::{
    MaybeTlsStream, client_async, connect_async, tungstenite::client::IntoClientRequest as _,
};
use tokio_util::sync::CancellationToken;

use crate::relay;

mod clients;
mod headers;

use clients::Clients;

/// Validates the guest after TCP connect, before any application bytes are sent.
/// Guards for the same identity and address must be interchangeable.
#[async_trait]
pub trait ConnectionGuard: Send + Sync {
    fn identity(&self) -> &str;
    async fn verify(&self) -> Result<(), StatusCode>;
}

/// Resolve every ticket against the current owner, target, hostname and enabled port.
#[async_trait]
pub trait ApplicationRoutes: Send + Sync {
    async fn destination(&self, route: ApplicationRoute) -> Result<SocketAddr, StatusCode>;

    fn connection_guard(
        &self,
        _route: &ApplicationRoute,
        _address: SocketAddr,
    ) -> Result<Option<Arc<dyn ConnectionGuard>>, StatusCode> {
        Ok(None)
    }
}

struct StateData {
    clients: Clients,
    credential: String,
    dial_timeout: Duration,
    routes: Arc<dyn ApplicationRoutes>,
}

/// Mount the gateway relay separately from the controller bearer authentication.
pub fn router(
    credential: String,
    dial_timeout: Duration,
    routes: Arc<dyn ApplicationRoutes>,
) -> axum::Router {
    axum::Router::new()
        .route("/application", axum::routing::any(application))
        .with_state(Arc::new(StateData {
            clients: Clients::default(),
            credential,
            dial_timeout,
            routes,
        }))
}

async fn application(
    State(state): State<Arc<StateData>>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    Relay {
        credential: &state.credential,
        dial_timeout: state.dial_timeout,
        idle: Duration::from_millis(MIN_INTERMEDIARY_IDLE_MS),
        routes: state.routes.as_ref(),
    }
    .forward_with(&state.clients, upgrade, method, headers, body)
    .await
}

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

fn route(credential: &str, headers: &HeaderMap) -> Option<ApplicationRoute> {
    let ticket = single(headers, TICKET)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    verify_ticket(credential, ticket, now)
}

/// Borrow an existing provider state when the provider owns the HTTP handler.
pub struct Relay<'a> {
    pub credential: &'a str,
    pub dial_timeout: Duration,
    pub idle: Duration,
    pub routes: &'a dyn ApplicationRoutes,
}

impl Relay<'_> {
    pub async fn forward(
        &self,
        upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
        method: Method,
        headers: HeaderMap,
        body: Body,
    ) -> Result<Response, StatusCode> {
        self.forward_with(&Clients::default(), upgrade, method, headers, body)
            .await
    }

    async fn forward_with(
        &self,
        clients: &Clients,
        upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
        method: Method,
        headers: HeaderMap,
        body: Body,
    ) -> Result<Response, StatusCode> {
        let route = route(self.credential, &headers).ok_or(StatusCode::UNAUTHORIZED)?;
        let path = guest_path(&headers).ok_or(StatusCode::BAD_REQUEST)?;
        let address = self.routes.destination(route.clone()).await?;
        let guard = self.routes.connection_guard(&route, address)?;
        let timeout = self.dial_timeout;
        let idle = self.idle;
        let mut clean = headers::relay_headers(&headers)?;
        if let Ok(mut upgrade) = upgrade {
            let mut request = format!("ws://{address}{path}")
                .into_client_request()
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            clean.remove(header::CONTENT_LENGTH);
            request.headers_mut().extend(clean);
            let (guest, handshake) = tokio::time::timeout(timeout, async {
                if let Some(guard) = guard {
                    let stream = tokio::net::TcpStream::connect(address)
                        .await
                        .map_err(|_| StatusCode::BAD_GATEWAY)?;
                    guard.verify().await?;
                    client_async(request, MaybeTlsStream::Plain(stream)).await
                } else {
                    connect_async(request).await
                }
                .map_err(|_| StatusCode::BAD_GATEWAY)
            })
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)??;
            if let Some(protocol) = handshake.headers().get(header::SEC_WEBSOCKET_PROTOCOL) {
                upgrade.set_selected_protocol(protocol.clone());
            }
            return Ok(upgrade
                .on_upgrade(move |socket| {
                    relay::proxy(idle, socket, guest, CancellationToken::new())
                })
                .into_response());
        }
        if method == Method::CONNECT || headers.contains_key(header::UPGRADE) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let client = clients.client(address, timeout, guard)?;
        let upstream = client
            .request(method, format!("http://{address}{path}"))
            .headers(clean)
            .body(reqwest::Body::wrap_stream(body.into_data_stream()))
            .send()
            .await
            .map_err(clients::status)?;
        let status = upstream.status();
        let response_headers =
            headers::relay_headers(upstream.headers()).map_err(|_| StatusCode::BAD_GATEWAY)?;
        let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
        *response.status_mut() = status;
        *response.headers_mut() = response_headers;
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
