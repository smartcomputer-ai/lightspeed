mod guard;

use super::*;
use axum::{
    Router,
    body::Bytes,
    http::Uri,
    routing::{get, post},
};
use environment_protocol::application::issue_ticket;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{Error, Message};

const CREDENTIAL: &str = "test-provider-key";
const HOST: &str = "app.env.example";
const ORIGINAL: &str = "/.lightspeed/me?one=x%26y&one=z";

fn ticket_for(credential: &str, host: &str, time: u64) -> String {
    issue_ticket(credential, "universe", "environment", "target", host, time)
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

struct Routes(SocketAddr);

#[async_trait]
impl ApplicationRoutes for Routes {
    async fn destination(&self, route: ApplicationRoute) -> Result<SocketAddr, StatusCode> {
        assert_eq!(route.universe_id, "universe");
        assert_eq!(route.environment_id, "environment");
        assert_eq!(route.target_id, "target");
        if route.hostname != HOST {
            return Err(StatusCode::NOT_FOUND);
        }
        Ok(self.0)
    }
}

async fn start(guest: Router) -> String {
    let upstream = listener().await;
    let routes = Arc::new(Routes(upstream.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(upstream, guest).await.unwrap() });
    serve(routes).await
}

async fn serve(routes: Arc<dyn ApplicationRoutes>) -> String {
    let provider = listener().await;
    let url = format!("http://{}/application", provider.local_addr().unwrap());
    let app = router(CREDENTIAL.into(), Duration::from_secs(2), routes);
    tokio::spawn(async move { axum::serve(provider, app).await.unwrap() });
    url
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

#[tokio::test]
async fn requires_one_current_ticket_even_with_controller_bearer() {
    let client = client();
    let url = start(Router::new()).await;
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
}

#[tokio::test]
async fn requires_one_origin_form_path() {
    let url = start(Router::new()).await;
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
    let url = start(guest).await;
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
                ws.protocols(["guest-v1"])
                    .on_upgrade(|mut socket| async move {
                        let frame = socket.recv().await.unwrap().unwrap();
                        socket.send(frame).await.unwrap();
                    })
            },
        ),
    );
    let url = start(guest).await;
    let url = url.replacen("http", "ws", 1);
    let mut request = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {CREDENTIAL}").parse().unwrap(),
    );
    assert!(
        matches!(connect_async(request).await, Err(Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED)
    );
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().extend(forwarded());
    request
        .headers_mut()
        .insert(header::CONNECTION, "Upgrade, X-Internal".parse().unwrap());
    request
        .headers_mut()
        .insert(header::SEC_WEBSOCKET_PROTOCOL, "guest-v1".parse().unwrap());
    let (mut socket, handshake) = connect_async(request).await.unwrap();
    assert_eq!(
        handshake.headers()[header::SEC_WEBSOCKET_PROTOCOL],
        "guest-v1"
    );
    let frame = Message::Text("hello".into());
    socket.send(frame.clone()).await.unwrap();
    let received = tokio::time::timeout(Duration::from_secs(3), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(received, frame);
}

#[tokio::test]
async fn refuses_removed_routes_before_http_or_websocket_forwarding() {
    let url = start(Router::new().fallback(|| async { "unexpected" })).await;
    let mut headers = forwarded();
    headers.insert(
        TICKET,
        ticket_for(CREDENTIAL, "removed.example", now())
            .parse()
            .unwrap(),
    );
    let response = client()
        .get(&url)
        .headers(headers.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let mut request = url.replacen("http", "ws", 1).into_client_request().unwrap();
    request.headers_mut().extend(headers);
    assert!(
        matches!(connect_async(request).await, Err(Error::Http(response)) if response.status() == StatusCode::NOT_FOUND)
    );
}

#[tokio::test]
async fn refuses_invalid_upgrades_and_failed_guest_handshakes() {
    let url = start(Router::new().fallback(|| async { StatusCode::FORBIDDEN })).await;
    let response = client()
        .get(&url)
        .headers(forwarded())
        .header(header::UPGRADE, "h2c")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let mut request = url.replacen("http", "ws", 1).into_client_request().unwrap();
    request.headers_mut().extend(forwarded());
    assert!(
        matches!(connect_async(request).await, Err(Error::Http(response)) if response.status() == StatusCode::BAD_GATEWAY)
    );
}

#[tokio::test]
async fn rejects_malformed_connection_tokens_on_either_leg() {
    let url =
        start(Router::new().fallback(|| async { [(header::CONNECTION, "invalid token")] })).await;
    let client = client();
    let request = || client.get(&url).headers(forwarded());
    let invalid = request()
        .header(header::CONNECTION, "invalid token")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        request().send().await.unwrap().status(),
        StatusCode::BAD_GATEWAY
    );
}
