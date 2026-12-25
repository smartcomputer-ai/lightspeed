//! Publication belongs to the target, independent of Pod replacements. The
//! annotation is a record of what was enabled, never a source of addresses.
use std::{net::SocketAddr, sync::Arc};

use axum::http::StatusCode;
use environment_protocol::{
    application::{ApplicationRoute, hostname_label},
    control::{
        ingress::IngressOrigin,
        target::{IngressObservation, TargetObservation, TargetOwner, TargetPhase, TargetRef},
    },
    error::{Capability, PreconditionReason, ProtocolError},
    ids::{EnvironmentId, ProviderTargetId, UniverseId},
    routes::PublicUrl,
};
use environment_provider::application::{ApplicationRoutes, ConnectionGuard};
use kube::{ResourceExt, api::Patch};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Environment, Kubernetes, PodRoute, name, unavailable};

const ANNOTATION: &str = "environments.lightspeed.ai/application";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Publication {
    uid: String,
    port: u16,
    pub(super) ingress: IngressObservation,
}

impl Kubernetes {
    fn approved(&self, cr: &Environment, origin: IngressOrigin) -> Option<Publication> {
        let mut endpoint = self.application.as_ref()?.origin.clone();
        let snapshot = &cr.spec.template;
        let port = snapshot.application_port?;
        // Never grant a new port to an old snapshot, or keep using a port
        // that the operator has since removed from the live catalog.
        if !self
            .templates
            .iter()
            .any(|t| t.template_id == snapshot.template_id && t.application_port == Some(port))
        {
            return None;
        }
        let label = hostname_label(
            &cr.spec.universe_id,
            &cr.spec.environment_id,
            origin == IngressOrigin::Isolated,
        );
        let host = format!("{label}.{}", endpoint.domain()?);
        endpoint.set_host(Some(&host)).ok()?;
        Some(Publication {
            uid: cr.uid()?,
            port,
            ingress: IngressObservation {
                ingress_origin: origin,
                endpoint: PublicUrl::new(endpoint.origin().ascii_serialization()).ok()?,
            },
        })
    }

    pub(super) fn publication(&self, cr: &Environment) -> Option<Publication> {
        if cr.metadata.deletion_timestamp.is_some()
            || cr.status.as_ref().is_some_and(|s| s.failure.is_some())
        {
            return None;
        }
        let stored: Publication = serde_json::from_str(cr.annotations().get(ANNOTATION)?).ok()?;
        let expected = self.approved(cr, stored.ingress.ingress_origin)?;
        (stored == expected).then_some(expected)
    }

    pub(super) async fn change_publication(
        &self,
        target: TargetRef,
        origin: Option<IngressOrigin>,
    ) -> Result<TargetObservation, ProtocolError> {
        if self.application.is_none() {
            return Err(ProtocolError::capability_unavailable(
                Capability::Ingress,
                "application publishing is disabled",
            ));
        }
        let key = name(&target.owner);
        let _guard = self.lock(&key).lock().await;
        let mut cr = self
            .lookup(&target.owner, target.target_id.as_ref())
            .await?
            .ok_or_else(|| ProtocolError::not_found("target not found"))?;
        if cr.metadata.deletion_timestamp.is_some() {
            self.cache.invalidate(&key);
            return Ok(self.inspect(target.owner, cr).await?.0);
        }
        let desired =
            if let Some(origin) = origin {
                let publication = self.approved(&cr, origin).ok_or_else(|| {
                    ProtocolError::failed_precondition(
                        PreconditionReason::IngressUnsupported,
                        "template has no approved application port",
                    )
                })?;
                let (obs, _) = self.inspect_workload(target.owner.clone(), &cr).await?;
                if obs.phase != TargetPhase::Active {
                    return Err(ProtocolError::failed_precondition(
                        PreconditionReason::TargetNotActive,
                        "application target is not active",
                    ));
                }
                Some(serde_json::to_string(&publication).map_err(|_| {
                    ProtocolError::internal("cannot serialize application publication")
                })?)
            } else {
                None
            };
        // Removal does not require the old template, approval or a reachable Pod.
        if cr.annotations().get(ANNOTATION) != desired.as_ref() {
            let version = cr
                .resource_version()
                .ok_or_else(|| ProtocolError::internal("missing target resource version"))?;
            let uid = cr
                .uid()
                .ok_or_else(|| ProtocolError::internal("missing target UID"))?;
            let patch = Patch::Merge(json!({
                "metadata": {
                    "uid": uid,
                    "resourceVersion": version,
                    "annotations": {(ANNOTATION): desired},
                }
            }));
            cr = self
                .environments
                .patch(&key, &Default::default(), &patch)
                .await
                .map_err(unavailable)?;
            if cr.annotations().get(ANNOTATION) != desired.as_ref() {
                self.cache.invalidate(&key);
                return Err(ProtocolError::unavailable(
                    "publication update was not applied",
                ));
            }
        }
        // Fence the previous origin before any subsequent await, including
        // when a repeated revoke finds that the write already succeeded.
        self.cache.observe_local(&cr);
        Ok(self.inspect(target.owner, cr).await?.0)
    }

    pub(super) fn application_port(&self, cr: &Environment, hostname: &str) -> Option<u16> {
        let publication = self.publication(cr)?;
        let url = url::Url::parse(publication.ingress.endpoint.as_str()).ok()?;
        (url.domain() == Some(hostname)).then_some(publication.port)
    }

    fn application_route(&self, route: &ApplicationRoute) -> Result<PodRoute, StatusCode> {
        let denied = StatusCode::NOT_FOUND;
        let owner = TargetOwner {
            universe_id: UniverseId::new(route.universe_id.as_str()).map_err(|_| denied)?,
            environment_id: EnvironmentId::new(route.environment_id.as_str())
                .map_err(|_| denied)?,
        };
        let id = ProviderTargetId::new(route.target_id.as_str()).map_err(|_| denied)?;
        self.cached_route(owner, id, Some(&route.hostname))
            .map_err(|refusal| {
                if refusal.is_retryable() {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    denied
                }
            })
    }
}

// Keep only the Pod client and expected identity in the shared HTTP pool.
// Publication authorization is evaluated independently for every request.
struct Guard {
    pods: kube::Api<k8s_openapi::api::core::v1::Pod>,
    expected: PodRoute,
    checks: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl ConnectionGuard for Guard {
    fn identity(&self) -> &str {
        &self.expected.uid
    }

    async fn verify(&self) -> Result<(), StatusCode> {
        // Cold HTTP bursts must not crowd out envd or reconciliation.
        let _permit = self
            .checks
            .acquire()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        self.expected
            .verify(&self.pods)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }
}

#[async_trait::async_trait]
impl ApplicationRoutes for Kubernetes {
    async fn destination(&self, route: ApplicationRoute) -> Result<SocketAddr, StatusCode> {
        Ok(self.application_route(&route)?.address)
    }

    fn connection_guard(
        &self,
        route: &ApplicationRoute,
        address: SocketAddr,
    ) -> Result<Option<Arc<dyn ConnectionGuard>>, StatusCode> {
        let expected = self.application_route(route)?;
        if expected.address != address {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(Some(Arc::new(Guard {
            pods: self.pods.clone(),
            expected,
            checks: self
                .application
                .as_ref()
                .ok_or(StatusCode::NOT_FOUND)?
                .checks
                .clone(),
        })))
    }
}
