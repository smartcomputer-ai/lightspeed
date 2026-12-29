# Power and cleanup

A machine lives independently of the sessions that use it. This page explains
what the state of an environment means, how machines pause and wake up, and how
you close one.

## Interpret state and status

```bash
lightspeed environment list
lightspeed environment read ENVIRONMENT_ID
```

The **state** is the life of the environment:

| State | Meaning |
| --- | --- |
| `provisioning` | A provider is creating the machine, or Lightspeed has not reached its daemon yet. Registered and external environments skip this state. |
| `open` | The environment can be used. |
| `closing` | The provider is removing the machine. |
| `closed` | The environment is gone for good. `closeReason` says why. |
| `failed` | The machine could not be created, or broke. `stateMessage` says why. |

The **status** adds what is known about the machine:

| Status | What the next tool call does |
| --- | --- |
| `ready` | Runs. An external environment always shows this, because Lightspeed connects to it only when it is used. |
| `paused`, `suspended`, `stopped` | Wakes the machine and waits for it. |
| `away` | The daemon of a registered machine is not connected. The call waits up to two minutes with a persistent key, and does not wait with an ephemeral one. |
| `unknown` | The provider could not tell. Look at the provider. |
| `provisioning` | Waits until the machine is ready. |
| `closing`, `closed`, `failed` | Is refused. |

A problem with a provider does not fail an environment at once. Lightspeed tries
again, at growing intervals of up to five minutes, and shows the latest problem
in `stateMessage`. An environment that is not ready 30 minutes after its creation
fails. It also fails if the provider reports the machine as broken, or if the
daemon of a new machine speaks another protocol version.

Lightspeed never replaces a lost machine in a session or profile. Choose another
one yourself.

## Pause, stop and wake a machine

This applies to machines that a provider created. The provider owns their power,
and its templates list the states that it supports. `lightspeed environment
template read TEMPLATE_ID --provider PROVIDER_ID` shows them.

| State | On an Incus VM | The next use |
| --- | --- | --- |
| `paused` | Execution stops. Memory and disk stay. | Continues at once. |
| `stopped` | The VM is off. The disk stays, running processes end. | Starts the VM again, which takes longer. |

The protocol also knows `suspended`, for providers that save the running machine
to disk. Incus does not support it. The Kubernetes provider has no power states.

**Using a machine wakes it.** You rarely need to do more. To change the power by
hand:

```bash
lightspeed environment power build-machine paused
lightspeed environment power build-machine running
```

The command returns the state that the provider reports. It fails if the provider
cannot be reached or does not support the state. Lightspeed does not repeat it
later.

**It does not check for running work.** Pausing freezes it, and stopping ends it.
Installed agents also end, and can continue
a conversation only if they can load it again.

What does not wake a machine: a conversation without tool calls on it, work on
workspace files, choosing it for a session, and visitors of an application on
it.

Lightspeed cannot change the power of your own machines. Start them, or their
daemon, yourself.

## Set an idle policy

A provider can pause, suspend, stop or close a machine that nobody uses. The
policy names how long the machine must be idle for each step. Every step is
optional, and the times must not decrease in this order.

A template has a default policy, which `environment template read` shows. The
operator of an Incus provider sets it in the
[configuration](incus-vms.md#configure-and-start-the-provider). To create a
machine with another policy, use the API, because `environment create` has no flag
for it. Save this as `machine.json`:

```json
{
  "environmentId": "build-machine",
  "requestId": "build-machine",
  "providerId": "incus-local",
  "templateId": "dev-small-v1",
  "idle": { "pauseAfterMs": 600000, "stopAfterMs": 14400000 }
}
```

```bash
lightspeed api environments/create --params machine.json
```

The policy of a machine cannot change afterwards.

**What keeps a machine awake.** Running commands, services that a
command left running, and installed agents and MCP servers. File operations and
new commands start the idle time again. Looking for prompt files and skills does
not count, and neither does a connection that Lightspeed keeps open for the next
command. Lightspeed stops an installed
agent when its session has been idle for a while. See
[Keep the agent's conversation](../using-lightspeed/sessions-and-runs.md#keep-the-agents-conversation).

The provider checks at intervals, on Incus every minute by default, so the times
are not exact. The idle time continues while a machine is paused: with a policy of
10 and 60 minutes, the machine stops about 50 minutes after it was paused.

## Close a machine deliberately

Nothing closes a machine together with a session or bot. Close it yourself when
its work is done, or let the idle policy do it.

Before you close a provisioned machine, save the files that you want to
keep, in a [connected workspace](connected-workspaces.md) or as [links](files.md), and look for other sessions, bots and profiles that use it.

```bash
lightspeed environment close ENVIRONMENT_ID
lightspeed environment read ENVIRONMENT_ID
```

**A provisioned machine is deleted with its disk.** Incus gives the guest up to 30
seconds to shut down. The environment is `closing` until the provider has removed
everything. If the provider has an error, Lightspeed tries again. Look at
`stateMessage` if it takes long.

**Your own machine only loses its connection.** This takes effect at once. A
connected registered daemon exits with status 4, or stays idle with
`--on-closed=park`. An external daemon keeps running. Programs that agents started
may still run, and files stay. Clean them up yourself.

Closing does not delete workspaces or stored credentials. Closed environments stay
on record. `lightspeed environment list --include-closed` shows them.

## When your own machine disconnects

The registration key decides what happens:

- **Persistent key**: the environment stays open. Start the daemon again with the
  same state directory, and it reconnects as the same environment. With
  `--offline-close-after` on the key, an environment closes when its daemon stays
  away that long.
- **Ephemeral key**: the environment closes when its daemon stops in the normal
  way. If the connection is lost, it closes after the key's `--grace`, five
  minutes by default.

A daemon whose environment was closed cannot return with the same identity. It
needs an empty state directory and a valid key. To put a new machine behind a
declared environment without closing it, see
[Replace a machine that lost its identity](registered-daemons.md#replace-a-machine-that-lost-its-identity).

Revoking a key stops new machines only. With `--close-environments`, it also
closes the environments that the key admitted.

## If a machine behaves unexpectedly

| Symptom | What to check |
| --- | --- |
| The machine never pauses | Its idle policy, and [what keeps a machine awake](#set-an-idle-policy). |
| A machine that you paused runs again | A tool call used it, perhaps from another session. |
| An environment closed while a session used it | `closeReason`: someone closed it, its key was revoked, its daemon stayed away too long, or the provider ended it, for example because of the idle policy. |
| An application on the machine goes offline | Visitors do not count as use. See [Networking and ingress](networking-and-ingress.md#open-an-application-on-a-machine). |
| The environment stays `closing` | The provider cannot be reached, or cannot delete the machine. |
