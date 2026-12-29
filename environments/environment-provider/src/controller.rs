//! Controller-plane handshake, bounded request pipelining and typed dispatch.

use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
    routing::get,
};
use environment_protocol::{
    CONTROLLER_PROTOCOL_REVISION, CONTROLLER_PROTOCOL_VERSION,
    control::{
        handshake::{
            ControllerCapabilities, ControllerInitializeParams, ControllerInitializeResponse,
        },
        ingress::{EnsureIngressParams, RemoveIngressParams},
        network::{
            MAX_DESTINATION_PORTS, MAX_NETWORK_DESTINATIONS, NetworkAccess, SetTargetNetworkParams,
            TargetNetwork,
        },
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, SetTargetPowerParams,
            TargetPhase, TargetRef, TargetResponse,
        },
        template::{ListTemplatesParams, ListTemplatesResponse},
    },
    error::{BusyReason, Capability, ProtocolError, ProtocolErrorKind},
    handshake::{ImplementationInfo, Plane},
    jsonrpc::{self, Request, Response as RpcResponse},
    manifest::{
        self, ControllerInitialize, IngressEnsure, IngressRemove, MessageKind, TargetClose,
        TargetCreate, TargetGet, TargetSetNetwork, TargetSetPower, TemplateList,
    },
};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc};

use crate::Auth;

/// Requests one controller connection may have in flight before `busy`.
const MAX_CONCURRENT_REQUESTS: usize = 32;

const _: () = assert!(
    MAX_CONCURRENT_REQUESTS >= environment_protocol::limits::MIN_CONCURRENT_REQUESTS as usize
);

#[async_trait]
pub trait Controller: Send + Sync + 'static {
    fn capabilities(&self) -> ControllerCapabilities;
    async fn list_templates(
        &self,
        params: ListTemplatesParams,
    ) -> Result<ListTemplatesResponse, ProtocolError>;
    async fn create_target(
        &self,
        params: CreateTargetParams,
    ) -> Result<TargetResponse, ProtocolError>;
    async fn get_target(&self, params: GetTargetParams) -> Result<TargetResponse, ProtocolError>;
    async fn close_target(
        &self,
        params: CloseTargetParams,
    ) -> Result<TargetResponse, ProtocolError>;
    async fn set_target_power(
        &self,
        _: SetTargetPowerParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Err(unavailable(Capability::Power))
    }
    /// The network is valid. Answer with what is active so far.
    async fn set_target_network(
        &self,
        _: SetTargetNetworkParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Err(unavailable(Capability::Network))
    }
    async fn ensure_ingress(
        &self,
        _: EnsureIngressParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Err(unavailable(Capability::Ingress))
    }
    async fn remove_ingress(
        &self,
        _: RemoveIngressParams,
    ) -> Result<TargetResponse, ProtocolError> {
        Err(unavailable(Capability::Ingress))
    }
}

fn unavailable(capability: Capability) -> ProtocolError {
    ProtocolError::capability_unavailable(
        capability,
        match capability {
            Capability::Ingress => "this provider has no public ingress configured",
            Capability::Network => "this provider cannot enforce the network of a target",
            _ => "this provider has no power control",
        },
    )
}

struct Service {
    handler: Box<dyn Controller>,
    initialize: ControllerInitializeResponse,
}

pub fn router(auth: Auth, server_info: ImplementationInfo, handler: impl Controller) -> Router {
    let initialize = ControllerInitializeResponse {
        protocol_version: CONTROLLER_PROTOCOL_VERSION,
        protocol_revision: CONTROLLER_PROTOCOL_REVISION,
        plane: Plane::Controller,
        server_info,
        capabilities: handler.capabilities(),
    };
    auth.protect(
        Router::new()
            .route("/control", get(control_upgrade))
            .with_state(Arc::new(Service {
                handler: Box::new(handler),
                initialize,
            })),
    )
}

async fn control_upgrade(State(app): State<Arc<Service>>, upgrade: WebSocketUpgrade) -> Response {
    crate::with_limits(upgrade).on_upgrade(move |socket| connection(app, socket))
}

