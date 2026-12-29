//! Kubernetes adapters for the independent controller, data and application routers.

use std::{sync::Arc, time::Duration};

use axum::{Router, extract::State, http::StatusCode, routing::get};
use environment_protocol::{
    control::{
        handshake::ControllerCapabilities,
        ingress::{EnsureIngressParams, RemoveIngressParams},
        network::SetTargetNetworkParams,
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, TargetRef, TargetResponse,
        },
        template::{ListTemplatesParams, ListTemplatesResponse},
    },
    error::ProtocolError,
    handshake::ImplementationInfo,
    routes::DataRouteRefusal,
};
use environment_provider::{Auth, controller::Controller};

use crate::Backend;

mod data;

#[async_trait::async_trait]
impl<B: Backend> crate::relay::RouteLookup for B {
    async fn lookup(&self, target: TargetRef) -> Result<std::net::SocketAddr, DataRouteRefusal> {
        self.route(target).await
    }

    async fn verify(
        &self,
        target: TargetRef,
        address: std::net::SocketAddr,
    ) -> Result<(), DataRouteRefusal> {
        self.verify_route(target, address).await
    }
}

pub(crate) struct KubernetesController(pub(crate) Arc<dyn Backend>);

#[async_trait::async_trait]
impl Controller for KubernetesController {
    fn capabilities(&self) -> ControllerCapabilities {
        ControllerCapabilities {
            power: false,
            ingress: self.0.ingress_enabled(),
            network: self.0.network_enforced(),
        }
    }

    async fn list_templates(
        &self,
        params: ListTemplatesParams,
    ) -> Result<ListTemplatesResponse, ProtocolError> {
        self.0.list(params).await
    }

    async fn create_target(
        &self,
        params: CreateTargetParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Ok(TargetResponse {
            target: self.0.create(params).await?,
        })
    }

    async fn get_target(&self, params: GetTargetParams) -> Result<TargetResponse, ProtocolError> {
        Ok(TargetResponse {
            target: self.0.get(params).await?,
        })
    }

    async fn close_target(
        &self,
        params: CloseTargetParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Ok(TargetResponse {
            target: self.0.close(params).await?,
        })
    }

    async fn set_target_network(
        &self,
        params: SetTargetNetworkParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Ok(TargetResponse {
            target: self.0.set_network(params).await?,
        })
    }

    async fn ensure_ingress(
        &self,
        params: EnsureIngressParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Ok(TargetResponse {
            target: self.0.ensure_ingress(params).await?,
        })
    }

    async fn remove_ingress(
        &self,
        params: RemoveIngressParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Ok(TargetResponse {
            target: self.0.remove_ingress(params).await?,
        })
    }
}

pub async fn serve_on(
    listener: tokio::net::TcpListener,
    credential: String,
    backend: impl Backend,
) -> anyhow::Result<()> {
    anyhow::ensure!(!credential.is_empty(), "a provider credential is required");
    let auth = Auth::bearer(&credential);
    let backend = Arc::new(backend);
    let server_info = ImplementationInfo::new("lightspeed-provider-kubernetes")?
        .with_version(release_info::ENVIRONMENTS.version)?
        .with_git_sha(release_info::GIT_SHA)?
        .with_target(release_info::TARGET)?;
    let router = Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(readiness))
        .route("/metrics", get(metrics))
        .with_state(backend.clone() as Arc<dyn Backend>)
        .merge(backend.application_router())
        .merge(data::router(backend.clone(), auth))
        .merge(environment_provider::controller::router(
            auth,
            server_info,
            KubernetesController(backend),
        ));
    axum::serve(listener, router).await?;
    Ok(())
}

// Aggregate process counters only. Scrapers do not need the provider credential.
async fn metrics(State(backend): State<Arc<dyn Backend>>) -> impl axum::response::IntoResponse {
    let mut text = crate::metrics::requests();
    text.push_str(&backend.metrics());
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
}

