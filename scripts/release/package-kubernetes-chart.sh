#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

if [[ $# != 2 || ! $1 =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "usage: package-kubernetes-chart.sh VERSION IMAGE" >&2
  exit 2
fi
version=$1
image=$2
# Standalone builds may use a local tag. Publication requires a GHCR digest.
if [[ ! $image =~ ^[a-zA-Z0-9][a-zA-Z0-9._/:-]*(@sha256:[0-9a-f]{64})?$ ]]; then
  echo "invalid Kubernetes provider image" >&2
  exit 1
fi

chart=lightspeed-kubernetes-operator
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp -R "charts/$chart" "$stage/"
printf '\nimage: "%s"\n' "$image" >> "$stage/$chart/values.yaml"
mkdir -p dist/charts
helm package "$stage/$chart" --version "$version" --app-version "$version" --destination dist/charts
