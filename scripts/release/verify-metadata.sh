#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
source release/metadata.env

# Tools outside of ours read these versions from their own files.
for version in "$LIGHTSPEED_ENVIRONMENTS_VERSION" "$LIGHTSPEED_RUNTIME_VERSION" "$LIGHTSPEED_PACKAGES_VERSION"; do
  if [[ ! "$version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "expected a version such as 0.16.0, not $version" >&2
    exit 1
  fi
done
grep -Fx "appVersion: \"$LIGHTSPEED_ENVIRONMENTS_VERSION\"" environments/charts/lightspeed-kubernetes-operator/Chart.yaml >/dev/null
grep -Fx "version = \"$LIGHTSPEED_PACKAGES_VERSION\"" sdks/python/pyproject.toml >/dev/null
grep -Fx -A1 'name = "lightspeed-ai-sdk"' sdks/python/uv.lock | grep -Fx "version = \"$LIGHTSPEED_PACKAGES_VERSION\"" >/dev/null
cargo metadata --locked --offline --no-deps --format-version 1 >/dev/null

grep -F "channel = \"$LIGHTSPEED_RELEASE_RUST_VERSION\"" rust-toolchain.toml >/dev/null
grep -F "pub const REQUIRED_SCHEMA_REVISION: i64 = $LIGHTSPEED_SCHEMA_REVISION;" \
  runtime/store-pg/src/migrations.rs >/dev/null
grep -F "pub const HTTP_CONTRACT_REVISION: &str = \"$LIGHTSPEED_HTTP_CONTRACT_REVISION\";" \
  api/src/http_contract.rs >/dev/null
grep -F "pub const ENVD_PROTOCOL_VERSION: u32 = $LIGHTSPEED_ENVD_PROTOCOL_VERSION;" \
  environments/environment-protocol/src/version.rs >/dev/null
grep -F "pub const CONTROLLER_PROTOCOL_VERSION: u32 = $LIGHTSPEED_CONTROLLER_PROTOCOL_VERSION;" \
  environments/environment-protocol/src/version.rs >/dev/null
if [[ ! "$LIGHTSPEED_ENVD_TARGET" =~ -linux-musl$ ]]; then
  echo "LIGHTSPEED_ENVD_TARGET must be a static musl target" >&2
  exit 1
fi
grep -F "rustup target add $LIGHTSPEED_ENVD_TARGET" release/build-env.Dockerfile >/dev/null
test "$LIGHTSPEED_ENVD_TARGETS" = "$LIGHTSPEED_ENVD_TARGET,x86_64-pc-windows-msvc"
grep -F "$LIGHTSPEED_RELEASE_BUILD_BASE_IMAGE" release/build-env.Dockerfile >/dev/null