async fn readiness(State(backend): State<Arc<dyn Backend>>) -> StatusCode {
    if tokio::time::timeout(Duration::from_secs(2), backend.ready())
        .await
        .unwrap_or(false)
    {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use environment_client::{
        ClientError, ConnectOptions, ControllerClient, DataClient,
        conformance::{
            controller::{self, ControllerConformance},
            data_route::expect_refusal,
        },
    };
    use environment_protocol::{
        control::{
            ingress::IngressOrigin,
            target::{IngressObservation, PowerState, TargetObservation, TargetOwner, TargetPhase},
        },
        error::PreconditionReason,
        ids::{EnvironmentId, ProviderTargetId, TemplateId, UniverseId},
        routes::{DataRouteBase, PublicUrl},
    };
    use tokio::net::TcpListener;

    use super::*;
    use environment_protocol::jsonrpc::{self, Response as RpcResponse};
    use futures_util::{SinkExt as _, StreamExt as _};
    use serde_json::Value;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    // The conformance suite creates one target and also probes unrelated owners.
    #[derive(Default)]
    struct FakeBackend {
        owner: Mutex<Option<TargetOwner>>,
        guest: Option<SocketAddr>,
        ingress: bool,
    }

    fn observation(owner: TargetOwner, active: bool) -> TargetObservation {
        TargetObservation {
            owner,
            target_id: active.then(|| ProviderTargetId::new("pod-1").unwrap()),
            phase: if active {
                TargetPhase::Active
            } else {
                TargetPhase::Closed
            },
            power: active.then_some(PowerState::Running),
            ingress: None,
            message: None,
            network: None,
            mounts: vec![],
        }
    }

    #[async_trait::async_trait]
    impl Backend for FakeBackend {
        fn ingress_enabled(&self) -> bool {
            self.ingress
        }

        fn application_router(&self) -> Router {
            if self.ingress {
                Router::new().route("/application", get(|| async { StatusCode::NO_CONTENT }))
            } else {
                Router::new()
            }
        }

        async fn ensure_ingress(
            &self,
            params: EnsureIngressParams,
        ) -> Result<TargetObservation, ProtocolError> {
            let mut target = observation(params.target.owner, true);
            target.ingress = Some(IngressObservation {
                ingress_origin: params.origin,
                endpoint: PublicUrl::new("https://app.example.org").unwrap(),
            });
            Ok(target)
        }

        async fn remove_ingress(
            &self,
            params: RemoveIngressParams,
        ) -> Result<TargetObservation, ProtocolError> {
            Ok(observation(params.target.owner, true))
        }

        async fn ready(&self) -> bool {
            true
        }

        async fn list(
            &self,
            _: ListTemplatesParams,
        ) -> Result<ListTemplatesResponse, ProtocolError> {
            Ok(ListTemplatesResponse {
                templates: vec![crate::tests::config().templates[0].describe().unwrap()],
            })
        }

        async fn create(
            &self,
            params: CreateTargetParams,
        ) -> Result<TargetObservation, ProtocolError> {
            let mut owner = self.owner.lock().unwrap();
            Ok(observation(owner.get_or_insert(params.owner).clone(), true))
        }

        async fn get(&self, params: GetTargetParams) -> Result<TargetObservation, ProtocolError> {
            let target = params.target;
            let owner = self.owner.lock().unwrap();
            if owner.is_some()
                && target
                    .target_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == "pod-1")
                && owner.as_ref() != Some(&target.owner)
            {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::OwnerMismatch,
                    "foreign owner",
                ));
            }
            if owner.as_ref() != Some(&target.owner)
                || target.target_id.is_some_and(|id| id.as_str() != "pod-1")
            {
                return Err(ProtocolError::not_found("missing Pod"));
            }
            Ok(observation(target.owner, true))
        }

        async fn close(
            &self,
            params: CloseTargetParams,
        ) -> Result<TargetObservation, ProtocolError> {
            let mut owner = self.owner.lock().unwrap();
            if owner.as_ref() == Some(&params.target.owner) {
                *owner = None;
            }
            Ok(observation(params.target.owner, false))
        }

        async fn route(&self, target: TargetRef) -> Result<SocketAddr, DataRouteRefusal> {
            if self.owner.lock().unwrap().as_ref() != Some(&target.owner)
                || target.target_id.is_none_or(|id| id.as_str() != "pod-1")
            {
                return Err(DataRouteRefusal::Gone {});
            }
            self.guest.ok_or(DataRouteRefusal::Booting {})
        }
    }

    fn owner(n: usize) -> TargetOwner {
        TargetOwner {
            universe_id: UniverseId::new("test").unwrap(),
            environment_id: EnvironmentId::new(format!("env-{n}")).unwrap(),
        }
    }

    fn options() -> ConnectOptions {
        ConnectOptions::new(ImplementationInfo::new("test").unwrap())
    }

    async fn start(backend: FakeBackend) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve_on(listener, TOKEN.to_owned(), backend));
        format!("ws://{address}")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn credential_is_required_at_startup() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            serve_on(listener, String::new(), FakeBackend::default()),
        )
        .await
        .expect("server started without credentials")
        .unwrap_err();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enabled_ingress_is_advertised_dispatched_and_mounted() {
        let endpoint = start(FakeBackend {
            ingress: true,
            ..Default::default()
        })
        .await;
        let (client, info) = ControllerClient::connect_initialized(
            &format!("{endpoint}/control"),
            options().with_bearer_token(TOKEN),
        )
        .await
        .unwrap();
        assert_eq!(
            info.server_info.version(),
            Some(release_info::ENVIRONMENTS.version)
        );
        assert_eq!(info.server_info.git_sha(), Some(release_info::GIT_SHA));
        assert_eq!(info.server_info.target(), Some(release_info::TARGET));
        assert!(info.capabilities.ingress);
        assert!(!info.capabilities.power);
        let target = TargetRef {
            owner: owner(1),
            target_id: None,
        };
        let enabled = client
            .ensure_ingress(&EnsureIngressParams {
                target: target.clone(),
                origin: IngressOrigin::Isolated,
            })
            .await
            .unwrap();
        assert_eq!(
            enabled.target.ingress.unwrap().ingress_origin,
            IngressOrigin::Isolated
        );
        let removed = client
            .remove_ingress(&RemoveIngressParams { target })
            .await
            .unwrap();
        assert!(removed.target.ingress.is_none());
        client.close().await.unwrap();

        // The application router has its own authorization, independent of /control.
        let result = tokio_tungstenite::connect_async(format!("{endpoint}/application")).await;
        assert!(
            matches!(result, Err(tokio_tungstenite::tungstenite::Error::Http(response))
            if response.status() == StatusCode::NO_CONTENT)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn controller_and_data_routes_conform() {
        let guest = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = start(FakeBackend {
            guest: Some(guest.local_addr().unwrap()),
            ..Default::default()
        })
        .await;
        let envd = tokio::spawn(async move {
            use tokio_tungstenite::tungstenite::Message;
            let (stream, _) = guest.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let Ok(jsonrpc::Message::Request(request)) = jsonrpc::parse(text.as_str()) else {
                panic!("expected data initialize");
            };
            assert_eq!(request.method, "initialize");
            let fixture: Value = serde_json::from_str(include_str!(
                "../../environment-protocol/fixtures/data/initialize.json"
            ))
            .unwrap();
            let reply = RpcResponse::success(request.id, &fixture["response"]);
            socket
                .send(Message::Text(reply.to_text().into()))
                .await
                .unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        });
        let counter = AtomicUsize::new(0);
        let mut suite = ControllerConformance::new(
            format!("{endpoint}/control"),
            options().with_bearer_token(TOKEN),
            TemplateId::new("small").unwrap(),
            Arc::new(move || owner(counter.fetch_add(1, Ordering::Relaxed))),
        );
        suite.data_route_base =
            Some(DataRouteBase::derived_from_controller(&suite.endpoint).unwrap());
        suite.poll_interval = Duration::from_millis(10);
        suite.settle_timeout = Duration::from_secs(5);
        controller::run(&suite)
            .await
            .into_result()
            .expect("controller and routes conform");
        tokio::time::timeout(Duration::from_secs(2), envd)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn standalone_route_refuses_ownership_lost_during_handshake() {
        struct Lookup(Mutex<Option<SocketAddr>>);

        #[async_trait::async_trait]
        impl crate::relay::RouteLookup for Lookup {
            async fn lookup(&self, _: TargetRef) -> Result<SocketAddr, DataRouteRefusal> {
                self.0.lock().unwrap().ok_or(DataRouteRefusal::Gone {})
            }

            async fn verify(
                &self,
                target: TargetRef,
                address: SocketAddr,
            ) -> Result<(), DataRouteRefusal> {
                if self.lookup(target).await? != address {
                    return Err(DataRouteRefusal::Gone {});
                }
                Ok(())
            }
        }

        let guest = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let routes = Arc::new(Lookup(Mutex::new(Some(guest.local_addr().unwrap()))));
        let router = data::router(routes.clone(), Auth::bearer(TOKEN));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/routes/test/env-1/pod-1",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let envd = tokio::spawn(async move {
            let (stream, _) = guest.accept().await.unwrap();
            *routes.0.lock().unwrap() = None;
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let refusal = expect_refusal(&url, options().with_bearer_token(TOKEN))
            .await
            .unwrap();
        assert_eq!(refusal, DataRouteRefusal::Gone {});
        drop(
            tokio::time::timeout(Duration::from_secs(2), envd)
                .await
                .expect("envd handshake")
                .unwrap(),
        );
        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn data_routes_require_auth_and_refuse_before_upgrade() {
        let endpoint = start(FakeBackend {
            owner: Mutex::new(Some(owner(1))),
            ..Default::default()
        })
        .await;
        let url = format!("{endpoint}/routes/test/env-1/pod-1");
        for options in [options(), options().with_bearer_token("wrong")] {
            assert!(matches!(
                DataClient::connect_initialized(&url, options).await,
                Err(ClientError::UpgradeRejected { status: 401, .. })
            ));
        }
        let options = options().with_bearer_token(TOKEN);
        assert_eq!(
            expect_refusal(&url, options.clone()).await.unwrap(),
            DataRouteRefusal::Booting {}
        );
        assert_eq!(
            expect_refusal(&url.replace("env-1", "env-2"), options)
                .await
                .unwrap(),
            DataRouteRefusal::Gone {}
        );
    }
}
