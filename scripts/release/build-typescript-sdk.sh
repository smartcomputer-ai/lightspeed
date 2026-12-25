#!/usr/bin/env bash
# Packs the TypeScript SDK as npm gets it, with its version.
#   scripts/release/build-typescript-sdk.sh <output directory, from the root of the repository>
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
source release/metadata.env
out_dir=${1:?usage: build-typescript-sdk.sh <output directory>}
mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
git_sha="${LIGHTSPEED_GIT_SHA:-$(git rev-parse HEAD)}"

# The package is built outside of the workspace, with its own lock file, so that a
# dependency it does not declare fails here.
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp -R sdks/typescript "$stage/sdk"
rm -rf "$stage/sdk/node_modules" "$stage/sdk/dist"
node scripts/release/stage-npm-package.mjs "$stage/sdk" "$LIGHTSPEED_PACKAGES_VERSION" "$git_sha"
cd "$stage/sdk"
npm ci --ignore-scripts
npm pack --pack-destination "$out_dir"

for entry in package/package.json package/release.json package/dist/index.js package/schema/api.schema.json; do
  tar -tzf "$out_dir/lightspeed-ai-sdk-$LIGHTSPEED_PACKAGES_VERSION.tgz" "$entry" >/dev/null
done
