//! Short-lived, provider-scoped authorization for a single application route.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DOMAIN: &[u8] = b"lightspeed/application-ticket/v1\0";
const LIFETIME_SECONDS: u64 = 30;

/// The provider must match every field against the currently enabled route.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplicationRoute {
    pub universe_id: String,
    pub environment_id: String,
    pub target_id: String,
    pub hostname: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Ticket {
    issued_at: u64,
    route: ApplicationRoute,
}

fn signature(credential: &str, payload: &str) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(credential.as_bytes()).expect("HMAC accepts any key length");
    mac.update(DOMAIN);
    mac.update(payload.as_bytes());
    mac
}

/// Issue a bearer ticket valid for 30 seconds from the given Unix time.
pub fn issue_ticket(
    credential: &str,
    universe_id: &str,
    environment_id: &str,
    target_id: &str,
    hostname: &str,
    now_seconds: u64,
) -> String {
    let ticket = Ticket {
        issued_at: now_seconds,
        route: ApplicationRoute {
            universe_id: universe_id.into(),
            environment_id: environment_id.into(),
            target_id: target_id.into(),
            hostname: hostname.into(),
        },
    };
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&ticket).expect("serializable ticket"));
    let tag = signature(credential, &payload).finalize().into_bytes();
    format!("{payload}.{}", URL_SAFE_NO_PAD.encode(tag))
}

/// Authenticate before decoding the route. Reject future and expired tickets.
pub fn verify_ticket(credential: &str, ticket: &str, now_seconds: u64) -> Option<ApplicationRoute> {
    let (payload, tag) = ticket.split_once('.')?;
    if credential.is_empty() || tag.len() != 43 {
        return None;
    }
    let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
    signature(credential, payload).verify_slice(&tag).ok()?;
    let ticket: Ticket = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (now_seconds.checked_sub(ticket.issued_at)? < LIFETIME_SECONDS).then_some(ticket.route)
}

/// Preserve the original Incus public label. Isolated routes need a distinct
/// origin because public applications may have installed service workers.
pub fn hostname_label(universe_id: &str, environment_id: &str, isolated: bool) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ingress");
    for part in [universe_id, environment_id] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let label = crate::bytes::encode_hex(&hash.finalize()[..10]);
    if isolated {
        format!("u-{label}")
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_binds_the_route_and_exact_lifetime() {
        let ticket = issue_ticket("key", "u", "e", "target.1", "app.example", 100);
        for now in [100, 129] {
            assert_eq!(
                verify_ticket("key", &ticket, now),
                Some(ApplicationRoute {
                    universe_id: "u".into(),
                    environment_id: "e".into(),
                    target_id: "target.1".into(),
                    hostname: "app.example".into(),
                })
            );
        }
        for now in [99, 130, u64::MAX] {
            assert_eq!(verify_ticket("key", &ticket, now), None);
        }
    }

    #[test]
    fn rejects_forgery_and_malformed_tickets() {
        let ticket = issue_ticket("key", "u", "e", "target", "app.example", 100);
        assert!(verify_ticket("other", &ticket, 100).is_none());
        let (payload, tag) = ticket.split_once('.').unwrap();
        let other = issue_ticket("key", "u", "e", "target", "other.example", 100);
        let forged = format!("{}.{tag}", other.split_once('.').unwrap().0);
        let mut mac = Hmac::<Sha256>::new_from_slice(b"key").unwrap();
        mac.update(payload.as_bytes());
        let unscoped = format!(
            "{payload}.{}",
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        );
        for invalid in ["", ".", payload, &forged, &unscoped, &format!("{ticket}.")] {
            assert!(verify_ticket("key", invalid, 100).is_none());
        }
    }

    #[test]
    fn labels_preserve_public_origins_and_separate_isolated_routes() {
        assert_eq!(
            hostname_label("universe-a", "environment-a", false),
            "fe3b0f7f859e0de2654e"
        );
        assert_eq!(
            hostname_label("universe-a", "environment-a", true),
            "u-fe3b0f7f859e0de2654e"
        );
        assert_ne!(
            hostname_label("ab", "c", false),
            hostname_label("a", "bc", false)
        );
    }
}
