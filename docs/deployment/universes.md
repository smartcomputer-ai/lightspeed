# Universes

A universe separates one group's sessions, files, and credentials from everyone
else's in the same deployment. This page explains what a universe isolates, how
to create, protect, and delete one, and how several universes can share
credentials.

One universe is enough for one team. Add another when two teams, customers, or
stages such as testing and production must not share data.

## What a universe isolates

Every resource belongs to one universe. The same ID can exist in two universes
and means two different things.

| Separate in each universe | Shared by the deployment |
| --- | --- |
| Sessions, runs, and sub-agents | Runtime processes, task queues, and worker capacity |
| Profiles, bots, and model defaults | The PostgreSQL database and the object store |
| Workspaces and stored blobs | The master key that encrypts credentials |
| Model providers, credentials, and MCP servers | [Shared vaults](#share-credentials-between-universes), in the universes that use them |
| Environments and their registration keys | Environment providers, in the universes bound to them |

A universe is a boundary for data and not for callers. A runtime token works in
every universe and can do everything there. Give a token only to people and
services that may see all of them. To give people access to single universes,
you need accounts and roles, which the [Lightspeed Platform](../platform.md)
adds.

A universe does not reserve capacity. Use separate deployments when you need
separate administrators, encryption keys, capacity, or failure domains.

## Universes and the authentication mode

`LIGHTSPEED_AUTH_MODE` decides which universes the runtime serves:

- **`authenticated`**: the runtime starts without a universe. You create as many
  as you need, and every configured token can use all of them.
- **`single`**: for private development on one machine. At startup the runtime
  creates the universe whose UUID is in `LIGHTSPEED_PG_UNIVERSE_ID`. Sessions,
  workspaces, and other resources are served for this universe only, and the CLI
  selects it for you. The commands on this page also work in this mode, but you
  cannot work in another universe that you create.

Do not delete the universe of a `single` deployment. The runtime does not start
with the UUID of a deleted universe.

## Create and select a universe

You need a [CLI connection](../using-lightspeed/cli.md) to the runtime.

```bash
lightspeed universe create --handle research --name "Research"
lightspeed universe use research
lightspeed universe status
```

`create` prints the universe's UUID and handle. `use` saves the selection in
your connection. To address another universe in one command, add
`--universe HANDLE_OR_UUID`. `lightspeed universe list` shows all of them and
marks the selected one.

The **UUID** never changes. The **handle** is a name that is unique in the
deployment: 1 to 63 lowercase letters, digits, and hyphens, starting and ending
with a letter or a digit. Without `--handle`, the runtime makes one from the
UUID, such as `u-41d07ab355e1`.

A new universe is empty. Continue with [Models and
credentials](../using-lightspeed/models-and-credentials.md), or attach a [shared
vault](#share-credentials-between-universes) that already has your model keys.
To provision machines, also let the universe use an environment provider:

```bash
lightspeed environment binding put PROVIDER_ID
```

`universe create` also takes these options:

| Option | Effect |
| --- | --- |
| `--id UUID` | Use this UUID. Repeating the command returns the existing universe without changing it, so a script can run it again. A deleted universe's UUID cannot be used again. |
| `--protected` | Refuse deletion. See [Protect a universe or let it expire](#protect-a-universe-or-let-it-expire). |
| `--expires-in 7d` | Delete the universe after this time. |
| `--metadata KEY=VALUE` | Describe the universe. Repeat it for more entries. |
| `--vault VAULT` | Use this shared vault. Repeat it for more vaults, in lookup order. |

You can also create and list universes with the runtime image. This uses the
database directly, so it works while the runtime is stopped:

```bash
docker run --rm --network lightspeed --env-file runtime.env \
  "$LIGHTSPEED_RUNTIME_IMAGE" universe create --handle research
```

## Change the handle, name, or metadata

```bash
lightspeed universe set-handle research research-archive
lightspeed universe metadata put research-archive team=data stage=production
lightspeed universe list --metadata team=data
```

A new handle takes effect at once. Requests and scripts that use the previous
handle fail, and another universe may take it. Use the UUID where a name must
never change.

`metadata put` replaces all entries, so list every entry you want to keep. A
universe has at most 32 entries, with keys of up to 64 bytes and values of up to
256 bytes. A key cannot start with `lightspeed.`.

To change the display name later, save the parameters as `name.json` and call
the API operation:

```json
{ "universe": "research-archive", "displayName": "Research archive" }
```

```bash
lightspeed api deployment/universes/configuration/put --params name.json
```

## Protect a universe or let it expire

Protection stops a universe from being deleted by mistake. The runtime refuses
to delete it until you remove the protection.

```bash
lightspeed universe protect research
lightspeed universe unprotect research
```

An expiry does the opposite. It suits universes for tests or demonstrations:

```bash
lightspeed universe set-expiry trial 7d
lightspeed universe set-expiry trial never
```

When the time has passed, the runtime deletes the universe as described below.
Using the universe does not move the date. A universe cannot be protected and
have an expiry at the same time, so remove one before you set the other.

## Delete a universe

Deletion is permanent. To get a deleted universe back, you must restore the
whole deployment from its [recovery
set](upgrades-and-recovery.md#preserve-a-complete-recovery-set).

```bash
lightspeed universe delete trial --wait
```

The CLI asks you to type the handle. `--yes` skips the question in scripts.
`--wait` waits up to five minutes for the cleanup to finish. Give it a longer
time with a value such as `--wait 30m`.

The runtime closes the universe at once: it refuses new requests and releases
the handle. A process with the `sessions` role then does the cleanup in the
background. It removes bot schedules, stops workflows, closes provisioned
machines, and deletes the stored objects and database records. You can repeat
the command to see whether the state is `deleting` or `deleted`.

The runtime keeps a permanent record of each deleted universe:

```bash
lightspeed universe list --deleted
lightspeed universe list --deleted --json
```

In the JSON output, `summary` counts what the universe contained and what was
removed. `summary.removed.environmentsUnconfirmed` lists machines whose provider
did not confirm the closure in time. Look for these machines at the provider and
remove them there.

Deleting a universe does not remove:

- machines that you connected yourself, and the daemon that runs on them
- shared vaults
- backups, and the histories that Temporal keeps for closed workflows
- messages sent to, and changes made in, external systems

## Share credentials between universes

Each universe has its own vault for its credentials and model providers. A
**shared vault** holds credentials and model providers for several universes.
Use one when they should all use the same model account or tool credential.

```bash
lightspeed vault create team-keys --display-name "Team keys"
lightspeed model provider put openai --vault team-keys --api-key-env OPENAI_API_KEY
lightspeed universe vaults set research team-keys
lightspeed universe vaults read research
```

`universe vaults set` replaces the universe's complete list. Name the vaults in
lookup order, at most seven. Without any vault, it detaches them all.
`lightspeed vault list` shows how many universes use each vault.

### Know which record is used

The runtime looks for a model provider in the universe's own vault first, then
in the shared vaults in the order of the list. It uses the first record with the
requested ID and does not continue if that record is disabled or has no key. A
universe can therefore replace a shared provider with its own record of the same
ID.

A credential for an MCP server or a [variable of an
environment](../environments/variables.md) is looked up in the same order when you set
it. The reference then keeps the vault in which it was found.

To see the shared records beside the universe's own:

```bash
lightspeed model provider list --include-attached
lightspeed credential list --include-attached
```

### Manage what a shared vault holds

Add `--vault VAULT` to the `lightspeed model provider` and
`lightspeed credential` commands to work in a shared vault. A changed key
applies to every universe that uses the vault, from the next request. Those
universes also share the account's quota.

Some rules are stricter than in a universe's own vault:

- A model provider takes an API key or no authentication. It cannot use an OAuth
  credential.
- A credential needs an `--audience`, unless you create it with `--retrievable`.
- A provider's key can be used in variables of environments only if you set
  `--bindable`.

A vault cannot be deleted while a universe uses it, and cannot be detached from
a universe while one of its MCP servers or a variable of its environments refers to it.
The error names what still uses the vault.

```bash
lightspeed universe vaults set research
lightspeed vault delete team-keys
```

## Use the HTTP API

The operations are under `/api/v1/universes` and `/api/v1/vaults`. Creating a
universe through the API requires a `universeId` that you choose:

```bash
curl --fail-with-body http://127.0.0.1:18080/api/v1/universes \
  --header "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  --header "Content-Type: application/json" \
  --data '{"universeId":"6f9f3d2e-6a5b-4a0e-9d0c-2f4f5f1c7a10","handle":"research"}'
```

After you request a deletion, `GET /api/v1/universes/{universe}` with the UUID
still returns the universe and its cleanup step. HTTP 410 (`gone`) means that
the cleanup is complete. See the [API
reference](../../api/contract/api-reference.md#deployment-operations) for all
operations and [Build with the API and
SDKs](../integrating-and-extending/api-and-sdks.md) for the clients.
