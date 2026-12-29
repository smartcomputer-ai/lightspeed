# Deployment overview

A Lightspeed deployment is one program, `lightspeed-runtime`, with a PostgreSQL
database and a Temporal service. This page shows the parts, how clients reach
them, and which decisions you make before you install.

To install, follow [Self-host Lightspeed](self-hosting.md). To try Lightspeed on
your own computer, use the [quickstart](../getting-started/quickstart.md) instead.

## The parts

| Part | What it does | Who provides it |
| --- | --- | --- |
| Runtime | Serves the HTTP API and runs sessions, bots, and Code Mode. | You run one or more `lightspeed-runtime` processes. |
| Temporal | Schedules the durable work and keeps its history. | Your own Temporal service, or a managed one. |
| PostgreSQL | Stores sessions, workspaces, bots, encrypted credentials, and blobs up to 64 KiB. | Your own database, or a managed one. |
| Object storage | Stores blobs larger than 64 KiB. | An S3-compatible service or Azure Blob storage. Without it, larger writes fail. |
| Environments | Give agents a machine with files and processes. | Optional: a daemon on your machines, or a provider that creates machines. |

```mermaid
flowchart TD
  Clients[CLI, SDKs, HTTP clients] -->|Runtime token| API
  Senders[Webhook senders] --> Edge[HTTPS reverse proxy]
  Daemons[Environment daemons] --> Edge
  Edge -->|Webhooks| Hooks
  Edge -->|Two daemon routes| Environments
  subgraph Runtime[lightspeed-runtime]
    API[HTTP API, port 18080, private]
    Hooks[Bot webhooks, port 18082]
    Environments[Environments, port 18083]
    Workers[Workers]
  end
  Runtime <--> Temporal[Temporal]
  Runtime --> Database[(PostgreSQL)]
  Runtime --> Objects[(Object storage)]
  Runtime --> Models[Model providers and MCP servers]
```

The runtime keeps nothing on its own disk. You can replace a process or move it to
another host, as long as it uses the same database, Temporal namespace, object
storage, and secrets.

## Decide who can reach the API

The runtime knows deployments and universes, but no people. Every configured
**runtime token has full authority**: whoever holds one can read each session in
each universe, use the stored credentials through agents, run commands on
connected machines, and delete everything. There are no restricted tokens and no
roles.

Therefore keep the HTTP API private:

- **Do not publish port 18080 on the internet.** Let only your own services and
  administrators reach it, over a private network, a VPN, or an SSH tunnel.
- **Do not give a token to a browser, a mobile app, or an agent.** Your backend
  holds the token, decides what each of its users may do, and calls the runtime
  for them. It can name the user in the `x-lightspeed-actor` header. The runtime
  records that name but does not check it.
- **Publish only what outside systems need**: the bot webhooks, and the two routes
  where environment daemons connect. They have their own listeners and their own
  authentication. See
  [Configure the public edge](self-hosting.md#configure-the-public-edge).

If people need accounts of their own with different permissions, the
[Lightspeed Platform](../platform.md) adds them.

`LIGHTSPEED_AUTH_MODE` turns the token check on. Always set it to
`authenticated` on a server. The other value, `single`, serves one universe
without any check and is only for a private development machine.

## Runtime roles and scaling

One process can do everything. It is the right start, and enough for many
installations. The work is divided into roles, so that you can later run some of
them in processes of their own:

| Role | Work it does | Listener |
| --- | --- | --- |
| `gateway` | HTTP API and bot webhooks | 18080 and 18082 |
| `environment-gateway` | Connections to environments, and the creation and closing of provisioned machines | 18083 |
| `sessions` | Agent sessions, sub-agents, and the commands that agents wait for, plus the cleanup of old sessions and blobs | None |
| `bots` | Bots and their triggers | None |
| `code` | JavaScript of Code Mode | None |

Without a setting, a process runs all roles. `LIGHTSPEED_ROLES` or `--roles`
selects some of them. Leave out a role only if another process runs it, or if
nobody uses it: without `bots`, for example, you can create bots but they never
react.

You can run several processes with the same role. They share the work through
Temporal. [Operate Lightspeed](operations.md#scale-the-process-that-does-the-work)
explains when that helps and what to configure.

## What must survive

Back up the PostgreSQL database, Temporal's own storage, and the object storage
together. Keep the master key that encrypts stored credentials with your recovery
material: without it, nobody can read them again. Files on connected machines are
not part of these backups. See [Upgrades and recovery](upgrades-and-recovery.md).

## Next

- [Self-host Lightspeed](self-hosting.md) installs a runtime on one Linux host.
- [Configure a deployment](configuration.md) covers storage, Temporal, tokens,
  addresses, and the model catalog.
- [Universes](universes.md) separate teams, customers, or stages in one deployment.
- [Environment variables](../reference/environment-variables.md) lists every setting.
