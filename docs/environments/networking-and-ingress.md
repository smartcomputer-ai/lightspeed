# Networking and ingress

This page describes the network connections between Lightspeed and the machines
that agents use: what must be reachable, what must stay private, and how to open
a web application that runs on a machine. It is for the person who runs the
deployment.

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
| An address works locally, but not from a container | `127.0.0.1` is the container that connects. Use an address that it can reach. |
