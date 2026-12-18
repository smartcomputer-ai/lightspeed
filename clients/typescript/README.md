# Lightspeed TypeScript SDK

The TypeScript SDK is a typed client for the Lightspeed API. It runs in Node.js
and in the browser. A session holds your conversation with an agent. To give
the agent a task, you start a run in that session. You can follow its messages
and tool calls as it works, or wait for its reply and send a follow-up.

## Install

With Node.js 24 or newer, install the SDK from npm.

```bash
npm install @lightspeed-ai/sdk
```

## Connect

Use your Lightspeed deployment URL and the UUID or handle of the universe
where you want to work. Choose a universe with an agent model set up for
new sessions.

To get a personal API key, open the account menu in Lightspeed and choose
**Settings → API keys → New key**. Copy the secret when it appears and use it
for `LIGHTSPEED_API_TOKEN` below. [API key guide](https://ls.bot/docs/access-and-security/api-keys-and-service-access/#create-a-platform-api-key)

```bash
export LIGHTSPEED_API_URL="https://lightspeed.example"
export LIGHTSPEED_API_TOKEN="your-token"
export LIGHTSPEED_UNIVERSE="your-universe"
```

## Run an agent

Save this as `release-notes.mts`. The script opens a client, starts a session,
and gives the agent two changes to turn into release notes.

```ts
import { LightspeedClient } from "@lightspeed-ai/sdk";

const client = new LightspeedClient({
  endpoint: process.env.LIGHTSPEED_API_URL!,
  token: process.env.LIGHTSPEED_API_TOKEN!,
  universe: process.env.LIGHTSPEED_UNIVERSE!,
});

const changes = "Search now includes archived projects. CSV exports keep the column order.";
const prompt = `Write one release-note bullet for each change.\n${changes}`;

const { session } = await client.startSession({ displayName: "Release notes" });
const { run: started } = await client.startRun(session.id, prompt);
console.log(`Session ${session.id}, run ${started.id}`);

const { run } = await client.awaitRun(session.id, started.id);
if (run.status === "completed") {
  console.log(run.outputText ?? "Completed without text output");
} else {
  console.error(run.status);
  if (run.failure) console.error(run.failure.message);
}
```

Run `node release-notes.mts`. The IDs print as soon as Lightspeed accepts the
task. When the run finishes, the script prints the draft or the run's status
and failure details. To revise the draft, start another run in the same session
with `await client.startRun(session.id, "Shorten each bullet to one line.")`.
To display the reply as it arrives, [stream the agent's response](#stream-the-agents-response).

### If the script disconnects

Lightspeed executes the run on the server. If the script exits after printing
the IDs, open a client to the same universe and call
`await client.awaitRun(sessionId, runId)` again. To limit the wait to a minute,
pass `{ signal: AbortSignal.timeout(60_000) }` as the third argument. The run
keeps going when the wait expires. To stop the work, call
`await client.cancelRun(sessionId, runId)`.

If the connection drops during `startRun`, Lightspeed may have accepted the
task before you received its run ID. For a release job you'll retry, choose
a session ID and a submission ID before the first request and save them with
the job.

```ts
const { session } = await client.startSession({
  sessionId: "release-1.4",
  displayName: "Release 1.4",
});
const { run } = await client.startRun(session.id, prompt, { submissionId: "draft-notes" });
```

Retry with the same IDs and input. While Lightspeed remembers that submission,
it returns the original run. It keeps a bounded number of recent submissions,
so save the run ID once you receive it. You can use it to read the run later
from TypeScript or the [Python SDK](https://github.com/smartcomputer-ai/lightspeed/tree/main/clients/python).

### Inspect a run

To see what the agent did, pass the run to `runTimeline`. It puts messages
in order and pairs each tool call with its result.

```ts
import { runTimeline } from "@lightspeed-ai/sdk";

const { run } = await client.readRun(sessionId, runId);
for (const item of runTimeline(run)) {
  if (item.type === "message") {
    console.log(item.role, item.entry.text);
  } else if (item.type === "tool") {
    console.log(item.name, item.call?.status ?? item.step?.status);
  }
}
```

For a tool Lightspeed ran, `item.call` includes its status and output preview.
If the preview was truncated, use its `outputRef` to read the full output.

To report progress while waiting, pass an `onEvent` callback to `awaitRun`.
It receives events for that run. The returned `cursor` marks how far the
client read in the session. Pass it as `after` on the next wait in the same
session to continue from there.

<a id="follow-a-session-live"></a>

## Stream the agent's response

Use `client.followSession(sessionId)` to stream the agent's response as it
writes. Each update contains the current drafts and any newly committed events.
When a message is committed, the same update adds the event and removes its
draft. Render the two together so the reader sees the message once.

```ts
import type { SessionEventView } from "@lightspeed-ai/sdk";

const transcript: SessionEventView[] = [];
for await (const { events, state } of client.followSession(sessionId)) {
  transcript.push(...events);
  render(transcript, state.drafts);
}
```

Here `render` is your UI's drawing function. The SDK reconnects after a
transient failure and rebuilds the drafts. To resume after closing the UI,
save `state.cursor` with the transcript and pass it as `after` when you open
the stream again. Use `readEvents` to page through committed history. If your
application reads the HTTP stream directly, the SDK also exposes
`openFollowSession`, `readSessionFollowStream`, and `applySessionFollowUpdate`.
[Read the HTTP stream](https://ls.bot/docs/integrating-and-extending/api-and-typescript/#read-the-http-stream)

### Derive transcript authors and times

To show who sent a message and when, pass the session ID and its loaded events
to `transcriptMetadata`. Look up the message's context entry ID in the returned
map. If the reader scrolls back, compute the map again with both the earlier
pages and the live events. An earlier page can contain the time Lightspeed
accepted a message that waited in a queue.

The `requestedBy` field carries the recorded attribution. A user ID derived
from a message's `origin` is a display claim. Your UI can resolve the ID to a
name. [Transcript authors and times](https://ls.bot/docs/integrating-and-extending/api-and-typescript/#build-transcript-authors-and-times)

## Connection options

Use a Platform API key with your Platform URL, or a runtime token with a
direct runtime URL. A personal key acts as you. A service-user key acts as
that service user. Platform checks the identity's permissions and the key's
restrictions, and supplies the actor for the request.

### Use a saved CLI connection in Node.js

A local script can reuse the deployment, credential, and universe you've
selected in the Lightspeed CLI. Import the factory from the Node.js entry
point.

```ts
import { createClientFromConnection } from "@lightspeed-ai/sdk/node";

const client = await createClientFromConnection();
const { sessions } = await client.listSessions();
for (const session of sessions ?? []) console.log(session.id);
```

Pass `{ name: "work" }` to select a named connection. The SDK reads that
connection's credential file for each request and renews CLI logins while
the server allows it. [Connect to Platform with the CLI](https://ls.bot/docs/using-lightspeed/cli/#connect-to-platform)

### Serve a browser UI

A page served from the same origin as Platform can use the signed-in user's
session cookie. Omit `token` when constructing the browser client.

```ts
import { LightspeedClient } from "@lightspeed-ai/sdk";

const client = new LightspeedClient({
  endpoint: window.location.origin,
  universe: "your-universe",
});
```

If your application connects directly to the runtime, keep its runtime token
on your server. The token has access to every universe, including private
sessions. Point the browser client at your application's proxy. For each
request, the proxy authenticates the user, checks access to the requested
resource, and forwards the request with the server's token. Use
`client.withActor(userId)` on the server to record which user asked.

The `@lightspeed-ai/sdk/server` entry point exports `HTTP_OPERATIONS` for
registering routes and `prepareHttpRequest` for constructing requests. The
[run inspector example](https://github.com/smartcomputer-ai/lightspeed/tree/main/clients/typescript/examples/run-inspector)
uses these routes to list sessions, inspect runs, and stream downloads.

## Helpers and `call`

Runtime helpers take target IDs first and options in an object. You can also
call an operation by its API name. These calls read the same session with up
to five recent runs.

```ts
const byHelper = await client.readSession(sessionId, { runLimit: 5 });
const byName = await client.call("session/read", { sessionId, runLimit: 5 });
```

For Platform operations such as listing organizations or creating a universe,
use `client.platform`. Its helpers accept API field names, for example
`await client.platform.readOrganization({ organizationId })`.
When working with operation names in TypeScript, use `ClientOperationParams`
and `ClientOperationResult` to get the request and response types for both
runtime and Platform calls.

For live lists of sessions and resources, `watch` reports which rows changed.
Fetch the list again on `watch/reset`, including when the stream opens.

### Transfer files

A blob reference identifies stored bytes by their contents. Use `putBlob`
for a string or bytes already in memory. Given a reference from a tool
result, `readBlobText` decodes UTF-8 and `readBlobBytes` returns the bytes.

For a browser `File` or a disk-backed Node.js `Blob`, use
`await client.uploadFile(file)`. It uploads the file in parts and returns
`{ blobRef, bytes }`. If the transfer is interrupted, run it again with the
same file. The SDK checks which parts Lightspeed already has and sends the
missing ones. Pass an `onProgress(phase, bytes)` callback to show progress.

Use `openDownload("blobs/read", { blobRef }, { offset })` on the client to
resume a download. Before appending, check that the HTTP status is 206 and
`Content-Range` starts at the requested offset. A 200 response contains the
file from byte zero. Consume or cancel the response body when you're done.

### Handle errors

A structured API error rejects the promise with `LightspeedApiError`. Its
`kind` identifies the problem, such as `notFound`, and `payload` contains
the server's explanation. A network failure or an unusable response raises
`LightspeedTransportError`. Its `transient` flag tells you whether the request
may succeed on retry. If a write was interrupted, use the original request
and IDs to recover it.

## Write workflow code

A session can call a tool implemented by a Temporal workflow. For example, a
release review tool can ask a workflow to review the draft and send back a
reference to the result. Import the workflow types, signal names, and reply
helpers from `@lightspeed-ai/sdk/workflow` inside your workflow. The
[workflow tools guide](https://ls.bot/docs/integrating-and-extending/workflow-tools/#implement-the-started-workflow)
walks through the release review in TypeScript.

## API reference

Use your editor's type hints for helper signatures. For HTTP routes, fields,
and access requirements, see the [HTTP API reference](https://ls.bot/docs/reference/api/).

<details>
<summary>TypeScript helpers by area</summary>

| Area | Runtime helpers |
| --- | --- |
| initialize | `initialize` |
| Sessions | `startSession`, `readSession`, `listSessions`, `renameSession`, `shareSession`, `unshareSession`, `restartSession`, `closeSession`, `deleteSession` |
| session/metadata | `putSessionMetadata` |
| session/config | `getSessionConfigOptions`, `putSessionConfig` |
| session/interactions | `respondInteractions` |
| session/runs | `listRuns`, `readRun`, `cancelRun`, `startRun`, `steerRun` |
| session/context | `appendContext`, `compactContext`, `removeContext`, `replaceContext` |
| session/profiles | `applyProfile` |
| session/skills | `listSessionSkills` |
| session/environments | `activateEnvironment`, `deactivateEnvironment` |
| profiles | `createProfile`, `readProfile`, `listProfiles`, `putProfile`, `deleteProfile` |
| models | `listModels`, `readModelDefaults`, `putModelDefaults` |
| Environments | `createEnvironment`, `readEnvironment`, `listEnvironments`, `closeEnvironment`, `updateEnvironment` |
| environments/templates | `listEnvironmentTemplates`, `readEnvironmentTemplate` |
| environments/agents | `listEnvironmentAgents` |
| vfs | `createWorkspace`, `readWorkspace`, `listWorkspaces`, `deleteWorkspace`, `readWorkspaceFile`, `commitSnapshot`, `readSnapshot`, `updateWorkspace` |
| mcp | `readMcpServer`, `listMcpServers`, `putMcpServer`, `discoverMcpServerTools`, `deleteMcpServer` |
| Bots | `readBot`, `listBots`, `createBot`, `putBot`, `closeBot`, `deleteBot` |
| bots/events | `listBotEvents`, `admitBotEvent`, `replayBotEvent`, `readBotEvent` |
| session/retention | `putSessionRetention` |
| environments/credentials | `bindEnvironmentCredential`, `listEnvironmentCredentials`, `unbindEnvironmentCredential` |
| environments/external | `createExternalEnvironment` |
| environments/registered | `putRegisteredEnvironment`, `releaseRegisteredEnvironment` |
| environments/ingress | `putEnvironmentIngress` |
| environments/power | `putEnvironmentPower` |
| environments/providers | `listAvailableEnvironmentProviders`, `readAvailableEnvironmentProvider` |
| environments/jobs | `createEnvironmentJobs`, `readEnvironmentJobs`, `cancelEnvironmentJobs` |
| environments/registration-keys | `createEnvironmentRegistrationKey`, `putEnvironmentRegistrationKey`, `readEnvironmentRegistrationKey`, `listEnvironmentRegistrationKeys`, `updateEnvironmentRegistrationKey`, `rotateEnvironmentRegistrationKey`, `revokeEnvironmentRegistrationKey` |
| transcriptions | `startTranscription`, `readTranscription`, `cancelTranscription` |
| blobs | `putBlobs`, `hasBlobs`, `composeBlob`, `readBlobBytes`, `uploadBlob` |
| vaults | `listUniverseVaults` |
| credentials | `leaseCredential`, `createCredential`, `listCredentials`, `readCredential`, `putCredential`, `revokeCredential` |
| providers | `createProvider`, `listProviders`, `readProvider`, `putProvider`, `deleteProvider` |
| providers/installations | `listProviderInstallations`, `connectProviderInstallation` |
| bots/state | `readBotState` |
| bots/sessions | `rotateBotSession` |
| bots/triggers | `putBotTrigger`, `readBotTrigger`, `listBotTriggers`, `readBotTriggerSecrets`, `deleteBotTrigger` |
| bots/filters | `testBotFilter` |
| deployment/blobs | `copyBlobs` |
| deployment/vfs | `copyVfsSnapshot` |
| deployment/universes | `listDeletedUniverses`, `createUniverse`, `listUniverses`, `readUniverse`, `putUniverseConfiguration`, `putUniverseExpiry`, `putUniverseHandle`, `deleteUniverse`, `putUniverseVaults` |
| deployment/vaults | `createVault`, `listVaults`, `readVault`, `putVault`, `deleteVault` |
| deployment/sessions | `listDeletedSessions`, `purgeSession` |
| deployment/environment-provider-bindings | `listDeploymentEnvironmentProviderBindings` |
| deployment/model-catalog | `readModelCatalog` |
| deployment/environment-providers | `putEnvironmentProvider`, `listEnvironmentProviders`, `readEnvironmentProvider`, `deleteEnvironmentProvider`, `putUniverseEnvironmentProviderBinding`, `replaceUniverseEnvironmentProviderBindings`, `deleteUniverseEnvironmentProviderBinding` |
| universe | `watch` |
| session/events | `readEvents`, `followSession` |

Cross-universe copies require a direct runtime connection with deployment
access. Pass `sourceUniverseId` and `targetUniverseId` to either helper.

- `copyBlobs` takes `blobRefs` and follows all recorded dependencies recursively.
  The copied blobs have the same retention rules as new uploads.
- `copyVfsSnapshot` takes a committed `snapshotRef` and copies the manifest and
  its files. The target keeps the same snapshot reference. Use it to create a
  workspace or update an existing workspace’s head in a separate call.

Use `client.platform` for the following helpers.

| Area | Platform helpers |
| --- | --- |
| session | `readCurrentSession`, `revokeCurrentSession` |
| settings | `listPlatformSettings`, `putPlatformSetting` |
| users | `listPlatformUsers`, `getPlatformUser`, `putPlatformUser`, `resetPlatformUserIdentity`, `suspendPlatformUser`, `restorePlatformUser` |
| credentials | `listPersonalApiKeys`, `createPersonalApiKey`, `replacePersonalApiKey`, `revokePersonalApiKey` |
| service-users | `listServiceUserApiKeys`, `createServiceUserApiKey`, `putServiceUserApiKey`, `replaceServiceUserApiKey`, `revokeServiceUserApiKey`, `listFederatedCredentials`, `putFederatedCredential`, `deleteFederatedCredential` |
| organizations | `listOrganizations`, `enrollOrganization`, `createOrganization`, `ensurePersonalOrganization`, `readOrganization`, `updateOrganization`, `listOrganizationMembers`, `putOrganizationMember`, `removeOrganizationMember`, `listOrganizationApiKeys`, `listServiceUsers`, `createServiceUser`, `updateServiceUser` |
| organization apps | `listOrganizationApps`, `readOrganizationApp`, `createOrganizationApp`, `putOrganizationApp`, `updateOrganizationApp`, `rotateOrganizationAppSecret`, `deleteOrganizationApp` |
| universes | `adoptUniverse`, `createUniverse`, `readPlatformUniverse`, `updateUniverse`, `listUniverseGrants`, `putUniverseGrant`, `removeUniverseGrant`, `readUniverseAccessPolicy`, `putUniverseAccessPolicy`, `readUniverseEnvironmentProviderChoices`, `putUniverseEnvironmentProviderChoices`, `readUniverseVaultChoices`, `putUniverseVaultChoices`, `readUniverseTemplates`, `putUniverseTemplates`, `applyUniverseTemplates`, `readUniverseDocument`, `putUniverseDocument`, `deleteUniverseDocument` |
| environment-providers | `listEnvironmentProviderRules`, `readEnvironmentProviderRules`, `putEnvironmentProviderRules` |
| vaults | `listVaultRules`, `readVaultRules`, `putVaultRules` |
| templates | `listTemplates`, `readTemplate`, `putTemplate`, `deleteTemplate`, `applyTemplate` |

</details>

## Install a specific release

The SDK's types follow the Lightspeed release. Replace `<release-version>`
with your deployment's version to pin it in your application's dependencies.

```bash
npm install --save-exact "@lightspeed-ai/sdk@<release-version>"
```

## Develop this package

From the repository root, install dependencies and run the SDK checks.

```bash
npm install
npm run check --workspace @lightspeed-ai/sdk
```

When the API contract changes, regenerate the SDK with
`npm run generate --workspace @lightspeed-ai/sdk`. The runtime helper
inventory lives in `clients/typescript/scripts/helpers.mjs`. Update the table
above when adding a helper. [Contract guide](https://ls.bot/docs/development/changing-contracts/#regenerate-the-public-api-and-consumers)

The [cross-SDK test instructions](https://github.com/smartcomputer-ai/lightspeed/blob/main/platform/README.md#testing--visual-tests)
cover running TypeScript and Python against a local Platform deployment. The
test revokes the credentials it exercises, so create dedicated fixtures for
each run.

## License

Apache-2.0
