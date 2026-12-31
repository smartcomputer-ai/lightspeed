# Lightspeed HTTP API Reference

Generated from the Rust operation catalog. `openapi.json` defines the HTTP request and response shapes; `http.json` supplies the same route, policy and input-partition metadata to generated adapters.

Calls use resource URLs under `/api/v1` and return their response DTO directly. Errors use `application/problem+json` with a stable `kind` and typed extensions. Universe selection comes from the URL; a caller-supplied `x-lightspeed-universe` header is refused.

Every configured runtime token can call every operation. API family, role and target metadata support external gates such as Platform; the runtime does not enforce caller permissions.

SDK logical inputs and response DTOs use the draft-07 `api.schema.json` bundle.

Path identifiers are omitted from JSON bodies, including nested identifiers. Query scalars use their ordinary spelling, arrays repeat the key, and structured values use JSON encoding as declared in OpenAPI. Unknown query/body fields and duplicate scalar query keys are refused.

## Connection operations

### `initialize`

**Inspect the runtime connection**

Returns runtime identity, HTTP contract revision and configured-token attribution before selecting a universe. Requires authentication in authenticated mode; universe target headers are refused.

- HTTP: `GET /api/v1/connection`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"kind":"connection"}`
- Group: `none`
- Role: `none`


## Universe operations

### `universe/watch`

**Watch universe list changes**

Requires Accept: text/event-stream. Emits list rows after a short batching window, starting with watch/reset. Refetch on reset and periodically: signals can be lost. Ends after 15 minutes; reconnect to reauthenticate. Includes sub-agents; visibleTo restricts session access as on session/list.

- HTTP: `GET /api/v1/universes/{universe}/events`
- Success: `200`
- Transfer: `sse`
- Query: `kinds`, `visibleTo`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `none`
- Role: `viewer`
- Events: named SSE events with params-only JSON data; `watch/end` ends the stream.

### `vfs/workspaces/files/read`

**Read a workspace file**

Reads bytes at a path in the current workspace head.

- HTTP: `GET /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/files/content`
- Success: `200`
- Transfer: `binaryDownload`
- Query: `path`
- Path input fields: `workspaceId` → `workspaceId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vfs`
- Role: `viewer`

### `session/start`

**Start a session**

Starts a session of Lightspeed's agent with a profile or a configuration, unshared by default. Explicit metadata and retention override those of the profile. Retrying an ID returns the session and restarts it if stopped and without an integration. If the start fails, a server-allocated ID is closed. For an agent on a machine use session/external/start.

- HTTP: `POST /api/v1/universes/{universe}/sessions`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `access`, `config`, `deleteAfterCloseMs`, `displayName`, `environment`, `integration`, `metadata`, `profile`, `sessionId`
- Access: `{"action":"createSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/read`

**Read a session**

Returns stored state plus a bounded newest-first run-summary page, and needs no worker. An open session whose execution has stopped reports executionFailure. Follow nextRunCursor with session/runs/list when hasOlderRuns is true; use session/events/read for the transcript.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}`
- Success: `200`
- Transfer: `json`
- Query: `runLimit`
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `session/list`

**List sessions**

Returns a cursor-paginated summary list ordered by most recent update, optionally narrowed by filters such as visibleTo, which keeps sessions whose root is shared with the universe or was created by that actor. An unknown parameter is refused. Pages may shift while sessions are changing.

- HTTP: `GET /api/v1/universes/{universe}/sessions`
- Success: `200`
- Transfer: `json`
- Query: `closed`, `cursor`, `lifecycleControlled`, `limit`, `metadata`, `parent`, `subagent`, `profileId`, `trees`, `visibleTo`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `session/config/put`

**Configure a session**

Gives the session a profile, at one revision or following the latest, or a configuration of its own, and optionally another environment. Allowed at any time; the next run that starts uses it. The model's provider and API kind stay fixed. What doesn't fit is refused and not saved.

- HTTP: `PUT /api/v1/universes/{universe}/sessions/{sessionId}/config`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `config`, `environment`, `expectedConfigRevision`, `profile`
- Access: `{"action":"configureSession","kind":"universe"}`
- Group: `session`
- Role: `operator`

### `session/environment/put`

**Choose where a session works**

Sets the session's machine, its directory, or both, from the next run that starts. With only a directory, it stays on the machine of its profile. Null removes the choice, so that the profile's counts again. Needs environmentUse in the profile or configuration. The machine may still be starting, asleep or away. Commands on the former machine continue there.

- HTTP: `PUT /api/v1/universes/{universe}/sessions/{sessionId}/environment`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `environment`, `expectedConfigRevision`
- Access: `{"action":"configureSession","kind":"universe"}`
- Group: `session`
- Role: `operator`

### `session/external/start`

**Start an external session**

Starts a conversation with an agent that is installed on a machine, such as Claude Code or Codex, unshared by default. environments/agents/list names them. Retrying an ID returns the session. Runs, events and everything else work as in other sessions.

- HTTP: `POST /api/v1/universes/{universe}/external-sessions`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `access`, `agentId`, `deleteAfterCloseMs`, `directory`, `displayName`, `environmentId`, `metadata`, `options`, `sessionId`
- Access: `{"action":"createSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/external/read`

**Read an external agent's options**

Returns the options that the agent of the session offers with their current values, and those that were set. May wake the machine. Requires an open external session.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}/external`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"configureSession","kind":"universe"}`
- Group: `session`
- Role: `operator`

### `session/external/put`

**Set an external agent's options**

Replaces the options that are set for the agent of an idle external session. Leaving one out releases it, and the agent may keep its current value. The same options leave the revision untouched.

- HTTP: `PUT /api/v1/universes/{universe}/sessions/{sessionId}/external`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `expectedRevision`, `options`
- Access: `{"action":"configureSession","kind":"universe"}`
- Group: `session`
- Role: `operator`

### `session/rename`

**Rename a session**

Sets the display name, or clears it when displayName is omitted.

- HTTP: `PUT /api/v1/universes/{universe}/sessions/{sessionId}/name`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `displayName`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/metadata/put`

**Replace session metadata**

Replaces the complete descriptive key/value map (bounded like session/start); an omitted or empty map clears it. Record-only: the event log and updatedAtMs are untouched.

- HTTP: `PUT /api/v1/universes/{universe}/sessions/{sessionId}/metadata`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `metadata`
- Access: `{"action":"configureSession","kind":"universe"}`
- Group: `session`
- Role: `operator`

### `session/retention/put`

**Replace session retention**

Sets the positive close-relative automatic soft-deletion duration on a retention root, or clears it with null. Delegated children inherit the root policy and cannot override it. Retention does not permanently delete stored history.

- HTTP: `PUT /api/v1/universes/{universe}/sessions/{sessionId}/retention`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `deleteAfterCloseMs`
- Access: `{"action":"setSessionRetention","kind":"universe"}`
- Group: `session/delete`
- Role: `owner`

### `session/restart`

**Restart a stopped session**

Starts a new workflow execution for an open session whose last one stopped, from its log. A run that was not parked fails, a parked run keeps waiting, and queued runs start afterwards. A running session is left alone. Refused for a closed session and for one with no run history.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/restart`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: empty JSON object or no body
- Access: `{"action":"configureSession","kind":"universe"}`
- Group: `session`
- Role: `operator`

### `session/close`

**Close a session**

