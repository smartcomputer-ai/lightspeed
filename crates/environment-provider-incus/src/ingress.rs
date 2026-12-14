//! Provider-owned hostname allocation.

use environment_protocol::{control::ingress::IngressOrigin, routes::PublicUrl};

use crate::{Config, incus::OwnedTarget};

pub fn hostname(
    target: &OwnedTarget,
    public_base_url: &str,
    origin: IngressOrigin,
) -> anyhow::Result<String> {
    let base = reqwest::Url::parse(public_base_url)?;
    let domain = base
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("ingress publicBaseUrl has no host"))?;
    let label = environment_protocol::application::hostname_label(
        target.owner.universe_id.as_str(),
        target.owner.environment_id.as_str(),
        origin == IngressOrigin::Isolated,
    );
    Ok(format!("{label}.{domain}"))
}

pub fn public_endpoint(config: &Config, hostname: &str) -> anyhow::Result<PublicUrl> {
    let ingress = config
        .ingress
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("provider ingress is not configured"))?;
    let mut base = reqwest::Url::parse(&ingress.public_base_url)?;
    base.set_host(Some(hostname))
        .map_err(|_| anyhow::anyhow!("invalid ingress hostname"))?;
    Ok(PublicUrl::new(base.origin().ascii_serialization())?)
}

/// The hostname the provider allocates for the target.
pub fn allocated_hostname(
    config: &Config,
    target: &OwnedTarget,
    origin: IngressOrigin,
) -> anyhow::Result<String> {
    let ingress = config
        .ingress
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("provider ingress is not configured"))?;
    hostname(target, &ingress.public_base_url, origin)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{incus::InstanceStatus, policy};

    pub(crate) fn target() -> OwnedTarget {
        let owner = policy::tests::owner("universe-a", "environment-a");
        OwnedTarget {
            target_id: policy::instance_name(&owner).try_into().unwrap(),
            owner,
            template_id: "template-a".to_owned(),
            idle: None,
            status: InstanceStatus::Running,
            ipv4_address: Some("10.0.0.2".to_owned()),
            ingress_origin: None,
            invalid_ingress: false,
            ingress_hostname: None,
            ingress_port: None,
            location: Some("member-a".to_owned()),
        }
    }

    #[test]
    fn hostname_is_stable_and_does_not_expose_tenant_ids() {
        let allocated = hostname(
            &target(),
            "https://env.example.com",
            IngressOrigin::Original,
        )
        .expect("hostname");
        assert_eq!(allocated, "fe3b0f7f859e0de2654e.env.example.com");
        assert!(!allocated.contains("universe-a"));
        assert_eq!(
            allocated,
            hostname(
                &target(),
                "https://env.example.com",
                IngressOrigin::Original
            )
            .unwrap()
        );
    }
}
