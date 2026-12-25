# Environments

An environment is a machine that agents can work on: its files, its commands
and its background jobs. The agent itself keeps running in the Lightspeed
runtime. It uses an environment only for work that needs an operating system,
such as running tests or a command-line tool.

A session can therefore spend most of its time on conversation, MCP tools or
workspace files, and use a machine only when there is something to execute.

## Workspace files and machine files

Lightspeed keeps persistent files in workspaces, in its virtual file system
(VFS). A machine has its own ordinary file system. The two have separate tools
and separate contents:

| Files | Where they are | How a session gets access |
| --- | --- | --- |
| Workspace (VFS) | In Lightspeed's storage | A workspace attached in `features.vfs`, with `read` or `edit` access |
| Environment | On the machine that runs the daemon | An environment attached in `features.environments`, with an access level |

An agent that writes a test plan in its workspace and then uses a machine does
not find the plan there. The same path in both can name unrelated files. The
agent copies files with [transfer tools](vfs-transfer.md).

Prompt files and skills can come from either place, if you enable that in the
session's configuration. See
[Workspaces and skills](../using-lightspeed/workspaces-and-skills.md).

## How a machine becomes an environment

The daemon `lightspeed-envd` runs on the machine and carries out file and
process operations. There are three ways to connect it:

| Source | Connection | Who manages the machine | Use it for |
| --- | --- | --- | --- |
| Registered | The daemon dials out to Lightspeed with a registration key | You | A workstation, VM, container or pod, also behind NAT |
| External | Lightspeed dials an address that you register | You | The local development daemon, or a daemon on a protected network |
| Provisioned | A provider creates the machine and routes Lightspeed to its daemon | The provider | Machines on demand |

An environment belongs to one universe. Its ID never changes, and profiles,
sessions and credential bindings refer to it by that ID.

A **registration key** admits machines into a universe. After its first
connection, each daemon uses an identity of its own to reconnect. You can also
[declare a machine](registered-daemons.md#declare-fixed-machines-before-their-daemons-register)
before it exists, under an ID that you choose.

A **provider** creates machines from templates that its operator approved. It
also runs their power, idle policy and wake-up. The release includes two:

| Provider | Machines | Power |
| --- | --- | --- |
| [Incus](incus-vms.md) | Virtual machines | Can be paused and stopped, by hand or when idle. Wakes on use. |
| Kubernetes | Pods, or StatefulSets with a persistent workspace volume | Runs until the environment is closed. |

A [Helm chart](../../environments/charts/lightspeed-kubernetes-operator/)
installs the Kubernetes provider. Its
[values schema](../../environments/charts/lightspeed-kubernetes-operator/values.schema.json)
lists the settings: the namespace for the pods, the Secret with the provider
credential, and the templates. Register its Service with the path `/control`,
as described for [Incus](incus-vms.md#register-the-provider-and-bind-a-universe).
To connect other infrastructure, see
[Implement an environment provider](../integrating-and-extending/environment-providers.md).

## How a session uses a machine

A session's configuration lists the environments that it may use, each with an
access level: `read`, `edit`, `exec` or `jobs`. One of them is active, and the
file and process tools work on that machine. A profile saves this setup and can
name a default environment. See [Using environments](using-environments.md).

A session does not reserve a machine. Several sessions and bots can use the
same one, and then share its files, processes and credentials. Use separate
environments for work that must not mix.

If the active machine is closed or lost, the session reports that. It never
selects another one by itself.

## How long a machine lives

An environment and a session have separate lifetimes. Closing or deleting a
session leaves its environments open, and several sessions can use one
environment one after another.

- **Registered and external** machines stay under your control. Lightspeed
  cannot power them on or off. Closing the environment only ends Lightspeed's
  access.
- **Provisioned** machines belong to their provider. Closing the environment
  deletes the machine and its disk.

See [Power and cleanup](power-and-cleanup.md).

## What an agent can reach

Commands run as the operating-system user that runs `lightspeed-envd`, with all
permissions of that user. The daemon's working directory is only a starting
point, not a sandbox. Choose a dedicated user, a container or a VM that has only
the access that the task needs.

File tools are limited to the daemon's filesystem root. That is the whole
machine unless you start the daemon with a narrower one. A session with `read`
access can therefore read every file under the root that the daemon's user can
read. File tools never reach the daemon's state directory with its private key,
its registration key file and, on Linux, the `/proc` and `/sys` file systems.

These limits do not apply to commands. Give a session `exec` access only on a
machine where a command may read everything that the daemon's user can read, or
use a machine that you can throw away. See
[Choose the access level](using-environments.md#choose-the-access-level).

[Credential bindings](credentials.md) supply secrets to commands without
putting them into the agent's instructions. The commands still receive the
plain values.

## Where to go next

- [Bring your own compute](bring-your-own-compute.md): connect a Linux or macOS
  machine and run a command on it from a chat.
- [Run envd on a Windows desktop](windows-desktop.md).
- [Run registered daemons](registered-daemons.md): Kubernetes, systemd and
  fixed machines.
- [Incus VMs](incus-vms.md): create machines on demand.
- [Using environments](using-environments.md): access levels, selection,
  profiles, bots and sub-agents.
- [Transfer files](vfs-transfer.md) between workspaces and machines.
- [Processes and jobs](processes-and-jobs.md): run commands and follow longer
  work.
- [Environment credentials](credentials.md): give secrets to commands.
- [Power and cleanup](power-and-cleanup.md): state, power, idle policy and
  closing.
- [Networking and ingress](networking-and-ingress.md): network routes,
  gateway replicas, and applications on a machine.

The [environment protocol](../reference/environment-protocol.md) describes the
interface of daemons and providers.
