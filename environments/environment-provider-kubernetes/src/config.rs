use std::{collections::BTreeSet, net::SocketAddr, path::PathBuf};

use anyhow::{Result, ensure};
use environment_protocol::{
    control::template::{EnvironmentTemplate, TemplateResources},
    ids::TemplateId,
    metadata::{DisplayName, Metadata},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::network::{EgressRule, Installation};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub namespace: String,
    pub credential_file: PathBuf,
    pub templates: Vec<Template>,
    pub application_base_url: Option<String>,
    #[serde(default)]
    pub workload_image_pull_secrets: Vec<PullSecret>,
    /// What machines may reach at most, as the egress rules of a
    /// NetworkPolicy. Without a rule, nothing.
    #[serde(default)]
    pub workload_egress: Vec<EgressRule>,
    #[serde(default)]
    pub network_policies: NetworkPolicies,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkPolicies {
    /// The administrator has seen that the cluster enforces them. Some
    /// network plugins ignore them without an error, which cannot be told
    /// from here.
    #[serde(default)]
    pub enforced: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullSecret {
    pub name: String,
}

fn valid_dns_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

impl Config {
    pub(crate) fn application_origin(&self) -> Result<Option<url::Url>> {
        let Some(raw) = self.application_base_url.as_deref() else {
            return Ok(None);
        };
        let invalid = "applicationBaseUrl must be an HTTPS DNS origin";
        let url = url::Url::parse(raw).map_err(|_| anyhow::anyhow!(invalid))?;
        let domain = url.domain().ok_or_else(|| anyhow::anyhow!(invalid))?;
        // Reserve room for the longest (isolated) label and its separator.
        ensure!(
            url.scheme() == "https"
                && url.port() != Some(0)
                && domain.len() <= 230
                && valid_dns_name(domain)
                && domain.split('.').all(|label| label.len() <= 63)
                && raw.strip_prefix("https://").is_some_and(|authority| {
                    let authority = authority.strip_suffix('/').unwrap_or(authority);
                    !authority.ends_with(':')
                        && authority
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
                }),
            "{invalid}"
        );
        Ok(Some(url))
    }

    pub fn validate(&self) -> Result<()> {
        let ns = &self.namespace;
        ensure!(
            (1..=63).contains(&ns.len())
                && !ns.starts_with('-')
                && !ns.ends_with('-')
                && ns
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid workload namespace"
        );
        for secret in &self.workload_image_pull_secrets {
            ensure!(
                valid_dns_name(&secret.name),
                "invalid workload image pull secret name"
            );
        }
        Installation::new(self.workload_egress.clone())?;
        ensure!(!self.templates.is_empty(), "empty catalog");
        let origin = self.application_origin()?;
        let mut ids = BTreeSet::new();
        for t in &self.templates {
            t.describe()?;
            ensure!(
                t.application_port.is_none() || origin.is_some(),
                "applicationPort requires applicationBaseUrl"
            );
            ensure!(ids.insert(&t.template_id), "duplicate template id");
        }
        Ok(())
    }

    pub async fn credential(&self) -> Result<String> {
        let file = tokio::fs::read_to_string(&self.credential_file).await?;
        let token = file.trim_end_matches(['\r', '\n']);
        ensure!(
            (1..=4096).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
            "expected 1–4096 visible ASCII bytes in credential file"
        );
        Ok(token.to_owned())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Template {
    pub template_id: String,
    pub display_name: String,
    pub image: String,
    pub cpu: String,
    pub memory: String,
    pub ephemeral_storage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1024, max = 65535), transform = port_schema)]
    pub application_port: Option<u16>,
}

fn port_schema(schema: &mut schemars::Schema) {
    // The API server uses the numeric bounds and warns on Rust's uint16 format.
    schema.remove("format");
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Workspace {
    pub size: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_class_name: Option<String>,
}

fn positive(value: &str) -> Result<u64> {
    ensure!(
        value.bytes().all(|b| b.is_ascii_digit()),
        "expected integer resource quantity"
    );
    let n = value.parse::<u64>()?;
    ensure!(n > 0 && n <= i64::MAX as u64, "invalid resource quantity");
    Ok(n)
}

fn bytes(value: &str) -> Result<u64> {
    for (suffix, scale) in [
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1u64 << 40),
        ("", 1),
    ] {
        if let Some(n) = value.strip_suffix(suffix) {
            return positive(n)?
                .checked_mul(scale)
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or_else(|| anyhow::anyhow!("resource quantity overflow"));
        }
    }
    unreachable!()
}

impl Template {
    pub fn describe(&self) -> Result<EnvironmentTemplate> {
        ensure!(
            self.image
                .split_once("@sha256:")
                .is_some_and(|(image, digest)| !image.is_empty()
                    && image
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b))
                    && digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
            "template image must be pinned by sha256 digest"
        );
        ensure!(
            self.application_port
                .is_none_or(|port| port >= 1024 && port != crate::pod::PORT),
            "applicationPort must be 1024..65535 excluding the envd port"
        );
        let vcpus = match self.cpu.strip_suffix('m') {
            Some(milli) => {
                let m = positive(milli)?;
                if m.is_multiple_of(1000) {
                    Some((m / 1000).try_into()?)
                } else {
                    None
                }
            }
            None => Some(positive(&self.cpu)?.try_into()?),
        };
        let ephemeral_bytes = bytes(&self.ephemeral_storage)?;
        let (disk, metadata) = match &self.workspace {
            Some(workspace) => {
                ensure!(
                    workspace
                        .storage_class_name
                        .as_deref()
                        .is_none_or(valid_dns_name),
                    "invalid workspace storage class"
                );
                (
                    bytes(&workspace.size)?,
                    Metadata::new([("workspace".into(), "persistent".into())].into())?,
                )
            }
            None => (ephemeral_bytes, Metadata::default()),
        };
        Ok(EnvironmentTemplate {
            template_id: TemplateId::new(&self.template_id)?,
            display_name: DisplayName::new(&self.display_name)?,
            description: None,
            power_states: vec![],
            public_ingress: self.application_port.is_some(),
            // Depends on the cluster and not on the template.
            network: None,
            hidden_secrets: false,
            idle: None,
            deprecated: false,
            metadata,
            resources: Some(TemplateResources {
                vcpus,
                memory_bytes: Some(bytes(&self.memory)?),
                disk_bytes: Some(disk),
            }),
        })
    }
}
