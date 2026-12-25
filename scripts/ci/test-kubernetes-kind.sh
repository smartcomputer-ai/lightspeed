#!/usr/bin/env bash
# Run only against a fresh, isolated cluster. Never use the runner's kubeconfig.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
source release/metadata.env
version=$LIGHTSPEED_ENVIRONMENTS_VERSION
sha=$(git rev-parse HEAD)
cluster="ls-$(openssl rand -hex 6)"
operator="local.test/provider-kubernetes:$cluster"
guest="local.test/envd:$cluster"
work=$(mktemp -d)
export KUBECONFIG="$work/config"
cleanup() {
  status=$?
  trap - EXIT
  set +e
  if ((status != 0)) && [[ -s "$KUBECONFIG" ]]; then
    kubectl -n operator logs deployment/ls-test --tail=40
    kubectl -n workloads get pods,pvc,sts,lsenv
  fi
  if [[ -n ${forward:-} ]]; then kill "$forward"; fi
  kind delete cluster --name "$cluster"
  docker image rm "$operator" "$guest" >/dev/null 2>&1
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT

# Reuse the workspace test build, but exercise the actual release Dockerfile.
cargo build --locked -p environment-provider-kubernetes -p environment-daemon
bin="${CARGO_TARGET_DIR:-target}/debug"
mkdir -p "$work/operator/dist/bin" "$work/guest"
strip -o "$work/operator/dist/bin/lightspeed-provider-kubernetes" "$bin/lightspeed-provider-kubernetes"
strip -o "$work/guest/lightspeed-envd" "$bin/lightspeed-envd"
docker build -t "$operator" --build-arg "LIGHTSPEED_RELEASE_VERSION=$version" \
  --build-arg "LIGHTSPEED_GIT_SHA=$sha" -f release/kubernetes-operator.Dockerfile "$work/operator"
docker run --rm "$operator" --version | grep -F "$sha"
docker run --rm "$operator" export-crd | diff -u environments/charts/lightspeed-kubernetes-operator/crds/lightspeedenvironments.yaml -
# This fixture is local to the test and never published as a workload image.
docker build -t "$guest" -f - "$work/guest" <<'DOCKER'
FROM debian:13-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
COPY lightspeed-envd /usr/local/bin/lightspeed-envd
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/lightspeed-envd"]
DOCKER
scripts/release/package-kubernetes-chart.sh "$version" "$operator"
kind create cluster --name "$cluster" --kubeconfig "$KUBECONFIG" --wait 90s \
  --image kindest/node@sha256:7416a61b42b1662ca6ca89f02028ac133a309a2a30ba309614e8ec94d976dc5a
kind load docker-image --name "$cluster" "$operator" "$guest"
# The catalog accepts only digest refs. Use containerd's imported manifest,
# not Docker's local config ID (they differ on classic Docker stores).
ctr=(docker exec "$cluster-control-plane" ctr -n k8s.io images)
digest=$("${ctr[@]}" ls | awk -v ref="$guest" '$1 == ref {print $3}')
[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
image="${guest%:*}@$digest"
"${ctr[@]}" tag --force "$guest" "$image"
kubectl create namespace workloads
kubectl label namespace workloads pod-security.kubernetes.io/enforce=restricted
kubectl create namespace operator
export LIGHTSPEED_KUBERNETES_CREDENTIAL_FILE="$work/token"
openssl rand -hex 32 > "$work/token"
kubectl -n operator create secret generic provider --from-file="credential=$work/token"
helm install test "dist/charts/lightspeed-kubernetes-operator-$version.tgz" \
  --namespace operator --wait --timeout 2m -f - <<VALUES
workloadNamespace: workloads
credentialSecret: {name: provider}
templates:
  - templateId: ephemeral
    displayName: Ephemeral
    image: $image
    cpu: 250m
    memory: 256Mi
    ephemeralStorage: 100Mi
  - templateId: persistent
    displayName: Persistent
    image: $image
    cpu: 250m
    memory: 256Mi
    ephemeralStorage: 100Mi
    workspace: {size: 1Gi, storageClassName: standard}
VALUES
# The file has to exist before the loop below reads it.
: >"$work/forward.log"
kubectl -n operator port-forward --address 127.0.0.1 svc/ls-test :8080 >"$work/forward.log" 2>&1 &
forward=$!
for _ in {1..50}; do
  port=$(sed -nE 's/^Forwarding from 127\.0\.0\.1:([0-9]+) .*/\1/p' "$work/forward.log")
  if [[ -n $port ]]; then break; fi
  sleep 0.2
done
[[ -n $port ]] || { cat "$work/forward.log"; exit 1; }
export LIGHTSPEED_KUBERNETES_CONTROLLER_URL="ws://127.0.0.1:$port/control"
export LIGHTSPEED_KUBERNETES_TEMPLATE_ID=ephemeral
export LIGHTSPEED_KUBERNETES_PERSISTENT_TEMPLATE_ID=persistent
export LIGHTSPEED_KUBERNETES_WORKLOAD_NAMESPACE=workloads
timeout 240 cargo test --locked -p environment-provider-kubernetes --test kubernetes_live -- --ignored
