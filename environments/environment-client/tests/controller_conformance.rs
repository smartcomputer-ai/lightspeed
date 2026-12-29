//! The controller suite against a small provider in memory: one with network
//! rules, one without, and ones that break the rules the suite checks.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use environment_client::{
    ConnectOptions,
    conformance::controller::{ConformanceReport, ControllerConformance, run},
};
use environment_protocol::{
    CONTROLLER_PROTOCOL_REVISION, CONTROLLER_PROTOCOL_VERSION,
    control::{
        handshake::{
            ControllerCapabilities, ControllerInitializeParams, ControllerInitializeResponse,
        },
        network::{
            DestinationObservation, DestinationState, NetworkAccess, NetworkHostKind,
            NetworkObservation, NetworkSupport, SetTargetNetworkParams, TargetNetwork,
        },
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, PowerState, TargetObservation,
            TargetOwner, TargetPhase, TargetResponse,
        },
        template::{EnvironmentTemplate, ListTemplatesResponse},
    },
    error::{Capability, PreconditionReason, ProtocolError},
    handshake::{ImplementationInfo, Plane},
    ids::{EnvironmentId, ProviderTargetId, TemplateId, UniverseId},
    jsonrpc::{self, Message as RpcMessage, Request, Response},
    manifest,
    metadata::{DescriptiveText, DisplayName, Metadata},
};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

/// How the provider breaks the contract.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Defect {
    None,
    /// Creates an open target where it cannot restrict one.
    IgnoresNetwork,
    /// Applies whatever revision arrives last.
    AppliesOlderRevisions,
    /// Reports a name as active that it cannot enforce.
    ClaimsNames,
}

struct Provider {
    network: Option<NetworkSupport>,
    defect: Defect,
    targets: Mutex<BTreeMap<TargetOwner, Target>>,
}

#[derive(Clone)]
struct Target {
    id: ProviderTargetId,
    network: Option<TargetNetwork>,
}

impl Provider {
    fn observe(&self, owner: &TargetOwner, target: &Target) -> TargetResponse {
        let network = target.network.as_ref().map(|network| NetworkObservation {
            revision: network.revision,
            access: network.access,
            destinations: network
                .destinations
                .iter()
                .map(|destination| {
                    let named = !matches!(destination.host.kind(), NetworkHostKind::Range(..));
                    let blocked = named
                        && self.network != Some(NetworkSupport::Names)
                        && self.defect != Defect::ClaimsNames;
                    DestinationObservation {
                        name: destination.name.clone(),
                        state: if blocked {
                            DestinationState::Blocked
                        } else {
                            DestinationState::Active
                        },
                        message: blocked
                            .then(|| DescriptiveText::new("only addresses can be enforced"))
                            .transpose()
                            .unwrap(),
                    }
                })
                .collect(),
        });
        TargetResponse {
            target: TargetObservation {
                target_id: Some(target.id.clone()),
                owner: owner.clone(),
                phase: TargetPhase::Active,
                power: Some(PowerState::Running),
                message: None,
                ingress: None,
                network,
                mounts: Vec::new(),
            },
        }
    }

    fn create(&self, params: CreateTargetParams) -> Result<TargetResponse, ProtocolError> {
        let restricted = params
            .network
            .as_ref()
            .is_some_and(|network| network.access == NetworkAccess::Restricted);
        if restricted && self.network.is_none() && self.defect != Defect::IgnoresNetwork {
            return Err(no_network());
        }
        let mut targets = self.targets.lock().unwrap();
        let next = targets.len() + 1;
        let target = targets
            .entry(params.owner.clone())
            .or_insert_with(|| Target {
                id: ProviderTargetId::new(format!("target-{next}")).unwrap(),
                network: params.network.filter(|_| self.network.is_some()),
            });
        Ok(self.observe(&params.owner, target))
    }

    fn get(&self, params: GetTargetParams) -> Result<TargetResponse, ProtocolError> {
        let targets = self.targets.lock().unwrap();
        if let Some(id) = &params.target.target_id
            && let Some((owner, _)) = targets.iter().find(|(_, target)| target.id == *id)
            && *owner != params.target.owner
        {
            return Err(ProtocolError::failed_precondition(
                PreconditionReason::OwnerMismatch,
                "the target belongs to another environment",
            ));
        }
        targets
            .get(&params.target.owner)
            .filter(|target| {
                let named = params.target.target_id.as_ref();
                named.is_none_or(|id| *id == target.id)
            })
            .map(|target| self.observe(&params.target.owner, target))
            .ok_or_else(|| ProtocolError::not_found("no such target"))
    }

    fn set_network(&self, params: SetTargetNetworkParams) -> Result<TargetResponse, ProtocolError> {
        let mut targets = self.targets.lock().unwrap();
        let target = targets
            .get_mut(&params.target.owner)
            .ok_or_else(|| ProtocolError::not_found("no such target"))?;
        let applied = target
            .network
            .as_ref()
            .map_or(0, |network| network.revision);
        if params.network.revision >= applied || self.defect == Defect::AppliesOlderRevisions {
            target.network = Some(params.network);
        }
        Ok(self.observe(&params.target.owner, target))
    }

    fn close(&self, params: CloseTargetParams) -> TargetResponse {
        let closed = self.targets.lock().unwrap().remove(&params.target.owner);
        TargetResponse {
            target: TargetObservation {
                target_id: closed.map(|target| target.id),
                owner: params.target.owner,
                phase: TargetPhase::Closed,
                power: None,
                message: None,
                ingress: None,
                network: None,
                mounts: Vec::new(),
            },
        }
    }

