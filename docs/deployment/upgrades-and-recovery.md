# Upgrades and recovery

This page explains how to move the runtime to another release, what to back up,
and how to recover. An upgrade has two risks: the new release must accept your
database, and open Temporal workflows must be able to continue on the new code.
Check both before the maintenance window.

## Prepare the target release

Read the release notes of every release between yours and the target. They name
schema changes, changed settings, and whether you need a new Temporal namespace.

[Get the target image](self-hosting.md#get-the-runtime) before you stop anything, and set
`LIGHTSPEED_RUNTIME_IMAGE` to it. To see its version and commit:

```bash
docker run --rm "$LIGHTSPEED_RUNTIME_IMAGE" --version
```

Keep the old image and its configuration until you no longer want to go back.

If you run your own Temporal server, check that it has the [two settings that
make tool calls fast](configuration.md#set-up-the-temporal-server). They do not
depend on the release of the runtime, so you can add them at any time.

The runtime, the environments (daemons and providers), and the SDKs with the CLI have
versions of their own. What has to match are the numbers below. They are in
[`release/metadata.env`](../../release/metadata.env) of the source, and each version on
the [release page](https://github.com/smartcomputer-ai/lightspeed/releases) states them in
its file `release.json`:

| Value | What it means for an upgrade |
| --- | --- |
| `LIGHTSPEED_SCHEMA_REVISION` | The database schema. A higher number means that you must run `migrate`. |
| `LIGHTSPEED_HTTP_CONTRACT_REVISION` | The HTTP API. The CLI refuses a runtime with another number. |
| `LIGHTSPEED_ENVD_PROTOCOL_VERSION` | A change means that you must [upgrade environment daemons](#upgrade-environment-daemons). |
| `LIGHTSPEED_CONTROLLER_PROTOCOL_VERSION` | A change means that you must redeploy every environment provider together with the runtime. |
| `LIGHTSPEED_ENVD_PROTOCOL_REVISION`, `LIGHTSPEED_CONTROLLER_PROTOCOL_REVISION` | The second part of these two versions, as in `8.1`. It goes up when something is added. Daemons and providers with another revision keep working, and only lack what was added. |

**Daemon protocol `8.0` and provider protocol `6.0` are the first with a revision.** When
you come from an older one, update every provider, every daemon and every image that
contains a daemon together with the runtime. Later, you need this only when the first
number changes.

**In the same release, jobs go away.** Agents
[run commands](../environments/commands.md), and wait for those that take long. Let jobs
finish or cancel them before the upgrade, also those that agents started, then [move to a
new Temporal namespace](#move-a-breaking-release-to-a-new-namespace). Read the results
that you still need before: a new daemon deletes what the old one kept of its jobs.

- **Programs that call `environments/jobs/create`, `read` or `cancel`** need a change. Use
  [`environments/commands/start`](../environments/commands.md#run-a-command-from-a-program),
  `read` and `cancel`. A result stays for two hours and not for seven days, and what a
  command leaves running is not stopped any more.
- **Bot triggers that poll a command** are deleted by `migrate`. A poll reads from a URL.
- **The access level `jobs` of an environment** is gone. Write `"access": "exec"` where
  your own files say `"access": "jobs"`, also in code that calls the API. The API refuses
  the old name.
- **Stored profiles** are changed by `migrate`. `exec` allows the same as `jobs` did.
- **Open sessions** get the new tools with their next run. Those that were created with `jobs` can do the same as
  with `exec`.
- **Instructions and skills** that name `job_run` or `job_submit` need a change. An agent
  that should leave something running now has to
  [detach it](../environments/commands.md#keep-a-command-running).

**For the upgrade to schema revision 25, the runtime must be stopped**, as in [the steps
below](#upgrade-the-single-host-installation), because `migrate` rebuilds indexes and
nothing can read or write files meanwhile.

**The same holds for schema revisions 26 and 27**, where `migrate` also [converts profiles and
sessions](#profiles-and-sessions-are-converted).

### Profiles and sessions are converted

With schema revision 27, profiles have a new structure, the database keeps every revision of
them, and each session has a profile or [a configuration of
its own](../using-lightspeed/profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own).
`migrate` converts everything that is stored, once. An older runtime can't read the result, so stop
every runtime before, start the new one on [a new Temporal
namespace](#move-a-breaking-release-to-a-new-namespace).

**Run `migrate` with the same settings as the runtime**, also those of the object store and its
credentials, because long instructions can be stored there. If it can't reach the store, it stops
with an error and gives nothing up. Correct the settings and run it again.

A profile keeps its revision number. A session gets a configuration of its own with what it
had, and stays on its active machine. It doesn't use its profile any more, until you [choose
the profile again](../using-lightspeed/profiles-and-instructions.md#choose-a-profile-or-a-configuration-of-its-own).

**Keep the output of `migrate`.** It lists what needs your attention, what each profile and session
loses, and under `GIVEN UP` what can't be converted, with the reasons. Those stay as they were, and
the runtime starts but can't open them. Save such a profile again under the same ID to replace it.

**To see all of this before the upgrade**, restore a backup of the database into a separate one, and
run `migrate` of the new release there. Copy `runtime.env` to `copy.env` for that, and put the
address of the copy there as `LIGHTSPEED_POSTGRES_URL`. The object store can stay the same,
because `migrate` only reads from it. Don't start a runtime with `copy.env`.

```bash
docker run --rm --network lightspeed --env-file copy.env \
  "$LIGHTSPEED_RUNTIME_IMAGE" migrate
```

**Check the MCP servers of machines.** Calls to them can't wait for approval any more. The output
lists the profiles and sessions that had this under `ATTENTION`. There you also find those that
lost their instructions, because the text was a reference to content that is gone.

These settings have no place in the new structure and are dropped:

- all machines but the active one of a session, or the default one of a profile
- attached workspaces beside a machine, and attached snapshots
- the working directory in attached workspaces, and your own folders for instructions and skills
- the choice of the machine by the agent, and `toolChoice`
- lists of tools for an MCP server or for code mode, and most limits of code mode
- `limits.maxTurns`, which only a single run can have now

**Change your own profile files**, because `lightspeed profile import` refuses the old
structure. Before:

```json
{
  "profileId": "coder",
  "instructions": { "type": "text", "text": "Write and test code." },
  "config": {
    "model": { "providerId": "openai", "apiKind": "openai:responses", "model": "gpt-6-astra" },
    "generation": { "reasoningEffort": "high" },
    "features": {
      "environments": {
        "prompts": {},
        "environments": [
          { "environmentId": "build", "default": true, "access": "exec", "workingDirectory": "/srv/shop" }
        ]
      },
      "mcp": { "servers": [{ "serverId": "github" }] },
      "web": { "fetch": {} }
    }
  },
  "retention": { "deleteAfterCloseMs": 2592000000 }
}
```

After:

```json
{
  "profileId": "coder",
  "instructions": "Write and test code.",
  "model": {
    "providerId": "openai",
    "apiKind": "openai:responses",
    "model": "gpt-6-astra",
    "options": { "reasoningEffort": "high" }
  },
  "environment": { "environmentId": "build", "directory": "/srv/shop" },
  "environmentUse": { "access": "exec", "instructions": true },
  "mcpServers": ["github"],
  "tools": { "webFetch": true },
  "lifecycle": { "deleteAfterCloseMs": 2592000000 }
}
```

In a release with schema revision 29 or later, [write `agents` instead of
`subagents`](#settings-for-sub-agents-are-converted) as well.

[What a profile contains](../using-lightspeed/profiles-and-instructions.md#what-a-profile-contains)
shows every setting. **Programs that call the API** use the same structure: `session/start` takes
a `profile` or a `config`, and `session/config/put` and `session/environment/put` change them
later. A session with an [installed
agent](../using-lightspeed/sessions-and-runs.md#run-an-installed-agent-on-an-environment) has
methods of its own: `session/external/start`, `session/external/read`, and
`session/external/put`.

### Settings for sub-agents are converted

With schema revision 29, everything that an agent may do with other agents is in one section
of its profile, and it has [new tools](../using-lightspeed/subagents-and-federation.md) for it.
Stop every runtime before you run `migrate`, and start the new one on [a new Temporal
namespace](#move-a-breaking-release-to-a-new-namespace). **Let open assignments end before**, or
they are cancelled.

`migrate` converts all profiles with their revisions, and the configurations of sessions:

| Before | Now |
| --- | --- |
| `subagents.agents` | `agents.profiles` |
| `subagents.maxDepth`, `maxConcurrent`, `runTimeoutMs` | The same in `agents` |
| `environmentUse.agents: true` | `agents.installed: "all"` |

- **Change your own profile files and programs.** The API refuses the old names.
- **Instructions and skills** that name `agent_run` or `agent_delegate` need a change:
  `agent_start` starts a child, `agent_assign` gives it more work, and `await` waits for the
  result. `session_rename` is now `agent_rename`.
- **Sub-agents can wait for people.** A call that needs approval was rejected in a sub-agent
  until now. It waits for an answer in the sub-agent's session. Set `runTimeoutMs` if nobody
  looks after it.
- **Submission IDs that begin with `subagent_run_`** are reserved for the runtime.

## Decide whether the release breaks open work

Temporal rebuilds a workflow by replaying its history through the workflow code.
If the new code issues other commands or expects other payloads, an open
workflow cannot continue on it. Read the release notes, then compare the two
releases in a checkout of the source:

```bash
scripts/release/workflow-compat.sh DEPLOYED_TAG TARGET_TAG
```

| Result | Meaning | What to do |
| --- | --- | --- |
| `restart-in-place` | The workflow code and the Temporal SDK did not change. | Keep the namespace. Open work continues after the restart. |
| `breaking` | Something changed that can break replay. | Let open work finish first, then start the new release on a new Temporal namespace. |

The script compares files. It does not replay your histories, so `breaking` can
be a false alarm. Treat it as breaking unless the release notes say otherwise.

`GET /health` can succeed although Temporal cannot replay a workflow. Look in
the Temporal UI for workflow tasks that fail with a nondeterminism or payload
error. If the new release has such failures, move to a new namespace.

### Move a breaking release to a new namespace

Create the namespace in your Temporal service. Set `TEMPORAL_NAMESPACE` to it in
the same step as the release change, on every runtime process and on every
worker of your own that runs [workflow
tools](../integrating-and-extending/workflow-tools.md). The old and the new code
then never see the same history.

Keep the runtime database unless the release notes say otherwise. It holds the
session logs, so conversations stay readable and sessions can be closed.
Schedules of bots are created again when the runtime starts. Workflows come back
when somebody uses them:

| Open work | What happens on the new namespace |
| --- | --- |
| Session | Reads report `executionFailure` with `missing`. The next message [restarts it](#restart-a-stopped-session) and is then handled as usual. You don't have to do anything. |
| Run that was executing | Fails when the session restarts, with a message that its workflow stopped. No tool call runs twice. |
| Run that waits for an approval, a promise, or a workflow | Continues to wait after the restart. A reply that arrived in the meantime is lost, so the wait lasts until the promise's deadline or until you cancel it. |
| Sub-agent and other started workflows | Do not continue. The parent's promise ends at its deadline or when you cancel it. |
| Command that an agent started on a machine | Keeps running. After the restart, the session follows it again, or stops it if its run has failed. |
| Transcription job | Lost, together with its idempotency key. A retry starts a new job. |
| Bot | Starts again at its next event. Its conversations continue in new sessions without the earlier context. |
| Bot events that were not delivered | Stay stored but are not delivered. [Replay them](../using-lightspeed/bots-and-triggers.md). |
| Bot deduplication and daily budget counts | Start from zero. |

All of this is much smaller on an idle installation, so let work finish first.

The old namespace stays available for inspection. Its bot schedules still start
workflows there that nothing executes, so delete the namespace when you no
longer need it. The main sessions that bots used before the move stay open until
someone closes them.

## Preserve a complete recovery set

Lightspeed has no backup command. Use the backup tools of your PostgreSQL,
Temporal, object store, and machines, and record which backups belong together.

| Material | Why you need it |
| --- | --- |
| Runtime PostgreSQL database | Holds universes, sessions, profiles, workspaces, bots, environments, credentials, the blob catalog, small blobs, and the migration ledger. |
| Object store | Holds the content of larger blobs. The database only knows where they are. |
| `LIGHTSPEED_SECRETS_MASTER_KEY` | Decrypts the stored credentials. Without this key they are lost. |
| Temporal persistence and namespace | Holds workflow histories, timers, and work in progress. Without it, open sessions can [restart from the database](#restart-a-stopped-session), with [these losses](#move-a-breaking-release-to-a-new-namespace). |
| Configuration and other secrets | Runtime API tokens, the environment gateway token, task queues, addresses, and provider settings. API tokens are in the configuration and not in the database. |
| Machines and daemon state directories | Hold the real files of environments, and daemon identities. |
| Images and executables of the release | The restored state needs the release that wrote it. |

An environment provider keeps no records of its own, but its configuration, its
client certificates, the machine inventory, and the disks need their own backup.

Keep the UUIDs of universes. Stored secrets are bound to the UUID of their
vault, so you cannot decrypt them after you copy the records to another
universe.

Backups that were taken at different moments may not fit together. Before you
take them, stop incoming work and the runtime. Record the release, the
configuration, and the time with the set.

### Rehearse a recovery

Restore a copy before you depend on the procedure. Use a separate database,
Temporal service, and object store. Block the copy's access to external systems:
a restored bot still has valid credentials and can do real work.

Check the old data first. Open a known session, read a workspace file and an
attachment, and use a stored credential. Then complete a small new run. A
successful installation from scratch does not prove that your existing data can
be recovered.

## Upgrade the single-host installation

These steps continue [Self-host Lightspeed](self-hosting.md): one container
named `lightspeed-runtime` on the Docker network `lightspeed`, with its settings
in `runtime.env`. Other installations need the same steps in the same order. Old
workers must stop before new workers start, so on Kubernetes use the `Recreate`
strategy.

1. [Check whether the release breaks open
   work](#decide-whether-the-release-breaks-open-work).
2. Stop the clients that submit work and close the public webhook route.
   Schedules and timers still start work inside the runtime, so [pause
   bots](../using-lightspeed/bots-and-triggers.md) with schedules.
3. Let important work finish, or cancel it. Answer the approvals you care about.
   This lists the sessions of the selected universe that are still busy:

   ```bash
   lightspeed session list --json | jq -r '.[] | select(.activity != "idle") | .id'
   ```

   Do not close sessions to pause them. A closed session cannot be opened again.
4. Stop the runtime:

   ```bash
   docker stop lightspeed-runtime
   ```

5. Take the backups of the [recovery set](#preserve-a-complete-recovery-set).
6. For a breaking release, create the new namespace and set `TEMPORAL_NAMESPACE`
   in `runtime.env`.
7. Check that `LIGHTSPEED_RUNTIME_IMAGE` names the new image and migrate the
   database:

   ```bash
   docker run --rm --network lightspeed --env-file runtime.env \
     "$LIGHTSPEED_RUNTIME_IMAGE" migrate

   docker run --rm --network lightspeed --env-file runtime.env \
     "$LIGHTSPEED_RUNTIME_IMAGE" schema-version
   ```

   If you come from a schema revision below 27, read what `migrate` says about [profiles and
   sessions](#profiles-and-sessions-are-converted).
8. Remove the stopped container. Then start the new image with the same
   `docker run` command as [the first
   time](self-hosting.md#migrate-and-start-the-runtime):

   ```bash
   docker rm lightspeed-runtime
   ```

9. Upgrade environment providers and daemons if their protocol version changed. The
   chart of the Kubernetes provider needs its [CRD
   first](../environments/networking-and-ingress.md#upgrade-the-chart).
10. Check the health endpoint and the logs. Open an existing session, read an
    existing file, and complete a small run in it.
11. Open the webhook route and start the clients again. Watch the work that was
    waiting.

The runtime stops cleanly on SIGTERM and SIGINT, which Docker and Kubernetes
send. Give it 30 seconds. It does not wait for every external effect: commands on
machines keep running, and the sessions follow them again after the start.

`migrate` checks the migration ledger, takes a database lock, and applies the
missing migrations one by one. Each migration is committed on its own. If one
fails, the earlier ones stay applied. Correct the cause and run the same
release's `migrate` again.

`schema-version` only reports. It exits with an error while a migration is
missing. The runtime also refuses to start then, and never migrates by itself.

## Restart a stopped session

A session whose workflow has stopped keeps its log and can come back. This
happens when the workflow failed, when someone terminated it, after a breaking
release, and after Temporal data was lost.

Reading the session shows the reason in `executionFailure`: `failed`,
`terminated`, `timedOut`, or `missing`:

- **`missing`** means that Temporal has no record of the workflow, as after a move to a new
  namespace. The next message restarts the session by itself. So does one that arrives long after
  a failure, when Temporal has deleted the old workflow.
- **After any other reason,** new runs answer `sessionExecutionStopped`, and the session stays
  stopped until you have looked at it and restart it:

```bash
lightspeed session restart SESSION_ID
```

Sub-agents and sessions with an
[integration](../integrating-and-extending/workflow-tools.md) never restart by themselves, whatever the reason: their
parent or workflow decides. A run that was waiting for an approval also needs this command first,
or a message.

You can repeat a restart safely. A session that already runs is left alone. API
clients call `session/restart`. For an ordinary session, a repeated
`session/start` with the same ID has the same effect. It does not restart a
session that a bot or another workflow controls, or a sub-agent.

The new execution loads the session from its log. Then:

- A run that was executing fails with a message that its workflow stopped. Its
  last model call or tool call may have completed and may have been paid for.
  Lightspeed does not repeat it, so that a payment or a `git push` cannot happen
  twice.
- A pending code tool call that is not safe to repeat fails.
- A waiting run continues to wait, and queued runs start after it.
- Notifications for the last eight finished runs are sent again. Receivers
  ignore duplicates.

What only the stopped execution knew is lost. This includes replies that were
sent to a waiting run while the session was stopped, and cancellations that were
not delivered yet. A started workflow may therefore run until it ends by itself.

A session without any run history cannot restart, because its start may not have
finished. Close it with `--force` and create a new one. Closing is permanent, so
do not do this to a session you want back.

## Upgrade environment daemons

A daemon and its gateway must use the same environment protocol version. The
gateway refuses a daemon with another version, and the error names both. Upgrade
daemons when `LIGHTSPEED_ENVD_PROTOCOL_VERSION` changes. Other releases can keep
the installed daemon. Update it anyway for a feature that came with a later revision.

How to upgrade depends on how the daemon runs:

- **In a container or on a read-only file system:** build an image with the new
  daemon and roll it out. Leave automatic upgrades off.
- **On a machine that you manage:** replace the executable and restart the
  service, or let the daemon [download the new
  build](#let-daemons-download-the-new-build).
- **On a provisioned machine:** update the provider's image or template, then
  create new machines. A machine with an old daemon fails when it should become
  ready, with an error that names both versions.

A restart keeps the daemon's identity if you keep the state directory. It does not keep
running work: the daemon stops running commands when it starts again, and their promises
fail. Read [Commands](../environments/commands.md#know-what-survives-a-restart)
before you upgrade a machine that is in use.

### Let daemons download the new build

`lightspeed-envd upgrade` installs the build that your deployment publishes.
Restart the daemon's service afterwards. With
`LIGHTSPEED_ENVD_AUTO_UPGRADE=true`, a registered daemon upgrades and restarts
itself when the gateway has another protocol version. It does not follow other
releases.

Both read a discovery document from
`https://<gateway-host>/.well-known/lightspeed-envd`. The runtime does not serve
this document. Add the route to your reverse proxy, or set
`LIGHTSPEED_ENVD_DISCOVERY_URL` to another HTTPS address:

```json
{
  "version": "0.21.0",
  "gitSha": "0123456789abcdef0123456789abcdef01234567",
  "protocolVersion": 8,
  "protocolRevision": 0,
  "artifacts": {
    "x86_64-unknown-linux-musl": {
      "file": "lightspeed-envd-x86_64-unknown-linux-musl.tar.gz",
      "sha256": "<sha256 of the archive>",
      "url": "https://downloads.example.com/lightspeed-envd-x86_64-unknown-linux-musl.tar.gz"
    }
  }
}
```

Each archive contains one file, `lightspeed-envd`. Its URL must use HTTPS and
end with the name in `file`. `lightspeed-envd --print-build` prints the values
that the document must contain. The daemon compares the checksum, version,
commit, target, and protocol before it replaces its executable.

The daemon tries one upgrade for each protocol version of the gateway, so an
outdated document cannot cause a loop. It retries network failures. A wrong
checksum or build stops the daemon. See the [environment-variable
reference](../reference/environment-variables.md#environment-daemon) for private
certificate authorities and the exit codes.

## Recover a failed upgrade

Keep the runtime stopped and the webhook route closed while you decide. Save the
exact error first. You can correct a configuration error without restoring data.

| Failure | Next step |
| --- | --- |
| The runtime says that a migration is required | Run `migrate` of the release you want to start, then `schema-version`. |
| A migration fails | Keep the logs. Earlier migrations may already be applied. Correct the cause and run the same release's `migrate` again. |
| The runtime says that the database has sessions or profiles that it can't read yet | `migrate` stopped early, or an older runtime was still running. Stop it, and run `migrate` again. It [converts](#profiles-and-sessions-are-converted) the rest. |
| An older image refuses the schema | Use an image that supports this schema, or restore the complete recovery set. |
| Stored credentials cannot be decrypted | Restore the master key that belongs to the database. |
| Sessions open but attachments fail | Check the object store and the locations that the database records. |
| Workflow tasks fail with a nondeterminism or payload error | The release was breaking. Move to [a new namespace](#move-a-breaking-release-to-a-new-namespace). |
| A session opens but reports `executionFailure` | Its workflow stopped. [Restart it](#restart-a-stopped-session). |
| Health checks succeed but no work progresses | Check the namespace, the task queues, and the workers. See [Troubleshoot a deployment](troubleshooting.md). |
| A daemon finds no download | Check the discovery document, the archive URL, and the checksum. |

There is no downgrade command. The runtime refuses a schema that is newer than
its own, a gap in the ledger, and a migration with another name or checksum. To
return to an old release after a migration, restore the whole recovery set.
Never edit the migration ledger to pass a check.
`LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA` is only for installations that create the
tables with their own tools. It does not repair a ledger.

Restore the database, Temporal state, object store, configuration, keys, and
machine state together, with the release that wrote them. If you restore only
one of them, blobs can be missing and workflows may not match their sessions.

A restored database does not undo messages that were sent, changes in other
systems, or commands that ran on machines. Check these before you submit the
same work again.
