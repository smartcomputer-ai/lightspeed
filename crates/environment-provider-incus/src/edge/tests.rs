use super::*;
use crate::{
    config::IngressConfig,
    server::{
        serve_on,
        tests::{CREDENTIAL, FakeBackend, config_with},
    },
};
use axum::{
    Router,
    body::Bytes,
    http::Uri,
    routing::{get, post},
};
use environment_protocol::application::issue_ticket;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{Error, Message};

const HOST: &str = "app.env.example";
const ORIGINAL: &str = "/.lightspeed/me?one=x%26y&one=z";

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
    let request = || client.get(&url).bearer_auth(CREDENTIAL).header(PATH, "/");
    for invalid in [
        request(),
        request().header(TICKET, CREDENTIAL),
        request().header(TICKET, ticket_for("another", HOST, now())),
        request().header(TICKET, ticket_for(CREDENTIAL, HOST, now() - 31)),
        request().header(TICKET, ticket()).header(TICKET, ticket()),
    ] {
        assert_eq!(
            invalid.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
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
async fn requires_one_origin_form_path() {
    let (url, _) = start(Some(CREDENTIAL), Router::new()).await;
    let client = client();
    let request = || client.get(&url).header(TICKET, ticket());
    for path in [
        "//other/path",
        "http://other/path",
        "*",
        "/a#b",
        "/a b",
        "/\\other",
        "other:80",
    ] {
        assert_eq!(
            request().header(PATH, path).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    for invalid in [request(), request().header(PATH, "/").header(PATH, "/two")] {
        assert_eq!(
            invalid.send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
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

fn guest_headers(headers: &HeaderMap, uri: &Uri) {
    assert_eq!(uri, ORIGINAL);
    assert_eq!(headers["x-forwarded-host"], HOST);
    assert_eq!(headers["x-lightspeed-identity"], "opaque");
    assert_eq!(headers[header::AUTHORIZATION], "Bearer guest");
    assert_eq!(headers[header::COOKIE], "app=yes");
    for name in [
        TICKET,
        PATH,
        "x_lightspeed_route",
        "x-internal",
        "proxy-authorization",
    ] {
        assert!(!headers.contains_key(name));
    }
}

fn forwarded() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        (PATH, ORIGINAL),
        ("x-forwarded-host", HOST),
        ("x-lightspeed-identity", "opaque"),
        ("authorization", "Bearer guest"),
        ("cookie", "app=yes"),
        ("x_lightspeed_route", "alias"),
        ("x-internal", "hop"),
        ("proxy-authorization", "private"),
    ] {
        headers.insert(name, value.parse().unwrap());
    }
    headers.insert(TICKET, ticket().parse().unwrap());
    headers
}

#[tokio::test]
async fn streams_http_preserving_guest_headers_and_redirects() {
    let guest = Router::new().route(
        "/.lightspeed/me",
        post(|headers: HeaderMap, uri: Uri, body: Body| async move {
            guest_headers(&headers, &uri);
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            for (name, value) in [
                ("location", "/elsewhere"),
                ("set-cookie", "a=1"),
                ("set-cookie", "b=2"),
                ("connection", "X-Internal"),
                ("x-internal", "hop"),
                (TICKET, "secret"),
                (PATH, "secret"),
            ] {
                response.headers_mut().append(name, value.parse().unwrap());
            }
            response
        }),
    );
    let (url, _) = start(Some(CREDENTIAL), guest).await;
    let chunks = futures_util::stream::iter(
        (0..40).map(|i| Ok::<_, std::io::Error>(Bytes::from(vec![i; 65536]))),
    );
    let response = client()
        .post(url)
        .headers(forwarded())
        .header(header::CONNECTION, "X-Internal")
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    let headers = response.headers();
    assert_eq!(headers[header::LOCATION], "/elsewhere");
    assert_eq!(headers.get_all(header::SET_COOKIE).iter().count(), 2);
    for name in ["x-internal", TICKET, PATH] {
        assert!(!headers.contains_key(name));
    }
    let body = response.bytes().await.unwrap();
    assert_eq!(body.len(), 40 * 65536);
    assert_eq!(body.last(), Some(&39));
}

#[tokio::test]
async fn websocket_checks_ticket_before_upgrade_and_relays_guest_headers() {
    let guest = Router::new().route(
        "/.lightspeed/me",
        get(
            |headers: HeaderMap, uri: Uri, ws: WebSocketUpgrade| async move {
                guest_headers(&headers, &uri);
                ws.on_upgrade(|mut socket| async move {
                    let frame = socket.recv().await.unwrap().unwrap();
                    socket.send(frame).await.unwrap();
                })
            },
        ),
    );
    let (url, _) = start(Some(CREDENTIAL), guest).await;
    let url = url.replacen("http", "ws", 1);
    let mut request = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {CREDENTIAL}").parse().unwrap(),
    );
    assert!(
        matches!(connect_async(request).await,Err(Error::Http(response)) if response.status()==StatusCode::UNAUTHORIZED)
    );
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().extend(forwarded());
    request
        .headers_mut()
        .insert(header::CONNECTION, "Upgrade, X-Internal".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let frame = Message::Text("hello".into());
    socket.send(frame.clone()).await.unwrap();
    let received = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(received, frame);
}
