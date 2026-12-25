//! Deployment-only application routing for the Platform gateway.

use std::{sync::Arc, time::SystemTime};

use axum::{
    Json,
    extract::{FromRequest, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use environment_protocol::application::{hostname_label, issue_ticket};
use environments::IngressAccess;
use serde::{Deserialize, Serialize};
use store_pg::ApplicationRouteTarget;
use url::Url;

use super::{ApiAdmission, GatewayState, authentication};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    origin: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Route {
    universe_id: String,
    environment_id: String,
    access: IngressAccess,
    endpoint: String,
    ticket: String,
}

fn authenticate(admission: ApiAdmission<'_>, headers: &HeaderMap) -> Result<(), StatusCode> {
    let ApiAdmission::Token { tokens } = admission else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    authentication::resolve_caller(tokens, headers)
        .map(|_| ())
        .map_err(|_| StatusCode::UNAUTHORIZED)
}

pub(super) async fn resolve(
    State(state): State<Arc<GatewayState>>,
    request: Request,
) -> Result<Response, StatusCode> {
    authenticate(state.api_admission(), request.headers())?;
    let Json(lookup) = Json::<Lookup>::from_request(request, &state)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let hostname = application_hostname(&lookup.origin).ok_or(StatusCode::BAD_REQUEST)?;
    let target = state
        .deployment_store()
        .application_route_target(&lookup.origin)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let route = route_for(target, &hostname, now.as_secs())?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(route)).into_response())
}

fn application_hostname(origin: &str) -> Option<String> {
    let url = Url::parse(origin).ok()?;
    if url.scheme() != "https" || url.origin().ascii_serialization() != origin {
        return None;
    }
    Some(url.domain()?.to_owned())
}

fn route_for(
    target: ApplicationRouteTarget,
    hostname: &str,
    now: u64,
) -> Result<Route, StatusCode> {
    let universe_id = target.universe_id.to_string();
    let environment_id = target.environment_id.as_str();
    let label = hostname_label(
        &universe_id,
        environment_id,
        target.access == IngressAccess::Universe,
    );
    if hostname.split_once('.').map(|(first, _)| first) != Some(label.as_str()) {
        return Err(StatusCode::NOT_FOUND);
    }

    // Only the registered data listener selects the destination. Its WebSocket
    // path is independent of the fixed HTTP application endpoint.
    let mut endpoint =
        Url::parse(target.data_route_base.as_str()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let scheme = if target.data_route_base.is_secure() {
        "https"
    } else {
        "http"
    };
    endpoint
        .set_scheme(scheme)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    endpoint.set_path("/application");
    let ticket = issue_ticket(
        target.credential.expose(),
        &universe_id,
        environment_id,
        target.target_id.as_str(),
        hostname,
        now,
    );
    Ok(Route {
        universe_id,
        environment_id: environment_id.to_owned(),
        access: target.access,
        endpoint: endpoint.into(),
        ticket,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeTokens;
    use environment_protocol::{
        application::verify_ticket, ids::ProviderTargetId, routes::DataRouteBase,
    };
    use uuid::Uuid;

    #[test]
    fn only_a_deployment_token_admits_application_lookups() {
        let token = "test-runtime-token-with-32-characters";
        let tokens = RuntimeTokens::from_configuration(
            [("LIGHTSPEED_API_TOKEN".into(), token.into())],
            |_| unreachable!(),
        )
        .unwrap();
        let mut headers = HeaderMap::new();
        assert_eq!(
            authenticate(ApiAdmission::Token { tokens: &tokens }, &headers),
            Err(StatusCode::UNAUTHORIZED)
        );
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(
            authenticate(ApiAdmission::Token { tokens: &tokens }, &headers),
            Ok(())
        );
        assert_eq!(
            authenticate(
                ApiAdmission::Local {
                    universe_id: Uuid::nil()
                },
                &headers
            ),
            Err(StatusCode::UNAUTHORIZED)
        );
        headers.append(header::AUTHORIZATION, "Bearer other".parse().unwrap());
        assert_eq!(
            authenticate(ApiAdmission::Token { tokens: &tokens }, &headers),
            Err(StatusCode::UNAUTHORIZED)
        );
    }

    #[test]
    fn lookup_accepts_only_an_exact_https_origin() {
        assert_eq!(
            application_hostname("https://app.example:8443").as_deref(),
            Some("app.example")
        );
        for origin in [
            "http://app.example",
            "https://app.example/",
            "https://app.example/app",
            "https://app.example?query",
            "https://app.example#fragment",
            "https://user@app.example",
            "https://app.example/..",
            "https://app.example:443",
            "https://127.0.0.1",
        ] {
            assert_eq!(application_hostname(origin), None, "{origin}");
        }
        assert!(
            serde_json::from_value::<Lookup>(serde_json::json!({
                "origin": "https://app.example", "endpoint": "https://other.example"
            }))
            .is_err()
        );
    }

    #[test]
    fn ticket_binds_the_isolated_hostname_and_registered_target() {
        for (access, base, expected) in [
            (
                IngressAccess::Universe,
                "wss://relay.example:8443/data/routes",
                "https://relay.example:8443/application",
            ),
            (
                IngressAccess::Public,
                "ws://agent.example/routes",
                "http://agent.example/application",
            ),
        ] {
            let target = || ApplicationRouteTarget {
                universe_id: Uuid::nil(),
                environment_id: environments::EnvironmentId::new("env_1"),
                target_id: ProviderTargetId::new("target_1").unwrap(),
                access,
                data_route_base: DataRouteBase::new(base).unwrap(),
                credential: "test-provider-secret".into(),
            };
            let universe = Uuid::nil().to_string();
            let name = |isolated| {
                format!(
                    "{}.apps.example",
                    hostname_label(&universe, "env_1", isolated)
                )
            };
            let isolated = access == IngressAccess::Universe;
            assert!(matches!(
                route_for(target(), &name(!isolated), 100),
                Err(StatusCode::NOT_FOUND)
            ));
            let hostname = name(isolated);
            let route = route_for(target(), &hostname, 100).unwrap();
            assert_eq!(route.endpoint, expected);
            assert_eq!(route.access, access);
            let claims = verify_ticket("test-provider-secret", &route.ticket, 129).unwrap();
            assert_eq!(claims.universe_id, universe);
            assert_eq!(claims.environment_id, "env_1");
            assert_eq!(claims.target_id, "target_1");
            assert_eq!(claims.hostname, hostname);
            assert!(verify_ticket("test-provider-secret", &route.ticket, 130).is_none());
        }
    }
}
