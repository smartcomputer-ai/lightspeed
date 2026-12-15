#!/usr/bin/env bash
# Linux x86-64 tools used for packaging and the optional disposable cluster.
set -euo pipefail
bin=$(mktemp -d "${RUNNER_TEMP:?}/operator-tools.XXXXXXXX")
cd "$bin"
fetch() {
  curl --fail --silent --show-error --location --retry 3 --output "$1" "$2"
  echo "$3  $1" | sha256sum --check --strict
}
fetch helm.tar.gz https://get.helm.sh/helm-v3.18.6-linux-amd64.tar.gz \
  3f43c0aa57243852dd542493a0f54f1396c0bc8ec7296bbb2c01e802010819ce
tar -xzf helm.tar.gz --strip-components=1 linux-amd64/helm
./helm version --short
if [[ "${1:-}" == --with-kind ]]; then
  fetch kind https://github.com/kubernetes-sigs/kind/releases/download/v0.30.0/kind-linux-amd64 \
    517ab7fc89ddeed5fa65abf71530d90648d9638ef0c4cde22c2c11f8097b8889
  fetch kubectl https://dl.k8s.io/release/v1.34.0/bin/linux/amd64/kubectl \
    cfda68cba5848bc3b6c6135ae2f20ba2c78de20059f68789c090166d6abc3e2c
  chmod +x kind kubectl
fi
echo "$bin" >> "${GITHUB_PATH:?}"
