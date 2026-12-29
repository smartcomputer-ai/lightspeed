# Networking and ingress

This page describes the network connections between Lightspeed and the machines
that agents use: what must be reachable, what must stay private, how to limit what
machines in Kubernetes may reach, and how to open a web application that runs on a
machine. It is for the person who runs the deployment. People who use a machine set
where it may connect to under [Limit what a machine can reach](network-access.md).

## Follow an environment operation

```mermaid
flowchart LR
  Worker[Runtime worker] -->|Private route with token|Gateway[Environment gateway]
  Registered[Registered daemon] -->|Dials out|Gateway
  Gateway -->|Dials|External[External daemon]
  Gateway -->|Data route|Provider[Provider]
  Provider -->|Private network|Guest[Daemon in the machine]
```

All file and process operations pass through the **environment gateway**, a role
of the runtime. It listens on `LIGHTSPEED_ENVIRONMENT_GATEWAY_BIND`, by default
`127.0.0.1:18083`. A registered daemon dials out to it. The gateway itself dials
external daemons and providers.

## Publish the routes for registered daemons

Machines outside the private network need two paths of the environment gateway,
through a proxy with HTTPS and WebSockets:

| Path | Purpose |
| --- | --- |
| `/environments/connect` | The daemon's permanent control connection |
| `/environments/data` | More connections from the daemon, opened when a tool needs them |

