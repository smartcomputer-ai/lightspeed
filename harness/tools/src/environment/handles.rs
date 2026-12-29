//! Compact model references; canonical IDs remain the routing and storage identity.

use harness::BlobRef;

pub fn environment_handle(id: &str) -> String {
    if id.len() <= 24 && !id.starts_with("env:") {
        return id.to_owned();
    }
    let digest = BlobRef::from_bytes(id.as_bytes());
    let hex = id
        .strip_prefix("environment_")
        .filter(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or_else(|| {
            digest
                .as_str()
                .strip_prefix("sha256:")
                .expect("sha256 reference")
        });
    format!("env:{}", &hex[..12])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_ids_get_a_short_handle() {
        assert_eq!(
            environment_handle("environment_9288e327bf634829b5127c7a14809ce9"),
            "env:9288e327bf63"
        );
        assert_eq!(environment_handle("ci"), "ci");
    }
}
