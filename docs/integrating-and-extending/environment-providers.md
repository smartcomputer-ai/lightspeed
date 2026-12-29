# Implement an environment provider

An environment provider supplies managed compute through Lightspeed's
environment protocol. Lightspeed asks it to create a target for an
environment and, later, to close it. Everything in between belongs to the
provider: power, idle policy, wake-up, ingress, network rules, placement, and any
pools or snapshots behind its targets. The provider also routes Lightspeed to the
daemon running inside each target.

The provider implements the controller plane of the
[environment protocol](../reference/environment-protocol.md). It does not need
Lightspeed's database, API implementation, harness, or Temporal runtime, and
it never calls Lightspeed. The included providers for
[Incus](../../environments/environment-provider-incus/README.md) and
[Kubernetes](../../environments/environment-provider-kubernetes/) are examples.
In Rust, you can build on the crate
[`environment-provider`](../../environments/environment-provider/src/lib.rs),
which serves the controller, the data routes and the application relay.

If you only need to connect an existing machine, you need no provider. See
[Bring your own compute](../environments/bring-your-own-compute.md).

## Separate control from execution

The controller manages targets: VMs, containers, sandboxes, or other units of
compute owned by the provider. Inside each target runs `lightspeed-envd`, the
daemon that serves filesystem and process operations. The
provider supplies compute and routing; it does not reimplement the daemon.
A target that exists in infrastructure is not necessarily ready to serve
data operations.

```mermaid
flowchart LR
  Runtime[Lightspeed runtime] -->|controller plane| Controller[Provider controller]
  Controller -->|create, power, close| Infrastructure[Compute infrastructure]
  Runtime -->|data route| Route[Provider data route]
  Route -->|wake, then data plane unchanged| Daemon[lightspeed-envd in target]
  Infrastructure --> Target[Target]
  Target --- Daemon
```

### Versions

The two planes have separate versions. A provider speaks
`CONTROLLER_PROTOCOL_VERSION`; the daemon in its targets speaks
`ENVD_PROTOCOL_VERSION`. Each has two parts. The controller plane is at `6.0` and
the data plane at `8.0`:

- **The first number must match the runtime exactly.** It goes up when something
  that exists changes or goes away.
- **The second one, the revision, may differ** in both directions. It goes up when
  something is added. State yours in `protocolRevision`, and never compare it.

