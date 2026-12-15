use std::{
    collections::HashMap,
    error::Error,
    fmt,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use reqwest::Client;

use super::ConnectionGuard;

const MAX_CLIENTS: usize = 128;

type Pools = HashMap<(String, SocketAddr), (Instant, Client)>;

#[derive(Default)]
pub(super) struct Clients(Mutex<Pools>);

impl Clients {
    pub(super) fn client(
        &self,
        address: SocketAddr,
        timeout: Duration,
        guard: Option<Arc<dyn ConnectionGuard>>,
    ) -> Result<Client, StatusCode> {
        let builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout);
        let Some(guard) = guard else {
            // No stable identity: never pool across requests.
            return builder.build().map_err(|_| StatusCode::BAD_GATEWAY);
        };
        let key = (guard.identity().to_owned(), address);
        let mut clients = self.0.lock().unwrap();
        if let Some((used, client)) = clients.get_mut(&key) {
            *used = Instant::now();
            return Ok(client.clone());
        }
        // Verify every new socket, including reconnects inside an existing pool.
        let client = builder
            .pool_max_idle_per_host(16)
            .pool_idle_timeout(Duration::from_secs(30))
            .connector_layer(tower::ServiceBuilder::new().and_then(move |connection| {
                let guard = guard.clone();
                async move {
                    guard.verify().await.map_err(Rejected)?;
                    Ok(connection)
                }
            }))
            .build()
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if clients.len() >= MAX_CLIENTS
            && let Some(oldest) = clients
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| key.clone())
        {
            clients.remove(&oldest);
        }
        clients.insert(key, (Instant::now(), client.clone()));
        Ok(client)
    }
}

#[derive(Debug)]
struct Rejected(StatusCode);

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("guest connection rejected")
    }
}

impl Error for Rejected {}

pub(super) fn status(error: reqwest::Error) -> StatusCode {
    let mut cause = error.source();
    while let Some(err) = cause {
        if let Some(rejected) = err.downcast_ref::<Rejected>() {
            return rejected.0;
        }
        cause = err.source();
    }
    StatusCode::BAD_GATEWAY
}