Closes an idle session and detaches its environment bindings. Without force, active work of any kind, including a pending detached promise, rejects the call. Force mode cancels active work, drops queued runs, and can recover a session whose workflow is unavailable.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/close`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `force`
- Access: `{"action":"closeSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/delete`

**Delete closed sessions**

Permanently deletes a closed retention-tree leaf, or its closed delegated-child subtree when cascade is true. Set softDelete to true to hide sessions while retaining records and history until a deployment administrator purges them. Prior soft deletion is not required for permanent deletion.

- HTTP: `DELETE /api/v1/universes/{universe}/sessions/{sessionId}`
- Success: `200`
- Transfer: `json`
- Query: `cascade`, `sharedOnly`, `softDelete`
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"deleteSession","kind":"universe"}`
- Group: `session/delete`
- Role: `operator`

### `session/share`

**Share a session with the universe**

Moves an unshared root session to universe visibility; its delegated children follow it. session/unshare moves it back. Refused on a bot's session, a delegated child, and a session already shared. Core applies it for any caller of the method; who may share is the caller's gate's decision.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/share`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: empty JSON object or no body
- Access: `{"action":"shareSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/unshare`

**Make a shared session unshared**

Moves a shared root session back to restricted visibility; its delegated children follow it. Open event streams are not cut off. Refused on a bot's session, a delegated child, and a session that is not shared. Core applies it for any caller of the method; who may unshare is the caller's gate's decision.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/unshare`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: empty JSON object or no body
- Access: `{"action":"shareSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/events/follow`

**Follow one session transcript**

Requires Accept: text/event-stream. Apply durable events and then draft changes before rendering. A frame that commits an item removes its draft. On disconnect, reconnect after the last applied sequence and rebuild drafts from the new stream. Streams rotate after 15 minutes.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}/follow`
- Success: `200`
- Transfer: `sse`
- Query: `after`
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`
- Events: named SSE events with params-only JSON data; `session/follow/end` ends the stream.

### `session/events/read`

**Read the session event stream**

Returns chronological events. Forward (default) follows after and supports long-polling. Backward reads the latest window below before (or the head); pass nextCursor as before until complete. Follow live events after the initial backward headCursor. Windows may split runs/tool batches; keep historical reconstruction separate from live controls.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}/events`
- Success: `200`
- Transfer: `json`
- Query: `after`, `before`, `direction`, `limit`, `waitMs`
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `session/context/append`

**Append keyed session context**

Admits a batch of keyed context entries with per-entry results. The same content under a key is a no-op. Different content replaces the earlier entry, which leaves active context, and goes last under a new id; a catalog supersedes instead. Invalid input can fail one entry without discarding successful entries.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/context/append`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `entries`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/context/remove`

**Remove keyed session context**

Removes active entries by stable key with per-key results. Missing keys are idempotent no-ops; runtime-reserved run keys cannot be removed.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/context/remove`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `keys`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/context/replace`

**Replace session context entries**

Replaces active tool results and user messages in place by entry id, with per-entry results, e.g. to withdraw content the provider rejects. Entries keep their ids, positions, and kinds, so a tool result takes only text and its call stays answered. Refused while a run is active; ids no longer in context report absent.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/context/replace`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `entries`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/context/compact`

**Compact session context**

Requests one standalone compaction in any automatic mode, including Disabled. Returns once it is accepted, running or queued until a safe turn boundary, not when it finishes. A refusal, such as one already pending, fails the call. Session events report the outcome; a failed one leaves the context unchanged. A wait that runs out fails with operationPending.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/context/compact`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: empty JSON object or no body
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/runs/start`

**Start an agent run**

Returns once the run is accepted — queued behind an active run, or running — not when it finishes. A compacting session holds the request; if the wait runs out the call fails with operationPending and the submission id, and the run still starts later. Retrying with that id cannot start a second run. Follow session events or reread the session.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/runs`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `config`, `notifyOnTerminal`, `source`, `submissionId`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/runs/list`

**List session runs**

Returns a newest-first keyset page of bounded run summaries, from current state for recent runs and from the session's log for older ones.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}/runs`
- Success: `200`
- Transfer: `json`
- Query: `cursor`, `limit`
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `session/runs/read`

**Read one session run**

Projects one run from its events. A run past the server's detail limit keeps its opening and its most recent turns and sets earlierEventsOmitted; session/events/read has the rest.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}/runs/{runId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`, `runId` → `runId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `session/runs/cancel`

**Cancel a run**

Requests cancellation of the named queued or active run and returns its summary; observe session events for terminal completion. In-flight model and tool activity is aborted; no grace turn runs.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/runs/{runId}/cancel`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`, `runId` → `runId`
- Request body: empty JSON object or no body
- Access: `{"action":"stopSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/interactions/respond`

**Respond to session interactions**

Accepts or declines open approvals and questions, with values for a question's fields. Responses apply independently; the first valid one settles an interaction. An accepted non-blocking answer steers the active run or starts one, named by deliveredTo. A response whose wait runs out reports pending and can still apply.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/interactions/respond`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: JSON object: `responses`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/runs/steer`

**Steer the active run**

Steer only the named run. Native await returns early; joined calls and blocking interactions do not. For new input, retry with the same submissionId; enqueueIfFinished starts a follow-up if the target finished. Send queuedRunId instead of items to convert a queued message. External agents must acknowledge steering.

- HTTP: `POST /api/v1/universes/{universe}/sessions/{sessionId}/runs/{runId}/steer`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`, `runId` → `runId`
- Request body: JSON object: `enqueueIfFinished`, `items`, `queuedRunId`, `submissionId`
- Access: `{"action":"controlSession","kind":"universe"}`
- Group: `session`
- Role: `contributor`

### `session/skills/list`

**List available session skills**

Returns separate VFS and environment catalogs with source, reference, availability, readable skill paths, and warnings. Refreshes only when open with no active or queued run, without waking environments. Absent catalogs are omitted.

- HTTP: `GET /api/v1/universes/{universe}/sessions/{sessionId}/skills`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `sessionId` → `sessionId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `environments/variables/put`

**Set environment variables**

Sets one or several variables that commands in the environment receive: plain values, or secrets from a retrievable credential or a bindable model API key provider in one of the universe's vaults. All or none are set; createOnly refuses names that exist. PATH, HOME and names starting with LIGHTSPEED_ are refused. Secret material is never returned.

- HTTP: `PUT /api/v1/universes/{universe}/environments/{environmentId}/variables`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `createOnly`, `variables`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/variables/list`

**List environment variables**

Returns the environment's variables with their plain values or the source of their secret, and why a variable cannot be delivered at the moment. Resolved secrets are never returned.

- HTTP: `GET /api/v1/universes/{universe}/environments/{environmentId}/variables`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/variables/delete`

**Delete an environment variable**

Removes one variable without touching the credential or provider it names. Running programs keep what they have.

- HTTP: `DELETE /api/v1/universes/{universe}/environments/{environmentId}/variables/{name}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`, `name` → `name`
- Request body: none
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/workspaces/put`

**Connect workspaces to an environment**

Makes VFS workspaces folders on the machine that are kept the same, or changes such connections. With access edit, changes on the machine go to the workspace too. All or none are written. A new folder must be empty. The first sync wakes no sleeping machine. Switching to read saves the machine's changes first, or is refused unless force is set.

- HTTP: `PUT /api/v1/universes/{universe}/environments/{environmentId}/workspaces`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `createOnly`, `force`, `workspaces`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/workspaces/list`

**List an environment's connected workspaces**

Returns the workspaces that are folders on the machine, whether each is up to date, and what stays on the machine only.

- HTTP: `GET /api/v1/universes/{universe}/environments/{environmentId}/workspaces`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/workspaces/delete`

**Disconnect a workspace from an environment**

Syncs a last time and ends the connection. The folder stays on the machine as an ordinary one, and the workspace is kept. If the last sync is not possible, for example because the machine is asleep, the call fails and the workspace stays connected; force disconnects it without that sync.

- HTTP: `DELETE /api/v1/universes/{universe}/environments/{environmentId}/workspaces/{workspaceId}`
- Success: `200`
- Transfer: `json`
- Query: `force`
- Path input fields: `environmentId` → `environmentId`, `workspaceId` → `workspaceId`
- Request body: none
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/network/read`

