//! Build identity embedded in every released Lightspeed executable.

pub const GIT_SHA: &str = env!("LIGHTSPEED_BUILD_GIT_SHA");
pub const RUST_VERSION: &str = env!("LIGHTSPEED_BUILD_RUST_VERSION");
pub const TARGET: &str = env!("LIGHTSPEED_BUILD_TARGET");

/// The version of a part. Parts are released on their own, so each has one.
pub struct Part {
    pub version: &'static str,
    /// With the commit, target and compiler, for `--version`.
    pub long_version: &'static str,
}

macro_rules! part {
    ($version:literal) => {
        Part {
            version: env!($version),
            long_version: concat!(
                env!($version),
                " (git ",
                env!("LIGHTSPEED_BUILD_GIT_SHA"),
                ", ",
                env!("LIGHTSPEED_BUILD_TARGET"),
                ", ",
                env!("LIGHTSPEED_BUILD_RUST_VERSION"),
                ")"
            ),
        }
    };
}

/// The daemon and the providers of machines.
pub const ENVIRONMENTS: Part = part!("LIGHTSPEED_BUILD_ENVIRONMENTS_VERSION");
/// The server.
pub const RUNTIME: Part = part!("LIGHTSPEED_BUILD_RUNTIME_VERSION");
