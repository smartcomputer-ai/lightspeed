#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
source release/metadata.env

version="${LIGHTSPEED_RELEASE_VERSION:-$LIGHTSPEED_PRODUCT_VERSION}"
git_sha="${LIGHTSPEED_GIT_SHA:-$(git rev-parse HEAD)}"
image="${1:-lightspeed-kubernetes-operator:$version}"
binary=lightspeed-provider-kubernetes

export LIGHTSPEED_RELEASE_VERSION="$version" LIGHTSPEED_GIT_SHA="$git_sha"
CARGO_BUILD_JOBS=4 cargo build --release --locked -p environment-provider-kubernetes \
  --target "$LIGHTSPEED_RELEASE_TARGET"
mkdir -p dist/bin
install -m 0755 "${CARGO_TARGET_DIR:-target}/$LIGHTSPEED_RELEASE_TARGET/release/$binary" "dist/bin/$binary"

docker build --file release/kubernetes-operator.Dockerfile \
  --build-arg "LIGHTSPEED_RELEASE_VERSION=$version" \
  --build-arg "LIGHTSPEED_GIT_SHA=$git_sha" \
  --tag "$image" .
LIGHTSPEED_PROVIDER_KUBERNETES_IMAGE="$image" EXPECTED_SHA="$git_sha" \
  scripts/release/smoke-images.sh --operator-only
scripts/release/package-kubernetes-chart.sh "$version" "$image"