    fn answer(&self, initialized: &mut bool, request: &Request) -> Result<Response, ProtocolError> {
        let id = request.id.clone();
        if request.method == manifest::ControllerInitialize::NAME {
            let params: ControllerInitializeParams = request.params()?;
            if params.protocol_version != CONTROLLER_PROTOCOL_VERSION {
                return Err(ProtocolError::version_mismatch(
                    CONTROLLER_PROTOCOL_VERSION,
                    params.protocol_version,
                ));
            }
            if std::mem::replace(initialized, true) {
                return Err(ProtocolError::invalid_request("already initialized"));
            }
            return Ok(Response::success(
                id,
                &ControllerInitializeResponse {
                    protocol_version: CONTROLLER_PROTOCOL_VERSION,
                    protocol_revision: CONTROLLER_PROTOCOL_REVISION,
                    plane: Plane::Controller,
                    server_info: ImplementationInfo::new("in-memory").unwrap(),
                    capabilities: ControllerCapabilities {
                        network: self.network.is_some(),
                        ..ControllerCapabilities::default()
                    },
                },
            ));
        }
        if !*initialized {
            return Err(ProtocolError::not_initialized());
        }
        match request.method.as_str() {
            manifest::TemplateList::NAME => Ok(Response::success(
                id,
                &ListTemplatesResponse {
                    templates: vec![EnvironmentTemplate {
                        template_id: template(),
                        display_name: DisplayName::new("In memory").unwrap(),
                        description: None,
                        power_states: vec![PowerState::Running],
                        public_ingress: false,
                        network: self.network,
                        hidden_secrets: false,
                        idle: None,
                        deprecated: false,
                        resources: None,
                        metadata: Metadata::default(),
                    }],
                },
            )),
            manifest::TargetCreate::NAME => {
                Ok(Response::from_result(id, self.create(request.params()?)))
            }
            manifest::TargetGet::NAME => Ok(Response::from_result(id, self.get(request.params()?))),
            manifest::TargetSetNetwork::NAME if self.network.is_some() => Ok(
                Response::from_result(id, self.set_network(request.params()?)),
            ),
            manifest::TargetClose::NAME => {
                Ok(Response::success(id, &self.close(request.params()?)))
            }
            method => {
                let capability = manifest::find(Plane::Controller, method)
                    .and_then(|method| method.capability)
                    .ok_or_else(|| ProtocolError::method_not_found(method))?;
                Err(ProtocolError::capability_unavailable(
                    capability,
                    "not served",
                ))
            }
        }
    }
}

fn no_network() -> ProtocolError {
    ProtocolError::capability_unavailable(Capability::Network, "no network rules here")
}

fn template() -> TemplateId {
    TemplateId::new("in-memory").unwrap()
}

/// Run the suite against a provider with these network rules.
async fn check(network: Option<NetworkSupport>, defect: Defect) -> ConformanceReport {
    let provider = Arc::new(Provider {
        network,
        defect,
        targets: Mutex::default(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let url = format!("ws://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let provider = provider.clone();
            tokio::spawn(async move {
                let mut socket = accept_async(stream).await.expect("upgrade");
                let mut initialized = false;
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let RpcMessage::Request(request) = jsonrpc::parse(&text).expect("a frame")
                    else {
                        continue;
                    };
                    let response = provider
                        .answer(&mut initialized, &request)
                        .unwrap_or_else(|error| Response::failure(Some(request.id), error));
                    if socket
                        .send(Message::text(response.to_text()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    let owners = Arc::new(Mutex::new(0));
    let mut suite = ControllerConformance::new(
        url,
        ConnectOptions::new(ImplementationInfo::new("suite-test").unwrap()),
        template(),
        Arc::new(move || {
            let mut count = owners.lock().unwrap();
            *count += 1;
            TargetOwner {
                universe_id: UniverseId::new("u1").unwrap(),
                environment_id: EnvironmentId::new(format!("env_{count}")).unwrap(),
            }
        }),
    );
    suite.settle_timeout = Duration::from_millis(200);
    suite.poll_interval = Duration::from_millis(10);
    run(&suite).await
}

fn ran(report: &ConformanceReport, name: &str) -> bool {
    report.checks.iter().any(|check| check.name == name)
}

fn failed(report: &ConformanceReport) -> Vec<&'static str> {
    report.failures().map(|check| check.name).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_provider_with_network_rules_passes() {
    for support in [NetworkSupport::Addresses, NetworkSupport::Names] {
        let report = check(Some(support), Defect::None).await;
        assert!(ran(&report, "target.setNetwork"));
        report.into_result().expect("the provider conforms");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_provider_without_network_rules_passes() {
    let report = check(None, Defect::None).await;
    assert!(ran(&report, "target.create.networkUnavailable"));
    assert!(!ran(&report, "target.setNetwork"));
    report.into_result().expect("the provider conforms");
}

#[tokio::test(flavor = "current_thread")]
async fn providers_that_break_the_network_rules_are_found() {
    let report = check(None, Defect::IgnoresNetwork).await;
    assert_eq!(failed(&report), ["target.create.networkUnavailable"]);
    for defect in [Defect::AppliesOlderRevisions, Defect::ClaimsNames] {
        let report = check(Some(NetworkSupport::Addresses), defect).await;
        assert_eq!(failed(&report), ["target.setNetwork"]);
    }
}
