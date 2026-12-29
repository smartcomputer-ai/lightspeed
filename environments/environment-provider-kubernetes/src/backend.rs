mod application;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use crate::{
    Backend,
    cache::Cache,
    config::{Config, Template},
    names::{Names, Resolver, SystemResolver},
    network::Installation,
    persistent::Live,
    pod,
    resource::{LightspeedEnvironment as Environment, name},
};
use environment_protocol::{
    control::{
        ingress::{EnsureIngressParams, RemoveIngressParams},
        network::{NetworkSupport, SetTargetNetworkParams},
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, PowerState, TargetObservation,
            TargetOwner, TargetPhase, TargetRef,
        },
        template::{EnvironmentTemplate, ListTemplatesParams, ListTemplatesResponse},
    },
    error::{PreconditionReason, ProtocolError},
    ids::ProviderTargetId,
    metadata::DescriptiveText,
    routes::DataRouteRefusal,
};
use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{LocalObjectReference, PersistentVolumeClaim, Pod, Service},
    networking::v1::NetworkPolicy,
};
use kube::{
    Api, Client, ResourceExt,
    api::{DeleteParams, ListParams, Preconditions},
};
use tokio::sync::Mutex;

// Captured from the same snapshot that authorized the destination. A Pod
// name and IP can both be reused, including by a StatefulSet replacement.
struct PodRoute {
    address: SocketAddr,
    name: String,
    uid: String,
    target: String,
    controller: k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference,
}

impl PodRoute {
    fn matches(&self, pod: &Pod) -> bool {
        pod.metadata.name.as_ref() == Some(&self.name)
            && pod.metadata.uid.as_ref() == Some(&self.uid)
            && pod.labels().get(crate::resource::TARGET_ID) == Some(&self.target)
            && pod.owner_references().contains(&self.controller)
            && pod::address(pod).is_some_and(|addr| addr.ip() == self.address.ip())
    }

    async fn verify(&self, pods: &Api<Pod>) -> Result<(), DataRouteRefusal> {
        let pod = pods
            .get(&self.name)
            .await
            .map_err(|_| DataRouteRefusal::Booting {})?;
        if !self.matches(&pod) {
            return Err(DataRouteRefusal::Booting {});
        }
        Ok(())
    }
}

