# Operate Lightspeed

This page is for the person who keeps a runtime running: what to monitor, how to find
the cause of a problem in the logs, how to add capacity, how to free storage, and how
to stop and restart safely.

The examples use the container `lightspeed-runtime` from
[Self-host Lightspeed](self-hosting.md).

## Know what health checks tell you

| Part | Check | What it proves |
| --- | --- | --- |
| Runtime with `gateway` or `environment-gateway` | `GET /health` on each listener | The listener answers. It does not check PostgreSQL, Temporal, or the workers. |
| The same | `GET /ready` on each listener | With the `environment-gateway` role, HTTP 503 means that the process is shutting down or could not renew its registration in the database. Otherwise HTTP 200. |
| Runtime with only `sessions`, `bots`, or `code` | No HTTP endpoint | Watch the process, and its pollers in Temporal. |
| Incus provider | `GET /health` | The Incus servers answer. Otherwise HTTP 503. |
| Environment daemon | No HTTP endpoint | Read its output, or run a harmless command on the machine. |

```bash
curl --fail http://127.0.0.1:18080/health
curl --fail http://127.0.0.1:18083/ready
```

A healthy listener can sit in front of a system that does no work: no worker runs, the
model key is wrong, or a machine is offline. Test the whole path from time to time,
and after each change:

```bash
lightspeed chat "Reply with the word ready."
```

