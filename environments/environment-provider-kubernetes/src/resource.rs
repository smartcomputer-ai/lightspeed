use crate::config::Template;
use environment_protocol::control::target::TargetOwner;
use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const FINALIZER: &str = "environments.lightspeed.ai/cleanup";
pub(crate) const MANAGER: &str = "lightspeed-provider-kubernetes";
pub(crate) const MANAGED_BY: &str = "app.kubernetes.io/managed-by";
pub(crate) const TARGET_ID: &str = "environments.lightspeed.ai/target-id";

#[expect(
    clippy::duplicated_attributes,
    reason = "each kube print column requires its own type"
)]
#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, KubeSchema)]
#[kube(
    group = "environments.lightspeed.ai",
    version = "v1alpha1",
    kind = "LightspeedEnvironment",
    plural = "lightspeedenvironments",
    shortname = "lsenv",
    printcolumn(
        name = "Environment",
        type_ = "string",
        json_path = ".spec.environmentId"
    ),
    printcolumn(
        name = "Template",
        type_ = "string",
        json_path = ".spec.template.templateId"
    ),
    printcolumn(name = "Failure", type_ = "string", json_path = ".status.failure"),
    printcolumn(
        name = "Age",
        type_ = "date",
        json_path = ".metadata.creationTimestamp"
    ),
    namespaced,
    status = "EnvironmentStatus"
)]
#[x_kube(validation = "self == oldSelf")]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSpec {
    pub universe_id: String,
    pub environment_id: String,
    pub template: Template,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentStatus {
    pub pod_uid: Option<String>,
    pub pvc_uid: Option<String>,
    pub stateful_set_uid: Option<String>,
    pub service_uid: Option<String>,
    pub failure: Option<String>,
}

pub(crate) fn name(owner: &TargetOwner) -> String {
    let digest = Sha256::new()
        .chain_update(owner.universe_id.as_str())
        .chain_update([0])
        .chain_update(owner.environment_id.as_str())
        .finalize();
    format!("ls-{}", hex::encode(&digest[..28]))
}

impl LightspeedEnvironment {
    pub(crate) fn approved(owner: &TargetOwner, template: Template) -> Self {
        let mut cr = Self::new(
            &name(owner),
            EnvironmentSpec {
                universe_id: owner.universe_id.to_string(),
                environment_id: owner.environment_id.to_string(),
                template,
            },
        );
        cr.metadata.finalizers = Some(vec![FINALIZER.into()]);
        cr.metadata.labels = Some([(MANAGED_BY.into(), MANAGER.into())].into());
        cr
    }
}