/// One controller connection: the JSON-RPC envelope, the `initialize`-first
/// handshake, and pipelined requests answered in any order by one writer.
async fn connection(app: Arc<Service>, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (outgoing, mut queue) = mpsc::channel::<Message>(MAX_CONCURRENT_REQUESTS * 2);
    let writer = tokio::spawn(async move {
        while let Some(message) = queue.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut initialized = false;
    while let Some(Ok(frame)) = stream.next().await {
        let reply = match frame {
            Message::Text(text) => match jsonrpc::parse(text.as_str()) {
                Err(rejection) => rejection.into_response(),
                Ok(jsonrpc::Message::Request(request)) => {
                    if request.method == ControllerInitialize::NAME {
                        Some(initialize(&app.initialize, &mut initialized, &request))
                    } else if !initialized {
                        Some(RpcResponse::failure(
                            Some(request.id),
                            ProtocolError::not_initialized(),
                        ))
                    } else {
                        match permits.clone().try_acquire_owned() {
                            Ok(permit) => {
                                let app = app.clone();
                                let outgoing = outgoing.clone();
                                tokio::spawn(async move {
                                    let response = handle(&app, request).await;
                                    let _ = outgoing
                                        .send(Message::Text(response.to_text().into()))
                                        .await;
                                    drop(permit);
                                });
                                None
                            }
                            Err(_) => Some(RpcResponse::failure(
                                Some(request.id),
                                ProtocolError::busy(
                                    Some(BusyReason::RequestLimit),
                                    None,
                                    format!(
                                        "more than {MAX_CONCURRENT_REQUESTS} requests in flight"
                                    ),
                                ),
                            )),
                        }
                    }
                }
                // The controller plane defines no notifications, and this
                // server sends no requests, so no response answers anything.
                Ok(jsonrpc::Message::Notification(_) | jsonrpc::Message::Response(_)) => None,
            },
            Message::Binary(_) => Some(RpcResponse::failure(
                None,
                ProtocolError::invalid_request("binary frames are not part of any plane"),
            )),
            Message::Ping(payload) => {
                if outgoing.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
                None
            }
            Message::Pong(_) => None,
            Message::Close(_) => break,
        };
        if let Some(reply) = reply
            && outgoing
                .send(Message::Text(reply.to_text().into()))
                .await
                .is_err()
        {
            break;
        }
    }
    drop(outgoing);
    let _ = writer.await;
}

fn initialize(
    info: &ControllerInitializeResponse,
    initialized: &mut bool,
    request: &Request,
) -> RpcResponse {
    let id = Some(request.id.clone());
    if *initialized {
        return RpcResponse::failure(
            id,
            ProtocolError::invalid_request("initialize was already called on this connection"),
        );
    }
    // The version decides before the rest of the params: a peer of another
    // version may send another shape.
    if let Some(version) = request
        .params
        .get("protocolVersion")
        .and_then(Value::as_u64)
        && version != u64::from(CONTROLLER_PROTOCOL_VERSION)
    {
        return RpcResponse::failure(
            id,
            ProtocolError::version_mismatch(
                CONTROLLER_PROTOCOL_VERSION,
                u32::try_from(version).unwrap_or(u32::MAX),
            ),
        );
    }
    match request.params::<ControllerInitializeParams>() {
        Ok(_) => {
            *initialized = true;
            RpcResponse::success(request.id.clone(), info)
        }
        Err(error) => RpcResponse::failure(id, error),
    }
}

async fn handle(app: &Service, request: Request) -> RpcResponse {
    let result = dispatch(app.handler.as_ref(), &app.initialize.capabilities, &request).await;
    RpcResponse {
        id: Some(request.id),
        result,
    }
}

/// Dispatch an initialized request against the capabilities advertised at handshake.
pub async fn dispatch(
    handler: &dyn Controller,
    capabilities: &ControllerCapabilities,
    request: &Request,
) -> Result<Value, ProtocolError> {
    let Some(spec) = manifest::find(Plane::Controller, &request.method)
        .filter(|spec| spec.kind == MessageKind::Request)
    else {
        return Err(ProtocolError::method_not_found(&request.method));
    };
    match spec.capability {
        Some(Capability::Ingress) if !capabilities.ingress => {
            return Err(unavailable(Capability::Ingress));
        }
        Some(Capability::Power) if !capabilities.power => {
            return Err(unavailable(Capability::Power));
        }
        Some(Capability::Network) if !capabilities.network => {
            return Err(unavailable(Capability::Network));
        }
        _ => {}
    }
    match request.method.as_str() {
        TemplateList::NAME => encode(handler.list_templates(request.params()?).await?),
        TargetCreate::NAME => {
            let params = request.params()?;
            check_network(handler, capabilities, &params).await?;
            encode(handler.create_target(params).await?)
        }
        TargetGet::NAME => encode(handler.get_target(request.params()?).await?),
        TargetSetPower::NAME => encode(handler.set_target_power(request.params()?).await?),
        TargetSetNetwork::NAME => {
            let params: SetTargetNetworkParams = request.params()?;
            validate_network(&params.network)?;
            encode(handler.set_target_network(params).await?)
        }
        TargetClose::NAME => encode(handler.close_target(request.params()?).await?),
        IngressEnsure::NAME => encode(handler.ensure_ingress(request.params()?).await?),
        IngressRemove::NAME => encode(handler.remove_ingress(request.params()?).await?),
        _ => Err(ProtocolError::method_not_found(&request.method)),
    }
}

/// Refuse a network that the new target could not enforce, so that a
/// restricted one never starts open.
async fn check_network(
    handler: &dyn Controller,
    capabilities: &ControllerCapabilities,
    params: &CreateTargetParams,
) -> Result<(), ProtocolError> {
    let Some(network) = &params.network else {
        return Ok(());
    };
    if !capabilities.network {
        return Err(unavailable(Capability::Network));
    }
    validate_network(network)?;
    if network.access != NetworkAccess::Restricted {
        return Ok(());
    }
    let catalog = handler
        .list_templates(ListTemplatesParams {
            universe_id: params.owner.universe_id.clone(),
        })
        .await?;
    // A template that does not exist is for `create_target` to refuse.
    if catalog
        .templates
        .iter()
        .find(|template| template.template_id == params.template_id)
        .is_none_or(|template| template.network.is_some())
    {
        return Ok(());
    }
    // A retry is answered with the existing target, whatever its template
    // says today.
    let existing = handler
        .get_target(GetTargetParams {
            target: TargetRef {
                owner: params.owner.clone(),
                target_id: None,
            },
        })
        .await;
    match existing {
        Ok(response) if response.target.phase != TargetPhase::Closed => Ok(()),
        Err(error) if error.kind() != ProtocolErrorKind::NotFound => Err(error),
        _ => Err(ProtocolError::capability_unavailable(
            Capability::Network,
            "targets of this template cannot enforce a restricted network",
        )),
    }
}

/// The rules of [`TargetNetwork`] that decoding does not check.
fn validate_network(network: &TargetNetwork) -> Result<(), ProtocolError> {
    let invalid = |message: String| Err(ProtocolError::invalid_field("network", message));
    if network.destinations.len() > MAX_NETWORK_DESTINATIONS as usize {
        return invalid(format!("more than {MAX_NETWORK_DESTINATIONS} destinations"));
    }
    let mut names = BTreeSet::new();
    for destination in &network.destinations {
        let name = destination.name.as_str();
        if !names.insert(name) {
            return invalid(format!("the destination {name} exists twice"));
        }
        if !(1..=MAX_DESTINATION_PORTS as usize).contains(&destination.ports.len())
            || destination.ports.contains(&0)
        {
            return invalid(format!(
                "the destination {name} needs 1 to {MAX_DESTINATION_PORTS} ports, each from 1"
            ));
        }
    }
    Ok(())
}

fn encode<T: Serialize>(value: T) -> Result<Value, ProtocolError> {
    serde_json::to_value(value)
        .map_err(|error| ProtocolError::internal(format!("encode result: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use environment_protocol::{
        control::target::{TargetObservation, TargetOwner},
        error::ErrorData,
        jsonrpc::Id,
    };
    #[test]
    fn initialize_enforces_version_and_runs_once() {
        let app = ControllerInitializeResponse {
            protocol_version: CONTROLLER_PROTOCOL_VERSION,
            protocol_revision: CONTROLLER_PROTOCOL_REVISION,
            plane: Plane::Controller,
            server_info: ImplementationInfo::new("test").unwrap(),
            capabilities: ControllerCapabilities {
                power: true,
                ..Default::default()
            },
        };
        let mut initialized = false;
        let params = |version: u32| serde_json::json!({"protocolVersion": version, "clientInfo": {"name": "test"}});
        let other = CONTROLLER_PROTOCOL_VERSION + 1;
        let request = Request::new(Id::Number(1), "initialize", &params(other)).unwrap();
        let mismatch = initialize(&app, &mut initialized, &request)
            .result
            .unwrap_err();
        assert_eq!(
            mismatch.data,
            ErrorData::VersionMismatch {
                expected: CONTROLLER_PROTOCOL_VERSION,
                received: other
            }
        );
        assert!(!initialized);

        let request = Request::new(
            Id::Number(2),
            "initialize",
            &params(CONTROLLER_PROTOCOL_VERSION),
        )
        .unwrap();
        let response: ControllerInitializeResponse = initialize(&app, &mut initialized, &request)
            .decode()
            .unwrap();
        assert!(initialized);
        assert_eq!(response.plane, Plane::Controller);
        assert!(response.capabilities.power);
        assert!(!response.capabilities.ingress);

        let repeat = initialize(&app, &mut initialized, &request)
            .result
            .unwrap_err();
        assert_eq!(repeat.kind(), ProtocolErrorKind::InvalidRequest);
    }

    /// A provider with one target of its own. The template `walled` can
    /// enforce a network and `plain` cannot.
    struct Fake {
        existing: bool,
    }

    fn target(owner: TargetOwner) -> TargetResponse {
        TargetResponse {
            target: TargetObservation {
                owner,
                target_id: None,
                phase: TargetPhase::Provisioning,
                power: None,
                message: None,
                ingress: None,
                network: None,
                mounts: Vec::new(),
            },
        }
    }

    #[async_trait]
    impl Controller for Fake {
        fn capabilities(&self) -> ControllerCapabilities {
            ControllerCapabilities {
                network: true,
                ..Default::default()
            }
        }

        async fn list_templates(
            &self,
            _: ListTemplatesParams,
        ) -> Result<ListTemplatesResponse, ProtocolError> {
            Ok(serde_json::from_value(serde_json::json!({"templates": [
                {"templateId": "walled", "displayName": "Walled", "network": "names"},
                {"templateId": "plain", "displayName": "Plain"},
            ]}))
            .unwrap())
        }

        async fn create_target(
            &self,
            params: CreateTargetParams,
        ) -> Result<TargetResponse, ProtocolError> {
            Ok(target(params.owner))
        }

        async fn get_target(
            &self,
            params: GetTargetParams,
        ) -> Result<TargetResponse, ProtocolError> {
            if self.existing {
                Ok(target(params.target.owner))
            } else {
                Err(ProtocolError::not_found("target not found"))
            }
        }

        async fn close_target(
            &self,
            params: CloseTargetParams,
        ) -> Result<TargetResponse, ProtocolError> {
            Ok(target(params.target.owner))
        }
    }

    async fn call(
        fake: &Fake,
        capabilities: &ControllerCapabilities,
        method: &str,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        let request = Request::new(Id::Number(1), method, &params).unwrap();
        dispatch(fake, capabilities, &request).await
    }

    fn create(template: &str, network: Value) -> Value {
        serde_json::json!({
            "owner": {"universeId": "u", "environmentId": "e"},
            "templateId": template,
            "network": network,
        })
    }

    fn needs_network(result: Result<Value, ProtocolError>) -> bool {
        matches!(
            result.unwrap_err().data,
            ErrorData::CapabilityUnavailable {
                capability: Capability::Network
            }
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_target_that_cannot_enforce_its_network_is_not_created() {
        let fake = Fake { existing: false };
        let offered = fake.capabilities();
        let open = serde_json::json!({"revision": 1, "access": "open"});
        let restricted = serde_json::json!({"revision": 1, "access": "restricted"});
        for (template, network) in [
            ("plain", &open),
            ("walled", &open),
            ("walled", &restricted),
            // Only the provider knows what to answer.
            ("missing", &restricted),
        ] {
            call(
                &fake,
                &offered,
                "target/create",
                create(template, network.clone()),
            )
            .await
            .unwrap();
        }
        let refused = create("plain", restricted);
        assert!(needs_network(
            call(&fake, &offered, "target/create", refused.clone()).await
        ));
        // A retry finds the target that exists.
        let retried = Fake { existing: true };
        call(&retried, &offered, "target/create", refused)
            .await
            .unwrap();

        let none = ControllerCapabilities::default();
        for network in [
            open,
            serde_json::json!({"revision": 1, "access": "restricted"}),
        ] {
            assert!(needs_network(
                call(&fake, &none, "target/create", create("walled", network)).await
            ));
        }
        call(&fake, &none, "target/create", create("walled", Value::Null))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_network_is_checked_before_the_provider_gets_it() {
        let fake = Fake { existing: true };
        let change = |destinations: Value| {
            serde_json::json!({
                "target": {"owner": {"universeId": "u", "environmentId": "e"}},
                "network": {
                    "revision": 2, "access": "restricted", "destinations": destinations,
                },
            })
        };
        let good = change(serde_json::json!([{"name": "a", "host": "10.0.0.1", "ports": [443]}]));
        // The default of a provider that does not implement it.
        for capabilities in [fake.capabilities(), ControllerCapabilities::default()] {
            assert!(needs_network(
                call(&fake, &capabilities, "target/setNetwork", good.clone()).await
            ));
        }
        for bad in [
            serde_json::json!([{"name": "a", "host": "10.0.0.1", "ports": []}]),
            serde_json::json!([{"name": "a", "host": "10.0.0.1", "ports": [0]}]),
            serde_json::json!([{"name": "a", "host": "10.0.0.1", "ports": vec![1; 65]}]),
            serde_json::json!([
                {"name": "a", "host": "10.0.0.1", "ports": [1]},
                {"name": "a", "host": "10.0.0.2", "ports": [1]},
            ]),
            (0..501)
                .map(|n| serde_json::json!({"name": format!("d{n}"), "host": "a.b", "ports": [1]}))
                .collect(),
        ] {
            let error = call(
                &fake,
                &fake.capabilities(),
                "target/setNetwork",
                change(bad),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ProtocolErrorKind::InvalidParams);
        }
    }
}
