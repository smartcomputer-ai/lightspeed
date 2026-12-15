//! Shared transport for environment providers. Controller and data routers
//! can be mounted independently of each other and of the application relay.

pub mod application;
pub mod controller;
pub mod data;
pub mod relay;

use axum::{
    Router,
    extract::{Request, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::IntoResponse,
};
use environment_protocol::limits::MAX_MESSAGE_BYTES;
use sha2::{Digest, Sha256};

/// Explicitly select whether the provider requires a bearer credential.
#[derive(Clone, Copy)]
pub struct Auth(Option<[u8; 32]>);

impl Auth {
    pub fn bearer(credential: &str) -> Self {
        Self(Some(Sha256::digest(credential.as_bytes()).into()))
    }

    pub fn unauthenticated() -> Self {
        Self(None)
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.0 else { return true };
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|token| {
                let presented = Sha256::digest(token.as_bytes());
                expected
                    .iter()
                    .zip(presented.iter())
                    .fold(0u8, |difference, (left, right)| difference | (left ^ right))
                    == 0
            })
    }

    // Authenticate before WebSocket extraction, only on the provider routes.
    fn protect(self, router: Router) -> Router {
        router.route_layer(middleware::from_fn(
            move |request: Request, next: Next| async move {
                if self.authorized(request.headers()) {
                    next.run(request).await
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        [(header::WWW_AUTHENTICATE, "Bearer")],
                    )
                        .into_response()
                }
            },
        ))
    }
}

fn with_limits(upgrade: WebSocketUpgrade) -> WebSocketUpgrade {
    upgrade
        .max_message_size(MAX_MESSAGE_BYTES as usize)
        .max_frame_size(MAX_MESSAGE_BYTES as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    const CREDENTIAL: &str = "0123456789abcdef0123456789abcdef";
    #[test]
    fn only_the_exact_bearer_credential_is_authorized() {
        let auth = Auth::bearer(CREDENTIAL);
        let mut headers = HeaderMap::new();
        assert!(!auth.authorized(&headers));
        headers.insert(header::AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!auth.authorized(&headers));
        headers.insert(header::AUTHORIZATION, CREDENTIAL.parse().unwrap());
        assert!(!auth.authorized(&headers));
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {CREDENTIAL}").parse().unwrap(),
        );
        assert!(auth.authorized(&headers));
    }

    #[test]
    fn without_a_credential_every_request_is_authorized() {
        let auth = Auth::unauthenticated();
        let mut headers = HeaderMap::new();
        assert!(auth.authorized(&headers));
        headers.insert(header::AUTHORIZATION, "Bearer anything".parse().unwrap());
        assert!(auth.authorized(&headers));
    }
}
