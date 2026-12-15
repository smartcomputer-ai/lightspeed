use super::*;
use crate::{
    config::IngressConfig,
    server::{
        serve_on,
        tests::{CREDENTIAL, FakeBackend, config_with},
    },
};
use axum::Router;
use environment_protocol::application::issue_ticket;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpListener;

const TICKET: &str = "x-lightspeed-route";
const PATH: &str = "x-lightspeed-path";
const HOST: &str = "app.env.example";

fn ticket_for(credential: &str, host: &str, time: u64) -> String {
    let target = crate::ingress::tests::target();
    issue_ticket(
        credential,
        target.universe().as_str(),
        target.owner.environment_id.as_str(),
        target.name(),
        host,
        time,
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn ticket() -> String {
    ticket_for(CREDENTIAL, HOST, now())
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

async fn start(credential: Option<&str>, guest: Router) -> (String, FakeBackend) {
    let backend = FakeBackend::default();
    let mut target = crate::ingress::tests::target();
    let guest_listener = listener().await;
    target.ipv4_address = Some("127.0.0.1".into());
    target.ingress_port = Some(guest_listener.local_addr().unwrap().port());
    target.ingress_hostname = Some(HOST.into());
    backend
        .instances
        .lock()
        .unwrap()
        .insert(target.name().into(), target);
    tokio::spawn(async move { axum::serve(guest_listener, guest).await.unwrap() });
    let mut config = config_with(19091, credential);
    Arc::get_mut(&mut config.0).unwrap().ingress = Some(IngressConfig {
        public_base_url: "https://env.example".into(),
    });
    let provider = listener().await;
    let url = format!("http://{}/application", provider.local_addr().unwrap());
    tokio::spawn(serve_on(provider, config, backend.clone()));
    (url, backend)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[tokio::test]
async fn requires_ticket_even_with_controller_bearer_or_without_configured_credential() {
    let client = client();
    let (url, _) = start(Some(CREDENTIAL), Router::new()).await;
    let response = client
        .get(&url)
        .bearer_auth(CREDENTIAL)
        .header(PATH, "/")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    for path in ["/control", "/routes/u/e/t"] {
        let response = client
            .get(url.replace("/application", path))
            .header(TICKET, ticket())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let (url, _) = start(None, Router::new()).await;
    let response = client
        .get(url)
        .header(TICKET, ticket())
        .header(PATH, "/")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn verifies_live_target_and_hostname_for_each_request() {
    let (url, backend) = start(
        Some(CREDENTIAL),
        Router::new().fallback(|| async { "ready" }),
    )
    .await;
    let target = crate::ingress::tests::target();
    let client = client();
    let get = |value| {
        client
            .get(&url)
            .header(PATH, "/")
            .header(TICKET, value)
            .send()
    };
    for invalid in [
        ticket_for(CREDENTIAL, "other.env.example", now()),
        issue_ticket(
            CREDENTIAL,
            "other",
            "environment-a",
            target.name(),
            HOST,
            now(),
        ),
        issue_ticket(
            CREDENTIAL,
            "universe-a",
            "other",
            target.name(),
            HOST,
            now(),
        ),
        issue_ticket(
            CREDENTIAL,
            "universe-a",
            "environment-a",
            "other",
            HOST,
            now(),
        ),
    ] {
        assert_eq!(get(invalid).await.unwrap().status(), StatusCode::NOT_FOUND);
    }
    let issued = ticket();
    assert_eq!(
        get(issued.clone()).await.unwrap().text().await.unwrap(),
        "ready"
    );
    backend.update(&target.owner, |t| t.status = InstanceStatus::Stopped);
    assert_eq!(
        get(issued.clone()).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    backend.update(&target.owner, |t| {
        t.status = InstanceStatus::Running;
        t.ingress_hostname = None;
    });
    assert_eq!(get(issued).await.unwrap().status(), StatusCode::NOT_FOUND);
}
