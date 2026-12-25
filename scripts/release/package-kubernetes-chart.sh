#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

if [[ $# -lt 2 || $# -gt 3 || ! $1 =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "usage: package-kubernetes-chart.sh VERSION IMAGE [OUTPUT_DIRECTORY]" >&2
  exit 2
fi
version=$1
image=$2
output=${3:-dist/charts}
# Standalone builds may use a local tag. Publication requires a GHCR digest.
if [[ ! $image =~ ^[a-zA-Z0-9][a-zA-Z0-9._/:-]*(@sha256:[0-9a-f]{64})?$ ]]; then
  echo "invalid Kubernetes provider image" >&2
  exit 1
fi

chart=lightspeed-kubernetes-operator
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp -R "environments/charts/$chart" "$stage/"
printf '\nimage: "%s"\n' "$image" >> "$stage/$chart/values.yaml"
mkdir -p "$output"
helm package "$stage/$chart" --version "$version" --app-version "$version" --destination "$output"
