# Incus environment provider

`lightspeed-provider-incus` creates and manages the virtual machines that
Lightspeed uses as environments, on an [Incus](https://linuxcontainers.org/incus/)
server or cluster. It relays connections to the daemon in each machine, wakes a
sleeping machine when it is used, and powers idle ones down.

This page is the reference for how the provider behaves. To build an image,
configure the provider, and register it, follow
[Incus VMs](../../docs/environments/incus-vms.md). To maintain a cluster, read
[Incus cluster operations](CLUSTER.md).

The provider speaks the controller plane of the
[environment protocol](../../docs/reference/environment-protocol.md) and depends
only on that. It does not know Lightspeed's database, API, harness, or Temporal.

## Run it

Start from [`config.example.json`](config.example.json) for one server or
[`config.cluster.example.json`](config.cluster.example.json) for a cluster. Build
an image with `image/build-image.sh`, and put its fingerprint in the template.
The provider accepts neither aliases nor images or cloud-init data chosen by a
universe.

```bash
cargo run -p environment-provider-incus -- \
  --config environments/environment-provider-incus/config.example.json
```

`LIGHTSPEED_INCUS_PROVIDER_CONFIG` can name the file instead of `--config`.

The one listener, `controllerListen`, serves:

| Path | Purpose | Credential |
| --- | --- | --- |
| `/control` | The controller, over WebSocket | Provider credential |
| `/routes/{universeId}/{environmentId}/{targetId}` | Connections to the daemon in a machine | Provider credential |
| `/application` | HTTP and WebSocket requests to a published port | Ticket for the route |
| `/health` | Mode of Incus, and name, status, and schedulability of each member | None |

`credentialFile` names a file with a secret of at least 32 bytes without
whitespace. A trailing newline is ignored. Lightspeed sends the secret as
`Authorization: Bearer`, and the provider refuses anything else with HTTP 401
before the WebSocket upgrade. Without `credentialFile`, the listener checks
nothing: run it that way only where nobody but Lightspeed can reach it. The
daemon in the machine has no authentication of its own, so keep the networks of
the machines private.

Register the controller in Lightspeed, for example as
`ws://127.0.0.1:19090/control`, with the same credential. Lightspeed derives the
address of the data routes from it. If the environment gateway reaches the
listener at another address, set that address as the data route base of the
provider. It must use `wss://` if the controller does.

The configuration contains no provider ID. You choose it when you register the
provider. It contains no universes either: every request names its universe.

## Incus topology

`incus.mode` is `single` for one standalone server, or `cluster` for one or more
endpoints of the same Incus cluster. The provider checks this at startup. In
cluster mode, all endpoints that it can reach must report the same members. It
warns about a cluster of two members, because the loss of one can cost the
quorum. Use three or more in production.

The provider does not form a cluster, add or remove members, prepare their
storage or uplinks, move machines, or repair a quorum. Do this with the Incus
CLI, as [Incus cluster operations](CLUSTER.md) describes.

In cluster mode, each universe gets an OVN network over the existing
`incus.clusterNetworkUplink`, and the provider must be able to route to addresses
in it. In single mode, each universe gets a bridge network.

Templates apply to the whole provider. A template can set `clusterGroup` to place
its machines on the members of that Incus group. Without it, Incus chooses among
all members that accept new instances. The provider does not count capacity
itself.

## Universes

The first request for a universe creates a restricted Incus project with a
network, an ACL, and a profile. All machines of the universe live there. Incus
chooses a free subnet and keeps it, so a new universe needs no change to the
configuration.

An entry in `network.deniedEgressCidrs` must not overlap with a subnet that Incus
chose for a universe. The provider refuses to prepare such a universe. It also
blocks traffic between the networks of different universes.

Whether a universe may use the provider is decided in Lightspeed. The provider
has no quotas per universe.

## Application ingress

A template can publish one port of its machines. It needs both
`publicIngress: true` and `ingressPort`, and the provider needs
`ingress.publicBaseUrl`, an HTTPS origin such as `https://env.example.com`, and
`credentialFile`. The ports 22, 2375, 2376, and the port of the daemon are not
allowed. Callers can only switch the endpoint on or off. They cannot choose the
port, address, or hostname.

The provider gives each published machine a hostname below `publicBaseUrl`. It
records hostname and port in the `user.lightspeed.*` metadata of the instance,
so it needs no database.

Visitors do not connect to the provider. A gateway receives their request, asks
the runtime for the route of the hostname, and forwards the request to
`/application` with a ticket that is valid for 30 seconds. The provider compares
the ticket with the current owner, machine, hostname, and port of a running
instance before it connects.

## Controller behavior

The protocol calls a machine a target, and the daemon in it is `envd`.

Every controller method answers within about five seconds with the target's
current observation. Slow Incus work (an image pull, a boot, a graceful stop)
runs as one background job per target, serialized per target; later calls
report `provisioning` or `closing` while it runs, and a failed create reports
`failed` with the Incus error as the target's `message`. Job state is in
memory; Incus itself, read through the deterministic owner name, is the record
of every target, so a provider restart loses nothing but the idle clock of
powered-down targets (see below).

- A target belongs to `{universeId, environmentId}`, and its instance name,
  which is its `targetId`, is derived from that owner. `target/create` looks
  up the owner's instance before applying any creation policy, so
  deprecating a template never affects existing targets.
- `target/get` only reads. A missing instance is `notFound`. Whether envd
  answers is not part of an observation: Lightspeed proves it by dialing the
  data route.
- `target/close` resolves the instance by owner when no target id is given,
  tries to stop it gracefully for up to 30 seconds, then forces the stop and
  deletes the instance, its disk, and its ingress metadata.
- `target/setPower` moves a target to `running`, `paused` (an Incus freeze)
  or `stopped`; Incus targets cannot be `suspended`. Lightspeed calls it only
  for a manual power change, and the provider stays the owner of power
  afterwards.
- Templates report typed `resources`, their `powerStates`, and their default
  `idle` policy. `memory` and `disk` must be whole Incus sizes such as
  `4GiB`; the provider converts them to bytes at startup.
- Cloud-init sets `LIGHTSPEED_ENVD_STATE_DIR=/var/lib/lightspeed-envd`, so the
  daemon key and records live outside the agent's `/workspace`.
- Incus API failures answer `unavailable`, which the runtime retries.
- The provider advertises `power`, and `ingress` when an `ingress` block is
  configured.

## Waking on dial

A dial of a paused or stopped target's data route wakes it: the provider
unfreezes or starts the instance and then tries envd until it answers. The
dial is held for at most five seconds, and a dial that arrives while a pause
or stop is still running waits for that power-down and the wake after it
before it tries envd. When envd answers in time the
connection upgrades and relays as usual; otherwise the provider refuses with
a typed JSON body and lets Lightspeed retry:

| Situation | Answer |
| --- | --- |
| The target was powered down and is waking | 503 `{"state":"waking"}`, `Retry-After: 2` |
| The target runs but envd does not answer yet | 503 `{"state":"booting"}`, `Retry-After: 2` |
| No instance exists for the owner, or it is being closed | 410 `{"state":"gone"}` |
| Incus reports the instance in its `Error` state | 409 `{"state":"failed","message":…}` |

An Incus API failure during the dial answers 502 without a body.

## Idle policy

The provider powers idle targets down on its own clock. A template may set a
default `idle` policy, and Lightspeed may pass another one on
`target/create`; the target keeps the policy it was created with, recorded
as the `user.lightspeed.idle` instance key. A policy names thresholds in
milliseconds, non-decreasing in the order `pauseAfterMs`, `stopAfterMs`,
`closeAfterMs`; `suspendAfterMs` is not accepted in a template here and
never fires, because Incus targets cannot be suspended.

Every `idleCheckSeconds` (default 60) the provider visits each target with a
policy:

- A running target's idle time is envd's `env/getIdle` report, read over
  the guest network. Running processes and processes a command left
  running hold it at zero, so they keep the target awake.
- A paused or stopped target has no envd to ask. The provider continues
  from the idle time it measured when it powered the target down, kept in
  memory; after a provider restart, or for a target someone else powered
  down, it starts from zero.
- An open data connection does not keep a target awake, because Lightspeed
  leaves connections open between two requests. Before the provider powers a
  target down or closes it, it closes the target's data connections and reads
  the idle time once more. A request that arrived until then keeps the target
  as it is. The next request dials again, which wakes the target.
- A target that is being dialed is never powered down or closed. If the dial
  woke it, it is left alone for a grace of `idleCheckSeconds`, at least 30
  seconds, after the dial was answered. Unpausing does not reset envd's idle
  time, so the grace keeps the next pass from pausing the target again before
  the caller's first call arrives.

The most escalated threshold the idle time has reached is applied when it
goes beyond the target's current power: pause, then stop, then close. An
idle close deletes the instance like `target/close`; Lightspeed then sees the
target gone and records the environment as ended by the provider. The next
data route dial wakes a paused or stopped target.

## Conformance

The ignored live tests in `tests/incus_live.rs` run against a live Incus
server or cluster, each creating and deleting one VM from the first
non-deprecated template in the fixed universe `lightspeed-conformance`:

- `the_controller_conforms_on_live_incus` runs the environment client's
  controller conformance suite;
- `the_guest_envd_conforms_on_live_incus` runs the data conformance suite
  against the guest's envd through the provider's data route;
- `a_paused_target_wakes_on_dial_on_live_incus` pauses a target and dials it
  awake;
- `the_idle_loop_pauses_an_idle_target_on_live_incus` creates a target with
  a short idle override and waits for the idle loop to pause it.

```bash
LIGHTSPEED_INCUS_PROVIDER_CONFIG=/absolute/path/provider.json \
  cargo test -p environment-provider-incus --test incus_live \
  the_controller_conforms_on_live_incus -- --ignored
```