**Read an environment's network**

Returns where the environment's programs may connect to, and what its provider last reported as active.

- HTTP: `GET /api/v1/universes/{universe}/environments/{environmentId}/network`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/network/update`

**Change an environment's network**

Opens or restricts where programs may connect to, and sets or removes named destinations, all at once. Applied while the machine runs; Lightspeed retries until its provider has it. On a machine nothing can enforce it for, a restriction is stored and reported as not enforced. Connections that are already open may continue.

- HTTP: `PATCH /api/v1/universes/{universe}/environments/{environmentId}/network`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `access`, `createOnly`, `destinations`, `removeDestinations`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/create`

**Create an environment**

Creates a provisioned environment, attributed to the caller, from a template of a provider enabled for the universe. Idempotent per requestId: same inputs, same environment; others conflict. Provisioning until the target's first envd handshake, then open; idle overrides the template default. Variables, network and workspaces are in place before a command.

- HTTP: `POST /api/v1/universes/{universe}/environments`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `displayName`, `environmentId`, `idle`, `metadata`, `network`, `providerId`, `requestId`, `templateId`, `variables`, `workspaces`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/read`

**Read an environment**

Returns one environment: its source, lifecycle state, derived display status, state message, close reason, daemon build, and the latest provider observation.

- HTTP: `GET /api/v1/universes/{universe}/environments/{environmentId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/agents/list`

**List environment agents**

Reads the configured agents advertised by the live environment daemon. An environment without configured agents returns an empty list. A powered-down environment can wake on this handshake.

- HTTP: `GET /api/v1/universes/{universe}/environments/{environmentId}/agents`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: none
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `environments`
- Role: `contributor`

### `environments/update`

**Update an environment**

Replaces the display name and caller metadata of an environment of any kind. Refused for a closed environment.

- HTTP: `PATCH /api/v1/universes/{universe}/environments/{environmentId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `displayName`, `metadata`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/list`

**List environments**

Lists the universe environments in id order, one page at a time, optionally filtered by provider, registration key, state, or metadata. Closed environments are omitted unless includeClosed is set or state is closed. Continue from nextAfter.

- HTTP: `GET /api/v1/universes/{universe}/environments`
- Success: `200`
- Transfer: `json`
- Query: `after`, `includeClosed`, `limit`, `metadata`, `providerId`, `registrationKeyId`, `state`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/close`

**Close an environment**

Closes an environment; idempotent. A provisioned environment moves to closing while Lightspeed asks its provider to remove the target, retrying until it is gone, then closed. External and registered environments close at once, and a connected registered daemon is told its environment closed.

- HTTP: `POST /api/v1/universes/{universe}/environments/{environmentId}/close`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: empty JSON object or no body
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/external/create`

**Register an external environment**

Creates an open environment backed by a Lightspeed-reachable envd endpoint, attributed to the caller. Idempotent per requestId. Reachability is checked on use.

- HTTP: `POST /api/v1/universes/{universe}/external-environments`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `displayName`, `endpoint`, `environmentId`, `metadata`, `requestId`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registered/put`

**Declare a registered environment**

Declares a fixed machine as an open environment with a chosen id before its daemon registers. The first daemon its persistent key admits under the given name is bound to it; until then it is away and tools wait. Repeating it changes nothing; display name and metadata converge. The key and name are fixed. Conflict: an id or name in use.

- HTTP: `PUT /api/v1/universes/{universe}/environments/{environmentId}/registration`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `displayName`, `metadata`, `name`, `registrationKeyId`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registered/release`

**Release a declared environment's daemon**

Forgets the daemon bound to a declared environment and ends its connection, so another daemon identity may bind under the same key and name. The environment keeps its id, its name, its variables and every reference to it. No effect when no daemon is bound. Refused for an environment that was not declared.

- HTTP: `POST /api/v1/universes/{universe}/environments/{environmentId}/release`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: empty JSON object or no body
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/ingress/put`

**Configure environment ingress**

Enables or disables ingress for an open provisioned environment. Access defaults to universe members. Specify public to allow anyone to connect. Returns source.publicEndpoint and source.ingressAccess. Providers without ingress reject the request. Retry if the provider is unreachable or times out.

- HTTP: `PUT /api/v1/universes/{universe}/environments/{environmentId}/ingress`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `access`, `enabled`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/power/put`

**Set environment power**

Synchronously moves an open provisioned environment's target to running, paused, suspended, or stopped via its provider and records the observation; the provider may also change power on idle. Rejected without provider power control or when the template lacks the state; an internal error, safe to retry, when the provider is unreachable or times out.

- HTTP: `PUT /api/v1/universes/{universe}/environments/{environmentId}/power`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `power`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/commands/start`

**Start a command**

Runs one command on an environment, without a session, and waits up to waitMs for its end. A repeated start with the same commandId and command answers the command that is there. Only the machine keeps the result: fetch it within two hours. Retry environmentNotReady with backoff, and operationPending with the same commandId.

- HTTP: `POST /api/v1/universes/{universe}/environments/{environmentId}/commands`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`
- Request body: JSON object: `argv`, `commandId`, `cwd`, `env`, `maxBytes`, `secrets`, `stdin`, `timeoutMs`, `waitMs`, `wake`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `environments`
- Role: `contributor`

### `environments/commands/read`

**Read a command**

Returns the state of a command that environments/commands/start began and a page of its output, from the beginning, from after, or the last tailBytes. Waits up to waitMs for its end. Once its end was read with all output, the machine keeps the result for one more minute.

- HTTP: `GET /api/v1/universes/{universe}/environments/{environmentId}/commands/{commandId}`
- Success: `200`
- Transfer: `json`
- Query: `after`, `maxBytes`, `tailBytes`, `waitMs`, `wake`
- Path input fields: `environmentId` → `environmentId`, `commandId` → `commandId`
- Request body: none
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `environments`
- Role: `contributor`

### `environments/commands/cancel`

**Cancel a command**

Asks a command and what it started to stop, and ends them by force after a grace period, or at once with force. Returns the state right after that; read the command to see how it ended. Wakes a sleeping machine.

- HTTP: `POST /api/v1/universes/{universe}/environments/{environmentId}/commands/{commandId}/cancel`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `environmentId` → `environmentId`, `commandId` → `commandId`
- Request body: JSON object: `force`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `environments`
- Role: `contributor`

### `environments/providers/list`

**List available environment providers**

Lists the deployment providers this universe may create environments from: those explicitly bound to this universe.

- HTTP: `GET /api/v1/universes/{universe}/environment-providers`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/providers/read`

**Read an available environment provider**

Returns one provider this universe may create environments from; not found when it may not. Templates and physical resource, network, and ingress policy remain provider-owned.

- HTTP: `GET /api/v1/universes/{universe}/environment-providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `providerId` → `providerId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/templates/list`

**List environment templates**

Reads templates live from the controllers of every provider available to the universe, or of one provider: compute, power states, public ingress, network rules, and default idle policy.

- HTTP: `GET /api/v1/universes/{universe}/environment-providers/{providerId}/templates`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `providerId` → `providerId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/templates/read`

**Read an environment template**

Returns one template, read live from the controller of a provider available to the universe.

- HTTP: `GET /api/v1/universes/{universe}/environment-providers/{providerId}/templates/{templateId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `providerId` → `providerId`, `templateId` → `templateId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `environments`
- Role: `viewer`

### `environments/registration-keys/create`

**Mint an environment registration key**

Creates a reusable universe-scoped key that lets outbound envd daemons register as environments. The plaintext secret is returned exactly once; only its hash is stored. Identity mode (immutable), active limit, disconnect grace, offline close-after, and expiry are the key's policy. Treat the secret like a cluster-join credential.

- HTTP: `POST /api/v1/universes/{universe}/environment-registration-keys`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `declaredOnly`, `displayName`, `ephemeralDisconnectGraceMs`, `expiresAtMs`, `identityMode`, `maxActiveEnvironments`, `offlineCloseAfterMs`, `registrationKeyId`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registration-keys/put`

**Declare an environment registration key**

Makes the key of this id exist with this policy and answer to exactly the supplied secret. Repeating it changes nothing. A missing key is created; a different secret retires the previous one at once, as rotation does. Conflict: a changed identity mode, a revoked key, or a secret that is or was a key's.

- HTTP: `PUT /api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `registrationKeyId` → `registrationKeyId`
- Request body: JSON object: `declaredOnly`, `displayName`, `ephemeralDisconnectGraceMs`, `expiresAtMs`, `identityMode`, `maxActiveEnvironments`, `offlineCloseAfterMs`, `secret`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registration-keys/read`

**Read an environment registration key**

Returns the key's display prefix, policy, status, and derived environment counts; never the secret or its hash.

- HTTP: `GET /api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `registrationKeyId` → `registrationKeyId`
- Request body: none
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registration-keys/list`

**List environment registration keys**

Lists this universe's registration keys with policy, status, and derived counts. Each key is the group of the environments it admitted.

- HTTP: `GET /api/v1/universes/{universe}/environment-registration-keys`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registration-keys/update`

**Update an environment registration key**

Replaces a key's editable policy: display name, active limit, disconnect grace, offline close-after, and expiry; an omitted field is unset. The identity mode is immutable. The active limit and expiry apply to later admissions; a changed disconnect grace or offline close-after applies at the next sweep to environments whose daemon is away.

- HTTP: `PATCH /api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `registrationKeyId` → `registrationKeyId`
- Request body: JSON object: `declaredOnly`, `displayName`, `ephemeralDisconnectGraceMs`, `expiresAtMs`, `maxActiveEnvironments`, `offlineCloseAfterMs`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registration-keys/rotate`

**Rotate an environment registration key**

Replaces the key's secret and display prefix and retires the old secret at once. The key keeps its id, group, policy, and the environments it admitted; daemons already registered are unaffected because they never present the key again. Returns the new secret once. Refused for a revoked key.

- HTTP: `POST /api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}/rotate`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `registrationKeyId` → `registrationKeyId`
- Request body: empty JSON object or no body
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `environments/registration-keys/revoke`

**Revoke an environment registration key**

Stops the key from admitting new daemon identities; already registered daemons keep reconnecting. With closeEnvironments, also closes every non-closed environment the key admitted. Idempotent.

- HTTP: `POST /api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}/revoke`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `registrationKeyId` → `registrationKeyId`
- Request body: JSON object: `closeEnvironments`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `environments`
- Role: `operator`

### `transcriptions/start`

**Start transcription**

Admit or rejoin a requester-scoped audio transcription. The resolved model is immutable. No session or run is created.

- HTTP: `POST /api/v1/universes/{universe}/transcriptions`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `audio`, `idempotencyKey`, `language`, `model`, `prompt`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `transcriptions`
- Role: `contributor`

### `transcriptions/read`

**Read transcription**

Read status and transcript text. Caller visibility is enforced by the external gate. Unsubmitted CAS results may expire.

- HTTP: `GET /api/v1/universes/{universe}/transcriptions/{transcriptionId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `transcriptionId` → `transcriptionId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `transcriptions`
- Role: `viewer`

### `transcriptions/cancel`

**Cancel transcription**

Cancel unfinished transcription. Repeated cancellation is safe; completed results remain unchanged. Caller ownership is enforced by the external gate.

- HTTP: `POST /api/v1/universes/{universe}/transcriptions/{transcriptionId}/cancel`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `transcriptionId` → `transcriptionId`
- Request body: empty JSON object or no body
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `transcriptions`
- Role: `contributor`

### `models/defaults/read`

**Read universe model defaults**

Returns the revision and the universe's agentRun and speechToText selections; an unset slot is null. Revision zero means no update has been made. Does not contact model providers.

- HTTP: `GET /api/v1/universes/{universe}/model-defaults`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `models`
- Role: `viewer`

### `models/defaults/put`

**Set a universe model default**

Sets or explicitly clears one purpose slot; once cleared, a session naming no model is refused with modelDefaultUnset. With expectedRevision the write is refused if the defaults changed since. Existing sessions and admitted work keep their model. A model the deployment does not allow is refused with modelNotAllowed. Does not contact provider discovery.

- HTTP: `PUT /api/v1/universes/{universe}/model-defaults/{slot}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `slot` → `slot`
- Request body: JSON object: `expectedRevision`, `model`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `models`
- Role: `operator`

### `models/list`

**Discover available models**

Queries each provider directly, with a brief process-local cache, and adds what the model catalog knows. Without an operation, it lists models that run agents or transcribe; with one, all that can be called for it. Models that may not be used are never listed. Each provider names the vault it resolved from; one that fails does not discard the others.

- HTTP: `GET /api/v1/universes/{universe}/models`
- Success: `200`
- Transfer: `json`
- Query: `operation`, `selectableOnly`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `models`
- Role: `viewer`

### `models/read`

**Read a model**

Returns one listed model, hidden or not, with the schema of the options that a direct call of it takes. A model that its provider does not list under this API kind is not found.

- HTTP: `GET /api/v1/universes/{universe}/models/details`
- Success: `200`
- Transfer: `json`
- Query: `apiKind`, `model`, `providerId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `models`
- Role: `viewer`

### `models/call`

**Ask a model**

Runs one operation of a model without an agent or a session and answers when it has: text, JSON, decisions, images or a transcript. That takes at most five minutes. A failure that may pass is followed by up to two more attempts while there is time, so a call can cost more than once. Closing the connection cancels it. An incomplete answer is an error.

- HTTP: `POST /api/v1/universes/{universe}/models/call`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `input`, `model`, `operation`, `options`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `models`
- Role: `contributor`

### `profiles/create`

**Create an agent profile**

Creates a new universe-scoped reusable profile document; use profiles/put for create-or-replace revision semantics.

- HTTP: `POST /api/v1/universes/{universe}/profiles`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `profile`
- Access: `{"action":"createProfile","kind":"universe"}`
- Group: `profiles`
- Role: `operator`

### `profiles/read`

**Read an agent profile**

Returns the complete profile document, of the current revision or of an earlier one. The revisions of a deleted profile stay readable.

- HTTP: `GET /api/v1/universes/{universe}/profiles/{profileId}`
- Success: `200`
- Transfer: `json`
- Query: `revision`
- Path input fields: `profileId` → `profileId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `profiles`
- Role: `viewer`

### `profiles/list`

**List agent profiles**

Returns lightweight summaries of universe-scoped reusable profiles.

- HTTP: `GET /api/v1/universes/{universe}/profiles`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `profiles`
- Role: `viewer`

### `profiles/put`

**Create or replace an agent profile**

Saves the complete profile document as a new revision. If nothing changed, the current revision stays. Earlier revisions stay readable; to go back, save one of them again. Use expectedRevision from profiles/read when replacing to prevent lost updates; absence writes unconditionally.

- HTTP: `PUT /api/v1/universes/{universe}/profiles/{profileId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `profileId` → `profile.profileId`
- Request body: JSON object: `expectedRevision`, `profile`
- Access: `{"action":"manageProfile","kind":"universe"}`
- Group: `profiles`
- Role: `operator`

### `profiles/delete`

**Delete an agent profile**

Hides the profile, so that no session can start with it. Its revisions stay, and sessions that were created or configured from it keep their configuration. Saving a profile under the same ID continues its numbering.

- HTTP: `DELETE /api/v1/universes/{universe}/profiles/{profileId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `profileId` → `profileId`
- Request body: none
- Access: `{"action":"manageProfile","kind":"universe"}`
- Group: `profiles`
- Role: `operator`

### `profiles/revisions/list`

**List the revisions of an agent profile**

Returns the saved states of the profile, newest first, also of one that was deleted. Read a state with profiles/read and its revision.

- HTTP: `GET /api/v1/universes/{universe}/profiles/{profileId}/revisions`
- Success: `200`
- Transfer: `json`
- Query: `before`, `limit`
- Path input fields: `profileId` → `profileId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `profiles`
- Role: `viewer`

### `blobs/put`

**Store content-addressed blobs**

Decodes and stores a batch of base64 payloads, returning immutable content references in request order. Re-uploading identical bytes is naturally deduplicated.

- HTTP: `POST /api/v1/universes/{universe}/blobs/batch`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `blobs`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `blobs/put`
- Role: `contributor`

### `blobs/compose`

**Join uploaded parts into one blob**

Streams the part blobs, in order, into blobRef and verifies its length and SHA-256 before publishing. Upload a large file as parts with blobs/upload, use blobs/has to resume, then compose. Composing existing content only renews its grace. Parts stay ordinary blobs, collected after the usual grace period.

- HTTP: `POST /api/v1/universes/{universe}/blobs/{blobRef}/compose`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `blobRef` → `blobRef`
- Request body: JSON object: `parts`, `sizeBytes`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `blobs/put`
- Role: `contributor`

### `blobs/read`

**Read a content-addressed blob**

Streams immutable blob bytes from this universe. Accepts one `Range: bytes=` range (start-, start-end or -suffix) and answers it with 206 and Content-Range; other ranges are ignored and the whole blob is sent. An unsatisfiable range gets 416 with the blob length. Content-Length reports the size of the sent bytes.

- HTTP: `GET /api/v1/universes/{universe}/blobs/{blobRef}/content`
- Success: `200`
- Transfer: `binaryDownload`
- Query: none
- Path input fields: `blobRef` → `blobRef`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `blobs/has`

**Check blob availability**

Checks a batch of content references without returning blob bodies, preserving request order.

- HTTP: `GET /api/v1/universes/{universe}/blobs/presence`
- Success: `200`
- Transfer: `json`
- Query: `blobRefs`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `session`
- Role: `viewer`

### `vfs/snapshots/commit`

**Commit a VFS snapshot**

Validates and stores an immutable filesystem manifest. Upload referenced file blobs first; the returned snapshot ref is content-addressed.

- HTTP: `POST /api/v1/universes/{universe}/vfs/snapshots`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `manifest`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `vfs`
- Role: `contributor`

### `vfs/snapshots/read`

**Read a VFS snapshot**

Returns an immutable snapshot manifest and aggregate file/byte counts; file bodies remain separate blobs.

- HTTP: `GET /api/v1/universes/{universe}/vfs/snapshots/{snapshotRef}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `snapshotRef` → `snapshotRef`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vfs`
- Role: `viewer`

### `vfs/workspaces/create`

**Create a mutable VFS workspace**

Creates a universe workspace attributed to the caller at an optional seed snapshot; absence starts from a server-created empty snapshot.

- HTTP: `POST /api/v1/universes/{universe}/vfs/workspaces`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `displayName`, `snapshotRef`, `workspaceId`
- Access: `{"action":"createWorkspace","kind":"universe"}`
- Group: `vfs`
- Role: `operator`

### `vfs/workspaces/read`

**Read a VFS workspace**

Returns workspace metadata, current head snapshot, and revision for safe updates.

- HTTP: `GET /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `workspaceId` → `workspaceId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vfs`
- Role: `viewer`

### `vfs/workspaces/list`

**List VFS workspaces**

Lists the mutable universe workspaces with head snapshots, sizes, and revisions.

- HTTP: `GET /api/v1/universes/{universe}/vfs/workspaces`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vfs`
- Role: `viewer`

### `vfs/workspaces/update`

**Update a VFS workspace**

Moves the workspace head to an existing snapshot, which requires use of the workspace, and updates its display name, which requires configuring it. A new name alone keeps the revision. Pass expectedRevision from a read to prevent lost updates.

- HTTP: `PATCH /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `workspaceId` → `workspaceId`
- Request body: JSON object: `displayName`, `expectedRevision`, `snapshotRef`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `vfs`
- Role: `contributor`

### `vfs/workspaces/files/update`

**Change files of a VFS workspace**

Writes, removes and moves files without sending the others. Upload new contents first. All changes become one revision or none, and none if they change nothing. Somebody else may change other files at the same time. Say with expected what a path has to hold, and the call fails with a conflict that names every path where something else is.

- HTTP: `PATCH /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/files`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `workspaceId` → `workspaceId`
- Request body: JSON object: `changes`, `expectedRevision`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `vfs`
- Role: `contributor`

### `vfs/workspaces/delete`

**Delete a VFS workspace**

Deletes the mutable workspace record; immutable snapshots and blobs remain content-addressed resources.

- HTTP: `DELETE /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `workspaceId` → `workspaceId`
- Request body: none
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `vfs`
- Role: `operator`

### `vfs/workspaces/environments/list`

**List the environments a VFS workspace is connected to**

Returns the machines that have the workspace as a folder, and whether each is up to date. Connect and disconnect with environments/workspaces/put and environments/workspaces/delete.

- HTTP: `GET /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/environments`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `workspaceId` → `workspaceId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vfs`
- Role: `viewer`

### `vfs/workspaces/revisions/list`

**List earlier states of a VFS workspace**

Returns the states that the workspace had, newest first, with who made them and why. Read a state with vfs/snapshots/read. A state is kept for 30 days after another one has replaced it.

- HTTP: `GET /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/revisions`
- Success: `200`
- Transfer: `json`
- Query: `before`, `limit`
- Path input fields: `workspaceId` → `workspaceId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vfs`
- Role: `viewer`

### `vfs/workspaces/revisions/restore`

**Restore an earlier state of a VFS workspace**

Makes the state of an earlier revision the newest one, as a new revision. Nothing is lost: the state before it stays in the list. Pass expectedRevision from a read to prevent lost updates.

- HTTP: `POST /api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/revisions/{revision}/restore`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `workspaceId` → `workspaceId`, `revision` → `revision`
- Request body: JSON object: `expectedRevision`
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `vfs`
- Role: `contributor`

### `mcp/servers/put`

**Create or replace an MCP server record**

Stores the complete catalog document with its optional credential from one of the universe's vaults. A new server is attributed to the caller. Use expectedRevision when replacing; token material is never accepted or returned, but serverUrl is stored and shown as written, so keep secrets out of it.

- HTTP: `PUT /api/v1/universes/{universe}/mcp/servers/{serverId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `serverId` → `server.serverId`
- Request body: JSON object: `expectedRevision`, `server`
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `mcp`
- Role: `operator`

### `mcp/servers/tools/discover`

**Discover MCP server tools**

Connects directly to the configured MCP server with its current universe credential and returns one bounded live tools/list result. The inventory is never persisted or cached and no tool is invoked.

- HTTP: `POST /api/v1/universes/{universe}/mcp/servers/{serverId}/tools/discover`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `serverId` → `serverId`
- Request body: empty JSON object or no body
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `mcp`
- Role: `operator`

### `mcp/servers/read`

**Read an MCP server record**

Returns one catalog document with defaults, auth policy, non-secret credential binding, status, and revision; no credential value is exposed.

- HTTP: `GET /api/v1/universes/{universe}/mcp/servers/{serverId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `serverId` → `serverId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `mcp`
- Role: `viewer`

### `mcp/servers/list`

**List MCP server records**

Lists the universe catalog entries, optionally filtered by lifecycle/configuration status.

- HTTP: `GET /api/v1/universes/{universe}/mcp/servers`
- Success: `200`
- Transfer: `json`
- Query: `status`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `mcp`
- Role: `viewer`

### `mcp/servers/delete`

**Delete an MCP server record**

Deletes the catalog document. Existing session configs that reference it are not silently rewritten and may need explicit reconfiguration.

- HTTP: `DELETE /api/v1/universes/{universe}/mcp/servers/{serverId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `serverId` → `serverId`
- Request body: none
- Access: `{"action":"configureResource","kind":"universe"}`
- Group: `mcp`
- Role: `operator`

### `vaults/list`

**List the universe's vaults**

Returns the vaults the universe uses in lookup order, its own first and then its shared vaults, each with the non-secret metadata of its credentials and providers. A model provider is looked up in this order and the first record with its id is used whole. Values are never returned. Each vault's contents are managed through the vault methods.

- HTTP: `GET /api/v1/universes/{universe}/vaults`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `vaults`
- Role: `viewer`

### `bots/create`

**Create a bot**

Creates the bot record, optionally with its triggers, and starts its controller. Fails if the bot id exists; a trigger failure rolls the bot back. Returns the created webhook triggers' ingest paths by trigger id.

- HTTP: `POST /api/v1/universes/{universe}/bots`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `bot`, `triggers`
- Access: `{"action":"createBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/put`

**Create or replace a bot document**

Replaces the mutable configuration whole and signals the controller, which applies it at its next idle boundary. Pass expectedRevision when replacing; a closed bot accepts label-only edits.

- HTTP: `PUT /api/v1/universes/{universe}/bots/{botId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `bot.botId`
- Request body: JSON object: `bot`, `expectedRevision`
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/read`

**Read a bot**

Returns the bot record, its current revision, and lifecycle columns.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/list`

**List bots**

Returns the roster: every bot with its trigger count, pending event count, and latest event, optionally narrowed by createdBy.

- HTTP: `GET /api/v1/universes/{universe}/bots`
- Success: `200`
- Transfer: `json`
- Query: `createdBy`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/close`

**Close a bot**

Terminal and idempotent: disables every trigger, drops schedules, and tells the controller to archive pending events and force-close its sessions. Returns once signalled; follow bots/state/read for closing to closed.

- HTTP: `POST /api/v1/universes/{universe}/bots/{botId}/close`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: empty JSON object or no body
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/delete`

**Delete a bot**

Closes the bot if needed, waits for its controller to complete, retains its session history, and removes the record so the bot id is free again.

- HTTP: `DELETE /api/v1/universes/{universe}/bots/{botId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: none
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/state/read`

**Read bot controller state**

Queries the controller workflow for its live snapshot (sessions, buffers, active and recent deliveries, budget) and lists sub-agent descendants. The controller is absent until the bot's first event.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}/state`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/sessions/rotate`

**Rotate a bot session**

Asks the controller to close one of the bot's sessions at its next idle boundary and continue on a fresh generation; queued deliveries follow.

- HTTP: `POST /api/v1/universes/{universe}/bots/{botId}/sessions/rotate`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: JSON object: `sessionId`
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/triggers/put`

**Create or replace a trigger**

Validates the trigger document (CEL parses, credentials exist, one inbox per bot), reconciles its Temporal Schedule, and stores it. A poll spec edit resets the cursor; a webhook keeps its URL token. Returns a webhook's ingest path beside the view.

- HTTP: `PUT /api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`, `triggerId` → `trigger.triggerId`
- Request body: JSON object: `expectedRevision`, `trigger`
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/triggers/read`

**Read a trigger**

Returns one trigger with its incidents and cursor. Read a webhook's ingest path through bots/triggers/secrets/read.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`, `triggerId` → `triggerId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/triggers/list`

**List a bot's triggers**

Returns every trigger of the bot ordered by id, without ingest paths.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}/triggers`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/triggers/secrets/read`

**Read a trigger's secrets**

Returns the webhook ingest path. Its token lets the holder post events to the bot. Requires bot-management permission.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}/secrets`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`, `triggerId` → `triggerId`
- Request body: none
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/triggers/delete`

**Delete a trigger**

Drops the trigger's Temporal Schedule, then the record; stored events keep their history.

- HTTP: `DELETE /api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`, `triggerId` → `triggerId`
- Request body: none
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/events/admit`

**Admit an event manually**

Stores an operator-authored event for the bot's main session and wakes the controller. eventId is the dedupe identity; a duplicate returns the stored row.

- HTTP: `POST /api/v1/universes/{universe}/bots/{botId}/events`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: JSON object: `event`
- Access: `{"action":"invokeBot","kind":"universe"}`
- Group: `bots`
- Role: `contributor`

### `bots/events/replay`

**Replay a stored event**

Re-admits the stored envelope as a fresh event with the original routing; the replay never coalesces.

- HTTP: `POST /api/v1/universes/{universe}/bots/{botId}/events/{seq}/replay`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`, `seq` → `seq`
- Request body: empty JSON object or no body
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `bots/events/list`

**List a bot's events**

Cursor-paginated event log, newest first, with outcomes; payload documents stay in the CAS.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}/events`
- Success: `200`
- Transfer: `json`
- Query: `cursor`, `limit`
- Path input fields: `botId` → `botId`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/events/read`

**Read an event by number**

Returns the event row and its full stored envelope document.

- HTTP: `GET /api/v1/universes/{universe}/bots/{botId}/events/{seq}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`, `seq` → `seq`
- Request body: none
- Access: `{"action":"read","kind":"universe"}`
- Group: `bots`
- Role: `viewer`

### `bots/filters/test`

**Test a CEL filter**

Evaluates a filter against one payload or a sample of recent stored events, reporting matches and evaluation errors without changing anything.

- HTTP: `POST /api/v1/universes/{universe}/bots/{botId}/filters/test`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `botId` → `botId`
- Request body: JSON object: `filter`, `limit`, `payload`
- Access: `{"action":"manageBot","kind":"universe"}`
- Group: `bots`
- Role: `operator`

### `blobs/upload`

**Upload a content-addressed blob**

Streams bytes into immutable universe storage. The path is the expected content digest; Content-Length is required and both length and digest are verified. An identical upload is idempotent. Admission refreshes the blob's collection grace period.

- HTTP: `PUT /api/v1/universes/{universe}/blobs/{blobRef}/content`
- Success: `200`
- Transfer: `binaryUpload`
- Query: none
- Path input fields: `blobRef` → `blobRef`
- Request body: `application/octet-stream`; `Content-Length` required
- Access: `{"action":"useResource","kind":"universe"}`
- Group: `blobs/put`
- Role: `contributor`


## Service operations

### `credentials/lease`

**Lease a retrievable credential**

Service callers only. Resolves the current access token of a credential in the universe's own vault through the broker, records the lease, and returns it once. Cache only in memory until expiry minus margin (or at most five minutes without expiry), re-lease after target 401/403, and never persist or place the token in workflow payloads.

- HTTP: `POST /api/v1/universes/{universe}/credential-leases`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `audience`, `credentialId`
- Access: `{"kind":"service"}`
- Group: `credentials/lease`
- Role: `none`


## Deployment operations

### `deployment/universes/deleted/list`

**List deleted universes**

Permanent deletion records, newest first, with resource counts and unconfirmed provider targets.

- HTTP: `GET /api/v1/deleted-universes`
- Success: `200`
- Transfer: `json`
- Query: `after`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/sessions/deleted/list`

**List deleted sessions**

Administrative metadata for soft-deleted sessions, ordered by session ID. Unavailable through universe-scoped methods.

- HTTP: `GET /api/v1/universes/{universe}/deleted-sessions`
- Success: `200`
- Transfer: `json`
- Query: `after`
- Path input fields: `universe` → `universe`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/sessions`
- Role: `none`

### `deployment/sessions/purge`

**Permanently delete a session**

Removes a soft-deleted session and its soft-deleted history subtree. Rejects any selected session that has not been soft-deleted. Releases event, checkpoint and blob references; unreferenced blobs follow normal garbage collection. Does not delete external workspaces, environments, backups or Temporal history.

- HTTP: `DELETE /api/v1/universes/{universe}/deleted-sessions/{sessionId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`, `sessionId` → `sessionId`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/sessions`
- Role: `none`

### `deployment/environment-provider-bindings/list`

**List a universe's deployment provider bindings**

Deployment configuration inventory of one universe's provider bindings.

- HTTP: `GET /api/v1/universes/{universe}/deployment-provider-bindings`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/blobs/copy`

**Copy blobs between universes**

Copies the roots and all recursively recorded dependencies, preserving edges even for existing blobs. Renews upload grace without creating permanent roots. Safe to retry.

- HTTP: `POST /api/v1/deployment/blobs/copy`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `blobRefs`, `sourceUniverseId`, `targetUniverseId`
- Access: `{"kind":"deployment"}`
- Group: `deployment/blobs`
- Role: `none`

### `deployment/vfs/snapshots/copy`

**Copy a VFS snapshot between universes**

Copies the committed manifest and exactly its files. Registers the same immutable snapshot in the target without moving workspace heads. Safe to retry.

- HTTP: `POST /api/v1/deployment/vfs/snapshots/copy`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: JSON object: `snapshotRef`, `sourceUniverseId`, `targetUniverseId`
- Access: `{"kind":"deployment"}`
- Group: `deployment/vfs`
- Role: `none`

### `deployment/universes/create`

**Create a universe**

Creates a universe for an explicit UUID with optional handle, metadata, protection, future expiry and shared vaults. Protection and expiry are mutually exclusive. Idempotent: existing universes retain all settings. A claimed handle or deleting/deleted UUID returns conflict.

- HTTP: `POST /api/v1/universes`
- Success: `200`, `201` (`created: true` selects 201; false selects 200)
- Transfer: `json`
- Query: none
- Request body: JSON object: `expiresAtMs`, `handle`, `metadata`, `protected`, `universeId`, `vaults`
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/universes/list`

**List universes**

Returns deployment-wide summaries, including metadata, protection, expiry and deleting universes. The metadata filter requires every supplied key/value pair. Aggregate counts and last session activity are approximate.

- HTTP: `GET /api/v1/universes`
- Success: `200`
- Transfer: `json`
- Query: `metadata`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/universes/read`

**Read a universe**

Returns one deployment tenant summary, addressed by UUID or active handle, with aggregate session, workspace, profile, and blob usage. Deleting universes remain readable by UUID. A permanently deleted UUID returns gone with its deletion record; an unknown UUID returns notFound.

- HTTP: `GET /api/v1/universes/{universe}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/universes/configuration/put`

**Update universe configuration**

Updates supplied displayName, metadata and protected. Omitted fields retain their values; metadata replaces the complete map. Protection refuses deletion and cannot coexist with an expiry. Clearing protection is explicit and never implied by deletion.

- HTTP: `PUT /api/v1/universes/{universe}/configuration`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: JSON object: `displayName`, `metadata`, `protected`
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/universes/expiry/put`

**Set or clear universe expiry**

Sets a future Unix timestamp or clears expiry with explicit null. Protected universes cannot have an expiry. Expiry starts the normal deletion process, attributed to the runtime; activity does not extend it.

- HTTP: `PUT /api/v1/universes/{universe}/expiry`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: JSON object: `expiresAtMs`
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/universes/handle/put`

**Rename a universe**

Changes the deployment-unique handle without changing the universe UUID or resources. The previous handle is released: requests and URLs that use it stop reaching this universe, and another universe may claim it. Claiming another universe's handle returns a conflict. Does not create a universe.

- HTTP: `PUT /api/v1/universes/{universe}/handle`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: JSON object: `handle`
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/universes/delete`

**Request universe deletion**

Refuses protected universes. Immediately fences an unprotected universe and releases its handle. A background worker removes schedules, workflows, environments, objects and rows. Repeated requests return deleting or deleted; unknown IDs return notFound.

- HTTP: `DELETE /api/v1/universes/{universe}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/universes`
- Role: `none`

### `deployment/environment-providers/put`

**Put an environment provider**

Sets the controller endpoint, optional data route base and optional write-only bearer credential (kept when omitted, removed by clearCredential). Universes need explicit bindings to use the provider. The controller is probed: a definitive refusal is invalidRequest, unreachable is accepted.

- HTTP: `PUT /api/v1/environment-providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `providerId` → `providerId`
- Request body: JSON object: `clearCredential`, `controllerEndpoint`, `credential`, `dataRouteBase`, `displayName`
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/environment-providers/list`

**List environment providers**

Returns every deployment-registered provider with its controller endpoint, data route base, and whether a credential is stored.

- HTTP: `GET /api/v1/environment-providers`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/environment-providers/read`

**Read an environment provider**

Returns one deployment-registered provider with its controller endpoint, data route base, and whether a credential is stored.

- HTTP: `GET /api/v1/environment-providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `providerId` → `providerId`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/environment-providers/delete`

**Delete an environment provider**

Deletes a deployment provider only when no universe binding and no non-closed environment references it.

- HTTP: `DELETE /api/v1/environment-providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `providerId` → `providerId`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/environment-providers/bindings/put`

**Put an environment provider binding**

Allows one universe to use a deployment provider. Repeating it changes nothing.

- HTTP: `PUT /api/v1/universes/{universe}/deployment-provider-bindings/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`, `providerId` → `providerId`
- Request body: empty JSON object or no body
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/environment-providers/bindings/replace`

**Replace a universe's environment provider bindings**

Atomically sets the complete set of providers this universe may use. All providers must exist. Duplicates are ignored and retained bindings keep their timestamps. The universe loses access to routes on removed providers. Existing environments remain listed and can be closed.

- HTTP: `PUT /api/v1/universes/{universe}/deployment-provider-bindings`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: JSON object: `providerIds`
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/environment-providers/bindings/delete`

**Delete an environment provider binding**

Stops a universe from using a provider. Its open environments on the provider lose access until it is bound again.

- HTTP: `DELETE /api/v1/universes/{universe}/deployment-provider-bindings/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`, `providerId` → `providerId`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/environment-providers`
- Role: `none`

### `deployment/vaults/create`

**Create a shared vault**

Creates a vault of credentials and model providers that universes can be given, under a deployment-unique handle, with optional UUID, display name and metadata. Idempotent by handle: an existing vault with the handle is returned unchanged with created false. A UUID that belongs to a universe or another vault returns conflict.

- HTTP: `POST /api/v1/vaults`
- Success: `200`, `201` (`created: true` selects 201; false selects 200)
- Transfer: `json`
- Query: none
- Request body: JSON object: `displayName`, `handle`, `metadata`, `vaultId`
- Access: `{"kind":"deployment"}`
- Group: `deployment/vaults`
- Role: `none`

### `deployment/vaults/list`

**List shared vaults**

Returns every shared vault ordered by handle, with how many universes have it. The metadata filter requires every supplied key/value pair. A universe's own vault is not listed.

- HTTP: `GET /api/v1/vaults`
- Success: `200`
- Transfer: `json`
- Query: `metadata`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/vaults`
- Role: `none`

### `deployment/vaults/read`

**Read a shared vault**

Returns one shared vault, addressed by UUID or handle, with how many universes have it. A universe's own vault is not addressed here; the vault methods reach it by the universe's id.

- HTTP: `GET /api/v1/vaults/{vault}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/vaults`
- Role: `none`

### `deployment/vaults/put`

**Update a shared vault**

Updates the supplied handle, displayName and metadata. Omitted fields keep their values; metadata replaces the complete map. A new handle releases the previous one, so requests using it stop reaching the vault. Claiming another vault's handle returns conflict.

- HTTP: `PUT /api/v1/vaults/{vault}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`
- Request body: JSON object: `displayName`, `handle`, `metadata`
- Access: `{"kind":"deployment"}`
- Group: `deployment/vaults`
- Role: `none`

### `deployment/vaults/delete`

**Delete a shared vault**

Deletes a shared vault with every provider and credential it holds. Refused while any universe has the vault; remove it from their vault lists first.

- HTTP: `DELETE /api/v1/vaults/{vault}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/vaults`
- Role: `none`

### `deployment/universes/vaults/put`

**Set a universe's shared vaults**

Replaces the shared vaults a universe uses, by UUID or handle, in lookup order after its own vault, which is never listed. At most seven. Refused when it would remove a vault that one of the universe's MCP servers or environment bindings still refers to; the error names them. Applies from the next request. Returns the universe's list as vaults/list does.

- HTTP: `PUT /api/v1/universes/{universe}/vaults`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `universe` → `universe`
- Request body: JSON object: `vaults`
- Access: `{"kind":"deployment"}`
- Group: `deployment/vaults`
- Role: `none`

### `deployment/model-catalog/read`

**Read the model catalog**

Returns the built-in model catalog merged with the deployment's catalog files: the files in the order they apply, default models, provider allow and deny lists, and every entry with the file that set each field. Reads the files only and never contacts a provider, so it shows no listed models or reported facts.

- HTTP: `GET /api/v1/model-catalog`
- Success: `200`
- Transfer: `json`
- Query: none
- Request body: none
- Access: `{"kind":"deployment"}`
- Group: `deployment/model-catalog`
- Role: `none`


## Vault operations

### `credentials/create`

**Create a credential**

Encrypts the secret on receipt and returns only metadata; an id in use is a conflict. With oauth, the secret is an access token the runtime refreshes through the given token endpoint. Brokered is the default and exposure is immutable; only a retrievable credential can be leased or bound. In a shared vault a brokered credential needs an audience.

- HTTP: `POST /api/v1/vaults/{vault}/credentials`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`
- Request body: JSON object: `audience`, `credentialId`, `displayName`, `expiresAtMs`, `exposure`, `metadata`, `oauth`, `providerId`, `scopes`, `secret`, `subjectHint`
- Access: `{"action":"configure","kind":"vault"}`
- Group: `credentials`
- Role: `none`

### `credentials/list`

**List credentials**

Lists non-secret metadata of the vault's credentials, optionally filtered by status.

- HTTP: `GET /api/v1/vaults/{vault}/credentials`
- Success: `200`
- Transfer: `json`
- Query: `status`
- Path input fields: `vault` → `vault`
- Request body: none
- Access: `{"action":"read","kind":"vault"}`
- Group: `credentials`
- Role: `none`

### `credentials/read`

**Read credential metadata**

Returns creator attribution, provider binding, scopes, audience, expiry, status, and secret-presence flags; the secret and any refresh token are never returned.

- HTTP: `GET /api/v1/vaults/{vault}/credentials/{credentialId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `credentialId` → `credentialId`
- Request body: none
- Access: `{"action":"read","kind":"vault"}`
- Group: `credentials`
- Role: `none`

### `credentials/put`

**Declare a token credential**

Makes the token credential of this id exist with these settings. A supplied secret replaces a different stored one; without one the stored secret is kept, or a new credential has none and fails every use until set. In a shared vault a brokered credential needs an audience. Conflict: another kind of credential, a revoked one, or changed exposure.

- HTTP: `PUT /api/v1/vaults/{vault}/credentials/{credentialId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `credentialId` → `credentialId`
- Request body: JSON object: `audience`, `displayName`, `dryRun`, `expiresAtMs`, `exposure`, `metadata`, `providerId`, `scopes`, `secret`, `subjectHint`
- Access: `{"action":"configure","kind":"vault"}`
- Group: `credentials`
- Role: `none`

### `credentials/revoke`

**Revoke a credential**

Marks the credential unusable by token consumers while retaining non-secret audit metadata. In a shared vault this applies to every universe that has the vault, from its next request.

- HTTP: `POST /api/v1/vaults/{vault}/credentials/{credentialId}/revoke`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `credentialId` → `credentialId`
- Request body: empty JSON object or no body
- Access: `{"action":"configure","kind":"vault"}`
- Group: `credentials`
- Role: `none`

### `providers/create`

**Register a credential provider**

Creates a model provider or GitHub App under the given id or an allocated one; an id in use is a conflict. API keys and private keys are encrypted on receipt and later shown only as hasSecret. A shared vault refuses a model provider that authenticates with a sign-in credential, and a new provider there is not bindable unless set.

- HTTP: `POST /api/v1/vaults/{vault}/providers`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`
- Request body: JSON object: `bindable`, `config`, `displayName`, `providerId`, `secret`
- Access: `{"action":"configure","kind":"vault"}`
- Group: `providers`
- Role: `none`

### `providers/list`

**List credential providers**

Lists non-secret model provider and GitHub App records of the vault.

- HTTP: `GET /api/v1/vaults/{vault}/providers`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`
- Request body: none
- Access: `{"action":"read","kind":"vault"}`
- Group: `providers`
- Role: `none`

### `providers/read`

**Read credential provider metadata**

Returns provider kind, non-secret configuration, secret-presence state, bindable setting and status; stored secrets are never returned.

- HTTP: `GET /api/v1/vaults/{vault}/providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `providerId` → `providerId`
- Request body: none
- Access: `{"action":"read","kind":"vault"}`
- Group: `providers`
- Role: `none`

### `providers/put`

**Declare a credential provider**

Makes the provider of this id exist with this configuration and, if given, this secret; one left out is kept, removed only by clearSecret. One that differs is rewritten in place after validation. Endpoint header credentials come from the same vault. A shared vault refuses a model provider that signs in, and a new provider there is not bindable unless set.

- HTTP: `PUT /api/v1/vaults/{vault}/providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `providerId` → `providerId`
- Request body: JSON object: `bindable`, `clearSecret`, `config`, `displayName`, `dryRun`, `secret`
- Access: `{"action":"configure","kind":"vault"}`
- Group: `providers`
- Role: `none`

### `providers/delete`

**Delete a credential provider**

Deletes the provider record and its directly stored secret; separately stored credentials remain independent records. Universes that use the provider stop finding it from their next request.

- HTTP: `DELETE /api/v1/vaults/{vault}/providers/{providerId}`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `providerId` → `providerId`
- Request body: none
- Access: `{"action":"configure","kind":"vault"}`
- Group: `providers`
- Role: `none`

### `providers/installations/list`

**List GitHub App installations**

Uses the private key of a GitHub App registered in the vault to query the installations it can reach and returns their account and permission metadata without tokens.

- HTTP: `GET /api/v1/vaults/{vault}/providers/{providerId}/installations`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `providerId` → `providerId`
- Request body: none
- Access: `{"action":"configure","kind":"vault"}`
- Group: `providers`
- Role: `none`

### `providers/installations/connect`

**Connect a GitHub App installation**

Creates or refreshes a vault credential for one installation of a GitHub App in the vault: the one named by id or account, else its only one. No token is returned; the broker mints short-lived ones on use. Only a retrievable credential can be bound or leased. In a shared vault every universe that has the vault gets tokens with the installation's full reach.

- HTTP: `POST /api/v1/vaults/{vault}/providers/{providerId}/installations/connect`
- Success: `200`
- Transfer: `json`
- Query: none
- Path input fields: `vault` → `vault`, `providerId` → `providerId`
- Request body: JSON object: `account`, `credentialId`, `displayName`, `exposure`, `installationId`
- Access: `{"action":"configure","kind":"vault"}`
- Group: `providers`
- Role: `none`