What you support, your [capabilities](#serve-the-controller-endpoint) and
templates say. You can therefore leave out an addition, or build a later one before
an earlier one. Two rules keep a provider working with a newer runtime:

- Skip members that you don't know in `initialize` and in every answer that you
  read.
- Refuse them in every other request, with `invalidParams`. Lightspeed only sends
  what you offer, so an unknown member there is a mistake.

A provider that only relays data-plane messages does not parse them, but it
still calls the daemon's `env/getIdle` to run idle policy, so it moves with
the daemon's first number. A provider that bakes the daemon into its images also
has to ship images whose daemon has the first number of the runtime.

## Know what Lightspeed decides

Lightspeed keeps durable retries for only two decisions: create the target
until the provider accepts it, and close it until it is gone. It records
what the provider reports, for display, and never acts on that record to
move power.

| Concern | Lightspeed | Provider |
| --- | --- | --- |
| Create | Chooses the provider and template; retries `target/create` until accepted. | Creates the target, or hands one out from a pool. |
| Readiness | Proves the daemon answers with one data-plane handshake, then opens the environment. | Holds or refuses data route dials until the guest is up. |
| Power | Passes a user's manual change through to `target/setPower`. | Owns every transition, including its own idle policy. |
| Idle | Validates the template default or a create-time override and passes it through. | Runs the clock, escalates stages, and keeps busy targets awake. |
| Wake | Dials the data route, and waits when the dial is refused with a 503. | Resumes the target when its data route is dialed. |
| Ingress | Passes a user's change through to `ingress/ensure` or `ingress/remove`. | Realizes the edge, hostname, port, and TLS. |
| Network | Stores where a target may connect to, and sends it until the provider reports that revision. | Enforces it, within the rules of its own installation. |
| Close | Decides when; retries `target/close` until the target is gone. | Destroys the target; may also end targets on its own and report them closed. |

## Serve the controller endpoint

The controller is one WebSocket endpoint. Whoever runs the deployment registers
its URL in Lightspeed. The URL may use `ws://`, `wss://`, or `unix:///absolute/path`,
under any path; the Incus provider uses `/control`. Use `wss` whenever the
controller is reachable beyond a single host.

A bearer credential is optional. When you configure one and the same value is
registered, every connection to the controller and to each
data route carries `Authorization: Bearer <credential>`. Compare it in
constant time and refuse a missing or wrong credential with HTTP 401 before
the WebSocket upgrade. Treat it as a secret in the provider's own
configuration, as the Incus provider does with its `credentialFile`. A
provider registered without a credential receives no `Authorization`
header; run it that way only where nothing but Lightspeed can reach it.

Run the shared JSON-RPC envelope and handshake on that socket. `initialize`
comes first, a repeat is `invalidRequest`, and another protocol version is
`versionMismatch`. The response names the `controller` plane and the
optional methods you serve:

```json
{
  "protocolVersion": 6,
  "protocolRevision": 0,
  "plane": "controller",
  "serverInfo": {"name": "example-provider", "version": "1.2.0"},
  "capabilities": {"power": true}
}
```

`power` serves `target/setPower`; `ingress` serves `ingress/ensure` and
`ingress/remove`; `network` serves `target/setNetwork` and the `network` of
`target/create`. Leave out what you don't serve. `template/list`, `target/create`, `target/get`, and
`target/close` are mandatory. Lightspeed reads `capabilities` on every
connection, never calls a method you do not advertise, and refuses the
corresponding API requests up front. If one arrives anyway, answer
`capabilityUnavailable`.

## Implement controller operations

| Method | Provider responsibility |
| --- | --- |
| `template/list` | Return the approved templates available to the supplied universe. |
| `target/create` | Return the owner's existing target, or apply template policy and start creating one. |
| `target/get` | Observe the target without changing anything. |
| `target/setPower` | Move the target to one of its template's power states, when you advertise `power`. |
| `target/setNetwork` | Replace the network rules of the target, when you advertise `network`. |
| `target/close` | Destroy everything the owner's target holds, ingress included. |
| `ingress/ensure`, `ingress/remove` | Apply or remove provider-approved application exposure, when you advertise `ingress`. |

A create request carries the target's owner, a template selection, and
optionally a display name, an idle policy that replaces the template's
default, and the [network](#restrict-the-network) of the target:

```json
{
  "owner": {"universeId": "u1", "environmentId": "env_1"},
  "templateId": "ubuntu-24.04-small",
  "displayName": "build box",
  "idle": {"pauseAfterMs": 600000, "stopAfterMs": 3600000},
  "network": {
    "revision": 1,
    "access": "restricted",
    "destinations": [{"name": "ledger", "host": "10.20.0.0/16", "ports": [1521]}]
  }
}
```

This comes from the protocol's
[create fixture](../../environments/environment-protocol/fixtures/controller/target.create.json),
which also shows the response and a typed error. The request does not carry
an arbitrary image, private address, or cloud-init document. Your template
policy decides what the caller may provision. Validate `idle` with the
protocol's rules and answer `invalidParams` for one that breaks them.

Every target and ingress method answers `{"target": <observation>}`.
The [protocol reference](../reference/environment-protocol.md#controller-plane)
states each method's rules and errors.

### Answer promptly

Every method returns within a few seconds. Slow work, such as an image pull,
a boot, or a graceful shutdown, continues in the background. The runtime
follows it with `target/get`. Container and cloud APIs are usually
asynchronous already: answer `target/create` with `phase: provisioning` as
soon as the request is accepted, even before your backend has assigned an
id, and include `targetId` in the first observation that has one. A target
handed out from a warm pool can answer `active` at once.

### Make ownership survive retries

A target belongs to exactly one owner: a universe and an environment. You
hold at most one target per owner. An ambiguous infrastructure response is
normal: a create can succeed while its response is lost. `target/create` is
therefore idempotent per owner. When the owner already has a target, return
its observation and apply no creation policy, so deprecating a template
never affects existing targets.

Every target method names the owner in a target reference,
`{owner, targetId?}`. Without `targetId`, resolve the owner's target yourself.
This is how Lightspeed closes a target whose id it never learned, so
`target/close` must work by owner alone and answer `closed` without a
`targetId` when you hold nothing for that owner. A target that belongs to
another owner is `failedPrecondition` (`ownerMismatch`). Knowing a native
target id is never enough to reach or destroy a target.

The Incus provider derives deterministic names from the owner and records
`user.lightspeed.*` ownership metadata on its native resources, so it can
restart and reconcile without a private database. Another provider can use
labels, tags, or its own store, but must preserve the same properties.

### Report what you observe

An observation has two axes. `phase` is `provisioning`, `active`, `closing`,
`closed`, `failed`, or `unknown`. While `active`, `power` is `running`,
`paused`, `suspended`, or `stopped`, in provider-neutral terms: a paused
container and a frozen VM are both `paused`. Templates list in
`powerStates` only the states `target/setPower` can actually reach.

Report infrastructure observation, not the state a caller requested. An
observation does not say whether the daemon answers; Lightspeed proves that
itself by dialing the data route. When a target is `failed` or `unknown`,
or a transition waits for something, say why in `message`; Lightspeed shows
it to users with the environment.

If a target sees folders of the host, list them in `mounts`, each with its
`guestPath` and an `access` of `readOnly` or `readWrite`. `share` may name the shared
folder and `hostPath` its place on the host. Everyone who can read the environment
sees these values, so leave `hostPath` out if that is not intended.

Lightspeed reads each open environment's target every 5 minutes for
display. A target that is `failed` fails the environment. A target that no
longer exists is `notFound` from `target/get`, or `closed`; Lightspeed then
closes the environment as ended by the provider. So a target you removed on
your own, or one deleted out of band, is noticed within that interval.

### Close means destroy

`target/close` removes everything the owner's target holds, its public
ingress included. Stop gracefully within your own bound, then force. Answer
`closing` while that runs and `closed` once nothing remains. Repeated close
calls are expected and must observe the same outcome. Lightspeed never calls
`ingress/remove` before close; that method exists only to disable ingress on
a target that stays.

### Restrict the network

A provider can limit where the programs of a target connect to. Advertise `network`
only if you enforce it outside the target: a program must not be able to undo it.
Each template says in its own `network` what its targets can do: `addresses`, or
`names` if a destination may also be a DNS name. The
[protocol reference](../reference/environment-protocol.md#network-of-a-target)
describes the fields.

- **Refuse instead of starting open.** Answer `capabilityUnavailable` with the
  capability `network` to a `restricted` network for a template that can't enforce
  it. The crate `environment-provider` does this for you, and checks the list.
- **Restrict before the first program runs**, and after every restart of the target
  or of your provider. Store the network with the target.
- **Your installation comes first.** Allow of a destination only what your own rules
  allow as well. Add nothing on your own, except what name lookups need.
- **Replace the whole list** on `target/setNetwork`, without a restart. Ignore a
  revision that is older than yours, and treat a repeated one as done.
- **Report each destination** in the `network` of the observation: `active`,
  `pending` until the rule is in place, or `blocked` with the reason as its
  `message`. If only a part is allowed, say `active` and name the rest in the message.
  Answer promptly, and let `target/get` show what comes later.
- **An error never opens a target.** If a rule can't be applied, what it would allow
  stays blocked.

If you can't be sure that your infrastructure enforces the rules, don't advertise
`network`. The Kubernetes provider, for example, asks its administrator to
[check that first](../environments/networking-and-ingress.md#restrict-machines-in-kubernetes).

### Serve applications

A provider can give a target an HTTPS address for a web application that runs on
it. This is optional: advertise `ingress` only if you implement it.

The provider's policy decides the port and the address. A caller cannot choose
them. A template with `publicIngress` allows an application on its targets.

- **`ingress/ensure`** names the target and an `origin`: `isolated` or `original`.
  The two must have different host names, and only one can be active. The runtime
  asks for `isolated` when only members of the universe may visit, and for
  `original` when everyone may. A browser then never mixes data of the two.
- **`ingress/remove`** turns the address off on a target that stays.
- The observation reports `{"ingressOrigin": "isolated", "endpoint": "https://..."}`
  as `ingress`, and nothing when the application is off. The first label of the
  host name must be the one that `hostname_label` in the
  [protocol crate](../../environments/environment-protocol/src/application.rs)
  returns.

Visitors do not reach the provider directly. An application gateway receives them,
decides who may enter, and gets a ticket for the machine from the runtime. It then
sends the request to `/application` on the host and port of your data routes, with
two headers:

| Header | Content |
| --- | --- |
| `X-Lightspeed-Route` | The ticket, signed with the provider credential. It names the owner, the target and the host name, and is valid for 30 seconds. |
| `X-Lightspeed-Path` | The visitor's original path and query. |

Check the ticket with `verify_ticket` from the same file. Then check that the
target still belongs to the owner, is running, and has this host name enabled.
Remove both headers, and forward the request to the application's port, with
streaming and WebSockets. Refuse a request without a valid ticket, also for the
`original` origin. Because the credential signs the tickets, a provider with ingress must
have one, and its clock must be correct.

The open source project has no application gateway. See
[Networking and ingress](../environments/networking-and-ingress.md#provider-ingress).

### Describe templates

Templates report their size as typed `resources`: `vcpus`, `memoryBytes`,
and `diskBytes`. Use `metadata` only for display facts, such as an image
fingerprint.

`powerStates`, `publicIngress`, `network` and `hiddenSecrets` say what the targets of
a template can do. Leave out what they can't. Set `hiddenSecrets` only if you also
[hide secrets](#hide-secrets) on their data routes.

### Return typed errors

Use the protocol's error kinds, each with its fixed integer code. Lightspeed
branches on them:

| Situation | Answer |
| --- | --- |
| Your backend API is unreachable or overloaded | `unavailable` or `busy`, optionally with `retryAfterMs`. The runtime retries. |
| A `restricted` network that the template can't enforce | `capabilityUnavailable` (`network`). |
| The template is deprecated or the target's owner differs | `failedPrecondition` with `templateDeprecated` or `ownerMismatch`. |
| The template or target does not exist | `notFound`. |
| A power state is not in the template's `powerStates`, or an idle policy does not validate | `invalidParams`. |
| A power change on a target that is not active | `failedPrecondition` (`targetNotActive`). |

Retryable kinds, `internal`, transport failures, and timeouts are retried
with backoff, up to 5 minutes apart. An environment that has not opened
within 30 minutes of its creation fails with the last error. Other
refusals fail a provisioning environment at once, so reserve them for
requests that can never succeed. A refused manual power or ingress change
is returned to the user who asked for it; nothing retries it.

## Own power and idle policy

The provider owns power. Lightspeed calls `target/setPower` only when a user
presses a power button, and stores nothing but the observation you answer
with. Your own idle policy may move the target again at any time, and
Lightspeed does not undo it.

A template names a default idle policy in its `idle` field, and
`target/create` may carry an override for one target. Keep the policy a
target was created with: Lightspeed never sends a later change. A policy
stages `pauseAfterMs`, `suspendAfterMs`, `stopAfterMs`, and `closeAfterMs`,
non-decreasing in that order. For a running target, read the daemon's
`env/getIdle` over your own channel to the guest and apply the most
escalated stage whose threshold `idleForMs` has reached and whose power
state your template supports. The protocol crate's
[`IdlePolicy::due_action`](../../environments/environment-protocol/src/idle.rs)
implements that rule. A powered-down target has no daemon to ask, so
continue its idle time on your own clock if later stages should still fire.

**An open data connection is not use.** Lightspeed keeps connections open between
two requests, so do not count them. Before you power a target down or close it:

1. Close the data connections that you relay to it. Lightspeed then dials again for
   its next request, and that dial wakes the target.
2. Read `env/getIdle` once more. If a request arrived in the meantime, leave the
   target as it is.

## Serve the data routes

A target's data route is your data route base followed by
`/{universeId}/{environmentId}/{targetId}`, each segment percent-encoded.
Lightspeed derives the base from your controller URL, its scheme, host and
port followed by `/routes`, unless the registration names another one. Serve
the routes there, or document which base to register. A `unix://`
controller always needs one. Lightspeed dials the route with the
credential when one is configured. Check that the owner in the path owns the
target, then connect the socket to the daemon in that target and relay
frames unchanged in both directions.

A dial is also the wake signal. When the target is paused, suspended, or
stopped, resume it, then try the daemon. Hold the dial for at most 5 seconds;
if the daemon answers in time, upgrade and relay. Otherwise refuse with a
typed JSON body that tells Lightspeed what to do:

| Situation | Answer |
| --- | --- |
| The target was powered down and is resuming | 503 `{"state": "waking"}` with `Retry-After` |
| The target runs, but the daemon does not answer yet | 503 `{"state": "booting"}` with `Retry-After` |
| The host has no room to start or resume the target now | 503 `{"state": "capacity"}` with `Retry-After` |
| No target exists for the owner, or it is closing | 410 `{"state": "gone"}` |
| The target is broken beyond recovery | 409 `{"state": "failed", "message": "..."}` |

`Retry-After` is in whole seconds, from 1 to 60. Lightspeed dials again
after it, and a tool call that needs the target keeps waiting meanwhile. A dial answered any other way is treated as an unreachable
provider.

A relay is an intermediary under the protocol's liveness rule:

- Forward ping and pong frames, and count every frame as activity.
- Never close a connection for idleness sooner than 60 seconds. A client
  waiting on a long read pings every 20 seconds and otherwise sends nothing.
- Accept and send WebSocket messages and frames of up to 16 MiB.

The data socket carries `secretEnv` values in plaintext. Use TLS or a
protected network on every hop, and keep those values out of logs, provider
metadata, and traces. [Variables](../environments/variables.md) describes how they
get there.

### Hide secrets

A provider can keep a secret away from the programs that use it. This is optional,
and needs more than a relay. The runtime marks such an entry of `secretEnv` with
`"as": "hidden"`, and only sends it if the data route offers it:

1. Set `hiddenSecrets` on the template, and `capabilities.secrets.hidden` in the
   `initialize` answer that you pass on from the daemon.
2. Take the secret out of the request, and give the daemon a placeholder instead.
3. Send the requests of the target through a proxy outside of it, which puts the
   secret in place of the placeholder. It may only do that toward the addresses in
   `audience`. If `audience` is empty, it never does.

The daemon can't do this itself, because it runs as the same user as the programs. If
the proxy isn't available, refuse the request. Never pass the secret on to the target.

## Meet the provider obligations

Lightspeed cannot enforce what happens inside your infrastructure, so these
rules are part of the contract. Every provider:

1. makes `target/create` and `target/close` idempotent per owner;
2. wakes a powered-down target when its data route is dialed, holding the
   upgrade at most 5 seconds before it answers a typed refusal;
3. decides idleness from the daemon's `env/getIdle`, so running processes,
   servers, and leftover process groups keep the target awake;
4. closes a target's data connections before it powers the target down or
   closes it, and does not let an open connection keep it awake;
5. reports `closed`, or `notFound` from `target/get`, for a target it
   removed on its own, such as by a lifetime limit or an idle
   `closeAfterMs`;
6. never snapshots or clones a daemon state directory that holds a daemon
   identity.

A provider with no idle logic is valid, but it does not limit costs: its targets
stay up until someone closes them.

## Run the daemon in your targets

Install `lightspeed-envd` in every target and start it as a passive listener
the data route can reach, for example on a private port or a Unix socket.
Configure it with environment variables; the
[daemon reference](../reference/environment-variables.md#environment-daemon)
lists them.

- Set `LIGHTSPEED_ENVD_CWD` to the agent's working directory and, when the
  agent should see only part of the filesystem, `LIGHTSPEED_ENVD_FS_ROOT`.
- Set `LIGHTSPEED_ENVD_STATE_DIR` to a directory outside the working
  directory that survives the restarts you intend to support, such as
  `/var/lib/lightspeed-envd`. It holds process spawn
  records and files that are still arriving. The daemon refuses every data-plane
  path inside it.
- Run the daemon as a user whose permissions fit the work. Commands run as
  that user, and the filesystem root is a boundary for data operations only,
  not for commands. Data operations reach every file that user can read
  under the root, except the state directory and, on Linux, the `/proc` and
  `/sys` filesystems.
- Pass every setting through the daemon's process environment or command
  line. The daemon does not load a `.env` file.

A passive daemon reached through your data route holds no registration
identity, so cloning a golden snapshot of such a target cannot duplicate a
daemon key.

The daemon reports a new `daemonInstanceId` after every start. It ends the
processes that were still running. Process
handles from an earlier instance answer `notFound` with reason
`daemonRestarted`. A container
runtime that restarts the daemon's process or replaces the container is
therefore visible to callers; avoid restarting a daemon that serves work.

`env/getIdle` reports how long the environment has been idle. Running
processes and process groups a command left running keep
`idleForMs` at zero; handshakes, idle reports, discovery scans, and connections
that are only open do not count as use.

## Test the provider

Start with the protocol's fixtures and the conformance suites. They need
no Lightspeed deployment:

```bash
cargo test -p environment-protocol
cargo test -p environment-client
```

The controller suite in
[`environment_client::conformance::controller`](../../environments/environment-client/src/conformance/controller.rs),
behind the client crate's `conformance` feature, drives your controller URL
with one template, and with your credential when you use one. It checks the
handshake rules, the HTTP 401 refusal, per-owner create idempotency, that
`target/get` never creates, owner fencing, close by owner and its
repetition, and `capabilityUnavailable` for what you do not advertise. If you
advertise `network`, it also creates its target with a restricted one, replaces it,
and checks what you report. Whether the rules work, only a program on the target can
show. The suite creates and
closes one target, so run it against a disposable account or project.
Lightspeed runs the same suite against its fake controller in CI, and the
Incus provider's live suite runs it against a real Incus server.

The data-route helpers in
[`environment_client::conformance::data_route`](../../environments/environment-client/src/conformance/data_route.rs)
check a refused dial: a typed body, the status it names, `Retry-After` on a
503, and an answer within the hold bound. Point them at the data route of a
target you have just paused.

The data suite in
[`environment_client::conformance::data`](../../environments/environment-client/src/conformance/data.rs)
drives a data endpoint through a data client. Point it at one of your
targets through your data route to verify that the relay passes the daemon's
behavior through: writes and reads, confinement, walks, and process output and
exits. It works in a fresh directory and removes it.

The suites do not cover everything. Also exercise ambiguous create retries,
cross-universe access, daemon startup lag, wake on dial from every power
state you support, an idle policy that pauses and later stops a quiet target,
a busy target that stays awake, relay idle behavior during a quiet long read,
a restricted target that tries other addresses from its first moment,
a close of a target whose create failed midway, and ingress teardown.

## Register and verify it in Lightspeed

Register the controller with the runtime, and let a universe use the provider:

```bash
lightspeed environment provider put example \
  --controller-endpoint wss://provider.internal/control \
  --credential-file ./provider-credential
lightspeed --universe development environment binding put example
lightspeed --universe development environment template list --provider example
```

Leave out the credential if your provider has none. Pass `--data-route-base` for a
`unix://` controller, or if Lightspeed reaches your data routes under another
address. The API operations are `deployment/environment-providers/put` and
`deployment/environment-providers/bindings/put`. A universe cannot use a provider
without a binding.

The registration opens a connection to the controller. It is refused if the
upgrade fails, for example with HTTP 404 for a wrong path or 401 for a wrong
credential, if the server is not a controller, or if the data route base is not
`wss` for a `wss` controller. A controller that cannot be reached yet is accepted.

Create an environment, wait until it is `ready`, let an agent write and read a file
and run a harmless command, and close it:

```bash
lightspeed environment create --id provider-test --provider example \
  --template TEMPLATE_ID --request-id provider-test
lightspeed environment read provider-test
lightspeed environment close provider-test
```

Before you close it, try each power state that you advertise, let the idle policy
pause the target, and wake it with a tool call. Afterwards, check in your
infrastructure that the target and its ingress are gone.

| Symptom | What to inspect |
| --- | --- |
| Provider registration is refused | Controller URL path, credential, plane, and that a configured data route base uses `wss` for a `wss` controller. |
| The target runs but the environment never opens | The daemon's startup, the data route base, and the data route's reachability from the environment gateway. The environment's state message names the last problem. |
| The environment fails with a version message | The daemon in your image speaks a protocol version with another first number than the runtime. Rebuild the image. |
| An environment stays provisioning with a state message | Transient controller errors are being retried; the message names the last failure. |
| Retrying create allocates another target | Ownership is not resolved before creation policy runs. |
| A tool call waits and then fails while the target sleeps | The data route does not wake the target, or never upgrades after waking. |
| A target sleeps while a command runs | The idle loop does not use `env/getIdle`. |
| A tool call hangs after its target went to sleep | The provider powered the target down without closing its data connections. |
| Long reads fail after about a minute | A relay closes quiet connections or drops pings. |
| A closed target still has public access | `target/close` did not remove ingress with the target. |