struct Application {
    origin: url::Url,
    credential: String,
    checks: Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
pub struct Kubernetes {
    pub(crate) environments: Api<Environment>,
    pub(crate) pods: Api<Pod>,
    pub(crate) claims: Api<PersistentVolumeClaim>,
    pub(crate) sets: Api<StatefulSet>,
    pub(crate) services: Api<Service>,
    pub(crate) policies: Api<NetworkPolicy>,
    pub(crate) installation: Arc<Installation>,
    /// The administrator says that the cluster enforces network policies.
    pub(crate) enforced: bool,
    pub(crate) names: Arc<Names>,
    templates: Arc<Vec<Template>>,
    application: Option<Arc<Application>>,
    pub(crate) pull_secrets: Arc<[LocalObjectReference]>,
    pub(crate) cache: Cache,
    // Single replica. Serialize mutations for each owner, including close during create.
    locks: Arc<[Mutex<()>; 64]>,
}

pub(crate) fn delete(uid: &str) -> DeleteParams {
    DeleteParams {
        preconditions: Some(Preconditions {
            uid: Some(uid.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn unavailable(error: kube::Error) -> ProtocolError {
    eprintln!("Kubernetes request failed: {error}");
    ProtocolError::unavailable("workload API unavailable")
}

fn mismatch() -> ProtocolError {
    ProtocolError::failed_precondition(
        PreconditionReason::OwnerMismatch,
        "target does not belong to this owner",
    )
}

fn observation(
    owner: TargetOwner,
    target_id: Option<ProviderTargetId>,
    phase: TargetPhase,
) -> TargetObservation {
    TargetObservation {
        owner,
        target_id,
        phase,
        power: (phase == TargetPhase::Active).then_some(PowerState::Running),
        message: None,
        ingress: None,
        network: None,
        mounts: Vec::new(),
    }
}

pub(crate) async fn bounded<T>(
    f: impl Future<Output = Result<T, ProtocolError>>,
) -> Result<T, ProtocolError> {
    tokio::time::timeout(Duration::from_secs(4), f)
        .await
        .map_err(|_| ProtocolError::unavailable("workload API timeout"))?
}

impl Kubernetes {
    pub fn new(client: Client, config: Config, credential: String) -> anyhow::Result<Self> {
        config.validate()?;
        anyhow::ensure!(!credential.is_empty(), "provider credential required");
        let application = config.application_origin()?.map(|origin| {
            Arc::new(Application {
                origin,
                credential,
                checks: Arc::new(tokio::sync::Semaphore::new(8)),
            })
        });
        Ok(Self {
            environments: Api::namespaced(client.clone(), &config.namespace),
            claims: Api::namespaced(client.clone(), &config.namespace),
            services: Api::namespaced(client.clone(), &config.namespace),
            sets: Api::namespaced(client.clone(), &config.namespace),
            policies: Api::namespaced(client.clone(), &config.namespace),
            installation: Arc::new(Installation::new(config.workload_egress)?),
            enforced: config.network_policies.enforced,
            names: Arc::new(Names::new(Arc::new(SystemResolver))),
            pods: Api::namespaced(client, &config.namespace),
            templates: Arc::new(config.templates),
            application,
            pull_secrets: config
                .workload_image_pull_secrets
                .into_iter()
                .map(|s| LocalObjectReference { name: s.name })
                .collect(),
            cache: Cache::default(),
            locks: Arc::new(std::array::from_fn(|_| Mutex::new(()))),
        })
    }

    /// Look up names in another way than with the name servers of this Pod.
    pub fn with_resolver(mut self, resolver: Arc<dyn Resolver>) -> Self {
        self.names = Arc::new(Names::new(resolver));
        self
    }

    pub(crate) fn lock(&self, name: &str) -> &Mutex<()> {
        &self.locks[name
            .bytes()
            .fold(0usize, |acc, b| (acc * 31 + b as usize) % self.locks.len())]
    }

    pub(crate) async fn lookup(
        &self,
        owner: &TargetOwner,
        id: Option<&ProviderTargetId>,
    ) -> Result<Option<Environment>, ProtocolError> {
        let cr = self
            .environments
            .get_opt(&name(owner))
            .await
            .map_err(unavailable)?;
        if let Some(cr) = cr {
            if cr.spec.universe_id != owner.universe_id.as_str()
                || cr.spec.environment_id != owner.environment_id.as_str()
            {
                return Err(mismatch());
            }
            if id.is_none_or(|id| Some(id.as_str()) == cr.metadata.uid.as_deref()) {
                return Ok(Some(cr));
            }
        }
        // Distinguish a known foreign UID from an expired or never-issued UID.
        if let Some(id) = id
            && self
                .environments
                .list(&ListParams::default())
                .await
                .map_err(unavailable)?
                .iter()
                .any(|e| e.metadata.uid.as_deref() == Some(id.as_str()))
        {
            return Err(mismatch());
        }
        Ok(None)
    }

    pub(crate) async fn inspect(
        &self,
        owner: TargetOwner,
        cr: Environment,
    ) -> Result<(TargetObservation, Option<SocketAddr>), ProtocolError> {
        let resource = pod::pod_name(&cr.uid().unwrap_or_default());
        let ((mut obs, addr), policy) =
            tokio::try_join!(self.inspect_workload(owner, &cr), async {
                self.policies.get_opt(&resource).await.map_err(unavailable)
            },)?;
        if obs.phase != TargetPhase::Closing {
            self.observe_policy(&cr, policy.as_ref(), &mut obs);
        }
        if !matches!(
            obs.phase,
            TargetPhase::Closing | TargetPhase::Closed | TargetPhase::Failed
        ) {
            obs.ingress = self.publication(&cr).map(|p| p.ingress);
        }
        Ok((obs, addr))
    }

    async fn inspect_workload(
        &self,
        owner: TargetOwner,
        cr: &Environment,
    ) -> Result<(TargetObservation, Option<SocketAddr>), ProtocolError> {
        let uid = cr
            .uid()
            .ok_or_else(|| ProtocolError::internal("environment missing UID"))?;
        let id = ProviderTargetId::new(&uid)
            .map_err(|_| ProtocolError::internal("invalid environment UID"))?;
        let mut obs = observation(owner, Some(id), TargetPhase::Provisioning);
        if cr.metadata.deletion_timestamp.is_some() {
            obs.phase = TargetPhase::Closing;
            return Ok((obs, None));
        }
        if let Some(failure) = cr.status.as_ref().and_then(|s| s.failure.as_ref()) {
            obs.phase = TargetPhase::Failed;
            obs.message = DescriptiveText::lossy(failure);
            return Ok((obs, None));
        }
        if cr.spec.template.workspace.is_some() {
            let live = self.persistent_resources(&uid).await.map_err(unavailable)?;
            let address = live.observe(cr, &mut obs);
            return Ok((obs, address));
        }
        let pod = self
            .pods
            .get_opt(&pod::pod_name(&uid))
            .await
            .map_err(unavailable)?;
        let address = Self::observe_ephemeral(cr, pod.as_ref(), &mut obs);
        Ok((obs, address))
    }

    fn observe_ephemeral(
        cr: &Environment,
        pod: Option<&Pod>,
        obs: &mut TargetObservation,
    ) -> Option<SocketAddr> {
        if let Some(failure) = pod::failure(cr, pod) {
            obs.phase = TargetPhase::Failed;
            obs.message = DescriptiveText::lossy(&failure);
        } else if let Some(pod) = pod
            && cr
                .status
                .as_ref()
                .and_then(|s| s.pod_uid.as_ref())
                .is_some()
            && pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running")
        {
            if let Some(addr) = pod::address(pod) {
                obs.phase = TargetPhase::Active;
                obs.power = Some(PowerState::Running);
                return Some(addr);
            }
            obs.message = DescriptiveText::lossy("waiting for a private Pod IP");
        } else {
            obs.message = DescriptiveText::lossy(pod::pending_reason(pod));
        }
        None
    }

    // One synchronous snapshot per lookup. Never keep a guard over an await,
    // a guest connection or the next handshake check.
    fn cached_route(
        &self,
        owner: TargetOwner,
        id: ProviderTargetId,
        hostname: Option<&str>,
    ) -> Result<PodRoute, DataRouteRefusal> {
        let gone = DataRouteRefusal::Gone {};
        let booting = DataRouteRefusal::Booting {};
        let snapshot = self.cache.snapshot().ok_or(booting.clone())?;
        let key = name(&owner);
        let cr = snapshot.environment(&key).ok_or(gone.clone())?;
        if cr.metadata.uid.as_deref() != Some(id.as_str())
            || cr.spec.universe_id != owner.universe_id.as_str()
            || cr.spec.environment_id != owner.environment_id.as_str()
            || cr.metadata.deletion_timestamp.is_some()
        {
            return Err(gone);
        }
        let port = match hostname {
            Some(host) => Some(self.application_port(cr, host).ok_or(gone.clone())?),
            None => None,
        };
        let resource = pod::pod_name(id.as_str());
        let persistent = cr.spec.template.workspace.is_some();
        let name = if persistent {
            format!("{resource}-0")
        } else {
            resource.clone()
        };
        let pod = snapshot.pod(&name);
        let mut obs = observation(owner, Some(id), TargetPhase::Provisioning);
        let address = if let Some(failure) = cr.status.as_ref().and_then(|s| s.failure.as_ref()) {
            obs.phase = TargetPhase::Failed;
            obs.message = DescriptiveText::lossy(failure);
            None
        } else if persistent {
            let live = Live {
                claim: snapshot.claim(&resource).cloned(),
                service: snapshot.service(&resource).cloned(),
                set: snapshot.set(&resource).cloned(),
                pod: pod.cloned(),
            };
            live.observe(cr, &mut obs)
        } else {
            Self::observe_ephemeral(cr, pod, &mut obs)
        };
        match address {
            Some(mut addr) => {
                if let Some(port) = port {
                    addr.set_port(port)
                }
                let pod = pod.ok_or(booting.clone())?;
                Ok(PodRoute {
                    address: addr,
                    name,
                    uid: pod
                        .uid()
                        .filter(|uid| !uid.is_empty())
                        .ok_or(booting.clone())?,
                    target: cr.uid().ok_or(gone)?,
                    controller: pod
                        .owner_references()
                        .iter()
                        .find(|r| r.controller == Some(true))
                        .cloned()
                        .ok_or(booting)?,
                })
            }
            None if obs.phase == TargetPhase::Failed => Err(DataRouteRefusal::Failed {
                message: obs
                    .message
                    .unwrap_or_else(|| DescriptiveText::new("target failed").unwrap()),
            }),
            None => Err(booting),
        }
    }

    async fn read(
        &self,
        target: TargetRef,
    ) -> Result<(TargetObservation, Option<SocketAddr>), ProtocolError> {
        let cr = self
            .lookup(&target.owner, target.target_id.as_ref())
            .await?
            .ok_or_else(|| ProtocolError::not_found("target not found"))?;
        self.inspect(target.owner, cr).await
    }
}

#[async_trait::async_trait]
impl Backend for Kubernetes {
    fn ingress_enabled(&self) -> bool {
        self.application.is_some()
    }

    fn application_router(&self) -> axum::Router {
        match &self.application {
            Some(app) => environment_provider::application::router(
                app.credential.clone(),
                Duration::from_secs(5),
                Arc::new(self.clone()),
            ),
            None => axum::Router::new(),
        }
    }

    fn network_enforced(&self) -> bool {
        self.enforced
    }

    async fn set_network(
        &self,
        params: SetTargetNetworkParams,
    ) -> Result<TargetObservation, ProtocolError> {
        self.change_network(params).await
    }

    async fn ensure_ingress(
        &self,
        params: EnsureIngressParams,
    ) -> Result<TargetObservation, ProtocolError> {
        bounded(self.change_publication(params.target, Some(params.origin))).await
    }

    async fn remove_ingress(
        &self,
        params: RemoveIngressParams,
    ) -> Result<TargetObservation, ProtocolError> {
        bounded(self.change_publication(params.target, None)).await
    }

    fn metrics(&self) -> String {
        self.cache.metrics()
    }

    async fn ready(&self) -> bool {
        self.cache.ready()
    }

    async fn list(&self, _: ListTemplatesParams) -> Result<ListTemplatesResponse, ProtocolError> {
        Ok(ListTemplatesResponse {
            templates: self
                .templates
                .iter()
                .map(|template| {
                    Ok(EnvironmentTemplate {
                        network: self.enforced.then_some(NetworkSupport::Names),
                        ..template.describe()?
                    })
                })
                .collect::<anyhow::Result<_>>()
                .map_err(|_| ProtocolError::internal("invalid catalog"))?,
        })
    }

    async fn create(&self, params: CreateTargetParams) -> Result<TargetObservation, ProtocolError> {
        bounded(async {
            let _guard = self.lock(&name(&params.owner)).lock().await;
            if let Some(cr) = self.lookup(&params.owner, None).await? {
                return Ok(self.inspect(params.owner, cr).await?.0);
            }
            if params.idle.is_some() {
                return Err(ProtocolError::invalid_field(
                    "idle",
                    "idle policies are unsupported",
                ));
            }
            let template = self
                .templates
                .iter()
                .find(|t| t.template_id == params.template_id.as_str())
                .ok_or_else(|| ProtocolError::not_found("template not found"))?;
            let desired = Environment::approved(&params.owner, template.clone(), params.network);
            if desired.spec.network.is_some() {
                self.check_network_is_stored(&desired).await?;
            }
            let cr = self
                .environments
                .create(&Default::default(), &desired)
                .await
                .map_err(unavailable)?;
            self.cache.observe_local(&cr);
            self.cache.enqueue(cr.name_any());
            let id = ProviderTargetId::new(cr.uid().unwrap_or_default())
                .map_err(|_| ProtocolError::internal("invalid environment UID"))?;
            let mut created = observation(params.owner, Some(id), TargetPhase::Provisioning);
            self.observe_policy(&cr, None, &mut created);
            Ok(created)
        })
        .await
    }

    async fn get(&self, params: GetTargetParams) -> Result<TargetObservation, ProtocolError> {
        Ok(bounded(self.read(params.target)).await?.0)
    }

    async fn close(&self, params: CloseTargetParams) -> Result<TargetObservation, ProtocolError> {
        bounded(async {
            let TargetRef { owner, target_id } = params.target;
            let name = name(&owner);
            let _guard = self.lock(&name).lock().await;
            let Some(cr) = self.lookup(&owner, target_id.as_ref()).await? else {
                // Fence even an absent object against delayed watch delivery.
                // A stale close must not evict a newer target for the same owner.
                let different_target = target_id.as_ref().is_some_and(|id| {
                    self.cache.snapshot().is_some_and(|snapshot| {
                        snapshot.environment(&name).is_some_and(|cached| {
                            cached.metadata.uid.as_deref() != Some(id.as_str())
                        })
                    })
                });
                if !different_target {
                    self.cache.invalidate(&name);
                }
                return Ok(observation(owner, None, TargetPhase::Closed));
            };
            let uid = cr
                .uid()
                .ok_or_else(|| ProtocolError::internal("environment missing UID"))?;
            if cr.metadata.deletion_timestamp.is_none() {
                self.environments
                    .delete(&name, &delete(&uid))
                    .await
                    .map_err(unavailable)?;
            }
            self.cache.invalidate(&name);
            self.cache.enqueue(name);
            let id = ProviderTargetId::new(uid)
                .map_err(|_| ProtocolError::internal("invalid environment UID"))?;
            Ok(observation(owner, Some(id), TargetPhase::Closing))
        })
        .await
    }

    async fn route(&self, target: TargetRef) -> Result<SocketAddr, DataRouteRefusal> {
        let id = target.target_id.ok_or(DataRouteRefusal::Gone {})?;
        Ok(self.cached_route(target.owner, id, None)?.address)
    }

    async fn verify_route(
        &self,
        target: TargetRef,
        address: SocketAddr,
    ) -> Result<(), DataRouteRefusal> {
        let id = target.target_id.ok_or(DataRouteRefusal::Gone {})?;
        let expected = self.cached_route(target.owner, id, None)?;
        if expected.address != address {
            return Err(DataRouteRefusal::Booting {});
        }
        expected.verify(&self.pods).await
    }
}
