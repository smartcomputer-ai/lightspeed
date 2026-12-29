# Troubleshoot a deployment

This page helps you find why a runtime does not start, a request fails, or
accepted work does not continue. Start at the last step that worked, and do not
restart services that do their job.

Before you change anything, write down the release, the time, the exact error,
the universe's UUID, and the ID of the session, run, bot, or environment. Save
the relevant logs. Remove credentials and private conversations before you share
them.

## Find where the problem is

| Symptom | Start here |
| --- | --- |
| The runtime does not start | [Startup and configuration](#startup-and-configuration) |
| The CLI or a client cannot connect, or a universe is unknown | [Connections and universes](#connections-and-universes) |
| A run is queued, waiting, or does not end | [Session progress](#session-progress) |
| Every tool call takes 0.4 seconds or more | [Every tool call is slow](#every-tool-call-is-slow) |
| The model refuses a request, or a tool is missing | [Models and MCP](#models-and-mcp) |
| A machine is disconnected, or a command does not see a file | [Environments](#environments) |
| A larger upload fails | [Blob writes](#blob-writes) |
| Closed work still uses storage or machines | [Retention and cleanup](#retention-and-cleanup) |

`GET /health` only shows that the process accepts HTTP requests. It does not
check Temporal, the workers, or access to a model. Complete a small run to check
all of them. [Operate Lightspeed](operations.md) lists the health endpoints and
explains the log identifiers.

## Startup and configuration

The runtime names the setting it refuses in its output:

```bash
docker logs --tail 100 lightspeed-runtime
```

| Error area | What to check |
| --- | --- |
| Authentication mode | `LIGHTSPEED_AUTH_MODE` is required. `authenticated` needs at least one [runtime token](../reference/environment-variables.md#runtime-api-tokens) of 32 characters or more. `single` needs `LIGHTSPEED_PG_UNIVERSE_ID`. |
| PostgreSQL connection | The database URL, the credentials, and the network path from inside the container. |
| Schema verification | Run `schema-version` with the image you want to start. If it asks for a migration, run `migrate`. See [Upgrades and recovery](upgrades-and-recovery.md#recover-a-failed-upgrade) for an error in the ledger. |
| Temporal connection | The address, the namespace, the certificates, and the API key. The namespace must exist. See [Secure the Temporal connection](configuration.md#secure-the-temporal-connection). |
| Object store | Every setting of the chosen backend, including the bucket or container. Even an empty variable counts as a setting, so remove the ones you do not use. See [Choose the blob backend](configuration.md#choose-the-blob-backend). |
| Listeners and environment routing | Each listener needs its own address and port. An environment listener that is not on the loopback address needs `LIGHTSPEED_ENVIRONMENT_PUBLIC_BASE_URL` or `LIGHTSPEED_ENVIRONMENT_REGISTRATION_URLS`. |
| Secrets | `LIGHTSPEED_SECRETS_MASTER_KEY` must be the base64 form of 32 bytes. Use the key that encrypted the stored credentials. |
| Model catalog | A file in `LIGHTSPEED_MODEL_CATALOG_FILES` is missing or invalid. The error names the file and the place in it. |

`localhost` inside a container is the container itself. Use an address that
other containers can reach. For a development runtime, `./dev.sh status` shows
which service failed.

## Connections and universes

```bash
lightspeed connect status
lightspeed universe list
```

| What you see | What to check |
| --- | --- |
| The CLI cannot reach the address | The runtime's private API listens on port 18080 by default. Use its address, not the public webhook or daemon address. |
| `request is not authenticated` (HTTP 401) | The runtime is in `authenticated` mode, and the connection has no token or a wrong one. The runtime reads its tokens at startup, so restart it after you change one. |
| `identity headers are not accepted in single mode` | The runtime is in `single` mode and takes no token. Add the connection again with `--single`. |
| `The deployment speaks an HTTP contract revision that this CLI does not support.` | Use the CLI of the runtime's release. |
| HTTP 404, `unknown universe` | Check the handle or UUID. A handle can have been changed, and a deleted universe is gone at once. In `single` mode, only the configured universe is served. |

A runtime token can do everything, so a refused operation is not a missing
permission. Read the error's `kind` and message. See [Universes](universes.md)
for protection, expiry, and deletion.

## Session progress

Read the session before you suspect a worker:

```bash
lightspeed session read SESSION_ID
lightspeed session read SESSION_ID --json
```

`activity` shows `idle`, `working`, or `waiting`. A new message can wait behind
an active run. A run can also wait for an approval, a timer, a command, or a
sub-agent. This is normal. Answer the approval, or look at what the run
waits for.

### The run waits for nothing

If you see no reason to wait, look at the workflow in the Temporal UI. Its ID is
`<universe-uuid>/<session-id>`. Check its status, failed activities, and the
workers that poll the session queue. Workflow and activity workers must both be
there. A process with only the `bots` role does not serve sessions.

A long session continues in several Temporal executions. Follow the chain to
find an older event. Temporal's run ID is not the Lightspeed run ID. [Find the
responsible process and
workflow](operations.md#find-the-responsible-process-and-workflow) explains the
identifiers in the logs.

### Every tool call is slow

If every tool call takes 0.4 seconds or more, even a command that does
nothing, look at the session's workflow in Temporal. When its steps start
exactly 50 ms apart, the Temporal server limits how often it takes up new work.
More runtime processes do not help. [Set up the Temporal
server](configuration.md#set-up-the-temporal-server) has the two settings that
remove the wait, and a command that lists when the steps started.

### The session's workflow stopped

If the session is open but its workflow is gone, reading it shows
`executionFailure`, and new runs answer `sessionExecutionStopped`. The logs
contain `session_workflow_failed` or `stale_active_projection`. Unless the reason is
`missing`, nothing restarts the session by itself. Save the history and the error, then [restart
it](upgrades-and-recovery.md#restart-a-stopped-session).

A session that answers `sessionBootstrapFailed` never finished its start and has
nothing to restart. Close it with `lightspeed session close SESSION_ID --force`
and create a new one. Closing is permanent, so do not close a session you want
back.

If the workflow runs but its tasks fail again and again with a nondeterminism
error, or with a payload that does not convert, the release cannot replay its
history. See [Decide whether the release breaks open
work](upgrades-and-recovery.md#decide-whether-the-release-breaks-open-work). The
log line `promise_repair_repeated` can be the first sign.

### A run failed

The newest runs are in the JSON output of `session read`. A failed run has a
`kind` and a message:

| Kind | Meaning |
| --- | --- |
| `modelFailure` | The provider, or the way to it, failed. Lightspeed retried for up to 21 minutes. |
| `requestRejected` | The provider or Lightspeed refused the request. Correct what the message names. The input that the model had not answered is removed from the context, so the next run does not send it again. |
| `contextFailure` | The conversation no longer fits the model, or has too many entries. See [Context that is too long](#context-that-is-too-long). |
| `outputTruncated` | The model reached its output limit. Raise `maxOutputTokens` or lower the reasoning effort. |
| `limitExceeded` | The run needed more turns than `maxTurns` allows. |
| `internal` | The session refused a step. Look for `session_step_refused` in the error log. |

`operationPending` is not a failure. The request still waits, usually for a
compaction. You can repeat it with the same submission ID. [Sessions and
runs](../using-lightspeed/sessions-and-runs.md) explains queues, steering, and
cancellation.

## Models and MCP

Check the provider ID, the API kind, and the model name together, in the
universe of the session. Then read the provider's error: a wrong key, a used-up
quota, an unsupported parameter, and a network failure need different
corrections.

```bash
lightspeed model provider list --include-attached
lightspeed model list
lightspeed model defaults read
```

| What you see | What to do |
| --- | --- |
| `modelDefaultUnset` | Name a model in the session or its profile, or set a default with `lightspeed model defaults set agent-run`. A provider key alone does not choose a model. Transcription needs the `speech-to-text` default. |
| `model provider … has no API key yet; set it under Models` | The provider was created without a key. Set one with `lightspeed model provider put`. |
| `credential … has no value yet` | Set the value with `lightspeed credential replace`. |
| A provider in a [shared vault](universes.md#know-which-record-is-used) is not used | The universe has its own record with this ID. If that record is disabled or has no key, the lookup stops there. Delete the record to use the shared one. |
| The provider refuses a request after you changed the model | Change back to the earlier model, or start a new session. |
| The log says `preview disabled` | Only the live preview of this answer stopped. The answer itself can still complete. |
| `Chat Completions stream ended without reporting usage` | The provider sent the answer without token counts. |

[Models and credentials](../using-lightspeed/models-and-credentials.md) explains
providers and defaults.

### Context that is too long

A session with automatic compaction makes its context smaller and tries again in
the same run. A session with compaction `disabled` does not. One very large
entry can still fail, and the error names it. A session can hold 2,000 context
entries. When it reaches this limit, turn compaction on or request one. See
[Manage long
conversations](../using-lightspeed/sessions-and-runs.md#manage-long-conversations).

If the provider keeps refusing the same entry, replace it. The run's failure
names the entries in `entryIds` when they are known. Cancel active work first:

```bash
lightspeed session context list SESSION_ID
lightspeed session context replace SESSION_ID item_12 "The file was too large."
lightspeed session context redact SESSION_ID item_12
```

`replace` writes your text. `redact` writes a note that the entry was removed.
Both work for user messages and tool results, and keep the session's event
history.

### An MCP tool is missing or fails

Registering a server does not give its tools to every session. Check that the
session's active configuration names the server, and that the server
offers the tool:

```bash
lightspeed mcp tools SERVER_ID
lightspeed session read SESSION_ID
```

A tool that waits for approval is not missing.

For a server on a private network, two settings are needed:
`--allow-private-network` on the server, and its host or address range in
`LIGHTSPEED_MCP_PRIVATE_NETWORKS` on the runtime. The error
`outbound hostname resolved to a forbidden address` means that the list covers
neither the host name nor every address it resolves to. If the credential is
refreshed with OAuth, the authorization server is checked on its own, so it also
needs an entry.

If the model provider executes the MCP calls, the provider must reach the
server. This is another network path than from the runtime. [Tools and
MCP](../using-lightspeed/tools-and-mcp.md) explains both.

## Environments

```bash
lightspeed environment read ENVIRONMENT_ID
```

Look at the source, the state, and the status message:

- **A paused or stopped machine** wakes up when a tool uses it. If the call
  keeps waiting, check the data route of the provider.
- **A disconnected registered machine** needs its daemon. Read the daemon's own
  output. The daemon uses two public WebSocket routes, and the control route can
  work while the data route fails. Check that the proxy allows WebSocket
  upgrades on both, and that the workers have the private gateway URL and token.
  Several gateways must reach each other. Keep the daemon's state directory,
  because it holds the identity.
- **A failed provisioned machine** needs its provider. Check the provider's
  `/health`, that the universe is [bound to the
  provider](universes.md#create-and-select-a-universe), the template, and the
  boot output of the machine.

[Bring your own compute](../environments/bring-your-own-compute.md), [Incus
VMs](../environments/incus-vms.md), and [Networking and
ingress](../environments/networking-and-ingress.md) have the detailed steps.

If a process does not see a workspace file, remember that a workspace and a
machine have separate file systems. [Connect the
workspace](../environments/connected-workspaces.md) to the machine, and check the working
directory of the command. A restarted daemon ends running commands, as
[Commands](../environments/commands.md#know-what-survives-a-restart) explains.

## Blob writes

`blob exceeds inline threshold (65536 bytes) but no object store is configured`
means that the deployment has only PostgreSQL, which stores blobs of up to 64
KiB. [Configure an object store](configuration.md#choose-the-blob-backend),
restart the runtime processes, and try again.

If an object store is configured, check whether a write or a read fails. For a
write, check the endpoint and the permissions. For a read, check that the object
is still at the location that the database recorded. Lightspeed does not copy
old objects when you change the bucket or the endpoint.

## Retention and cleanup

A closed session keeps its history until a retention rule or a person deletes
it. Automatic deletion waits for the deadline of the root session and until all
its sub-agents are closed. A warning in the log names up to eight sessions that
an open sub-agent holds back. Blobs are deleted later, when nothing refers to
them and their grace period has passed. See [Manage retention and blob
collection](operations.md#manage-retention-and-blob-collection).

Closing a session does not always end its machine. A machine follows its own
owner and idle policy, and a machine that you connected yourself always stays
yours. [Power and cleanup](../environments/power-and-cleanup.md) explains who
closes what.

A deleted universe removes both. Check its record for machines whose closure the
provider did not confirm. See [Delete a
universe](universes.md#delete-a-universe).
