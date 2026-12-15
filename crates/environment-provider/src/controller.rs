//! Controller-plane handshake, bounded request pipelining and typed dispatch.

use std::sync::Arc;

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
    CONTROLLER_PROTOCOL_VERSION,
    control::{
        handshake::{
            ControllerCapabilities, ControllerInitializeParams, ControllerInitializeResponse,
        },
        ingress::{EnsureIngressParams, RemoveIngressParams},
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, SetTargetPowerParams,
            TargetResponse,
        },
        template::{ListTemplatesParams, ListTemplatesResponse},
    },
    error::{BusyReason, Capability, ProtocolError},
    handshake::{ImplementationInfo, Plane},
    jsonrpc::{self, Request, Response as RpcResponse},
    manifest::{
        self, ControllerInitialize, IngressEnsure, IngressRemove, MessageKind, TargetClose,
        TargetCreate, TargetGet, TargetSetPower, TemplateList,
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
        _ => {}
    }
    match request.method.as_str() {
        TemplateList::NAME => encode(handler.list_templates(request.params()?).await?),
        TargetCreate::NAME => encode(handler.create_target(request.params()?).await?),
        TargetGet::NAME => encode(handler.get_target(request.params()?).await?),
        TargetSetPower::NAME => encode(handler.set_target_power(request.params()?).await?),
        TargetClose::NAME => encode(handler.close_target(request.params()?).await?),
        IngressEnsure::NAME => encode(handler.ensure_ingress(request.params()?).await?),
        IngressRemove::NAME => encode(handler.remove_ingress(request.params()?).await?),
        _ => Err(ProtocolError::method_not_found(&request.method)),
    }
}

fn encode<T: Serialize>(value: T) -> Result<Value, ProtocolError> {
    serde_json::to_value(value)
        .map_err(|error| ProtocolError::internal(format!("encode result: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use environment_protocol::{
        error::{ErrorData, ProtocolErrorKind},
        jsonrpc::Id,
    };
    #[test]
    fn initialize_enforces_version_and_runs_once() {
        let app = ControllerInitializeResponse {
            protocol_version: CONTROLLER_PROTOCOL_VERSION,
            plane: Plane::Controller,
            server_info: ImplementationInfo::new("test").unwrap(),
            capabilities: ControllerCapabilities {
                power: true,
                ingress: false,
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
}
