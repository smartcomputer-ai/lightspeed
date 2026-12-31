# Build with the API and SDKs

An application submits work to a Lightspeed session, follows the run, and uses
its result. Lightspeed keeps the session and run history. Your application
keeps the job ID and the Lightspeed IDs it needs to recover that work if a
response is lost.

The TypeScript and Python SDKs use the same HTTP API. This walkthrough uses
TypeScript and continues the release-notes example from
[Build your first agent](../getting-started/first-agent.md). The
[Python SDK guide](../../sdks/python/README.md) shows the same steps in Python.

## Prepare the connection

You need the address of a runtime, a token, and a universe with the
`release-editor` profile and the `release-notes` workspace from
[Build your first agent](../getting-started/first-agent.md).

**A runtime token has full authority over every universe of the deployment.**
Keep it on your server. If your application works on behalf of several people,
check their access in your application, and pass each person's ID as the `actor`
so that the runtime can record who asked. See
[Serve a browser UI](#serve-a-browser-ui).

Set these variables. With the development runtime from the
[quickstart](../getting-started/quickstart.md), the address is
`http://127.0.0.1:18080`, the universe is `development`, and the token is in the
file `.lightspeed/cli/cli.token` of your checkout.

```bash
export LIGHTSPEED_API_URL="https://runtime.example"
export LIGHTSPEED_API_TOKEN="your-token"
export LIGHTSPEED_UNIVERSE="your-universe"
export ACORN_RELEASE_JOB_ID="acorn-1.2-draft-001"
```

The job ID is your application's own. Use the same one every time you retry
that job.

The SDK needs Node.js 24 or newer. Use the version that matches your runtime.

```bash
npm install @lightspeed-ai/sdk
```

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
  profile: { profileId: "release-editor" },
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

Look at `release-notes.md` in the workspace to verify the file, or open the
session with `lightspeed chat --session SESSION_ID` and ask for a change.

## Keep retry identity with the business operation

Save the session ID, submission ID, request contents, and returned run ID with
the application job. If a run request's response is lost, resubmit the same
request with the same submission ID. While Lightspeed remembers that
submission, it returns the original run and rejects changed inputs under the
same ID. Call `readRun` once you know the run ID. The run-submission cache is
bounded, so use the saved run ID for recovery after long delays.

A repeated session ID identifies the existing session. To change its configuration,
update that session or use a new ID. `startRun` and `steerRun` generate
submission IDs when omitted. Pass your own IDs when work must survive a client
restart. `awaitRun` retries its reads; application code owns mutation retries.

## Reuse a saved CLI connection

A local script can use the server, token, and universe that you selected in the
[CLI](../using-lightspeed/cli.md#manage-connections-and-universes).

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

Omit the name to use the connection that the CLI has selected.

## Call the HTTP API

The same operations can be called over HTTP. This example reads information
about the server and lists sessions.

```bash
curl --fail-with-body \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  "$LIGHTSPEED_API_URL/api/v1/connection"

curl --fail-with-body \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  "$LIGHTSPEED_API_URL/api/v1/universes/$LIGHTSPEED_UNIVERSE/sessions?limit=20"
```

The universe is part of the route. Put path identifiers only in the URL, and use
the operation's declared encoding for query filters and cursors. Successful JSON
responses contain the declared record. Failures use an HTTP error status and a
problem document with a stable `kind`.

Credentials and model providers belong to a vault and use
`/api/v1/vaults/{vault}/…`. A universe's own vault has the UUID of the universe;
its handle does not work here. `GET /api/v1/universes/{universe}/vaults` lists the
vaults that the universe uses, including shared ones.

```bash
curl --fail-with-body \
  -H "Authorization: Bearer $LIGHTSPEED_API_TOKEN" \
  "$LIGHTSPEED_API_URL/api/v1/vaults/$LIGHTSPEED_UNIVERSE_ID/credentials"
```

Consult the [API reference](../../api/contract/api-reference.md)
for every route, its request fields, and its results. The
[OpenAPI document](../../api/contract/openapi.json) describes the same paths
for generators and other tools.

## Use helpers or `call`

Use named SDK helpers when you know the operation, or
`client.call(operation, params)` when selecting it by ID.

```ts
const { session } = await client.readSession(sessionId, { runLimit: 5 });
const result = await client.call("session/read", { sessionId, runLimit: 5 });
```

Helpers accept target IDs followed by operation options. If a service in front
of the runtime adds routes of its own, `client.request` calls them with the
same credential and error handling.

## Start and configure an environment agent

Use `listEnvironmentAgents` to discover the agents configured on an
environment. Pass the environment and an advertised `agentId` to
`startExternalSession`. Discovery can wake a powered-down environment.

```ts
const environmentId = "devbox";
const { agents } = await client.listEnvironmentAgents(environmentId);
const agent = agents.find(({ agentId }) => agentId === "codex");
if (!agent) throw new Error("The environment does not advertise codex");

const { session } = await client.startExternalSession({
  environmentId, agentId: agent.agentId, directory: "shop",
});
```

`directory` is where the agent works. A relative path starts at the root directory of the
machine, and without one the agent works there. The agent and its place are fixed when you
create the session. An external session uses the agent's own settings, so it takes no profile,
no configuration, and no workflow integration. After the start, runs, events, and everything
else work as in other sessions. `readSession` returns `external` for such a session only.

Call `readExternalSession` to see what this agent can configure. This can
start the agent or load its conversation. Save values while the session is
idle. Use the advertised option ID and one of its choices for a select control,
or a boolean for a toggle. In this example, `optionId` and `selectedValue` come
from your application's settings form.

```ts
const { options, revision } = await client.readExternalSession(session.id);
await client.putExternalSession(session.id, {
  expectedRevision: revision,
  options: { ...options, [optionId]: selectedValue },
});
```

`putExternalSession` replaces the saved values. Omit an option to release it and let the agent
manage the value. Reload the options after saving
because changing the model can change the available reasoning levels. If the
revision has changed, reload before retrying. If discovery returns
`requiresConfirmation`, a failed save may have changed some of the agent's
settings. Save your values again or release them before starting another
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
[TypeScript example](../../sdks/typescript/README.md#follow-a-session-live)
or [Python example](../../sdks/python/README.md#follow-a-session-live).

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

**A run's answer is its `outputText`, not its last message.** After the answer, the agent
can say a few more words when it is asked about
[commands that still run](../environments/commands.md#keep-a-command-running).
For a full result behind a content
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

**Not every message with the role `user` was written by somebody.** If its `source` has
the type `runtime`, Lightspeed wrote it for the agent, for example with the `label`
`running_commands` to say which commands still run or were stopped. Show it as a note.

## Keep session and resource lists current

List calls return the current session summaries, bots, environments, or
workspaces. Use `watch` in either SDK, or request
`GET /api/v1/universes/{universe}/events` with `Accept: text/event-stream`, to
receive changes for those lists.

Update rows by ID and refetch visible lists on `watch/reset`, including the
reset at connection start. Use the same filters as your ordinary list reads.
The watch has no replay cursor, so reconnect and refresh if the stream ends.
Continue using session event pages for durable transcript history.

## Ask a model from a program

`models/call` runs one operation of a model without a session. It answers when the
model has, after at most five minutes:

```ts
const { blobRef } = await client.uploadFile(screenshot);
const { answers } = await client.callModel({
  model: { providerId: "openai", apiKind: "openai:decisions", model: "gpt-6-luna" },
  operation: "decide",
  input: {
    content: [{ blobRef }],
    questions: { ready: { type: "yesNo", question: "Has the page loaded?" } },
  },
});
```

- **Find models** with `models/list` and an `operation`: `generate`, `decide`, `image`,
  or `transcribe`. `models/read` shows the settings of one model as `optionsSchema`.
- **Files** are blobs. Upload them first. A generated image comes back with a `blobRef`:
  download or use it, because unused blobs are removed after a while.
- **Incomplete answers are errors**, such as a refusal. What arrived of a text that was cut
  off is in `partialText`.
- **Nothing is kept.** If the connection is lost, the call is cancelled and its answer is
  gone. A proxy in between must wait that long.

The questions, the errors, and good uses are the same as for [an
agent](../using-lightspeed/model-calls.md). To follow a longer transcription, or to
repeat it safely, use the next section.

## Transcribe audio before submitting session input

1. Upload the audio to the universe's content store with `blobs/put`.
2. Call `transcriptions/start` with a stable `idempotencyKey` and an `audio`
   object with `blobRef`, `mime`, and `name`. Use the universe's
   speech-to-text default or supply an `openai:audio-transcriptions` model.
3. Save the `transcriptionId` and poll `transcriptions/read`. A succeeded job
   supplies `text` and `transcriptRef`. Failed jobs can include failure details.
4. Submit the transcript as text or `textRef`. When you submit unchanged
   text, an optional `provenanceRef` can point to the original audio blob.

Call `transcriptions/cancel` to stop a job.
Unsubmitted audio and transcripts can expire. Submit or preserve any results
you need to keep.

## Run a command on a machine

A program can [run a command on an environment](../environments/commands.md#run-a-command-from-a-program)
without a session, for example to check a machine before an agent uses it:

```ts
const { command } = await client.startEnvironmentCommand("workstation", "driver-check-1", {
  argv: ["oracle-check", "driver"],
  secrets: "none",
  waitMs: 10_000,
});
const fine = command.status === "exited" && command.exit?.type === "code" && command.exit.code === 0;
```

Every other `status` than `exited` means that there is no result.

## Serve a browser UI

Never send the runtime token to a browser. Keep it on your server, sign people
in there, check what each of them may do, and pass on the allowed requests.

The TypeScript server entry point `@lightspeed-ai/sdk/server` exports
`HTTP_OPERATIONS` with HTTP methods, paths, and parameter bindings. Use an
operation allowlist and a fixed upstream, and preserve cancellation for
event streams and binary transfers. The
[run inspector example](../../sdks/typescript/examples/run-inspector/README.md)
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
| `notFound` | Check the selected universe and the resource's ID. |
| `operationPending` | Keep the request and retry identity. The command can still be accepted. For run start or steering, use the `submissionId` returned in the error data. |
| `sessionExecutionStopped` | Read the stored session and decide whether to call `restartSession` or close it. A message to a session whose workflow is only `missing` doesn't get this error, because it restarts the session. |
| `conversationLost` | The external agent can no longer load the session's conversation. The session stays readable and closable. Start a new session to continue the work. |
| Aborted wait or timeout | Resume observation by run ID, or explicitly cancel the run. |

## Verify the integration

Run the example twice with the same job ID and confirm both attempts identify
the same run. Stop the observer and reconnect from a saved cursor. Exercise
cancellation and a failed run so your application can distinguish a terminal
result from a lost connection.

Use [Workflow tools](workflow-tools.md) when another durable workflow needs to
own a Lightspeed session or take part in one.
