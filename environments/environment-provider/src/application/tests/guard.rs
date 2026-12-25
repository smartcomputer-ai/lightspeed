use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use super::*;

struct Guard {
    uid: &'static str,
    checks: AtomicUsize,
    denied: bool,
}

impl Guard {
    fn new(uid: &'static str, denied: bool) -> Arc<Self> {
        Arc::new(Self {
            uid,
            denied,
            checks: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ConnectionGuard for Guard {
    fn identity(&self) -> &str {
        self.uid
    }

    async fn verify(&self) -> Result<(), StatusCode> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if self.denied {
            Err(StatusCode::FORBIDDEN)
        } else {
            Ok(())
        }
    }
}

struct Guarded {
    address: SocketAddr,
    current: Mutex<Arc<Guard>>,
}

#[async_trait]
impl ApplicationRoutes for Guarded {
    async fn destination(&self, _: ApplicationRoute) -> Result<SocketAddr, StatusCode> {
        Ok(self.address)
    }

    fn connection_guard(
        &self,
        route: &ApplicationRoute,
        address: SocketAddr,
    ) -> Result<Option<Arc<dyn ConnectionGuard>>, StatusCode> {
        assert_eq!(route.hostname, HOST);
        assert_eq!(address, self.address);
        Ok(Some(self.current.lock().unwrap().clone()))
    }
}

#[tokio::test]
async fn rejected_tcp_connections_receive_no_http_or_websocket_bytes() {
    let guest = listener().await;
    let guard = Guard::new("gone", true);
    let url = serve(Arc::new(Guarded {
        address: guest.local_addr().unwrap(),
        current: Mutex::new(guard.clone()),
    }))
    .await;
    for ws in [false, true] {
        let attempt = async {
            if ws {
                let mut request = url.replacen("http", "ws", 1).into_client_request().unwrap();
                request.headers_mut().extend(forwarded());
                assert!(
                    matches!(connect_async(request).await, Err(Error::Http(response)) if response.status() == StatusCode::FORBIDDEN)
                );
            } else {
                let response = client()
                    .post(&url)
                    .headers(forwarded())
                    .body("private")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
        };
        let inspect = async {
            let (socket, _) = guest.accept().await.unwrap();
            assert_eq!(socket.peek(&mut [0; 1]).await.unwrap(), 0);
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(attempt, inspect);
        })
        .await
        .unwrap();
    }
    assert_eq!(guard.checks.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn http_keepalive_is_scoped_to_identity_and_rechecks_new_sockets() {
    let guest = listener().await;
    let first = Guard::new("first", false);
    let routes = Arc::new(Guarded {
        address: guest.local_addr().unwrap(),
        current: Mutex::new(first.clone()),
    });
    let upstream = Router::new().fallback(|headers: HeaderMap| async move {
        if headers.contains_key("x-close") {
            [(header::CONNECTION, "close")].into_response()
        } else {
            "ok".into_response()
        }
    });
    tokio::spawn(async move { axum::serve(guest, upstream).await.unwrap() });
    let url = serve(routes.clone()).await;
    let client = client();
    let request = || client.get(&url).headers(forwarded());
    for _ in 0..2 {
        assert_eq!(request().send().await.unwrap().text().await.unwrap(), "ok");
    }
    assert_eq!(first.checks.load(Ordering::SeqCst), 1);

    // A replacement at the same address must not inherit the open socket.
    let second = Guard::new("second", false);
    *routes.current.lock().unwrap() = second.clone();
    assert_eq!(
        request()
            .header("x-close", "yes")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(second.checks.load(Ordering::SeqCst), 1);
    assert_eq!(request().send().await.unwrap().text().await.unwrap(), "ok");
    assert_eq!(second.checks.load(Ordering::SeqCst), 2);
}
