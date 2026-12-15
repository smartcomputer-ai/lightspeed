#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

if [[ $# != 1 || ! $1 =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "usage: publish-kubernetes-chart.sh VERSION" >&2
  exit 2
fi
version=$1
root=${GHCR_ROOT:?GHCR_ROOT is required}
tag=${STAGING_TAG:?STAGING_TAG is required}
: "${GITHUB_ENV:?GITHUB_ENV is required}"
if [[ ! $root =~ ^ghcr\.io/[a-z0-9._-]+/[a-z0-9._-]+$ || ! $tag =~ ^staging-[a-zA-Z0-9._-]+$ ]]; then
  echo "expected a GHCR repository and a staging tag" >&2
  exit 1
fi

chart=lightspeed-kubernetes-operator
file="$chart-$version.tgz"
repo="$root/charts/$chart"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp "dist/charts/$file" "$stage/"
# Helm's OCI config is the chart metadata serialized as JSON.
python3 - "$stage/$file" "$chart" "$version" "$root" > "$stage/config.json" <<'PY'
import json
import os
import re
import sys
import tarfile

import yaml

archive, chart, version, root = sys.argv[1:]
with tarfile.open(archive, "r:gz") as package:
    metadata = yaml.safe_load(package.extractfile(f"{chart}/Chart.yaml"))
    values = yaml.safe_load(package.extractfile(f"{chart}/values.yaml"))
if metadata["name"] != chart or metadata["version"] != version or metadata["appVersion"] != version:
    sys.exit("chart name or version mismatch")
image = values.get("image", "")
if not re.fullmatch(re.escape(root) + r"/provider-kubernetes@sha256:[0-9a-f]{64}", image):
    sys.exit("expected a digest-pinned Kubernetes provider image from the release repository")
if image != os.environ.get("LIGHTSPEED_PROVIDER_KUBERNETES_IMAGE", image):
    sys.exit("chart image differs from release image")
print(json.dumps(metadata))
PY

# Helm push would immediately assign the release version tag. Promote only
# after the complete bundle has been verified by the release workflow.
(
  cd "$stage"
  oras push --config config.json:application/vnd.cncf.helm.config.v1+json \
    --export-manifest manifest.json "$repo:$tag" \
    "$file:application/vnd.cncf.helm.chart.content.v1.tar+gzip"
)
digest="sha256:$(sha256sum "$stage/manifest.json" | cut -d' ' -f1)"
if [[ $(oras resolve "$repo:$tag") != "$digest" ]]; then
  echo "staged Helm manifest digest mismatch" >&2
  exit 1
fi
echo "LIGHTSPEED_KUBERNETES_CHART_URL=oci://$repo@$digest" >> "$GITHUB_ENV"
