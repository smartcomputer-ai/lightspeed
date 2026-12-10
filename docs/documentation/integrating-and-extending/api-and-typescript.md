# Build with the API and TypeScript client

An application submits work to a Lightspeed session, follows the run, and uses
its result. Lightspeed keeps the session and run history. Your application
keeps the job ID and the Lightspeed IDs it needs to recover that work if a
response is lost.

The TypeScript and Python SDKs use the same resource HTTP API. This walkthrough
uses TypeScript and continues the release-notes example from
[Build your first agent](../getting-started/first-agent.md).
See the [Python SDK guide](../../../clients/python/README.md) for Python examples.

## Platform access

Connect to your Platform origin or its `/api/v1` base URL. Use a service-user
API key for an unattended job or a personal API key for work under your own
account. Platform checks the identity's current permissions, the key's
restrictions, and the target resource. Select a universe UUID or handle on
the client. Platform supplies the actor identity from the credential.

A role determines which actions the identity can perform. A key can narrow
those actions to particular organizations, universes, or operation IDs. For
example, a service user with Contributor access can start sessions from a saved
profile. The same user's read-only key can inspect visible sessions but cannot
start one. See [People and roles](../access-and-security/people-and-roles.md)
and [API keys and service access](../access-and-security/api-keys-and-service-access.md).