The command ends with exit code 0 if the run completes, so a monitoring job can use
it. It creates a session each time. Close and delete these sessions, as described
under [Manage retention](#manage-retention-and-blob-collection).

## Find the responsible process and workflow

Collect the universe, the session, run, bot, or environment ID, and the time of the
error. `lightspeed universe status` shows the universe's UUID, which logs and
workflows use instead of the handle.

### Logs

```bash
docker logs --tail 100 lightspeed-runtime
```

`LIGHTSPEED_LOG_FORMAT` chooses `compact`, `pretty`, or `json`. Use `json` if you collect
logs in another system. `RUST_LOG` sets the level of detail. This value shows more of
the runtime for one investigation:

```dotenv
RUST_LOG=warn,temporal_runtime=debug,temporal_workflow=info
```

Create the container again after a change in `runtime.env`.
`docker restart` does not read the file again.

Log lines about sessions carry `universe_id`, `session_id`, `workflow_id`,
`temporal_run_id`, `lightspeed_run_id`, and `session_head_seq`. Watch for these events:

| `event` | Meaning | What to do |
| --- | --- | --- |
| `session_workflow_failed` | A session's workflow ended with an error. | Read `error`, then [restart the session](upgrades-and-recovery.md#restart-a-stopped-session). |
| `stale_active_projection` | A session has an active or queued run, but its workflow has stopped. Only a message restarts it, and only if Temporal has no record of the workflow. | The same. Do not delete anything in Temporal before you know the cause. |
| `session_rollover_delayed` | A session's workflow history is long, and work in progress keeps it from starting a fresh one. | Usually nothing. If it repeats for hours, look at the pending work in Temporal. |
| `promise_repair_repeated` | A repair signal from five minutes ago has not taken effect. The workflow is busy or stuck. | Look at its pending workflow task in Temporal. |

Every five minutes, each process with the `sessions` role also writes a summary of its
repair pass, with `duration_ms`, `sessions_scanned`, and the number of repairs and
errors.

### Temporal

The workflow of a session has the ID `<universe-uuid>/<session-id>`. In Temporal's web
interface or CLI, check its status, failed activities, and whether the task queue has
pollers.

The `sessions` role polls two task queues. The second one has `-watch` at the end of its
name. It is for requests that wait until a command on a machine has ended, so an
activity `watch_commands` that has been running for minutes is normal.

`temporal_run_id` and `lightspeed_run_id` are different things. A long session
continues in a new Temporal execution of the same workflow, and one Lightspeed run can
span both. Search the whole chain of executions for older events.

The runtime does not export metrics of its own. Use the logs, Temporal's metrics,
and those of your database and hosts.

### Store model requests for debugging

`LIGHTSPEED_LLM_DEBUG_DUMPS=true` stores the complete request to and response from the
model provider for each call. Credentials are removed, but the dumps contain the whole
conversation. Add `llm_runtime=debug` to `RUST_LOG` to see where each dump is
stored. Turn it on for one investigation, limit who can read the logs, and turn it
off again. The dumps are deleted with other unused blobs.

## Scale the process that does the work

Start with one process for all [roles](overview.md#runtime-roles-and-scaling). Before you
add another, find out what is slow: waiting work in a task queue, the model
provider's rate limits, or the database. More processes help only with the first.

To add capacity, start more processes with the same settings. Select roles with
`LIGHTSPEED_ROLES`, for example `sessions,code` for workers without a listener. Keep in
mind:

- Each process opens its own database connections and has its own blob cache of
  256 MiB, which `LIGHTSPEED_BLOB_CACHE_BYTES` changes.
- A process with the `code` role runs up to four scripts at once.
  `LIGHTSPEED_CODE_MAX_CONCURRENT_EXECUTIONS` changes that.
- Put a load balancer in front of several `gateway` processes. Any of them can answer
  any request.
- As soon as one process runs without the `environment-gateway` role, set
  `LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN` to the same random secret everywhere, for
  example from `openssl rand -hex 32`. Set `LIGHTSPEED_ENVIRONMENT_GATEWAY_URL` to an
  address that all workers can reach.

### Several environment gateways

Give each process with the `environment-gateway` role its own address, where the
others can reach it:

```dotenv
LIGHTSPEED_ENVIRONMENT_GATEWAY_PEER_URL=http://10.0.0.12:18083
LIGHTSPEED_ENVIRONMENT_GATEWAY_URL=http://environments.internal.example:18083
LIGHTSPEED_ENVIRONMENT_GATEWAY_TOKEN=<shared-secret>
```

The first value differs for each process. The other two are the same everywhere. A
machine stays connected to one gateway, and the gateways forward work to
the right one. Use `/ready` in the load balancer, so that it stops sending new
connections to a gateway that shuts down. The daemon reconnects by itself, but a
command that was running through the lost connection may be interrupted. Check what
it did before you repeat it. See
[Networking and ingress](../environments/networking-and-ingress.md).

## Manage retention and blob collection

Closing a session keeps its history. Storage is freed in steps:

1. **Close** the session: `lightspeed session close SESSION`.
2. **Delete** it: `lightspeed session delete SESSION` removes a closed session and its
   history at once. Add `--cascade` to include its sub-agents.
3. **Collect blobs**: a background job deletes blobs that nothing refers to any more,
   after a waiting time of seven days.

With `--metadata KEY=VALUE` instead of a session ID, `close` and `delete` work on every
session with that metadata.

To hide sessions first and decide later, delete them softly. That keeps their
history and frees nothing. You can also do it automatically, some time after a session
closes:

```bash
lightspeed session delete SESSION --soft-delete
lightspeed session retention SESSION --delete-after 30d
```

A session with sub-agents is hidden only when all of them are closed too. To list
softly deleted sessions of the universe `main`, and to remove one for good, use the
API operations:

```bash
echo '{"universe":"main"}' > deleted.json
lightspeed api deployment/sessions/deleted/list --params deleted.json

echo '{"universe":"main","sessionId":"SESSION"}' > purge.json
lightspeed api deployment/sessions/purge --params purge.json
```

### Blob collection

The seven days begin when a blob was last written, or when a request or an agent's tool
last used it. A download does not extend them. The time must be longer than anyone needs
between an upload and its first use. Change it with
`LIGHTSPEED_CAS_SWEEP_GRACE_MS`. The value `0` turns collection off.

To see what a pass would delete:

```bash
docker run --rm --network lightspeed --env-file runtime.env \
  "$LIGHTSPEED_RUNTIME_IMAGE" cas-sweep --dry-run
```

Without `--dry-run`, the command deletes. One pass looks at up to 100,000 records in each
universe, and the next one continues there. `leader_busy: true` means that the
background job is working at the moment and the command did nothing. `object_errors`
counts failures of the object storage, `errors` those of the database.

To remove a whole universe, see [Universes](universes.md#delete-a-universe).

## Stop and restart services

Stop the runtime with its normal signal, SIGTERM or SIGINT. It stops taking new work,
closes the connections to machines, and ends within about 30 seconds. `docker stop`
does this with the time from the self-hosting guide.

Sessions survive a restart: Temporal gives their work to the next process. A
command or request to an outside system that was in progress may run a second time or be
reported as failed. Check its result before you repeat it.

- **Restart with the same version**: at any time.
- **Start another version**: follow
  [Upgrades and recovery](upgrades-and-recovery.md). A version that changes the
  workflows needs a new Temporal namespace.
- **Planned maintenance**: look at active work first with `lightspeed session list`, and
  stop the systems that send new work.

Closing a session waits up to 45 seconds. If the answer is `operationPending`, the
session is still finishing something and closes later. `lightspeed session close SESSION
--force` cancels its work and closes it in any case. That is final.