Keep everything else on this listener private. `/environments/routes/` serves the
workers and `/environments/peer/` the other gateways, so refuse both at the public
edge. [Self-hosting](../deployment/self-hosting.md#configure-the-public-edge) shows
a proxy configuration.

- Publish both paths on the same host and under the same prefix. The daemon
  derives the data path from its connect URL. If only the first one works, the
  machine shows as `ready`, but every operation fails.
- Daemons sign the origin that they dial. The gateway accepts the origin in
  `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL` and those of the URLs in
  `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`, and refuses all others.
- Use `wss://`. The daemon accepts `ws://` only toward loopback, unless you set
  `LIGHTSPEED_ENVD_ALLOW_INSECURE_GATEWAY` for a private network that you trust.
- For a private certificate authority, set `LIGHTSPEED_ENVD_CA_FILE` on the
  daemon.

Every proxy on the way must forward WebSocket pings, allow at least 60 seconds
without data, and accept messages of up to 16 MiB.

## Run several gateway replicas

Workers and daemons can use one load-balanced address for several environment
gateways. A daemon's connections may then end at different replicas, which pass
the data on to each other. Each replica needs:

- `LIGHTSPEED_ENVIRONMENT_GATEWAY_PEER_URL`: its own address, at which the other
  replicas reach it directly;
- `LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN`: the same secret on all replicas and
  workers.

In a Kubernetes Deployment with IPv4, a replica can derive its address:

```yaml
env:
  - name: POD_IP
    valueFrom:
      fieldRef:
        fieldPath: status.podIP
  - name: LIGHTSPEED_ENVIRONMENT_GATEWAY_PEER_URL
    value: "http://$(POD_IP):18083"
```

Allow traffic between the gateways on that port, and use `/ready` as the readiness
check. A single gateway needs no peer URL.

Workers in other processes find the gateway through
`LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` and send the same token. See the
[environment-variable reference](../reference/environment-variables.md).

## Reach external daemons and providers

**External daemons** listen without authentication or TLS. Protect them with the
network. The address must be reachable from the environment gateway: in a
container, `127.0.0.1` is the container itself. A narrow filesystem root does not
make a daemon safe to publish, because it also runs commands. The runtime allows
external environments only with `LIGHTSPEED_ALLOW_EXTERNAL_ENVIRONMENTS=true`.

**Providers** need these connections:

- The environment gateway reaches the provider's controller and data routes.
- The provider reaches the daemon in each machine, on Incus normally port 19091
  of the guest's IPv4 address. This listener has no authentication either, so
  keep the guest networks private.
- The Incus provider also reaches the Incus API. It uses one managed bridge per
  universe on a single server, and one OVN network per universe in a cluster. See
  [Incus VMs](incus-vms.md).

## Restrict machines in Kubernetes

[Limit what a machine can reach](network-access.md) shows how to restrict a machine.
In Kubernetes, the provider gives each machine a NetworkPolicy of its own with
everything that it may reach. What it may allow at most, you set in the values of the
[Helm chart](../../environments/charts/lightspeed-kubernetes-operator/):

```yaml
workloadEgress:
  # Name lookups, in a rule of their own.
  - to:
      - namespaceSelector:
          matchLabels: { kubernetes.io/metadata.name: kube-system }
        podSelector:
          matchLabels: { k8s-app: kube-dns }
    ports:
      - { protocol: UDP, port: 53 }
      - { protocol: TCP, port: 53 }
  - to:
      - ipBlock:
          cidr: 0.0.0.0/0
          except: [10.0.0.0/8, 169.254.0.0/16]
    ports:
      - port: 443
  - to:
      - ipBlock: { cidr: 10.20.0.0/16 }
    ports:
      - port: 5432
networkPolicies:
  enforced: false
```

`workloadEgress` has the format of the `egress` rules of a NetworkPolicy. Without a
rule, machines reach nothing.

| The network of the machine | What it reaches |
| --- | --- |
| `open`, which is the default | Exactly what `workloadEgress` allows |
| `restricted` | Its own destinations, as far as `workloadEgress` allows them, and nothing else |

A destination that `workloadEgress` does not allow is reported as `blocked`, with the
reason. If it allows only some of the ports or addresses, those work, and the message
names the others. Rules that select pods or namespaces can't be compared with an
address, so they never allow a destination.

**A firewall around the cluster stays separate.** Lightspeed neither reads nor changes
it. A destination has to be allowed in both places.

### Check that the cluster enforces policies

Some network plugins ignore a NetworkPolicy without any error, and some apply it to a
new pod too late. The provider can't notice either. It therefore accepts `restricted`
machines only after you have checked the cluster and set `networkPolicies.enforced` to
`true`. This check needs a few minutes and removes everything again:

```bash
kubectl create namespace policy-test
kubectl -n policy-test run server --image=busybox:1.37 -- httpd -f -p 8080
kubectl -n policy-test run client --image=busybox:1.37 -- sleep 3600
kubectl -n policy-test wait --for=condition=Ready pod --all
server=$(kubectl -n policy-test get pod server -o jsonpath='{.status.podIP}')

# 1. Without a policy
kubectl -n policy-test exec client -- nc -z -w 5 "$server" 8080 && echo open

kubectl -n policy-test apply -f - <<'YAML'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: nothing
spec:
  podSelector: {}
  policyTypes: [Egress]
YAML
sleep 10

# 2. A pod that runs already
kubectl -n policy-test exec client -- nc -z -w 5 "$server" 8080 || echo blocked

# 3. A new pod, from its first moment
kubectl -n policy-test run new --image=busybox:1.37 --restart=Never -- sh -c \
  "for i in 1 2 3 4 5; do nc -z -w 1 $server 8080 && echo open; sleep 1; done; echo done"
sleep 20
kubectl -n policy-test logs new

kubectl delete namespace policy-test
```

| It prints, besides messages of `kubectl` | Meaning |
| --- | --- |
| `open`, `blocked`, `done` | The cluster enforces policies. Set `enforced: true`. |
| `open`, `open`, … | Policies have no effect. Use another network plugin, such as Calico or Cilium. |
| `open`, `blocked`, `open`, … `done` | New pods start without rules. In a test, the plugin built into k3s left them open for about a second. Don't set `enforced`. |

If a cluster has several kinds of nodes, check each of them. Don't add other policies
with `egress` rules to the namespace of the machines: policies only add up, so such a
rule opens restricted machines as well.

Setting `enforced` back to `false` opens nothing. Restricted machines keep their rules,
but nobody can change them, and new ones are refused.

### Names

A NetworkPolicy contains only addresses. For a destination such as `db.example.com`,
the provider looks up the addresses with the name servers of its own pod, and updates
the policy when they change:

- **It looks each name up every 30 seconds.** Connections to a new address can fail until
  then. An address that is no longer in the answer stays open for 10 minutes, so that
  connections survive if a service rotates its addresses.
- **A name without an address is `blocked`** until it has one. If the name servers stop
  answering, the known addresses stay open for an hour.
- **`*.example.com` is not possible** and always `blocked`. Add each name that is needed.
- **Machines need a rule for lookups.** A restricted machine gets the rules of
  `workloadEgress` that allow only port 53, and only if it has a destination with a name.
- **Other names with the same address are open too**, as is common with content delivery
  networks. Whoever controls a name decides which addresses it opens, within
  `workloadEgress`.

### Other limits

- **The node that runs a pod can stay reachable** from it, with everything that listens
  there. Kubernetes allows this, whatever a policy says.
- **Services and pods in the same cluster** are not suited as destinations. Depending on
  the plugin, a rule with an address does not apply to them.
- **Open connections may survive** a change that removes their destination.

### Upgrade the chart

Before the provider wrote these policies, the chart had one with `workloadEgress` for
all machines. An upgrade from such a version, 0.20.0 or earlier, needs two steps, in
this order:

1. **Update the CRD**, which Helm doesn't do. The old provider works with the new CRD:

   ```bash
   helm show crds CHART | kubectl apply --server-side --force-conflicts -f -
   ```

2. **Upgrade the release** as usual. This takes the outgoing connections away from all
   running machines, until the new provider has started and written their policies.
   Usually that takes a few seconds. To keep it short, pull the provider's image on the
   nodes first, and let Helm roll back if it can't start, with `--atomic`.

Machines never reach more than before in between. Existing ones stay `open`. After that,
check the cluster and set `enforced`. A provider that finds the old CRD keeps working,
but refuses the network of a machine with a message that names the CRD.

**If you go back to an older version, all restricted machines become open**, because its
policy for all machines applies again.

## Open an application on a machine

An agent can start a web server on its machine. The open source runtime does not
route visitors to it. You make it reachable as you would any other server:

- **On your own machine**, use a reverse proxy, a VPN or a tunnel that you
  already have.
- **On an Incus VM**, run a reverse proxy on a host that reaches the guest
  networks, and forward to the guest's address. `incus list --all-projects` shows
  the addresses.

Add authentication in the proxy or in the application. Lightspeed does not check
who opens it.

The application must listen on an address that the proxy can reach, such as
`0.0.0.0:8080`, not only on the machine's loopback. To try it on a machine with
Python 3, ask the agent to run this and to leave it running:

```bash
mkdir -p ingress-demo
printf 'Acorn environment is reachable\n' > ingress-demo/index.html
python3 -m http.server 8080 --bind 0.0.0.0 --directory ingress-demo
```

A running server keeps the machine awake. Visitors do not: they neither count as
use nor wake a machine that is paused or stopped. Choose an
[idle policy](power-and-cleanup.md#set-an-idle-policy) that fits.

### Provider ingress

Providers can also give a machine an HTTPS address of its own. This needs an
application gateway, which receives the visitors, asks the runtime for the right
machine, and passes the requests on to the provider. The open source project does
not include one. The [Lightspeed Platform](../platform.md) does, and signs
visitors in.

With such a gateway, prepare the Incus provider as follows. The provider needs a
`credentialFile` for this:

```json
{
  "ingress": { "publicBaseUrl": "https://apps.example.com" }
}
```

Allow one port in each template that may serve an application:

```json
{
  "publicIngress": true,
  "ingressPort": 8080
}
```

These are parts of the
[provider configuration](incus-vms.md#configure-and-start-the-provider). The ports
0, 22, 2375, 2376 and the daemon's port are not allowed. Restart the provider, and
send the traffic of `*.apps.example.com` to the application gateway, not to the
provider. Then turn the address of a machine on or off:

```bash
lightspeed environment ingress build-machine --enable
lightspeed environment ingress build-machine --disable
```

`environment read` shows the address as `publicEndpoint`. Without `--access
public`, the gateway is asked to admit only members of the universe.
[Serve applications](../integrating-and-extending/environment-providers.md#serve-applications)
describes the contract between gateway, runtime and provider.

## Find a connection failure

| Symptom | What to check |
| --- | --- |
| A daemon is connected, but commands fail | `/environments/data` at the public edge, its WebSocket handling, and with replicas the peer URLs and the shared token. |
| Commands fail on every machine | The worker's gateway URL and token, and whether it reaches the private route. |
| A daemon is refused because of its signature | It dials an origin that the gateway does not know. |
| Long operations break after about a minute | A proxy closes quiet connections or drops WebSocket pings. |
| The provider is healthy, but its machines fail | The daemon in the guest, the route from the provider to the guest, and the daemon's port. |
| A machine in Kubernetes reaches nothing | `workloadEgress`, and whether the machine has a NetworkPolicy: `kubectl -n NAMESPACE get networkpolicies`. If not, look at the provider's log. |
| A restricted machine doesn't reach a destination | The state and message of the destination, then the firewall around the cluster. |
| An address works locally, but not from a container | `127.0.0.1` is the container that connects. Use an address that it can reach. |