A trusted infrastructure service can connect directly to a private runtime.
A runtime token has full authority across the deployment. Keep it on the
server. If your application makes direct runtime calls on behalf of people,
enforce their access in your application. Any runtime token can set an actor
for attribution. See [Serve a browser UI](#serve-a-browser-ui).

## Prepare an endpoint and a profile

Set up the `release-editor` profile and the `release-notes` workspace from
[Build your first agent](../getting-started/first-agent.md). Confirm that the
profile can write to the workspace at `/workspace`.

Give the service user at least Contributor access to the universe and
create a key for it. If you use an operation allowlist on the key, include
`session/start`, `session/runs/start`, `session/events/read`, `session/read`, and
`session/runs/read` for the walkthrough.

Use Node.js 24 or newer. Pin the SDK version that matches your deployment,
replacing `<release-version>` with its version.

```bash
npm install --save-exact "@lightspeed-ai/sdk@<release-version>"
```

Supply `LIGHTSPEED_API_URL`, `LIGHTSPEED_API_TOKEN`, and `LIGHTSPEED_UNIVERSE`
through your application's protected configuration. For this example they
hold the Platform URL, API key, and universe UUID or handle. Set
`ACORN_RELEASE_JOB_ID` to an application job identifier such as
`acorn-1.2-draft-001`. Use the same identifier every time you retry that job.

## Submit and observe one task

Save this as `release-notes.mts`.

```ts
import { LightspeedClient } from "@lightspeed-ai/sdk";

function required(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`Missing ${name}`);
  return value;
}

const jobId = required("ACORN_RELEASE_JOB_ID");
const client = new LightspeedClient({
  endpoint: required("LIGHTSPEED_API_URL"),
  token: required("LIGHTSPEED_API_TOKEN"),
  universe: required("LIGHTSPEED_UNIVERSE"),
});

const { session } = await client.startSession({
  sessionId: `release-${jobId}`,
  displayName: "Acorn 1.2 release notes",
  profile: { kind: "named", profileId: "release-editor" },
});

const { run: started } = await client.startRun(
  session.id,
  "Read /workspace/changes.md, write the Acorn 1.2 release notes to " +
    "/workspace/release-notes.md, and return a short summary.",
  { submissionId: `draft-${jobId}` },
);
console.log({ sessionId: session.id, runId: started.id });

const { run } = await client.awaitRun(session.id, started.id, {
  signal: AbortSignal.timeout(5 * 60_000),
  onEvent(event) {
    console.log(event.cursor.seq, event.kind.type);
  },
});

if (run.status !== "completed") {
  throw new Error(`Run ${run.id} ${run.status}: ${run.failure?.message ?? "no details"}`);
}
console.log(run.outputText ?? "Completed without a text output");
```

Run `node release-notes.mts`. The start response confirms that Lightspeed has
accepted the run. `awaitRun` waits for a completed, failed, or cancelled
result. The timeout ends the client's wait. To stop running work, call
`cancelRun`.

Open `release-notes.md` in the workspace to verify the file. The session starts
unshared and belongs to the service user. A universe Owner can inspect its run
in Platform. Anyone with access to the workspace can inspect the file there.
See [Private and shared work](../access-and-security/private-and-shared-work.md).

## Keep retry identity with the business operation

Save the session ID, submission ID, request contents, and returned run ID with
the application job. If a run request's response is lost, resubmit the same
request with the same submission ID. While Lightspeed remembers that
submission, it returns the original run and rejects changed inputs under the
same ID. Call `readRun` once you know the run ID. The run-submission cache is
bounded, so use the saved run ID for recovery after long delays.

A repeated session ID identifies the existing session. To change its setup,
update that session or use a new ID. `startRun` and `steerRun` generate
submission IDs when omitted. Pass your own IDs when work must survive a client
restart. `awaitRun` retries its reads; application code owns mutation retries.

## Reuse a saved CLI connection

For a local script, sign in with the CLI and select an organization and
universe.

```bash
lightspeed connect login --url https://lightspeed.example --name work
lightspeed platform organization use ORGANIZATION_ID
lightspeed universe use my-universe
```

Use the saved connection from Node.js.

```ts
import { createClientFromConnection } from "@lightspeed-ai/sdk/node";

const client = await createClientFromConnection({ name: "work" });
const profiles = await client.listProfiles();
console.log(profiles);
```

Or use the asynchronous Python client.

```python
import asyncio
from lightspeed import AsyncLightspeedClient

async def main():
    async with await AsyncLightspeedClient.from_connection("work") as client:
        print(await client.call("profiles/list", {}))

asyncio.run(main())
```

Omit the connection name to use the current CLI selection. The factories use
the saved endpoint, resource selections, and credential file. They renew
CLI-owned sessions while the server allows renewal. If the login expires or is
revoked, run `lightspeed connect login` again. See
[Connect to Platform](../using-lightspeed/cli.md#connect-to-platform).

## Resource HTTP API

The same operations can be called over HTTP. This example reads connection
information and lists sessions through Platform. If the key has an operation
allowlist, grant it `initialize` and `session/list` for these calls.

```bash
curl --fail-with-body \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  "$LIGHTSPEED_API_URL/api/v1/connection"

curl --fail-with-body \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  "$LIGHTSPEED_API_URL/api/v1/universes/$LIGHTSPEED_UNIVERSE/sessions?limit=20"
```

Set `LIGHTSPEED_API_URL` to the Platform origin for these commands. The universe
is part of the route. Put path identifiers only in the URL, and use the
operation's declared encoding for any query filters or cursors. Successful
JSON responses contain the declared record. API failures use an HTTP error
status and a problem document with a stable `kind`.

Credentials and model providers belong to a vault and use
`/api/v1/vaults/{vault}/…`. A universe's own vault is named by the
universe's UUID; a universe handle does not name a vault. Through Platform, a
caller reaches only the own vault of a universe they belong to, with their
role in it. `GET /api/v1/universes/{universe}/vaults` lists the vaults the
universe uses, including any shared vaults attached to it.

```bash
curl --fail-with-body \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  "$LIGHTSPEED_API_URL/api/v1/vaults/$LIGHTSPEED_UNIVERSE_ID/credentials"
```

Consult the [API reference](../../../crates/api/contract/api-reference.md)
for runtime routes, request fields, and results. The
[OpenAPI document](../../../crates/api/contract/openapi.json) describes the
same resource paths. Platform serves the routes it authorizes and exposes its
own organization, service-user, grant, and key operations under
`/api/v1/platform`. See the
[Platform SDK operations](../../../clients/typescript/README.md#helpers-and-call).

## Use helpers or `call`

Use named SDK helpers when you know the operation, or
`client.call(operation, params)` when selecting it by ID. Both use the same
credential and permissions.

```ts
const { session } = await client.readSession(sessionId, { runLimit: 5 });
const result = await client.call("session/read", { sessionId, runLimit: 5 });
```

Runtime helpers accept target IDs followed by operation options. Platform
helpers live under `client.platform` and take a parameter object. Pass the
organization ID explicitly, even when the saved CLI connection has selected it.

```ts
const { organization } = await client.platform.readOrganization({ organizationId });
```

Use `client.platform.createUniverse` when creating a universe in a Platform
organization. Creation requires an eligible organization role, a credential
that permits creation, and room under the applicable universe limit. The
runtime's deployment operation is for creating universes directly on a
private runtime.

## Start and configure an environment agent

Use `listEnvironmentAgents` to discover the agents configured on an
environment. Pass the environment and an advertised `agentId` to
`startSession`. Through Platform, creating an external session requires an
Operator or Owner with access to the environment. Discovery can wake a
powered-down environment.

```ts
const environmentId = "devbox";
const { agents } = await client.listEnvironmentAgents(environmentId);
const agent = agents.find(({ agentId }) => agentId === "codex");
if (!agent) throw new Error("The environment does not advertise codex");

const { session } = await client.startSession({
  engine: { type: "external", environmentId, agentId: agent.agentId },
});
```

Set `engine.cwd` to an absolute path on the environment to choose a working
directory. The engine is fixed when you create the session. External sessions
use the agent's own settings. Lightspeed profiles and workflow integrations
are available for sessions using the Lightspeed engine.

Call `getSessionConfigOptions` to see what this agent can configure. This can
start the agent or load its conversation. Save overrides while the session is
idle. Use the advertised option ID and one of its choices for a select control,
or a boolean for a toggle. In this example, `optionId` and `selectedValue` come
from your application's settings form.

```ts
const { config, configRevision } = await client.getSessionConfigOptions(session.id);
await client.putSessionConfig(session.id, {
  expectedConfigRevision: configRevision,
  config: { ...config, options: { ...config.options, [optionId]: selectedValue } },
});
```

`putSessionConfig` replaces the saved overrides. Omit an option to release its
override and let the agent manage the value. Reload the options after saving
because changing the model can change the available reasoning levels. If the
revision has changed, reload before retrying. If discovery returns
`requiresConfirmation`, a failed save may have changed some of the agent's
settings. Save your overrides again or release them before starting another
run.

Submit text with `startRun(session.id, "What is in this directory?")`. Use the
same session ID for follow-ups and a fresh submission ID for each new task.

## Follow events and reconnect

Use `readEvents(sessionId, { after, limit, waitMs })` for paginated session
history and forward long polling. Save the continuation cursor after processing
a page. On a restart, resume after that cursor and make repeated processing
safe in your application. An empty page means there is nothing new to read yet.
Use the run's status to determine whether it finished.

`awaitRun` accepts a saved `after` cursor. Its `onEvent` callback receives
events for the requested run, and `onPage` receives every event on each
session page. For a transcript, page backward with `before` and
`nextCursor`, then follow live events from the initial page's `headCursor`.

## Follow a live transcript

Use `followSession` to show text as the run produces it. Each update gives you
committed events and drafts of assistant text, reasoning, and tool output.
Add the events to the transcript and render that transcript with `state.drafts`
from the same update. If you load recent history first, pass
`{ after: headCursor.seq }` from its initial page so the stream picks up where
that history ends.

The SDK reconnects after the stream ends or a transient failure. See the
[TypeScript example](../../../clients/typescript/README.md#follow-a-session-live)
or [Python example](../../../clients/python/README.md#follow-a-session-live).

### Read the HTTP stream

Request `GET /api/v1/universes/{universe}/sessions/{sessionId}/follow?after=<seq>`
with `Accept: text/event-stream`. Each connection starts with an empty draft
list. Apply the committed events and then the draft changes before rendering.
A frame that commits an item also removes its draft.

- `session/follow/update` carries `events` since the previous cursor (possibly
  none), the new cursor `through`, and the `drafts` changes for that cursor.
- `session/follow/read` carries `after` and `drafts` when the next event is too
  large for the stream frame. Call `session/events/read` with the frame's
  `after` and `limit: 1`. Apply that event and the frame's draft changes as one
  update through `after.seq + 1`.
- `session/follow/end` closes the stream, which lasts up to 15 minutes. Keep
  your committed events and reconnect from their last applied sequence with an
  empty draft list. Drafts can arrive once the stream catches up with history.

Draft keys contain `runId`, `generation`, `itemId`, and `turnId` when present.
A `put` adds an item at the end of the list or replaces it in place. `append`
extends an item's text, and `remove` drops it from the list. A tool draft's
`callId` identifies the committed tool call whose output it shows.

<a id="read-content-through-the-public-projection"></a>

## Inspect a run

Use `readSession` for session state and recent runs, `listRuns` for older
summaries, and `readRun` for an individual run. To show messages and tool
calls together, pass that run to `runTimeline`.

```ts
import { runTimeline } from "@lightspeed-ai/sdk";

const { run } = await client.readRun(sessionId, runId);
for (const item of runTimeline(run)) {
  if (item.type === "message") console.log(item.role, item.entry.text);
  if (item.type === "tool") console.log(item.name, item.call?.status ?? item.step?.status);
}
```

For tools Lightspeed schedules, use `call` for status, timing, and output
preview. For provider-hosted or external tools, use `step` for status,
activity, and duration. An external run reports its conversation as entries
and has no tool batches or token usage. Read an external tool's arguments
and output from the `text` of its call and result entries.

Use `outputText` for visible terminal text. For a full result behind a content
reference, call `readBlobBytes` with its `blobRef` and decode the bytes according
to their declared representation. A tool result can expose an `outputRef` when
its preview is truncated. Read a known UTF-8 result with `readBlobText`.
Use `readEvents` for history omitted from a bounded run view.

## Build transcript authors and times

`transcriptMetadata(sessionId, events)` returns author and timestamp information
keyed by context entry ID. Pass the union of loaded history and live events.
Recompute when more events arrive, since an older page can supply the original
acceptance time of a message that waited in a queue. `transcriptAuthor` applies
the same author rule to a single entry. Resolve actor IDs to names in your
application. Treat message origin as display metadata.

## Keep session and resource lists current

List calls return the current session summaries, bots, environments, or
workspaces. Use `watch` in either SDK, or request
`GET /api/v1/universes/{universe}/events` with `Accept: text/event-stream`, to
receive changes for those lists.

Update rows by ID and refetch visible lists on `watch/reset`, including the
reset at connection start. Use the same filters as your ordinary list reads.
The watch has no replay cursor, so reconnect and refresh if the stream ends.
Continue using session event pages for durable transcript history.

## Transcribe audio before submitting session input

1. Upload the audio to the universe's content store with `blobs/put`.
2. Call `transcriptions/start` with a stable `idempotencyKey` and an `audio`
   object with `blobRef`, `mime`, and `name`. Use the universe's
   **Speech-to-text** default or supply an `openai:audio-transcriptions` model.
3. Save the `transcriptionId` and poll `transcriptions/read`. A succeeded job
   supplies `text` and `transcriptRef`. Failed jobs can include failure details.
4. Submit the transcript as text or `textRef`. When you submit unchanged
   text, an optional `provenanceRef` can point to the original audio blob.

On Platform, transcription drafts can be read or cancelled only by the
identity that created them. Call `transcriptions/cancel` to stop a job.
Unsubmitted audio and transcripts can expire. Submit or preserve any results
you need to keep.

## Serve a browser UI

A browser app served from the Platform origin can use a signed-in Platform
session and the same `/api/v1` resource routes. For a standalone app, keep the
runtime token on your server and authorize callers and resource access there.

The TypeScript server entry point `@lightspeed-ai/sdk/server` exports
`HTTP_OPERATIONS` with HTTP methods, paths, and parameter bindings. Use an
operation allowlist and a fixed upstream, and preserve cancellation for
event streams and binary transfers. The
[run inspector example](../../../clients/typescript/examples/run-inspector/README.md)
shows a server-owned credential, an application login, and streamed downloads.

<a id="handle-errors-and-lifecycle-explicitly"></a>

## Handle errors and lifecycle

`LightspeedApiError` exposes the HTTP `status`, stable `kind`, and structured
`data`. `LightspeedTransportError` means the client could not use a response or
reach the server. If that happens during a write, check the known resource or
retry with the original identity before submitting new work.

| Result | What to do |
| --- | --- |
| `unauthenticated` | Check that the credential is valid for the endpoint. |
| `forbidden` or `notFound` | Check the selected universe, the identity's permissions, the key's restrictions, and visibility of the resource. |
| `operationPending` | Keep the request and retry identity. The command can still be accepted. For run start or steering, use the `submissionId` returned in the error data. |
| `sessionExecutionStopped` | Read the stored session and decide whether to call `restartSession` or close it. |
| `conversationLost` | The external agent can no longer load the session's conversation. The session stays readable and closable. Start a new session to continue the work. |
| Aborted wait or timeout | Resume observation by run ID, or explicitly cancel the run. |

## Verify the integration

Run the example twice with the same job ID and confirm both attempts identify
the same run. Stop the observer and reconnect from a saved cursor. Exercise
cancellation and a failed run so your application can distinguish a terminal
result from a lost connection.

Use [Workflow tools](workflow-tools.md) when another durable workflow needs
to own or participate in a Lightspeed session.
