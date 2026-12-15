# Upgrades and recovery

A Lightspeed upgrade has two compatibility checks. The target release must
accept your database schema, and open Temporal workflows must be able to
replay on the new code. Make both decisions before your maintenance window
and keep a recovery set with the release that produced it.

<a id="upgrade-from-v02-to-v03"></a>

## Check compatibility before reusing state

The current runtime and Platform use new database baselines. To move from
the previous baseline, provision fresh databases for both applications and
use a new Temporal namespace. The migrators reject previous ledgers.

Keep the old release and its recovery set when you need to retain existing
work. Plan a separate data migration and verify it on copies before
switching traffic. Include organizations, members, universe grants, private
session owners, and external credential references in that verification.
Export any configuration you can recreate and update the documents for the
target version before applying them.

For disposable local state, stop the launcher and run `./dev.sh reset`.
It recreates the development databases and clears the development
object-store prefix. Choose a fresh `TEMPORAL_NAMESPACE` as well.

<a id="organization-and-service-user-terminology-change"></a>

### Move to Platform access and the HTTP API

Before switching clients to a deployment with the new baseline:

1. Give the runtime and Platform a matching private runtime token, for example
   `LIGHTSPEED_API_TOKEN_PLATFORM` on the runtime and
   `LIGHTSPEED_PLATFORM_API_TOKEN` on Platform. Both support a `_FILE` form.
   Update [the public edge](self-hosting.md#configure-the-public-edge)
   and webhook routes together.
2. Use matching CLI and SDK versions for the resource HTTP API. Replace
   former runtime caller keys with a Platform API key or CLI browser
   sign-in for scoped access. Update integrations to use `organizationId`
   and `serviceUserId`, and change outbound `auth/*` operation names to
   `credentials/*`. See [API and TypeScript](../integrating-and-extending/api-and-typescript.md).
3. Point Configurator at Platform and install it with a restricted
   service-user key. See [Configurator MCP](../integrating-and-extending/configurator-mcp.md).

Verify that intended users and keys can reach their universes. Check
private-session access using a creator, an Owner, and an ordinary member.
Review default universe access for each shared organization. It starts at
Viewer, and an organization can choose another role or grant-only access.

### Review configuration reused from older deployments

| Configuration | Current form |
| --- | --- |
| Model endpoint and MCP headers | Use tagged `literal` or `credential` values. Put secrets in credentials. See [custom request headers](../using-lightspeed/tools-and-mcp.md#authenticate-with-custom-request-headers). |
| Credentials bound into machines | Use a retrievable credential or a model API key provider. See [Environment credentials](../environments/credentials.md#choose-a-credential-source). |
| Private MCP OAuth | List the MCP server and any separate OAuth host in `LIGHTSPEED_MCP_PRIVATE_NETWORKS` for calls and token refresh, and in `LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS` for sign-in. |
| Daemon settings | Pass settings in the process environment or service manager. |
| Temporal address | Use a host and port in `TEMPORAL_ADDRESS`. Configure TLS and credentials separately. See [Temporal configuration](configuration.md#secure-the-temporal-connection). |

## Retain a coherent release

Build or obtain the target release before the maintenance window. Keep its
manifest together with the deployed release's manifest and images. The
manifest records the source revision, HTTP contract revision and contract artifact checksum, runtime and
Platform schema revisions, Platform migration baseline, environment protocol,
image references, and binary checksums.

Select runtime and Platform from the same release. Review compatible
Configurator, CLI/client, environment provider, and daemon
artifacts when those components are installed. A mutable image tag alone is
insufficient to reproduce the installation; retain revision-specific tags or
the manifest's immutable image references.

The [build and release guide](../../releasing.md) describes artifact
construction. The target release's metadata and migration instructions decide
compatibility with the state you actually have. Platform migration checks cover the journal beginning at the baseline named
in `LIGHTSPEED_PLATFORM_UPGRADE_FROM`. Check the release notes before reusing a
database from another baseline.

## Decide whether the release breaks open work

Temporal rebuilds a workflow by replaying its history through the current
code. If the new code issues different commands or expects different payloads,
an open execution may fail to replay. Check the release notes and compare
the deployed and target revisions from a source checkout.

```bash
scripts/release/workflow-compat.sh DEPLOYED_TAG TARGET_REF
```

The script reports changes in workflow source and selected dependencies.
Use it alongside the release notes and dependency changes to make the
compatibility decision.

| Result | Meaning | What to do |
| --- | --- | --- |
| `restart-in-place` | The files checked by the script are unchanged. | Keep the namespace when the release supports replaying open work. |
| `breaking` | The comparison found changes that may affect replay. | Drain first, then start on a new Temporal namespace. |

An application health check can pass even when Temporal cannot replay an
execution. Check failing tasks in the Temporal UI for nondeterminism or
payload errors. If the target release cannot replay them, move to a new
namespace.

### Move a breaking release to a new namespace

Create the namespace in your Temporal service. Set `TEMPORAL_NAMESPACE` to it on every
runtime process and on any custom worker running your workflow
tools, in the same step as the release change. No history replays on changed code, so
no ordering between old and new builds matters, and the old namespace stays available
for inspection until you retire it. Bot schedules left behind in it start workflows
that nothing runs, so retire it once you are done with it.

Keep the runtime database unless the release notes require otherwise. The session
log lives there, so transcripts, session reads and force close keep working, and
Temporal schedules come back when the runtime starts. Workflows do not come back on
their own:

| Open work | What happens on the new namespace |
| --- | --- |
| Session | Reads report `executionFailure: missing`, and runs are refused with `sessionExecutionStopped`, until someone [restarts it](#restart-a-stopped-session). |
| Run that was executing | Fails at restart with a message saying its workflow stopped, so no tool call runs twice. |
| Run parked on an approval, promise or workflow | Keeps waiting after restart. A reply its receiver sent in the meantime is lost, so that wait lasts until the promise's deadline or a cancel. |
| Sub-agent, environment job and other started workflows | Do not continue. The parent's promise ends at its deadline or on a cancel. The job's process on its machine is not stopped by this. |
| Transcription job | Lost, along with its idempotency key, so a retry starts a new job. |
| Bot controller | Starts again at the bot's next event, moving past every retained main and per-key generation, so its conversations carry on in new sessions with no earlier context. |
| Undelivered bot events | Not rescanned. They stay stored without being delivered, and need replaying from Activity. |
| Bot dedupe tails, daily budget counts | Reset. |

Old main sessions stay open until someone closes them. Drain first, as the procedure
below describes: everything in this table is much smaller on an idle installation.

## Review model and context configuration

Remove `LIGHTSPEED_CHAT_PROVIDER` and `LIGHTSPEED_CHAT_MODEL` from the runtime
environment before starting current workers; both variables are retired and
cause startup to fail. After the runtime is available, save the intended
provider/API/model route in each universe's **Agent runs** default using
**Models → Defaults** or `lightspeed model defaults set agent-run`. Configure
**Speech-to-text** separately for dictation.
The runtime no longer reads `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`; store
those keys in each universe or in a shared vault attached to it.
See [Configure universe model defaults](../using-lightspeed/cli.md#configure-universe-model-defaults).

Model catalog files no longer set default models. Remove any `defaultModels`
section from the files in `LIGHTSPEED_MODEL_CATALOG_FILES` before starting
current workers; a file that still has one stops startup. Universes that relied
on those defaults need their own, set directly or through a
[template](universe-templates.md). See [Describe models](configuration.md#describe-models).

Existing sessions retain their stored model. New sessions and configuration
replacements resolve an omitted compaction policy to automatic standalone
compaction; preserve an explicit Disabled setting when automatic compaction and
context-limit recovery should stay off. Review these settings when applying a
profile or replacing configuration during an upgrade.
See [Manage long conversations](../using-lightspeed/sessions-and-runs.md#manage-long-conversations).

Audio integrations must transcribe before session admission. Run start,
context append, and steering reject raw audio; use the
[standalone transcription flow](../integrating-and-extending/api-and-typescript.md#transcribe-audio-before-submitting-session-input)
and submit prepared text.

## Enable company sign-in on an existing Platform

Before enabling OIDC, configure `LIGHTSPEED_PLATFORM_ADMIN_EMAIL` to
designate an existing local password administrator for emergency access.
Verify emergency login. Use a separate email for that account. Existing local
and company accounts are separate identities, and an email collision must be
resolved explicitly before company sign-in.

Follow [Company sign-in (SSO)](../access-and-security/single-sign-on.md) to
configure your provider. Verify a regular login, a Platform Admin login,
a denied login, and emergency access before opening the deployment to members.
Review existing organization memberships and grants as part of that change.
To prepare accounts ahead of the first sign-in, see [Pre-provision company
users](../access-and-security/company-user-provisioning.md).

To move an existing deployment to a different provider or issuer, reset each
company user's identity rather than creating new accounts. See [Migrate to
another provider](../access-and-security/company-user-provisioning.md#migrate-to-another-provider).

## Preserve a complete recovery set

Lightspeed has no integrated backup/restore command. Use the backup procedures
for your PostgreSQL, Temporal, object store, and compute infrastructure, and
record how their recovery points fit together.

| Material | Why recovery needs it |
| --- | --- |
| Runtime PostgreSQL database and migration ledger | Universe records, sessions/events, checkpoints, profiles, workspace references, blob catalog and inline content, credentials, environment registration keys, bots, and environment state. |
| Platform PostgreSQL database and migration ledger | Login accounts and sessions, organizations, memberships and universe grants, Platform API keys, settings, universe templates (their rules, where each is installed, and which resources each owns), and access history. |
| Temporal persistence and namespace configuration | Workflow histories, timers, schedules, and in-flight orchestration. Without it, open sessions can [restart from the runtime database](#restart-a-stopped-session), with [these losses](#move-a-breaking-release-to-a-new-namespace). Nothing rebuilds the rest. |
| Configured object-store content | The bytes referenced by object-backed blobs. Restoring their database catalog does not reconstruct missing objects. |
| Runtime master key | Existing encrypted secret values and credentials need the same `LIGHTSPEED_SECRETS_MASTER_KEY`. |
| Deployment configuration and other stable secrets | Runtime API tokens, Platform authentication secret, environment routing token, service addresses, task queues, provider configuration, and credentials. |
| Machine/VM storage and daemon state | Real environment files, daemon identity, and persisted job records/output live outside the VFS and application databases. |
| Release artifacts | The exact compatible images, executables, and manifests needed to run the restored state. |

The Incus provider is stateless as a controller, but its configuration and TLS
client files, the Incus inventory, and VM disks still need an infrastructure
recovery plan. A runtime database backup does not contain those disks.

Preserve universe UUIDs and their Platform mappings. Secret encryption binds
ciphertext to the universe UUID, secret ID, and kind, so relabeling restored
records with a new UUID can make their credentials unreadable. Runtime API
tokens live in configuration or mounted secret files, not in PostgreSQL; restore
those secrets and the matching trusted-client configuration separately.

A useful recovery set has a defined relationship between its snapshots.
Independent database dumps taken while writers continue do not by themselves
establish consistency with each other, Temporal, or object storage. Quiesce
application writes and incoming work according to the infrastructure's backup
procedure, and retain the configuration and release record from that point.

## Rehearse against isolated infrastructure

Restore a copy before relying on the recovery procedure. Use separate
PostgreSQL databases, Temporal state, and object storage, and keep external
effects contained during the rehearsal. A restored bot can still hold valid credentials. Starting it against
production Incus or webhook destinations can perform real work.

Start with existing data: sign in, open a known universe and session, read a
workspace file and attachment, and verify that stored credentials can be
resolved. Then exercise a small controlled run and the optional capabilities
the installation needs. Check the old data as well as newly created records.

Record the steps, durations, and any manual reconciliation. A successful
fresh-install test does not establish that an older history or migration
ledger can be recovered.

## Upgrade the single-host installation

Confirm that the target release supports your retained databases. If it
starts from a [new baseline](#check-compatibility-before-reusing-state), follow
[Self-host Lightspeed](self-hosting.md) with fresh databases, or prepare and
test a separate data migration.

For a compatible database upgrade, use the retained `runtime.env` and
`platform.env` from self-hosting. Set `LIGHTSPEED_RELEASE_ID` to the new image
tag. Keep the old tag and configuration in the deployment record.

Stop old workers before the first new worker begins polling their queues.
On Kubernetes, use the `Recreate` strategy to avoid an overlap.

1. [Decide whether the release is breaking](#decide-whether-the-release-breaks-open-work).
2. Restrict incoming user and webhook traffic. Stop clients that submit work. Remember that runtime timers and schedules
   can produce work independently of the public HTTP listener.
3. Drain. Inspect active runs, environment jobs, and bot activity. Let important work finish, or cancel it and inspect effects
   already performed. Answer pending approvals you care about. This matters most
   for a breaking release, which loses what is still in flight. Closing a session
   is a permanent lifecycle operation, so do not use it as a temporary maintenance
   pause.
4. Stop all application writers and workers, including separately deployed
   Configurator services. Keep the durable infrastructure
   available for the migration and backup procedure.
5. Capture or confirm the coordinated recovery set described above.
6. Apply runtime migrations with the target image. For a breaking release, create
   the new namespace and set `TEMPORAL_NAMESPACE` on the runtime and any custom worker.
   Then recreate the application containers from that same release.
7. Verify existing data and useful work before reopening ingress. Inspect
   delayed bot work as processing resumes. After a breaking release,
   restart the open sessions you still want.

For the two application containers in the self-hosting recipe:

```bash
docker stop lightspeed-platform lightspeed-runtime
```

The runtime shuts down gracefully on SIGTERM, which Docker and Kubernetes both send
by default, and on SIGINT. Give it time to finish: the self-hosting recipe sets
`--stop-timeout 30`, and Kubernetes' default termination grace period is the same.
Its worker shutdown has a bounded wait, so a completed `docker stop` does not prove
every external effect finished. A foreground command whose tool call is dropped by
the shutdown is sent a terminate if the runtime lives long enough to send it, and
one that had already returned a handle keeps running. Inspect and manage machine
processes as part of the maintenance plan.

Once the recovery set is confirmed, run the target runtime's migration and
diagnostic commands from the deployment directory:

```bash
docker run --rm --network lightspeed --env-file runtime.env \
  "lightspeed-runtime:$LIGHTSPEED_RELEASE_ID" migrate

docker run --rm --network lightspeed --env-file runtime.env \
  "lightspeed-runtime:$LIGHTSPEED_RELEASE_ID" schema-version
```

`migrate` verifies the ledger, takes a database migration lock, and applies
pending migrations. Each migration commits separately. If one succeeds and
the next fails, the earlier change remains applied. Diagnose the failure and
rerun the same target release after correcting its cause; do not assume the
entire sequence rolled back.

`schema-version` inspects the result. It does not migrate and can exit
unsuccessfully when migration is still required. Normal runtime startup also
verifies the schema without applying migrations.

After successful migration, remove the stopped application containers so the
same service names can be reused:

```bash
docker rm lightspeed-platform lightspeed-runtime
```

Recreate the runtime using [Migrate and start the runtime](self-hosting.md#migrate-and-start-the-runtime),
starting at its `docker run -d` command. Recreate Platform using
[Start the Platform](self-hosting.md#start-the-platform). Retain the network,
protected environment files, persistent infrastructure, and target image tag;
the earlier network-creation and key-generation steps are not upgrade steps.
Platform applies its own database migrations when the new container starts.

Recreate installed optional services from their compatible artifacts. Check
health and logs, sign in, open an existing session, read existing content, and
complete a small run. Verify resumed workflow processing, machine access, and
bot delivery. Reopen ingress after those checks and observe deferred work.

## Restart a stopped session

A session whose workflow execution has stopped keeps its log and can come back. This
is how open sessions return after a breaking release, and also after an operator
terminates a workflow, a store rejection ends one, or Temporal data is lost. Nothing
does it for you: a stopped session stays stopped until someone asks.

`session/read` reports the stop in `executionFailure` (`failed`, `terminated`,
`timedOut` or `missing`), and a run start answers `sessionExecutionStopped`. Choose
**Restart** on the session's banner, or run:

```bash
lightspeed session restart "<session-id>"
```

API clients can call `session/restart`. Through Platform, this requires
Operator access or higher. A Contributor can restart an ordinary session
they can see by retrying `session/start` with its ID. Integrated sessions, including bot sessions, and sub-agent
sessions take `session/restart` only. A retried `session/start` for an integrated session
answers `sessionExecutionStopped` rather than restarting. Restart is safe to repeat: a session already running answers
`restarted: false`.

A new execution loads the session from the log. Then:

- A run that was not parked fails with a message saying its workflow stopped. A
  generation or tool call cut off by the stop may have finished and been paid for,
  and this is the accepted price of not repeating a paid call or a `git push`.
- A pending code tool call that is not safe to retry fails.
- A parked run keeps waiting, and queued runs start afterwards.
- Terminal notifications for the last 8 finished runs go out again, as do pushed
  invocations with a promise still pending. Receivers deduplicate them.

A restart does not recover what only the stopped execution held. A reply sent to a
parked run during the outage is lost. Pending promise cancellations are lost, so a
receiver may not hear of a cancel and a started execution may run until it ends by
itself. A session with no
run history cannot restart, because it may never have finished setup: force close it
and create a new one. A force close is permanent, so do not use it on a session you
want back.

<a id="upgrade-environment-daemons-deliberately"></a>

## Upgrade environment daemons

An outbound daemon and its gateway must agree on the environment protocol.
The release metadata records that protocol, and the gateway reports a mismatch
when an incompatible daemon connects. Provider controllers have their own
protocol number: redeploy every provider together with a runtime release that
changes it. A provider that runs idle policy also reads its daemons' idle
reports, so it moves with the daemon protocol as well. A provisioned machine
whose baked-in daemon speaks another version fails when it becomes ready,
with an error naming both versions, so recreate such machines from an
updated image.

`lightspeed-envd upgrade` installs the build named by the deployment's discovery
document. It verifies the archive checksum and checks the candidate's version,
source revision, target, and protocol before replacing the executable. A
separately running daemon service still needs a restart to use a manual update.

The discovery document is served by the deployment. Neither the runtime nor
Platform automatically serves `/.well-known/lightspeed-envd`, and the
self-hosting proxy recipe does not install it. Releases produce `envd.json`;
artifacts with null download URLs need usable HTTPS archive URLs supplied by
the serving deployment. Configure that route and validate its downloads before
relying on daemon upgrades.

`LIGHTSPEED_ENVD_AUTO_UPGRADE=true` opts an outbound daemon into upgrading on a
protocol mismatch. It does not update on every version or source change. The
daemon replaces its executable and re-executes with its arguments, working
directory, state directory, and identity retained. The daemon attempts one
upgrade per protocol version the gateway names, so a stale discovery document
cannot cause an upgrade loop. Network failures while fetching the document or
archive are retried; a checksum or build-fact mismatch stops the daemon. Keep
automatic upgrade off for daemons in containers and on read-only root
filesystems, and roll out a new image instead; see
[Run registered daemons](../environments/registered-daemons.md#provide-the-daemon-binary).
See the
[daemon reference](../reference/environment-variables.md#environment-daemon)
for discovery URL and private-CA settings.

Passive Incus guests do not use outbound automatic upgrade. Update the image
template for new VMs and manage existing guest binaries through their machine
administration path. The supplied service's permissions also restrict where
it can write, so an in-place executable replacement may require administrator
action.

Daemon identity persistence and process persistence are different. On daemon
restart, persisted nonterminal jobs become `Interrupted` and their surviving
processes are stopped. Earlier process handles report that the daemon
restarted; process groups they left running are reported as leftovers and
are not killed. Retaining the state directory preserves identity and recorded
output, not a running operating-system execution. See
[Processes and jobs](../environments/processes-and-jobs.md) before scheduling a
machine update around active work.

## Recover a failed upgrade

Keep ingress and workers stopped while deciding whether to repair the target
release or restore the recorded recovery set. Preserve the exact error and
the old and new manifests. A configuration error may be corrected without
restoring data. A schema failure needs a repaired or restored database. A workflow
that cannot replay needs [a new namespace](#move-a-breaking-release-to-a-new-namespace),
which leaves the database as it is.

The runtime migration ledger rejects schemas newer than its executable, gaps,
and changed migration names or checksums. There is no general downgrade
command. Returning to an old image after migration is therefore not a complete
rollback procedure.

Do not rewrite migration ledger rows to make a check pass.
`LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA` exists for intentionally externally
managed schemas; it does not migrate tables or bypass a corrupted or stale
ledger. Preserve a valuable historical database and establish a validated
migration path. Resetting a disposable development database is a separate
choice, not a production recovery method.

If restoration is required, restore the compatible databases, Temporal state,
objects, configuration, keys, and relevant machine state together,
using the release recorded with that recovery point. Rehearse the restoration
in isolation first. Changing one store while leaving the others at a different
point can leave missing blobs, mismatched workflow state, or broken universe
mappings.

A restored database does not undo messages already sent, remote API changes,
or machine commands already executed. Inspect those effects before resubmitting
work. The promise reaper reports a failed session workflow and does not restart
it. Investigate its Temporal history and stored state, then
[restart the session](#restart-a-stopped-session) or close it and create
replacement work.

| Failure | Next step |
| --- | --- |
| Runtime says migration is required | Run the intended release's explicit migrator, then its schema diagnostic. |
| A later migration fails | Preserve logs and inspect with the same target release; earlier migrations may already have committed. |
| An older image rejects the schema | Use a compatible image or restore the complete earlier recovery set. |
| Existing credentials no longer decrypt | Restore the matching master key and original universe mappings. |
| Sessions load but attachments fail | Verify object-store data and physical locations as well as the database catalog. |
| Daemon upgrade cannot find a download | Verify deployment discovery, target archive URL, checksum metadata, and executable permissions. |
| Restored listeners are healthy but work stalls | Verify namespace, workflows, role pollers, retained blobs, and optional service state through a complete test task. |
| Workflow tasks keep failing after an upgrade, with a nondeterminism error or an activity payload that does not convert | The release was breaking. Move to [a new namespace](#move-a-breaking-release-to-a-new-namespace). A payload error also heals under a build that reads the payload. |
| A session reads fine but reports `executionFailure` | Its workflow has stopped. [Restart it](#restart-a-stopped-session). |
