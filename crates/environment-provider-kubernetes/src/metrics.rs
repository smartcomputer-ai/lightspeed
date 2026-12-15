//! Count logical API requests at the client boundary, including watch setup
//! but not individual events. Never use names, namespaces or URIs as labels.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use axum::http::{Method, Request};
use kube::{
    Client, Config,
    client::{Body, ClientBuilder},
};
use tower::util::MapRequestLayer;

static GET: AtomicU64 = AtomicU64::new(0);
static LIST: AtomicU64 = AtomicU64::new(0);
static WATCH: AtomicU64 = AtomicU64::new(0);
static WRITE: AtomicU64 = AtomicU64::new(0);

fn counter(request: &Request<Body>) -> &'static AtomicU64 {
    match request.extensions().get::<&'static str>().copied() {
        Some("watch" | "watch_metadata") => &WATCH,
        Some("list" | "list_metadata") => &LIST,
        _ if request.method() == Method::GET => &GET,
        _ => &WRITE,
    }
}

pub fn client(config: Config) -> kube::Result<Client> {
    Ok(ClientBuilder::try_from(config)?
        .with_layer(&MapRequestLayer::new(|request| {
            counter(&request).fetch_add(1, Relaxed);
            request
        }))
        .build())
}

pub(crate) fn requests() -> String {
    use std::fmt::Write;
    let mut output =
        String::from("# TYPE lightspeed_provider_kubernetes_api_requests_total counter\n");
    for (verb, value) in [
        ("get", &GET),
        ("list", &LIST),
        ("watch", &WATCH),
        ("write", &WRITE),
    ] {
        writeln!(
            output,
            "lightspeed_provider_kubernetes_api_requests_total{{verb=\"{verb}\"}} {}",
            value.load(Relaxed)
        )
        .unwrap();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode};
    use k8s_openapi::api::core::v1::Pod;
    use kube::Api;

    #[tokio::test]
    async fn client_counts_kube_operations_without_resource_labels() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(|| async { StatusCode::FORBIDDEN });
            axum::serve(listener, app).await.unwrap();
        });
        let config = Config::new(format!("http://{addr}").parse().unwrap());
        let pods = Api::<Pod>::namespaced(client(config).unwrap(), "test-namespace");
        let _ = pods.get("test-pod").await;
        let _ = pods.list(&Default::default()).await;
        let _ = pods.watch(&Default::default(), "0").await;
        let _ = pods.delete("test-pod", &Default::default()).await;
        let text = requests();
        for verb in ["get", "list", "watch", "write"] {
            assert!(text.contains(&format!("{{verb=\"{verb}\"}} 1\n")), "{text}");
        }
        assert!(!text.contains("test-"));
        server.abort();
    }
}
